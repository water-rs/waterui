use super::ViewBuilder;
use super::headless::HeadlessPlatformWindow;
use super::window::{CapturedSnapshot, root_window};
use super::{
    FrameMode, FrameReader, RenderDiagnosticsConfig, RuntimeWindow, advance_runtime,
    axes_whose_limits_changed, clamp_window_size, handle_input_events, pump_window_semantics,
    render_window, render_window_with_capture, reports_ui_idle, schedule_animation_update,
    schedule_redraw_or_refresh,
};
#[cfg(hydrolysis_gpu_painter)]
use super::{WindowFrame, acquire_surface_frame, surface_error_requires_reconfigure};
use crate::platform::{
    InputEvent, OffscreenPainter, OffscreenTarget as _, PaintedWindow as _, PlatformWindow as _,
};
#[cfg(hydrolysis_gpu_painter)]
use crate::platform::{
    OffscreenGpuContext, OffscreenSurface, SurfaceError, SurfaceFrame, SurfaceProvider,
};
use crate::renderer::tests::{MinimalTestTheme, test_environment};
use crate::renderer::{FontFamilyResolution, HydrolysisRenderer, InteractionKey};
use crate::text::ParleyEngine;
use crate::theme::TextCaretMotion;
use core::time::Duration;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;
use waterui::component::list::List;
use waterui::window::Window;
use waterui::{Binding, Signal, ViewExt as _};
use waterui_animation::animation::Animation;
use waterui_core::id::SelfId;
use waterui_core::{AnyView, Environment, binding};
use waterui_graphics::Color;
use waterui_layout::scroll::ScrollController;

#[test]
fn changed_rebuild_input_wakes_platform_window() {
    let mut runtime = test_runtime_window(&test_environment());
    runtime.clear_frame_mode();
    runtime.renderer.root_cell().mark_layout();

    schedule_redraw_or_refresh(&mut runtime, true);

    assert!(runtime.mode.is_pending());
    assert!(
        runtime.platform.take_redraw_request(),
        "rebuild input must wake the platform event loop for the next frame"
    );
}

#[test]
fn changed_reactive_input_refreshes_retained_tree() {
    let mut runtime = test_runtime_window(&test_environment());
    runtime.clear_frame_mode();
    runtime.renderer.context_mark_layout();

    schedule_redraw_or_refresh(&mut runtime, true);

    assert!(
        runtime.mode == FrameMode::Refresh,
        "a pending reactive patch must be sampled before presenting the next frame"
    );
    assert!(
        runtime.platform.take_redraw_request(),
        "reactive input must wake the platform event loop"
    );
}

#[test]
fn changed_scroll_input_schedules_a_full_frame_and_wakes_platform_window() {
    let mut runtime = test_runtime_window(&test_environment());
    runtime.clear_frame_mode();

    // A consumed scroll schedules the one per-frame pass — patch, layout,
    // re-encode — like every other content change.
    schedule_redraw_or_refresh(&mut runtime, true);

    assert!(runtime.mode.is_pending());
    assert!(
        runtime.mode == FrameMode::Refresh,
        "every awake frame runs the full pass, layout included"
    );
    assert!(
        runtime.platform.take_redraw_request(),
        "scroll input must wake the platform event loop for the next frame"
    );
}

#[test]
fn animation_ticks_schedule_full_frames() {
    let mut runtime = test_runtime_window(&test_environment());
    runtime.clear_frame_mode();

    schedule_animation_update(&mut runtime, true);

    assert!(runtime.mode.is_pending());
    assert!(
        runtime.mode == FrameMode::Animate,
        "an animation tick schedules the same full frame as any content change, \
         marked as continuation work rather than an unapplied update"
    );
}

#[cfg(hydrolysis_gpu_painter)]
#[test]
fn only_invalid_swap_chains_require_surface_reconfiguration() {
    assert!(surface_error_requires_reconfigure(SurfaceError::Lost));
    assert!(surface_error_requires_reconfigure(SurfaceError::Outdated));
    assert!(!surface_error_requires_reconfigure(SurfaceError::Timeout));
    assert!(!surface_error_requires_reconfigure(SurfaceError::Occluded));
}

#[cfg(hydrolysis_gpu_painter)]
#[test]
fn invalid_swap_chain_is_reconfigured_and_retried_in_the_same_frame() {
    let mut surface = RecoveringSurface::new(SurfaceError::Outdated);

    let frame = acquire_surface_frame(&mut surface)
        .expect("surface acquisition must recover after reconfiguration");

    assert_eq!(surface.acquire_count, 2);
    assert_eq!(surface.resize_count, 1);
    surface.present(frame);
}

#[test]
fn text_caret_tick_wakes_redraw_without_layout_rebuild() {
    let mut runtime = test_runtime_window(&test_environment());
    let now = Instant::now();
    let motion = TextCaretMotion::new(Duration::from_millis(1_000), Duration::from_millis(16), 0.2);
    runtime.renderer.set_frame_instant(now);
    runtime.renderer.set_text_caret_motion(motion);
    // Focus by identity: the caret animates off the focused field's identity, and
    // this runtime emits no text-input targets, so there is no position to name.
    // Every focused key has an owner; the root cell owns this one.
    let focused_field = Rc::new(());
    let key = InteractionKey::for_rc(&focused_field, 0);
    runtime.renderer.bind_root_owned_key(&key);
    assert!(runtime.renderer.set_focused_text_input_key(Some(key)));
    assert!(runtime.renderer.root_is_dirty());
    assert!(
        !runtime
            .renderer
            .root_marks()
            .contains(crate::renderer::Dirty::STRUCTURE)
    );
    assert!(runtime.renderer.take_patch_request());
    runtime.clear_frame_mode();
    assert!(!runtime.platform.take_redraw_request());

    let deadline = now
        .checked_add(motion.frame_interval())
        .expect("test caret deadline overflow");
    let env = Environment::new();

    assert!(advance_runtime(&mut runtime, &env, deadline).is_some());
    assert!(
        !runtime.mode.is_pending(),
        "the caret repaints through the transient text-input overlay on present; \
         a tick must not schedule retained-scene work, or an idle window could \
         never stay idle"
    );
    assert!(runtime.renderer.take_redraw_request());
    assert!(runtime.platform.take_redraw_request());
}

/// A hidden window parks the pump: no frame renders, no wake deadline or
/// platform redraw is posted, and work armed while hidden stays armed —
/// the contract's "no frames, no wakes, no GPU pulls" half. Un-hiding
/// renders exactly one frame from the current state, not a replay of the
/// frames that were skipped.
#[test]
fn hidden_window_parks_the_pump_and_restores_exactly_one_frame() {
    let env = test_environment();
    let mut runtime = test_runtime_window(&env);
    let mut now = Instant::now();

    // Settle the mount frames; the window goes idle on its own.
    let idle_frames = drive_until_idle(&mut runtime, &env, &mut now, 60);
    assert!(idle_frames < 60, "the window never went idle before hiding");
    let presented_before = runtime.presented_frames;

    runtime.set_hidden(true);
    // Work that lands while hidden stays armed: neither the pump tick nor
    // a platform redraw already in flight when the window hid may render it.
    runtime.renderer.root_cell().mark_layout();
    now += Duration::from_millis(32);
    assert!(
        advance_runtime(&mut runtime, &env, now).is_none(),
        "a hidden window reports no wake deadline"
    );
    assert!(
        !render_window(&mut runtime, &env, &mut || false).presented(),
        "a hidden window presents no frame"
    );
    runtime.platform.request_redraw();
    assert!(
        !render_window(&mut runtime, &env, &mut || false).presented(),
        "a stale in-flight wake renders nothing either"
    );
    assert_eq!(
        runtime.presented_frames, presented_before,
        "frames presented while hidden"
    );
    let _ = runtime.platform.take_redraw_request();
    assert!(
        !runtime.platform.take_redraw_request(),
        "a hidden window posts no wakes — armed work stays armed"
    );

    // Visibility returns: the armed rebuild and the refresh the un-hide
    // schedules produce exactly one frame, and the pump idles after it.
    runtime.set_hidden(false);
    assert!(runtime.mode.is_pending(), "un-hiding must arm a refresh");
    let mut rendered = 0;
    for _ in 0..10 {
        now += Duration::from_millis(16);
        let _ = advance_runtime(&mut runtime, &env, now);
        let wake = runtime.mode.is_pending() | runtime.platform.take_redraw_request();
        if !wake {
            break;
        }
        if render_window(&mut runtime, &env, &mut || false).presented() {
            rendered += 1;
        }
    }
    assert_eq!(rendered, 1, "un-hiding must render exactly one frame");
}

/// A surface that fails for good — here, a device whose recovery budget ran
/// out — ends the window's rendering: the frame reports the failure and the
/// pump asks for no further frame, instead of spinning on redraws that would
/// fail the same way forever.
#[test]
#[cfg(hydrolysis_gpu_painter)]
fn a_terminal_frame_failure_requests_no_further_frame() {
    let env = test_environment();
    let gpu = OffscreenGpuContext::for_tests();
    let platform = HeadlessPlatformWindow::on_painter(&OffscreenPainter::Gpu(gpu.clone()), 16, 16);
    let mut runtime = runtime_window_with_platform(Window::new("", || ()), platform, &env);
    let mut now = Instant::now();
    assert!(
        drive_until_idle(&mut runtime, &env, &mut now, 60) < 60,
        "the window never went idle"
    );

    // The device dies and every rebuild fails until the budget runs out.
    runtime
        .platform
        .surface()
        .gpu()
        .device_loss()
        .simulate_loss("gone for good");
    let unrecoverable = (0..=crate::platform::MAX_UNPRODUCTIVE_LOSSES)
        .find_map(|_| {
            gpu.recoverable()
                .ensure_live(|_| Err("no adapter".to_owned()))
                .err()
        })
        .expect("failed rebuilds exhaust the recovery budget");

    runtime.request_refresh();
    let _ = runtime.platform.take_redraw_request();
    match render_window(&mut runtime, &env, &mut || false) {
        WindowFrame::Failed(crate::renderer::FrameError::DeviceUnrecoverable(error)) => {
            assert_eq!(error.reason(), unrecoverable.reason());
        }
        other => panic!("an unrecoverable device must end the window's rendering, got {other:?}"),
    }
    assert!(!runtime.mode.is_pending(), "a failed frame arms no refresh");
    assert!(
        !runtime.platform.take_redraw_request(),
        "a failed frame posts no redraw"
    );
}

/// An animation in flight does not wake a hidden pump: no gesture
/// deadline, no platform redraw — the armed wake the visible pump would
/// post simply never runs.
#[test]
fn hidden_window_reports_no_deadline_for_an_armed_animation() {
    let mut runtime = test_runtime_window(&test_environment());
    let now = Instant::now();
    let motion = TextCaretMotion::new(Duration::from_millis(1_000), Duration::from_millis(16), 0.2);
    runtime.renderer.set_frame_instant(now);
    runtime.renderer.set_text_caret_motion(motion);
    let focused_field = Rc::new(());
    let key = InteractionKey::for_rc(&focused_field, 0);
    runtime.renderer.bind_root_owned_key(&key);
    assert!(runtime.renderer.set_focused_text_input_key(Some(key)));

    let env = Environment::new();
    let deadline = now
        .checked_add(motion.frame_interval())
        .expect("test caret deadline overflow");

    // The same arm the caret test proves wakes a visible pump.
    runtime.set_hidden(true);
    assert!(
        advance_runtime(&mut runtime, &env, deadline).is_none(),
        "an armed caret animation must not wake a hidden window"
    );
    assert!(
        !runtime.platform.take_redraw_request(),
        "an armed caret animation must not post a redraw while hidden"
    );
    assert!(
        !render_window(&mut runtime, &env, &mut || false).presented(),
        "a hidden window presents no frame"
    );
}

/// The pump's "first frame presented; ui idle" readiness line must stay
/// quiet while parked: the Choreographer wake a parked pump cannot unpost
/// presents nothing, and a present-named line there reads as a frame
/// presented while hidden — the false positive a device run counts.
#[test]
fn hidden_window_reports_no_ui_idle_readiness() {
    assert!(
        !reports_ui_idle(true, false, true),
        "a parked pump must not report 'first frame presented; ui idle'"
    );
    assert!(
        reports_ui_idle(true, false, false),
        "a visible pump going idle after presenting reports readiness"
    );
    assert!(
        !reports_ui_idle(false, false, false),
        "readiness requires a presented frame"
    );
    assert!(
        !reports_ui_idle(true, true, false),
        "readiness requires the pump to be idle"
    );
}

/// The un-hide contract hosts without an about-to-wait pass rely on:
/// `sync_occlusion_and_post_restore` posts exactly one restore wake when
/// the platform report flips the pump back to visible. It is what the
/// Android host calls from `set_visible` and `surface_resized` — the
/// resize that gives a band parked on a 0x0 attach its real extent —
/// where only a Choreographer post reaches the frame scheduler.
/// `sync_occlusion` itself must never post: a winit desktop's platform
/// delivers its own restore event, and a second post would double the
/// restore frame.
#[test]
fn un_hide_sync_posts_exactly_one_restore_wake() {
    let mut runtime = test_runtime_window(&test_environment());
    runtime.platform.set_occluded(true);
    runtime.sync_occlusion();
    assert!(runtime.is_hidden(), "an occluded report must park the pump");
    assert!(
        !runtime.platform.take_redraw_request(),
        "sync_occlusion arms only — the restore post is the host's choice"
    );

    runtime.platform.set_occluded(false);
    runtime.sync_occlusion_and_post_restore();
    assert!(!runtime.is_hidden(), "a clear report must unpark the pump");
    assert!(
        runtime.platform.take_redraw_request(),
        "un-hiding through the posting sync must wake the frame scheduler"
    );
    assert!(
        !runtime.platform.take_redraw_request(),
        "the restore wake is a single post, not a stream"
    );

    // Re-syncing a window already visible posts nothing again.
    runtime.sync_occlusion_and_post_restore();
    assert!(
        !runtime.platform.take_redraw_request(),
        "a sync that did not un-hide posts no wake"
    );
}

/// `request_redraw`'s hidden gate: callers outside `advance_runtime` —
/// the winit runner's cross-window rebuild flush, GPU settle wakes, a
/// stale in-flight platform post — reach the platform's redraw post
/// directly, and a parked window must absorb them. Without the gate each
/// of those would keep waking a hidden pump.
#[test]
fn a_hidden_window_absorbs_direct_redraw_requests() {
    let mut runtime = test_runtime_window(&test_environment());
    let _ = runtime.platform.take_redraw_request();

    runtime.set_hidden(true);
    runtime.request_redraw();
    assert!(
        !runtime.platform.take_redraw_request(),
        "a hidden window must not reach the platform redraw post"
    );

    runtime.set_hidden(false);
    runtime.request_redraw();
    assert!(
        runtime.platform.take_redraw_request(),
        "a visible window's redraw request must reach the platform"
    );
}

/// The window's effective size limits reach the platform: the content's
/// measured minimum is the default, the maximum stays unbounded unless the
/// app pins one, and explicit limits override both.
#[test]
fn window_size_limits_reach_the_platform_window() {
    use waterui_core::layout::Size;
    use waterui_layout::frame::Frame;

    // Content with finite bounds declares no stretch axis, so the measured
    // minimum reaches the platform while the maximum stays open — the window
    // resizes and maximizes with the content laid out inside it.
    let content = || {
        Frame::new(())
            .min_width(200.0)
            .min_height(100.0)
            .max_width(640.0)
            .max_height(480.0)
    };
    let window = Window::new("", content);
    let mut runtime = runtime_window_for(window, &test_environment());
    let env = Environment::new();
    let _ = super::pump_window_semantics(&mut runtime, &env);
    let (min, max) = runtime
        .platform
        .applied_size_limits()
        .expect("runner must apply size limits on the pump");
    assert_eq!(min, Some(Size::new(200.0, 100.0)));
    assert_eq!(max, None);

    // Explicit limits win over the content-derived ones on both axes.
    let window = Window::new("", content)
        .min_size(Size::new(300.0, 150.0))
        .max_size(Size::new(640.0, 480.0));
    let mut runtime = runtime_window_for(window, &test_environment());
    let _ = super::pump_window_semantics(&mut runtime, &env);
    let (min, max) = runtime
        .platform
        .applied_size_limits()
        .expect("runner must apply size limits on the pump");
    assert_eq!(min, Some(Size::new(300.0, 150.0)));
    assert_eq!(max, Some(Size::new(640.0, 480.0)));
}

/// Clamping only moves an axis that falls outside the new limits, to the
/// nearer bound; a size inside the limits passes through untouched.
#[test]
fn clamp_window_size_only_moves_out_of_bounds_axes() {
    use waterui_core::layout::Size;

    let min = Some(Size::new(200.0, 100.0));
    let max = Some(Size::new(640.0, 480.0));

    // Inside the limits: untouched — a re-measure keeps the user's size.
    assert_eq!(
        clamp_window_size(Size::new(400.0, 300.0), min, max, (true, true)),
        Size::new(400.0, 300.0)
    );
    // Below the minimum: lifted to it.
    assert_eq!(
        clamp_window_size(Size::new(50.0, 300.0), min, max, (true, true)),
        Size::new(200.0, 300.0)
    );
    // Above the maximum: pulled down to it.
    assert_eq!(
        clamp_window_size(Size::new(800.0, 300.0), min, max, (true, true)),
        Size::new(640.0, 300.0)
    );
    // Out of bounds on one axis only: the other axis passes through.
    assert_eq!(
        clamp_window_size(Size::new(50.0, 700.0), min, max, (true, true)),
        Size::new(200.0, 480.0)
    );
    // An inverted range floors the maximum at the minimum rather than
    // reporting an empty box.
    assert_eq!(
        clamp_window_size(
            Size::new(400.0, 300.0),
            Some(Size::new(700.0, 100.0)),
            Some(Size::new(640.0, 480.0)),
            (true, true),
        ),
        Size::new(700.0, 300.0)
    );
}

/// A re-apply clamps only the axes whose applied limits changed: a
/// width-only move never snaps the height, and the first apply — with no
/// previous limits — moves no axis at all, so a launch frame below the
/// content minimum keeps its size until that axis's own limit moves.
#[test]
fn a_reapply_clamps_only_the_axes_whose_limits_changed() {
    use waterui_core::layout::Size;

    let installed = (Some(Size::new(200.0, 100.0)), Some(Size::new(640.0, 480.0)));
    let wider_min = (Some(Size::new(500.0, 100.0)), Some(Size::new(640.0, 480.0)));
    let taller_max = (Some(Size::new(200.0, 100.0)), Some(Size::new(640.0, 400.0)));

    // The first apply has no previous limits: it installs, moving no axis.
    assert_eq!(axes_whose_limits_changed(None, installed), (false, false));
    // A width-only move names the width axis; a height-max move the height.
    assert_eq!(
        axes_whose_limits_changed(Some(installed), wider_min),
        (true, false)
    );
    assert_eq!(
        axes_whose_limits_changed(Some(installed), taller_max),
        (false, true)
    );
    // An identical re-apply moves nothing.
    assert_eq!(
        axes_whose_limits_changed(Some(installed), installed),
        (false, false)
    );

    // The frame therefore clamps on the moved axis only: 90 is below the
    // height minimum, yet stays put while only the width's limit moved —
    // and lifts only when the height's own limit moves.
    let settled = Size::new(600.0, 90.0);
    assert_eq!(
        clamp_window_size(settled, wider_min.0, wider_min.1, (true, false)),
        Size::new(600.0, 90.0)
    );
    assert_eq!(
        clamp_window_size(settled, wider_min.0, wider_min.1, (true, true)),
        Size::new(600.0, 100.0)
    );
}

/// A root stretching on one axis — a text field, a row with a `Spacer`, a
/// frame pinned infinite on one side — leaves the window maximum unbounded
/// on both axes: the axis it does not claim is laid out inside a larger
/// offer per the layout spec, not capped to a measurement.
#[test]
fn stretch_axis_content_leaves_the_window_maximum_unbounded() {
    use waterui_layout::frame::Frame;

    let window = Window::new("", || {
        Frame::new(().size(100.0, 50.0)).max_width(f32::INFINITY)
    });
    let mut runtime = runtime_window_for(window, &test_environment());
    let _ = super::pump_window_semantics(&mut runtime, &test_environment());
    let (min, max) = runtime
        .platform
        .applied_size_limits()
        .expect("runner must apply size limits on the pump");
    assert!(min.is_some());
    assert_eq!(
        max, None,
        "a stretching root applies no window maximum on either axis"
    );
}

/// An app-pinned maximum may leave one axis unbounded explicitly: a `+∞`
/// component inside `Window::max_size` binds only the other axis — a window
/// past the bound clamps on that axis and keeps its size on the open one.
#[test]
fn an_infinite_max_size_component_leaves_that_axis_unbounded() {
    use waterui_core::layout::Size;

    let max = binding(Size::new(640.0, 480.0));
    let window = Window::new("", || ().size(100.0, 50.0)).max_size(max.clone());
    let env = test_environment();
    let mut runtime = runtime_window_for(window, &env);
    let _ = pump_window_semantics(&mut runtime, &env);

    // The user stretches the window past the pinned maximum.
    runtime.platform.push_event(InputEvent::Resize {
        width: 900,
        height: 700,
    });
    let _ = handle_input_events(&mut runtime, &env);
    let _ = pump_window_semantics(&mut runtime, &env);
    assert_eq!(
        *runtime.window.frame().snapshot().size(),
        Size::new(900.0, 700.0)
    );

    max.set(Size::new(500.0, f32::INFINITY));
    let _ = pump_window_semantics(&mut runtime, &env);
    let (_, applied_max) = runtime
        .platform
        .applied_size_limits()
        .expect("runner must apply size limits on the pump");
    assert_eq!(applied_max, Some(Size::new(500.0, f32::INFINITY)));
    assert_eq!(
        *runtime.window.frame().snapshot().size(),
        Size::new(500.0, 700.0),
        "the bounded axis clamps while the +∞ axis keeps the user size"
    );
}

/// A NaN in the app's `frame` binding is a programming error: the runner
/// reports it at the read, naming the field and the value, and reads the
/// component as zero rather than quietly repairing it deeper in the geometry
/// path.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "Window::frame.width must be finite, got NaN")
)]
fn a_nan_frame_reports_the_field_and_value() {
    use waterui::binding;
    use waterui_core::layout::{Point, Rect, Size};

    let frame = binding(Rect::new(Point::new(0.0, 0.0), Size::new(f32::NAN, 300.0)));
    let window = Window::new("", || ().size(100.0, 50.0)).frame(&frame);
    let mut runtime = runtime_window_for(window, &test_environment());
    let _ = pump_window_semantics(&mut runtime, &test_environment());
    let read = crate::platform::validated_window_frame(runtime.window.frame().snapshot());
    assert!(read.width().abs() < f32::EPSILON);
    assert!((read.height() - 300.0).abs() < f32::EPSILON);
}

/// The same trust boundary applies to the explicit size limits: a NaN
/// `min_size` is reported at the read naming the field, and the axis has no
/// minimum.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "Window::min_size.width must be finite, got NaN")
)]
fn a_nan_min_size_reports_the_field_and_value() {
    use waterui_core::layout::Size;

    let window = Window::new("", || ().size(100.0, 50.0)).min_size(Size::new(f32::NAN, 100.0));
    let mut runtime = runtime_window_for(window, &test_environment());
    let _ = pump_window_semantics(&mut runtime, &test_environment());
}

/// `max_size` accepts `+∞` per axis but nothing else non-finite: the axis is
/// reported and unbounded.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(
        expected = "Window::max_size.height must be finite or +inf for an unbounded axis, got NaN"
    )
)]
fn a_nan_max_size_reports_the_field_and_value() {
    use waterui_core::layout::Size;

    let window = Window::new("", || ().size(100.0, 50.0)).max_size(Size::new(640.0, f32::NAN));
    let mut runtime = runtime_window_for(window, &test_environment());
    let _ = pump_window_semantics(&mut runtime, &test_environment());
}

/// A platform that reports a scale factor that is not finite and positive is
/// reported, and the surface is taken at scale 1.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(expected = "hydrolysis runner: invalid scale factor 0")
)]
fn an_invalid_platform_scale_factor_reports_and_reads_as_one() {
    assert_eq!(
        super::window::create_bounds(200, 100, 0.0),
        kurbo::Rect::new(0.0, 0.0, 200.0, 100.0)
    );
}

/// A re-measure on a screen change updates the limits only: a user-set size
/// inside the new limits is left alone.
#[test]
#[expect(
    clippy::similar_names,
    reason = "the names follow the fixture domain vocabulary; renaming would obscure rather than clarify"
)]
fn a_remeasure_preserves_the_user_size_inside_the_new_limits() {
    use waterui_core::dynamic::watch;
    use waterui_core::layout::Size;

    let main = binding(false);
    let main_for_view = main.clone();
    let window = Window::new("", move || {
        let main = main_for_view.clone();
        watch(main, |main| {
            ().size(
                if main { 700.0 } else { 200.0 },
                if main { 500.0 } else { 100.0 },
            )
        })
    });
    let env = test_environment();
    let mut runtime = runtime_window_sized(window, 800, 600, &env);
    let _ = pump_window_semantics(&mut runtime, &env);

    // The user settles on a size beyond the loading screen's box.
    runtime.platform.push_event(InputEvent::Resize {
        width: 900,
        height: 700,
    });
    let _ = handle_input_events(&mut runtime, &env);
    let _ = pump_window_semantics(&mut runtime, &env);
    assert_eq!(
        *runtime.window.frame().snapshot().size(),
        Size::new(900.0, 700.0)
    );

    // The main screen re-measures: only the limits move.
    main.set(true);
    let _ = pump_window_semantics(&mut runtime, &env);
    let (min, max) = runtime
        .platform
        .applied_size_limits()
        .expect("runner must apply size limits on the pump");
    assert_eq!(min, Some(Size::new(700.0, 500.0)));
    assert_eq!(max, None);
    assert_eq!(
        *runtime.window.frame().snapshot().size(),
        Size::new(900.0, 700.0),
        "a re-measure must not override a user size inside the new limits"
    );
}

/// A re-measure clamps a user size that falls outside the new limits.
#[test]
fn a_remeasure_clamps_the_window_size_into_the_new_limits() {
    use waterui_core::dynamic::watch;
    use waterui_core::layout::Size;

    let main = binding(false);
    let main_for_view = main.clone();
    let window = Window::new("", move || {
        let main = main_for_view.clone();
        watch(main, |main| {
            ().size(
                if main { 700.0 } else { 200.0 },
                if main { 500.0 } else { 100.0 },
            )
        })
    });
    let env = test_environment();
    let mut runtime = runtime_window_sized(window, 800, 600, &env);
    let _ = pump_window_semantics(&mut runtime, &env);

    runtime.platform.push_event(InputEvent::Resize {
        width: 400,
        height: 300,
    });
    let _ = handle_input_events(&mut runtime, &env);
    let _ = pump_window_semantics(&mut runtime, &env);
    assert_eq!(
        *runtime.window.frame().snapshot().size(),
        Size::new(400.0, 300.0)
    );

    // The new screen's minimum is larger than the user size: the window clamps
    // into the new limits — and only the size moves, not the layout semantics.
    main.set(true);
    let _ = pump_window_semantics(&mut runtime, &env);
    assert_eq!(
        *runtime.window.frame().snapshot().size(),
        Size::new(700.0, 500.0),
        "a size outside the new limits clamps to the nearer bound"
    );
    let _ = pump_window_semantics(&mut runtime, &env);
    assert_eq!(runtime.platform.surface().size(), (700, 500));
}

/// An explicit `Window::max_size` wins over the user size: a window larger
/// than the pin clamps down to it.
#[test]
fn an_explicit_maximum_clamps_a_larger_window() {
    use waterui_core::layout::Size;

    // The pin is reactive: tightening it below the settled window size is a
    // limits change, so the window is clamped into it.
    let pinned_max = Binding::container(Size::new(2000.0, 2000.0));
    let window = Window::new("", || ()).max_size(pinned_max.clone());
    let mut runtime = runtime_window_sized(window, 800, 600, &test_environment());
    let _ = pump_window_semantics(&mut runtime, &Environment::new());
    assert_eq!(
        *runtime.window.frame().snapshot().size(),
        Size::new(800.0, 600.0),
        "a pin the window already satisfies leaves its size alone"
    );
    pinned_max.set(Size::new(500.0, 400.0));
    let _ = pump_window_semantics(&mut runtime, &Environment::new());
    assert_eq!(
        *runtime.window.frame().snapshot().size(),
        Size::new(500.0, 400.0),
        "tightening the app-pinned maximum clamps the window into it"
    );
}

#[test]
fn zero_layout_minimum_is_not_replaced_by_ideal_size() {
    use waterui_core::layout::{
        Layout, LayoutError, PlacementInput, ProposalSize, Rect, Size, SubView, SubviewPlacement,
        UnitPoint,
    };
    use waterui_layout::container::FixedContainer;

    #[derive(Debug)]
    struct IdealOnlyLayout;

    impl Layout for IdealOnlyLayout {
        fn resolve_extent(
            &self,
            input: PlacementInput,
            _children: &[&dyn SubView],
        ) -> Result<Rect, LayoutError> {
            Ok(input.bounds.align(input.extent()?, UnitPoint::TOP_LEADING))
        }

        fn size_that_fits(&self, proposal: ProposalSize, _children: &[&dyn SubView]) -> Size {
            Size::new(
                proposal.width.unwrap_or(500.0),
                proposal.height.unwrap_or(400.0),
            )
        }

        fn place(
            &self,
            _bounds: Rect,
            _proposal: ProposalSize,
            _children: &[&dyn SubView],
        ) -> Vec<SubviewPlacement> {
            Vec::new()
        }
    }

    let window = Window::new("", || FixedContainer::new(IdealOnlyLayout, ()));
    let mut runtime = runtime_window_for(window, &test_environment());
    let _ = super::pump_window_semantics(&mut runtime, &Environment::new());
    let (min, _) = runtime
        .platform
        .applied_size_limits()
        .expect("runner must apply size limits on the pump");

    assert!(
        approx::relative_eq!(min.expect("content-derived minimum must exist").width, 0.0),
        "a valid zero minimum must not fall back to the content's ideal width: left {:?}, right {:?}",
        min.expect("content-derived minimum must exist").width,
        0.0
    );
}

/// The reported minimum must be a box the content can actually occupy: text
/// re-wraps at the minimum width, so the minimum height is the wrapped height,
/// not the single-line height a per-axis probe reports.
#[test]
fn window_minimum_is_the_coupled_box_not_independent_axes() {
    use waterui::prelude::text;

    let env = test_environment();
    let minimum_of = |content: &'static str| {
        let window = Window::new("", move || text(content));
        let mut runtime = runtime_window_for(window, &env);
        let _ = super::pump_window_semantics(&mut runtime, &env);
        runtime
            .platform
            .applied_size_limits()
            .expect("runner must apply size limits on the pump")
            .0
            .expect("content-derived minimum must exist")
    };

    // Five words collapse to one word per line at the minimum width, so the
    // window's minimum height must be five text lines — the per-axis probes
    // used to report one line here, a box the content could never fit in.
    let wrapped = minimum_of("AAAA AAAA AAAA AAAA AAAA");
    let single_line = minimum_of("AAAA");
    assert!(
        wrapped.height >= single_line.height * 4.0,
        "minimum {wrapped:?} must be the height the text needs at its minimum \
         width, not the single-line height {single_line:?}"
    );
    assert!(
        wrapped.width <= single_line.width * 2.0,
        "minimum width {wrapped:?} should be word-granular, not the full line"
    );
}

#[test]
fn rapid_resize_events_keep_the_retained_tree_at_the_latest_size() {
    use std::{cell::Cell, rc::Rc};

    let build_count = Rc::new(Cell::new(0));
    let window = Window::new("", {
        let build_count = Rc::clone(&build_count);
        move || build_count.set(build_count.get() + 1)
    });
    let env = test_environment();
    let mut runtime = runtime_window_for(window, &env);
    // The rendered idle-drive below resolves the window's background through
    // the theme, so the test runs against the installed test theme.
    let _ = pump_window_semantics(&mut runtime, &env);
    assert_eq!(build_count.get(), 1);

    runtime.platform.push_event(InputEvent::Resize {
        width: 960,
        height: 720,
    });
    runtime.platform.push_event(InputEvent::Resize {
        width: 320,
        height: 240,
    });
    runtime.platform.push_event(InputEvent::Resize {
        width: 640,
        height: 480,
    });
    let _ = handle_input_events(&mut runtime, &env);
    let _ = pump_window_semantics(&mut runtime, &env);

    assert_eq!(
        build_count.get(),
        1,
        "resize must retain the existing view tree"
    );
    assert_eq!(runtime.platform.surface().size(), (640, 480));
    approx::assert_relative_eq!(runtime.window.frame().snapshot().width(), 640.0);
    approx::assert_relative_eq!(runtime.window.frame().snapshot().height(), 480.0);

    // The runtime's own `frame` write on a resize must not loop
    // (water-rs/waterui#2131): the declaration's subscription requests one
    // bounded refresh, then the window goes idle and stays idle.
    let mut now = Instant::now();
    let settle = drive_until_idle(&mut runtime, &env, &mut now, 60);
    assert!(
        settle < 60,
        "the resize must not loop: the window stayed awake for {settle} frames"
    );
}

/// A window declaration input changed while the pump is parked must still
/// reach it: `RuntimeWindow` holds a subscription on every reactive input
/// of the declaration for the window's lifetime, so `handle().set_background`
/// or a `title` write on an idle window requests a frame — and the frame the
/// background write produces paints the new clear colour (water-rs/waterui#2131).
#[test]
fn an_idle_window_repaints_when_its_background_changes() {
    let title = binding(waterui_core::Str::from("old title"));
    let window = Window::new(title.clone(), || ());
    let handle = window.handle();
    let env = test_environment();
    let mut runtime = runtime_window_sized(window, 16, 16, &env);
    let mut now = Instant::now();

    let idle_frames = drive_until_idle(&mut runtime, &env, &mut now, 60);
    assert!(idle_frames < 60, "the window never went idle");

    handle.set_background(Color::srgb(255, 0, 0));
    assert!(
        runtime.renderer.has_pending_semantic_update(),
        "a write to the window's background binding must request a frame"
    );

    // The flag becomes a scheduled refresh on the next advance, and the
    // frame it runs paints the new clear colour behind the (empty) content.
    now += Duration::from_millis(16);
    let _ = advance_runtime(&mut runtime, &env, now);
    assert!(
        runtime.mode.is_pending(),
        "the binding's update must arm a refresh frame"
    );
    let snapshot =
        render_window_with_capture(&mut runtime, &env, FrameReader::Snapshot, &mut || false)
            .snapshot
            .and_then(CapturedSnapshot::into_sdr)
            .expect("the refresh frame captures a snapshot");
    let pixel = &snapshot.rgba8()[0..4];
    assert!(
        pixel[0] > 200 && pixel[1] < 60 && pixel[2] < 60 && pixel[3] == 255,
        "the snapshot must show the new background colour, got {pixel:?}"
    );

    // The repaint is one bounded frame: the window settles and stays idle.
    let settle = drive_until_idle(&mut runtime, &env, &mut now, 60);
    assert!(
        settle < 60,
        "the window never went idle after the background repaint"
    );

    // `title` is a declaration input too — the pump only `.snapshot()`s it
    // per frame, so its subscription is the only thing that wakes an idle
    // window for a rename.
    title.set(waterui_core::Str::from("new title"));
    assert!(
        runtime.renderer.has_pending_semantic_update(),
        "a write to the window's title must request a frame"
    );
    let settle = drive_until_idle(&mut runtime, &env, &mut now, 60);
    assert!(
        settle < 60,
        "the window never went idle after the title rename"
    );
}

/// A theme change must reach an idle window whose content reads no theme
/// token: the window's lifetime watches cover its resolved background and
/// the installed colour scheme (water-rs/waterui#3548), so flipping the
/// scheme binding schedules a frame whose clear is the new scheme's
/// `Background` — the appearance-flip path #1972 exposed.
#[test]
fn a_scheme_change_repaints_the_clear_colour_of_an_idle_window() {
    use waterui::theme::ColorScheme;
    use waterui::theme::color::Background;

    let scheme = binding(ColorScheme::Light);
    let env = crate::renderer::tests::test_environment_with_scheme(scheme.clone());
    let window = Window::new("", || ());
    let mut runtime = runtime_window_sized(window, 16, 16, &env);
    let mut now = Instant::now();

    let idle_frames = drive_until_idle(&mut runtime, &env, &mut now, 60);
    assert!(idle_frames < 60, "the window never went idle");

    scheme.set(ColorScheme::Dark);
    assert!(
        runtime.renderer.has_pending_semantic_update(),
        "a scheme flip must request a frame for the clear colour"
    );

    // The flag becomes a scheduled refresh on the next advance, and the
    // frame it runs clears to the new scheme's `Background`.
    now += Duration::from_millis(16);
    let _ = advance_runtime(&mut runtime, &env, now);
    assert!(
        runtime.mode.is_pending(),
        "the scheme watch must arm a refresh frame"
    );
    let snapshot =
        render_window_with_capture(&mut runtime, &env, FrameReader::Snapshot, &mut || false)
            .snapshot
            .and_then(CapturedSnapshot::into_sdr)
            .expect("the refresh frame captures a snapshot");
    let srgb =
        waterui_graphics::color::working::to_srgb(Color::new(Background).resolve(&env).snapshot());
    let pixel = &snapshot.rgba8()[0..4];
    for (channel, expected) in pixel[..3].iter().zip([srgb.red, srgb.green, srgb.blue]) {
        assert!(
            expected.mul_add(-255.0, f32::from(*channel)).abs() <= 1.0,
            "the clear colour must be the dark scheme's `Background`, got {pixel:?}"
        );
    }
    assert_eq!(pixel[3], 255, "the opaque clear keeps full alpha");

    // The repaint is one bounded frame: the window settles and stays idle.
    let settle = drive_until_idle(&mut runtime, &env, &mut now, 60);
    assert!(
        settle < 60,
        "the window never went idle after the scheme repaint"
    );
}

#[test]
fn pending_lazy_height_refresh_precedes_scroll_input() {
    use waterui::ViewExt as _;
    use waterui_core::dynamic::watch;
    use waterui_core::id::SelfId;
    use waterui_layout::scroll::scroll;
    use waterui_layout::stack::VStack;

    let expanded = binding(false);
    let expanded_for_view = expanded.clone();
    let rows = vec![SelfId::new(0usize)];
    let window = Window::new("", move || {
        let expanded = expanded_for_view.clone();
        scroll(VStack::for_each(rows.clone(), move |_| {
            let expanded = expanded.clone();
            watch(expanded, |expanded| {
                ().size(800.0, if expanded { 1_200.0 } else { 200.0 })
            })
        }))
    });
    let env = test_environment();
    let mut runtime = runtime_window_for(window, &env);
    let _ = pump_window_semantics(&mut runtime, &env);

    expanded.set(true);
    runtime.platform.push_event(InputEvent::Scroll {
        x: 400.0,
        y: 300.0,
        dx: 0.0,
        dy: -4.0,
        is_line_delta: false,
    });
    let _ = handle_input_events(&mut runtime, &env);

    let metrics = runtime
        .renderer
        .scroll_metrics_at(400.0, 300.0)
        .expect("scroll target must remain registered after the input geometry refresh");
    assert!(
        metrics.max_y > 8.0,
        "expanded lazy item must update the scroll extent before input dispatch: {metrics:?}"
    );
    assert!(
        runtime
            .renderer
            .handle_scroll(400.0, 300.0, 0.0, -4.0, false),
        "scroll input must see a Dynamic lazy item's latest height before the pending frame is presented"
    );
}

/// The background a frame pumps reaches the platform's compositor hook:
/// `set_blur_behind(true)` for the behind-window levels, `false` for a
/// within-window level and for a colour — the headless window records the
/// last request the way a winit window records its protocol state.
#[test]
fn a_behind_window_material_asks_the_platform_to_blur_behind() {
    use waterui::background::Material;

    let env = test_environment();
    for (material, expected) in [
        (Material::UltraThin, true),
        (Material::Thin, true),
        (Material::Regular, false),
        (Material::Thick, false),
        (Material::UltraThick, false),
    ] {
        let window = Window::new("", || ()).background(material);
        let mut runtime = runtime_window_for(window, &env);
        render_window(&mut runtime, &env, &mut || false);
        assert_eq!(
            runtime.platform.blur_behind(),
            Some(expected),
            "{material:?} must dispatch set_blur_behind({expected})"
        );
    }

    // A colour asks for no compositor blur, translucent or not.
    for color in [
        waterui::Color::srgb(51, 51, 51),
        waterui::Color::srgb(51, 51, 51).with_opacity(0.5),
    ] {
        let window = Window::new("", || ()).background(color);
        let mut runtime = runtime_window_for(window, &test_environment());
        render_window(&mut runtime, &env, &mut || false);
        assert_eq!(
            runtime.platform.blur_behind(),
            Some(false),
            "a colour window background must dispatch set_blur_behind(false)"
        );
    }
}

/// Every frame dispatches the resolved transparency and sRGB clear colour to
/// `PaintedWindow::set_background_color`, following reactive switches between
/// `Opaque`, opaque `Color`, and translucent `Color`.
#[test]
fn window_background_dispatches_resolved_color_to_platform_window() {
    use waterui::window::WindowBackground;

    let env = test_environment();
    let background = binding(WindowBackground::Color(waterui::Color::srgb(
        0x1d, 0x1f, 0x21,
    )));
    let window = Window::new("", || ()).background(background.clone());
    let mut runtime = runtime_window_for(window, &env);

    render_window(&mut runtime, &env, &mut || false);
    let (transparent, color) = runtime
        .platform
        .background_color()
        .expect("render_window must dispatch set_background_color");
    assert!(!transparent);
    assert!((color.components[0] - f32::from(0x1d_u8) / 255.0).abs() <= 1e-4);
    assert!((color.components[1] - f32::from(0x1f_u8) / 255.0).abs() <= 1e-4);
    assert!((color.components[2] - f32::from(0x21_u8) / 255.0).abs() <= 1e-4);
    assert!((color.components[3] - 1.0).abs() <= 1e-4);

    background.set(WindowBackground::Color(
        waterui::Color::srgb(0x1d, 0x1f, 0x21).with_opacity(0.5),
    ));
    runtime.request_refresh();
    render_window(&mut runtime, &env, &mut || false);
    let (transparent, color) = runtime
        .platform
        .background_color()
        .expect("render_window must dispatch translucent background");
    assert!(transparent);
    assert!((color.components[3] - 0.5).abs() <= 1e-4);

    background.set(WindowBackground::Opaque);
    runtime.request_refresh();
    render_window(&mut runtime, &env, &mut || false);
    let (transparent, opaque_color) = runtime
        .platform
        .background_color()
        .expect("render_window must dispatch opaque theme background");
    assert!(!transparent);
    assert!((opaque_color.components[3] - 1.0).abs() <= 1e-4);
    assert_ne!(
        opaque_color.components,
        [
            f32::from(0x1d_u8) / 255.0,
            f32::from(0x1f_u8) / 255.0,
            f32::from(0x21_u8) / 255.0,
            1.0
        ]
    );
}

fn runtime_window_for(
    window: Window<impl ViewBuilder>,
    env: &Environment,
) -> RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine> {
    runtime_window_sized(window, 16, 16, env)
}

fn runtime_window_sized(
    window: Window<impl ViewBuilder>,
    width: u32,
    height: u32,
    env: &Environment,
) -> RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine> {
    let platform =
        HeadlessPlatformWindow::on_painter(&OffscreenPainter::for_tests(), width, height);
    runtime_window_with_platform(window, platform, env)
}

fn runtime_window_with_platform(
    window: Window<impl ViewBuilder>,
    mut platform: HeadlessPlatformWindow,
    env: &Environment,
) -> RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine> {
    let window = root_window(window, env);
    platform.apply_properties(&window);
    let renderer = HydrolysisRenderer::with_engine(
        Rc::new(MinimalTestTheme::default()),
        ParleyEngine::system(FontFamilyResolution::Strict),
    );
    RuntimeWindow::new_painted(
        window,
        platform,
        renderer,
        RenderDiagnosticsConfig {
            enabled: false,
            interval: Duration::from_secs(1),
            slow_frame_threshold_override: None,
        },
        env,
    )
}

/// The host-side construction, input pump and scene pump need only
/// `PlatformWindow`: these helpers are deliberately generic over it, so an
/// accidental `PaintedWindow` bound fails this test's compilation.
#[test]
fn host_window_pipeline_requires_no_gpu_surface_trait() {
    fn construct<P: crate::platform::PlatformWindow, E: crate::text::TextEngine>(
        window: Window<impl ViewBuilder>,
        platform: P,
        renderer: HydrolysisRenderer<E>,
        env: &Environment,
    ) -> RuntimeWindow<P, E> {
        RuntimeWindow::new(
            root_window(window, env),
            platform,
            renderer,
            RenderDiagnosticsConfig {
                enabled: false,
                interval: Duration::from_secs(1),
                slow_frame_threshold_override: None,
            },
            env,
        )
    }
    fn pump<P: crate::platform::PlatformWindow, E: crate::text::TextEngine>(
        runtime: &mut RuntimeWindow<P, E>,
        env: &Environment,
    ) {
        assert!(
            !handle_input_events(runtime, env),
            "an idle window stays open"
        );
        assert!(
            super::window::pump_window_scene(runtime, env, &mut || false).built,
            "the first pump builds the tree"
        );
    }

    let platform = HeadlessPlatformWindow::on_painter(&OffscreenPainter::for_tests(), 320, 200);
    let env = test_environment();
    let mut runtime = construct(
        Window::new("", || ()),
        platform,
        HydrolysisRenderer::with_engine(
            Rc::new(MinimalTestTheme::default()),
            ParleyEngine::system(FontFamilyResolution::Strict),
        ),
        &env,
    );
    pump(&mut runtime, &env);
}

/// An animated `List` scroll must keep the window awake until it settles.
///
/// This drives the runtime the way the winit loop does — a frame runs only while
/// the runtime is still asking to be woken — so a scroll that fails to schedule
/// its own animation frames shows up as the loop going idle almost immediately.
/// Pumping frames unconditionally cannot see that, because it supplies the very
/// frames the bug withholds.
#[test]
fn an_animated_list_scroll_keeps_the_window_awake_until_it_settles() {
    const ROWS: usize = 200;
    const TARGET_ROW: usize = 40;
    /// Hard stop so a runaway loop fails loudly instead of hanging.
    const MAX_FRAMES: usize = 400;

    let controller = ScrollController::new(0usize);
    let controller_for_view = controller.clone();
    let window = Window::new("", move || {
        let rows = (0..ROWS).map(SelfId::new).collect::<Vec<_>>();
        AnyView::new(
            List::for_each(rows, |_row| ().size(160.0, ROW_HEIGHT_FOR_JUMP_TEST))
                .scroll_controller(&controller_for_view),
        )
    });
    let env = test_environment();
    let mut runtime = runtime_window_sized(window, 160, 320, &env);
    let mut now = Instant::now();

    // Settle the initial layout, then let the window go idle.
    let idle_frames = drive_until_idle(&mut runtime, &env, &mut now, MAX_FRAMES);
    assert!(
        idle_frames < MAX_FRAMES,
        "the window never went idle before the jump"
    );

    controller.animate_to(TARGET_ROW, Animation::default());
    // The frame the button press itself produces: the loop is already running an
    // iteration for that input, and this is where the scroll gets armed.
    now += Duration::from_millis(16);
    let _ = advance_runtime(&mut runtime, &env, now);
    render_window(&mut runtime, &env, &mut || false);

    // Everything after this point has to be self-sustaining. The flight is
    // continuation work, never an unapplied change: no frame of it may leave
    // the tree it emitted stale (water-rs/waterui#2243).
    let animation_frames =
        drive_until_idle_checking(&mut runtime, &env, &mut now, MAX_FRAMES, |runtime| {
            assert!(
                !runtime.renderer.has_pending_semantic_update(),
                "a gliding list scroll must not leave a pending semantic update after its frame"
            );
        });

    assert!(
        animation_frames < MAX_FRAMES,
        "the scroll never settled: the window stayed awake for {animation_frames} frames"
    );
    // `Animation::default()` resolves to a 250ms ease-in-out, so a real
    // animation spans many frames. A scroll that teleported, or one whose
    // frames were never scheduled, would idle again almost at once.
    assert!(
        animation_frames >= 8,
        "an animated scroll should span many frames; the window went idle after \
         {animation_frames}, so the scroll landed without animating"
    );
}

/// Runs frames while the runtime is still asking to be woken, returning how many
/// it took to go idle. This is the winit loop's rule: no wake request, no frame.
fn drive_until_idle(
    runtime: &mut RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine>,
    env: &Environment,
    now: &mut Instant,
    max_frames: usize,
) -> usize {
    drive_until_idle_checking(runtime, env, now, max_frames, |_| {})
}

/// [`drive_until_idle`], running `check` on the window after every frame.
fn drive_until_idle_checking(
    runtime: &mut RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine>,
    env: &Environment,
    now: &mut Instant,
    max_frames: usize,
    mut check: impl FnMut(&RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine>),
) -> usize {
    for frame in 0..max_frames {
        let wake = runtime.mode.is_pending()
            | runtime.platform.take_redraw_request()
            | runtime.renderer.has_pending_frame_request();
        if !wake {
            return frame;
        }
        *now += Duration::from_millis(16);
        let _ = advance_runtime(runtime, env, *now);
        render_window(runtime, env, &mut || false);
        check(runtime);
    }
    max_frames
}

/// Row height used by the jump test; any fixed height works, it only has to be
/// stable so the target sits a predictable distance away.
const ROW_HEIGHT_FOR_JUMP_TEST: f32 = 24.0;

/// The one-time build path records the presentation hosts once, inside
/// the window capture: a `.context_menu` presentation already open when
/// the tree is first built mounts there under its host cell — painted and
/// registered once, never again outside a reader.
#[test]
fn an_open_context_menu_presentation_builds_once_through_the_build_path() {
    use waterui_controls::menu::{CommandExt as _, ResolvedMenuItem};

    let mut env = test_environment();
    let mut runtime = sized_test_runtime_window(320, 240, &env);
    env.insert(crate::renderer::HydrolysisWindowOrigin { x: 0.0, y: 0.0 });
    let items = vec![ResolvedMenuItem::Command(
        "Copy"
            .action(|| {})
            .resolve::<waterui_controls::NoopSlot>(&env),
    )];
    let nodes = crate::renderer::popup_menu_nodes(&items, &env, runtime.renderer.window_closable());
    assert!(runtime.renderer.show_context_menu(
        nodes,
        None,
        waterui_core::layout::Point::new(40.0, 40.0),
        &env,
        true,
    ));
    assert!(
        !runtime.renderer.has_render_tree(),
        "the menu must be open before the first build"
    );

    assert!(render_window(&mut runtime, &env, &mut || false).presented());
    assert!(runtime.renderer.has_render_tree());
    assert!(
        runtime
            .renderer
            .context_menu_presentation_frames()
            .is_some(),
        "the drawn presentation mounts on the build frame"
    );
    let built_targets = runtime.renderer.registries().pointer_targets.len();
    let built_occluders = runtime.renderer.registries().gesture_occluders.len();

    // A later refresh records the hosts through the ordinary path; the
    // build frame registered exactly what it does.
    runtime.renderer.root_cell().mark_layout();
    runtime.request_refresh();
    assert!(render_window(&mut runtime, &env, &mut || false).presented());
    assert!(
        runtime
            .renderer
            .context_menu_presentation_frames()
            .is_some()
    );
    assert_eq!(
        runtime.renderer.registries().pointer_targets.len(),
        built_targets,
        "the build frame must register the presentation's targets once"
    );
    assert_eq!(
        runtime.renderer.registries().gesture_occluders.len(),
        built_occluders,
        "the build frame must register the presentation's occluders once"
    );
}

fn test_runtime_window(
    env: &Environment,
) -> RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine> {
    sized_test_runtime_window(16, 16, env)
}

fn sized_test_runtime_window(
    width: u32,
    height: u32,
    env: &Environment,
) -> RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine> {
    let window = Window::new("", || ());
    let mut platform =
        HeadlessPlatformWindow::on_painter(&OffscreenPainter::for_tests(), width, height);
    let window = root_window(window, env);
    platform.apply_properties(&window);
    let renderer = HydrolysisRenderer::with_engine(
        Rc::new(MinimalTestTheme::default()),
        ParleyEngine::system(FontFamilyResolution::Strict),
    );
    RuntimeWindow::new_painted(
        window,
        platform,
        renderer,
        RenderDiagnosticsConfig {
            enabled: false,
            interval: Duration::from_secs(1),
            slow_frame_threshold_override: None,
        },
        env,
    )
}

#[cfg(hydrolysis_gpu_painter)]
struct RecoveringSurface {
    inner: OffscreenSurface,
    first_error: Option<SurfaceError>,
    acquire_count: usize,
    resize_count: usize,
}

#[cfg(hydrolysis_gpu_painter)]
impl RecoveringSurface {
    fn new(first_error: SurfaceError) -> Self {
        Self {
            inner: OffscreenSurface::on_context(
                OffscreenGpuContext::for_tests(),
                16,
                16,
                wgpu::TextureFormat::Rgba8Unorm,
            ),
            first_error: Some(first_error),
            acquire_count: 0,
            resize_count: 0,
        }
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl crate::platform::PresentationSurface for RecoveringSurface {
    fn device(&self) -> &wgpu::Device {
        self.inner.device()
    }

    fn queue(&self) -> &wgpu::Queue {
        self.inner.queue()
    }

    fn generation(&self) -> &crate::platform::GpuGeneration {
        self.inner.generation()
    }

    fn size(&self) -> (u32, u32) {
        self.inner.size()
    }

    fn resize(&mut self, width: u32, height: u32) {
        self.resize_count += 1;
        crate::platform::PresentationSurface::resize(&mut self.inner, width, height);
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl SurfaceProvider for RecoveringSurface {
    fn acquire(&mut self) -> Result<SurfaceFrame, SurfaceError> {
        self.acquire_count += 1;
        self.first_error
            .take()
            .map_or_else(|| SurfaceProvider::acquire(&mut self.inner), Err)
    }

    fn present(&mut self, frame: SurfaceFrame) {
        self.inner.present(frame);
    }

    fn format(&self) -> wgpu::TextureFormat {
        self.inner.format()
    }
}

/// Regression test for water-rs/hydrolysis#228: an `on_change` handler fed by
/// `debounce` must still fire once the quiet period elapses. `OnChange`
/// retains only the guard `watch()` returns, so the `Debounce` value drops
/// when `body` evaluates — and with it the cell holding the upstream
/// subscription, unless the guard keeps it alive. The timer itself has to run
/// on the runner's local executor, the queue every `pump_*` drains the way
/// the winit loop drains `PollLocalTasks`.
#[test]
fn debounced_on_change_fires_after_the_quiet_period() {
    use nami::SignalExt as _;
    use waterui::text;
    use waterui_core::handler::AnyViewBuilder;

    // `pumped_test_environment` leaves the local-executor slot open so the
    // runtime installs its draining `HeadlessMainThreadExecutor` — a parked
    // runnable would make the timer invisible regardless of the bug.
    let env = crate::renderer::tests::pumped_test_environment();
    let source = binding(0i32);
    let fired = Rc::new(RefCell::new(Vec::<i32>::new()));
    let builder = {
        let source = source.clone();
        let fired = Rc::clone(&fired);
        AnyViewBuilder::<AnyView>::new(move || {
            let debounced = source.debounce(Duration::from_millis(20));
            AnyView::new(text!("x").on_change(&debounced, {
                let fired = Rc::clone(&fired);
                move |value: i32| {
                    fired.borrow_mut().push(value);
                }
            }))
        })
    };
    let mut runtime =
        crate::HeadlessRuntime::new_for_tests(env, builder, 200, 120, MinimalTestTheme::default());
    let executor = super::executor::HeadlessMainThreadExecutor::thread_shared();

    // The mount pump builds the view, installs the watch, and drops the
    // `Debounce` value — where a buggy subscription died with it.
    let _ = runtime.pump_snapshot();
    source.set(1);
    // The first drain polls the spawned task once, arming the real
    // `async_io::Timer`; its reactor-thread wake re-queues the runnable.
    let _ = runtime.pump_offscreen();
    // Wait on the wake edge itself: the executor signals when the reactor
    // thread re-queues the runnable, however long that takes a loaded
    // runner. The deadline fails the test only when the timer never fires.
    let deadline = Instant::now() + Duration::from_secs(10);
    while fired.borrow().is_empty() {
        assert!(
            executor.wait_queued(deadline.saturating_duration_since(Instant::now())),
            "the debounce timer never re-queued its runnable on the local executor"
        );
        let _ = runtime.pump_offscreen();
    }

    assert_eq!(
        fired.borrow().as_slice(),
        &[1],
        "debounce never re-emitted: the upstream watch died with the combinator"
    );
}

/// A `Binding::set` outside a frame must schedule one
/// (water-rs/waterui#2286): the host wake installed at mount fires on the
/// none→some pending-request edge — once per burst — and the pump's drain
/// re-arms it. The counter is supplied by the platform before mount, not
/// installed over the runtime's wake, and the binding belongs to content.
#[test]
fn a_binding_set_outside_a_frame_fires_the_installed_wake_once() {
    let value = Binding::i32(0);
    let content = value.clone();
    let env = test_environment();
    let mut runtime =
        runtime_window_for(Window::new("", move || waterui::text!("{content}")), &env);
    let mut now = Instant::now();
    assert!(drive_until_idle(&mut runtime, &env, &mut now, 60) < 60);
    let fires = Rc::clone(&runtime.platform.frame_wake_count);
    let initial = fires.get();

    value.set(1);
    assert_eq!(
        fires.get(),
        initial + 1,
        "the content set fires the platform wake"
    );
    assert!(runtime.renderer.has_pending_frame_request());
    assert!(
        runtime.renderer.root_is_dirty(),
        "the content watcher marks its NodeCell"
    );

    value.set(2);
    assert_eq!(
        fires.get(),
        initial + 1,
        "a set while the request is pending fires nothing"
    );

    assert!(drive_until_idle(&mut runtime, &env, &mut now, 60) < 60);
    assert!(!runtime.renderer.has_pending_frame_request());
    let drained = fires.get();
    value.set(3);
    assert_eq!(fires.get(), drained + 1);
}

#[test]
fn frame_transaction_serves_running_animation_on_vsync() {
    use super::window::FrameTransaction;
    use crate::renderer::Next;
    use waterui_frame_rate::FrameRate;

    let now = Instant::now();
    let due = now + Duration::from_millis(8);
    let next = Next::At {
        time: due,
        rate: FrameRate::FAST,
    };
    assert!(!FrameTransaction::engine_frame_due(&next, now, None));
    assert!(
        FrameTransaction::engine_frame_due(&next, now, Some(now)),
        "a display callback must not be skipped for an ideal-period deadline"
    );
    assert!(FrameTransaction::engine_frame_due(&next, now, Some(due)));
    assert!(FrameTransaction::engine_frame_due(&next, due, None));
    assert!(!FrameTransaction::engine_frame_due(
        &Next::Idle,
        now,
        Some(due)
    ));
}

#[test]
fn frame_transaction_gates_wakes_and_renders_the_restore_frame() {
    use super::window::{FrameDemand, FrameTransaction};

    let transaction = Rc::new(FrameTransaction::default());
    let mut platform = HeadlessPlatformWindow::on_painter(&OffscreenPainter::for_tests(), 16, 16);
    platform.frame_transaction = Some(Rc::clone(&transaction));
    let env = test_environment();
    let mut runtime = runtime_window_with_platform(Window::new("", || ()), platform, &env);
    let now = Instant::now();
    transaction.sync_occlusion(runtime.platform.is_occluded());
    let _ = pump_frame_transaction(&mut runtime, &transaction, &env, now);
    assert!(!pump_frame_transaction(
        &mut runtime,
        &transaction,
        &env,
        now
    ));
    let fires = Rc::clone(&runtime.platform.frame_wake_count);
    let initial = fires.get();

    transaction.begin();
    transaction.sync_occlusion(false);
    runtime.renderer.root_cell().mark_layout();
    assert_eq!(
        fires.get(),
        initial,
        "visibility sync must not reopen a transaction"
    );
    assert!(
        transaction.finish(
            false,
            FrameDemand {
                mode: runtime.mode,
                redraw_pending: runtime.platform.take_redraw_request(),
                signals_pending: runtime.renderer.has_pending_frame_request(),
            }
        ),
        "a request raised inside the transaction must schedule continuation"
    );
    let _ = pump_frame_transaction(&mut runtime, &transaction, &env, now);
    assert!(!pump_frame_transaction(
        &mut runtime,
        &transaction,
        &env,
        now
    ));

    runtime.renderer.root_cell().mark_layout();
    assert_eq!(
        fires.get(),
        initial + 1,
        "closing the transaction reopens the gate"
    );
    let _ = pump_frame_transaction(&mut runtime, &transaction, &env, now);
    assert!(!pump_frame_transaction(
        &mut runtime,
        &transaction,
        &env,
        now
    ));

    runtime.platform.set_occluded(true);
    transaction.sync_occlusion(runtime.platform.is_occluded());
    runtime.sync_occlusion();
    let before_hide = fires.get();
    let presented = runtime.presented_frames;
    runtime.renderer.root_cell().mark_layout();
    assert_eq!(fires.get(), before_hide);
    assert!(!pump_frame_transaction(
        &mut runtime,
        &transaction,
        &env,
        now
    ));
    assert!(runtime.renderer.has_pending_frame_request());
    assert_eq!(runtime.presented_frames, presented);

    runtime.platform.set_occluded(false);
    transaction.sync_occlusion(runtime.platform.is_occluded());
    runtime.sync_occlusion_and_post_restore();
    assert!(
        runtime.platform.take_redraw_request(),
        "restore must post its frame"
    );
    assert!(runtime.mode.is_pending());
    let _ = pump_frame_transaction(&mut runtime, &transaction, &env, now);
    assert!(!pump_frame_transaction(
        &mut runtime,
        &transaction,
        &env,
        now
    ));
    assert_eq!(runtime.presented_frames, presented + 1);
    assert!(!runtime.renderer.has_pending_frame_request());
}

/// The cross-thread redraw handle's UI-thread post reads the gate as it
/// stands when the post runs: one drained inside a transaction must not
/// post a second frame into the one already running (water-rs/waterui#2287).
#[test]
fn frame_transaction_gates_a_ui_thread_wake() {
    use super::window::{FrameDemand, FrameMode, FrameTransaction};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let transaction = FrameTransaction::default();
    let posts = Arc::new(AtomicUsize::new(0));
    let wake = transaction.ui_thread_wake({
        let posts = Arc::clone(&posts);
        move || {
            posts.fetch_add(1, Ordering::Relaxed);
        }
    });
    let posted = || posts.load(Ordering::Relaxed);

    transaction.sync_occlusion(false);
    wake();
    assert_eq!(posted(), 1, "an idle visible window posts the frame");

    transaction.begin();
    wake();
    assert_eq!(posted(), 1, "a post inside a transaction joins it");
    let _ = transaction.finish(
        false,
        FrameDemand {
            mode: FrameMode::Idle,
            redraw_pending: true,
            signals_pending: false,
        },
    );
    wake();
    assert_eq!(posted(), 2, "closing the transaction reopens the gate");

    transaction.sync_occlusion(true);
    wake();
    assert_eq!(posted(), 2, "an occluded window posts nothing");
}

#[test]
fn frame_transaction_consumes_a_focused_fields_caret_redraw() {
    use super::window::FrameTransaction;
    use waterui_controls::text_field::TextField;
    use waterui_core::Str;

    let value = binding::<Str>(Str::from("Caret"));
    let env = test_environment();
    let mut runtime = runtime_window_sized(
        Window::new("", move || TextField::new("Value", &value).hide_label()),
        240,
        120,
        &env,
    );
    let transaction = FrameTransaction::default();
    let now = Instant::now();
    let _ = pump_frame_transaction(&mut runtime, &transaction, &env, now);
    assert!(runtime.renderer.set_focused_text_input(Some(0)));
    // Settle focus animations before exercising the redraw-only caret path.
    for second in 0..3 {
        let _ = pump_frame_transaction(
            &mut runtime,
            &transaction,
            &env,
            now + Duration::from_secs(second),
        );
    }
    assert!(!runtime.mode.is_pending());
    let presented = runtime.presented_frames;
    let tick = now + Duration::from_secs(3);
    let _ = pump_frame_transaction(&mut runtime, &transaction, &env, tick);
    assert_eq!(
        runtime.presented_frames,
        presented + 1,
        "the caret tick must render"
    );
    assert!(
        !runtime.renderer.has_pending_frame_request(),
        "the caret redraw must not latch the pump awake"
    );
    assert!(
        !pump_frame_transaction(&mut runtime, &transaction, &env, tick),
        "without another caret tick the pump must idle"
    );
    assert_eq!(runtime.presented_frames, presented + 1);
}

/// A redraw request raised before a transaction's render is served by that
/// render, so the frame schedules no successor (water-rs/waterui#2325): an
/// empty Choreographer callback per change was the Android symptom. Only a
/// request raised after the render — an animation asking for its next
/// frame — counts toward the transaction's continuation.
#[test]
fn a_frame_transaction_serves_redraws_raised_before_its_render() {
    use super::window::{FrameDemand, FrameTransaction};

    let transaction = FrameTransaction::default();
    let env = test_environment();
    let mut runtime = test_runtime_window(&env);
    let mut now = Instant::now();

    // Settle the mount frames; the window must be idle before the change.
    let mut frames = 0;
    while frames < 60 && pump_frame_transaction(&mut runtime, &transaction, &env, now) {
        now += Duration::from_millis(16);
        frames += 1;
    }
    assert!(frames < 60, "the window never went idle");

    // A reactive mark between frames is the state change that posted this
    // frame; `advance_runtime`'s dirty-mark path then requests the refresh
    // and the redraw — demand this render serves in full.
    now += Duration::from_millis(16);
    runtime.renderer.context_mark_layout();
    assert!(
        !pump_frame_transaction(&mut runtime, &transaction, &env, now),
        "a redraw request the frame renders must not schedule an empty successor"
    );

    // The same request raised after the render is the continuation path: it
    // schedules the next frame.
    now += Duration::from_millis(16);
    runtime.renderer.context_mark_layout();
    transaction.begin();
    let _ = advance_runtime(&mut runtime, &env, now);
    let surface_attached = !runtime.platform.is_occluded();
    assert!(FrameTransaction::take_render_request(
        &mut runtime,
        surface_attached,
        HeadlessPlatformWindow::take_redraw_request,
    ));
    assert!(render_window(&mut runtime, &env, &mut || false).presented());
    runtime.request_redraw();
    assert!(
        transaction.finish(
            runtime.platform.is_occluded(),
            FrameDemand {
                mode: runtime.mode,
                redraw_pending: runtime.platform.take_redraw_request(),
                signals_pending: runtime.renderer.has_pending_frame_request(),
            },
        ),
        "a redraw request raised after the render must schedule another frame"
    );
}

fn pump_frame_transaction(
    runtime: &mut RuntimeWindow<HeadlessPlatformWindow, crate::text::ParleyEngine>,
    transaction: &super::window::FrameTransaction,
    env: &Environment,
    now: Instant,
) -> bool {
    use super::window::{FrameDemand, FrameTransaction};

    transaction.begin();
    let _ = advance_runtime(runtime, env, now);
    let surface_attached = !runtime.platform.is_occluded();
    // The platform's redraw latch drains at the render boundary, the same
    // place `AndroidSession::on_frame` drains `redraw_pending`: a request
    // raised before the render is served by it.
    if FrameTransaction::take_render_request(
        runtime,
        surface_attached,
        HeadlessPlatformWindow::take_redraw_request,
    ) {
        assert!(render_window(runtime, env, &mut || false).presented());
    }
    transaction.finish(
        runtime.platform.is_occluded(),
        FrameDemand {
            mode: runtime.mode,
            redraw_pending: runtime.platform.take_redraw_request(),
            signals_pending: runtime.renderer.has_pending_frame_request(),
        },
    )
}

/// The run entry installs its tracing subscriber before it invokes the app
/// factory: events the application emits while building its `App` reach the
/// log instead of being dropped (water-rs/waterui#2513). The headless
/// one-shot `run` is the only `hydrolysis::run` that returns — the winit
/// `run` never does, so this test exists only under that cfg — and only
/// where the headless one-shot `run` itself exists: not on Android or iOS,
/// whose hosts mount `runner::android` / `runner::apple` instead.
#[cfg(all(
    not(hydrolysis_desktop_host),
    not(hydrolysis_uikit),
    not(target_os = "android")
))]
#[test]
fn a_run_installs_tracing_before_the_app_factory_runs() {
    // SAFETY: nextest gives each test its own process, so mutating the
    // environment races with nothing.
    unsafe { std::env::set_var("RUST_LOG", "trace") };
    let mut factory_saw_subscriber = false;
    super::run(
        |env| {
            use waterui::app::App;

            // `set_global_default` succeeds only where no subscriber exists:
            // an Err means `run` installed the subscriber first, an Ok means
            // the factory ran against none — the #2513 order.
            factory_saw_subscriber = tracing::subscriber::set_global_default(
                tracing::subscriber::NoSubscriber::default(),
            )
            .is_err();
            App::new(env)
        },
        Environment::new(),
        crate::testing::TestStyle::new(),
    );
    assert!(
        factory_saw_subscriber,
        "the app factory ran before the tracing subscriber was installed"
    );
}

#[test]
fn self_pace_interval_only_caps_votes_below_display_peak() {
    use super::window::self_pace_interval;
    use waterui_frame_rate::FrameRate;

    assert_eq!(self_pace_interval(None, 120.0), None);
    assert_eq!(self_pace_interval(Some(FrameRate::FAST), 120.0), None);
    assert_eq!(self_pace_interval(Some(FrameRate::SLOW), 60.0), None);

    let slow_on_120 = self_pace_interval(Some(FrameRate::SLOW), 120.0)
        .expect("SLOW (60Hz cap) self-paces on a 120Hz display");
    assert!((slow_on_120.as_secs_f64() - 1.0 / 60.0).abs() < 0.0005);

    let cinema = self_pace_interval(Some(FrameRate::fixed(24.0)), 60.0)
        .expect("24Hz fixed vote self-paces below 60Hz display");
    assert!((cinema.as_secs_f64() - 1.0 / 24.0).abs() < 0.0005);
}

#[test]
fn windows_compositor_boost_only_activates_above_60hz() {
    use super::window::should_boost_windows_clock;
    use waterui_frame_rate::FrameRate;

    assert!(!should_boost_windows_clock(None, 120.0));
    assert!(!should_boost_windows_clock(Some(FrameRate::SLOW), 120.0));
    assert!(!should_boost_windows_clock(Some(FrameRate::FAST), 60.0));
    assert!(should_boost_windows_clock(Some(FrameRate::FAST), 120.0));
}

#[test]
fn hidden_runtime_window_drops_effective_frame_rate_vote() {
    use crate::HeadlessRuntime;
    use crate::testing::TestStyle;
    use waterui::prelude::text;
    use waterui_core::handler::AnyViewBuilder;
    use waterui_frame_rate::FrameRate;

    let mut runtime = HeadlessRuntime::new_for_tests(
        test_environment(),
        AnyViewBuilder::new(|| AnyView::new(text("Voted").frame_rate(Some(FrameRate::FAST)))),
        64,
        64,
        TestStyle::new(),
    );
    let _ = runtime.pump(false);
    assert_eq!(runtime.effective_frame_rate_vote(), Some(FrameRate::FAST));

    runtime.set_hidden_for_tests(true);
    assert_eq!(runtime.effective_frame_rate_vote(), None);

    runtime.set_hidden_for_tests(false);
    assert_eq!(runtime.effective_frame_rate_vote(), Some(FrameRate::FAST));
}

#[test]
fn app_phase_updates_environment_signal_and_runs_background_hook_in_headless_runtime() {
    use std::cell::Cell;
    use std::rc::Rc;

    use crate::HeadlessRuntime;
    use crate::testing::TestStyle;
    use nami::SignalExt as _;
    use waterui::app::{App, AppPhase};
    use waterui::env::use_env;
    use waterui::prelude::text;
    use waterui_core::handler::AnyViewBuilder;

    #[waterui::state]
    #[derive(Clone)]
    struct Store {
        saves: Rc<Cell<u32>>,
    }

    impl Store {
        fn record_save(&self) {
            self.saves.set(self.saves.get() + 1);
        }
    }

    let saves = Rc::new(Cell::new(0_u32));
    let store = Store {
        saves: Rc::clone(&saves),
    };
    let mut parts = App::new(Environment::new())
        .state(&store)
        .on_phase_change(|phase: AppPhase, store: Store| async move {
            if phase == AppPhase::Background {
                core::future::ready(()).await;
                store.record_save();
            }
        })
        .into_parts();

    let phase_signal = parts
        .env()
        .get::<nami::Computed<AppPhase>>()
        .expect("App::new installs Computed<AppPhase> in env")
        .clone();
    let mut runtime = HeadlessRuntime::new_for_tests(
        parts.env().clone(),
        AnyViewBuilder::new(|| {
            AnyView::new(use_env(
                |waterui::State(phase): waterui::State<nami::Computed<AppPhase>>| {
                    text(phase.map(|p| format!("phase:{p:?}")).computed())
                },
            ))
        }),
        120,
        40,
        TestStyle::new(),
    );

    let phase = parts.take_phase();
    let phase_handle = phase.start(parts.env());
    let _ = runtime.pump(false);
    assert_eq!(phase_signal.snapshot(), AppPhase::Active);
    assert_eq!(saves.get(), 0);

    phase_handle.set_phase(AppPhase::Inactive);
    let _ = runtime.pump(false);
    assert_eq!(phase_signal.snapshot(), AppPhase::Inactive);
    assert_eq!(saves.get(), 0);

    // Transition to Background fires the async hook once; a duplicate Background is ignored.
    phase_handle.set_phase(AppPhase::Background);
    phase_handle.set_phase(AppPhase::Background);
    let _ = runtime.pump(false);
    assert_eq!(phase_signal.snapshot(), AppPhase::Background);
    assert_eq!(saves.get(), 1);
}

#[test]
#[cfg(hydrolysis_canvas)]
fn canvas_every_sleeps_until_deadline_then_wakes_and_steps() {
    use std::cell::Cell;

    use nami::SignalExt as _;
    use waterui_core::layout::{Rect as LayoutRect, Size as LayoutSize};
    use waterui_graphics::canvas::Canvas;
    use waterui_graphics::color::WorkingColor;
    use waterui_layout::Affine2;

    let env = test_environment();
    let interval = Duration::from_millis(500);
    let observed_step = Rc::new(Cell::new(Duration::ZERO));
    let step_capture = Rc::clone(&observed_step);
    let window = Window::new("canvas-every", move || {
        let step_capture = Rc::clone(&step_capture);
        Canvas::new(move |cx| {
            let tick = cx.every(interval);
            let step_watch = Rc::clone(&step_capture);
            cx.keep(tick.watch(move |change| step_watch.set(*change.value())));
            cx.transform(
                tick.map(|t| Affine2::translate(t.as_secs_f32() * 100.0, 0.0)),
                |cx| {
                    cx.fill(
                        LayoutRect::from_size(LayoutSize::new(10.0, 10.0)),
                        WorkingColor::WHITE,
                    );
                },
            );
        })
    });
    let mut runtime = runtime_window_with_platform(
        window,
        HeadlessPlatformWindow::on_painter(&OffscreenPainter::for_tests(), 64, 64),
        &env,
    );
    let t0 = Instant::now();
    runtime.renderer.set_frame_instant(t0);
    assert!(render_window(&mut runtime, &env, &mut || false).presented());

    let expected_first = t0 + interval;
    assert_eq!(runtime.renderer.next_wake_deadline(), Some(expected_first));
    assert!(
        !runtime.mode.is_pending(),
        "a canvas waiting on NextFrame::At must go idle between steps"
    );
    let _ = runtime.platform.take_redraw_request();

    // Before the deadline: no redraw requested, same deadline stays armed.
    let early = t0 + Duration::from_millis(200);
    assert_eq!(
        advance_runtime(&mut runtime, &env, early),
        Some(expected_first)
    );
    assert!(!runtime.mode.is_pending());
    assert!(!runtime.platform.take_redraw_request());
    assert_eq!(observed_step.get(), Duration::ZERO);

    // At the deadline: advance_runtime wakes the window and marks the canvas dirty.
    assert_eq!(advance_runtime(&mut runtime, &env, expected_first), None);
    assert!(runtime.mode.is_pending());
    assert!(runtime.platform.take_redraw_request());
    assert!(render_window(&mut runtime, &env, &mut || false).presented());
    assert_eq!(observed_step.get(), interval);
    assert_eq!(
        runtime.renderer.next_wake_deadline(),
        Some(t0 + interval * 2)
    );
    assert!(!runtime.mode.is_pending());
}

#[test]
fn web_wake_plan_arms_timeout_for_idle_text_caret_blink_and_rearms_after_tick() {
    use super::web_deadline::{WebWakePlan, plan_web_wake};

    let env = test_environment();
    let mut runtime = test_runtime_window(&env);
    let t0 = Instant::now();
    let blink_interval = Duration::from_millis(530);
    let motion = TextCaretMotion::new(blink_interval * 2, blink_interval, 0.2);
    runtime.renderer.set_frame_instant(t0);
    runtime.renderer.set_text_caret_motion(motion);

    let focused_field = Rc::new(());
    let key = InteractionKey::for_rc(&focused_field, 0);
    runtime.renderer.bind_root_owned_key(&key);
    assert!(runtime.renderer.set_focused_text_input_key(Some(key)));
    assert!(runtime.renderer.take_patch_request());
    runtime.clear_frame_mode();
    let _ = runtime.platform.take_redraw_request();

    // The focus frame has settled and no continuous rAF work remains, so the
    // web runner must arm a timeout for the next caret blink instead of idling.
    let expected_first = t0 + blink_interval;
    let first_deadline = runtime.renderer.next_wake_deadline();
    assert_eq!(first_deadline, Some(expected_first));
    assert!(!runtime.mode.is_pending());
    assert_eq!(
        plan_web_wake(runtime.is_hidden(), false, first_deadline, t0),
        WebWakePlan::TimeoutMs(530)
    );

    // An early wake before the blink deadline leaves the same deadline armed
    // and schedules only the remaining delay.
    let early = t0 + Duration::from_millis(200);
    let remaining_deadline = advance_runtime(&mut runtime, &env, early);
    assert_eq!(remaining_deadline, Some(expected_first));
    assert!(!runtime.renderer.take_redraw_request());
    assert!(!runtime.platform.take_redraw_request());
    assert_eq!(
        plan_web_wake(runtime.is_hidden(), false, remaining_deadline, early),
        WebWakePlan::TimeoutMs(330)
    );

    // Once the timeout fires at `expected_first`, `advance_runtime` requests a
    // redraw and advances the caret deadline by one blink interval.
    let next_deadline = advance_runtime(&mut runtime, &env, expected_first);
    assert!(runtime.renderer.take_redraw_request());
    assert!(runtime.platform.take_redraw_request());
    assert_eq!(next_deadline, Some(expected_first + blink_interval));
    assert_eq!(
        plan_web_wake(runtime.is_hidden(), false, next_deadline, expected_first),
        WebWakePlan::TimeoutMs(530)
    );

    // Hiding the page suppresses the timeout even while a caret deadline exists.
    runtime.set_hidden(true);
    assert_eq!(
        plan_web_wake(runtime.is_hidden(), false, next_deadline, expected_first),
        WebWakePlan::Idle
    );
}
