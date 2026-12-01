//! The `waterui-testing` harness surface itself: snapshot capture, styled
//! mounts, `mount_app`, the perf entry points, and pointer/hover/drag/magnify
//! routing on the rendered runtime.
//!
//! Returned from `backends/hydrolysis/tests/harness.rs` under
//! water-rs/waterui#1673: the suite belongs to the crate that owns the
//! harness.

use std::rc::Rc;
#[cfg(feature = "gpu")]
use std::sync::Arc;
#[cfg(feature = "gpu")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use hydrolysis_m3::Material3;
use waterui::Signal as _;
use waterui::SignalExt as _;
use waterui::ViewExt as _;
use waterui::app::App;
use waterui::color::WorkingColor;
use waterui::component::{text, vstack};
use waterui::graphics::canvas::Canvas;
use waterui::graphics::color::Srgb;
use waterui::layout::scroll::{Axis, ScrollView};
use waterui::theme;
use waterui::{Computed, Plugin, View};
use waterui_core::handler::AnyViewBuilder;
use waterui_core::layout::{Point, Rect, Size};
use waterui_core::{AnyView, Environment};

use crate::{PerfConfig, Role, mount_app, ui};
/// Installs the custom foreground token the origin tests layered over the
/// theme package: the harness no longer takes a theme-installer closure, so
/// the override is a view-scoped plugin — applied after the style's tokens,
/// on the mounted view's environment scope, which is where the origin's
/// builder closure wrote it.
struct ForegroundSlot(WorkingColor);

impl waterui::Plugin for ForegroundSlot {
    fn install(self, env: &mut Environment) {
        theme::install_color_signal::<theme::color::Foreground>(env, Computed::constant(self.0));
    }
}

const fn white_foreground() -> ForegroundSlot {
    ForegroundSlot(WorkingColor::new([1.0, 1.0, 1.0, 1.0]))
}

// Origin: waterui `testing/src/tests.rs`.
#[test]
fn smoke_snapshot_size_matches_target() {
    let mut app = ui()
        .viewport(64, 48)
        .theme(Material3::defaults())
        .mount_offscreen(|| ());
    let snapshot = app.snapshot();
    assert_eq!(snapshot.width(), 64);
    assert_eq!(snapshot.height(), 48);
    assert_eq!(snapshot.rgba8().len(), 64 * 48 * 4);
}

#[test]
fn ui_builder_clones_reuse_one_painter_across_mounts() {
    let builder = ui().viewport(64, 48).theme(Material3::defaults());
    let clone = builder.clone();
    assert!(Rc::ptr_eq(&builder.painter, &clone.painter));
    let mut first = builder.clone().mount_offscreen(|| ());
    assert!(
        builder.painter.get().is_some(),
        "mounting should populate the shared painter"
    );
    let mut second = clone.mount_offscreen(|| ());
    assert!(
        builder.painter.get().is_some(),
        "shared painter stays populated across cloned builders"
    );
    assert_eq!(first.snapshot().width(), 64);
    assert_eq!(second.snapshot().width(), 64);
}

// Origin: waterui `testing/src/tests.rs`.
#[test]
fn smoke_theme_foreground_slot_snapshot_preserves_semantic_labels() {
    let mut app = ui()
        .viewport(240, 120)
        .theme(Material3::defaults())
        .mount_offscreen(|| {
            vstack((text("Theme slot").body(), text("Theme slot").body()))
                .background(Srgb::BLACK)
                .install(white_foreground())
        });
    assert_eq!(
        app.query()
            .role(Role::LABEL)
            .label("Theme slot")
            .all()
            .len(),
        2,
        "theme slot text should stay queryable under custom theme environment"
    );
    let snapshot = app.snapshot();
    assert_eq!(snapshot.width(), 240);
    assert_eq!(snapshot.height(), 120);
    assert_eq!(snapshot.rgba8().len(), 240 * 120 * 4);
}

/// A view that draws widget chrome mounts under the default theme: the scroll
/// view's scrollbar and the button both read a widget theme from the
/// environment, and `ui()` used to install none (#290).
///
/// Origin: waterui `testing/src/tests.rs`.
#[test]
fn default_theme_renders_hydrolysis_widgets() {
    let mut app = ui()
        .viewport(240, 160)
        .theme(Material3::defaults())
        .mount_offscreen(|| {
            ScrollView::new(
                Axis::Vertical,
                vstack((
                    waterui::component::button("Submit").action(|| {}),
                    text("Scrolled content").body(),
                )),
            )
        });
    assert_eq!(app.query().role(Role::BUTTON).all().len(), 1);
    let snapshot = app.snapshot();
    assert_eq!(snapshot.rgba8().len(), 240 * 160 * 4);
}

/// `mount_app` runs the application path: the app's own environment is
/// mounted verbatim, and the configured scale factor scales the captured
/// snapshot. The origin's `install_default_theme(&mut env)` on the app
/// environment has no equivalent here — the style the builder carries now
/// installs the theme.
///
/// Origin: waterui `testing/src/tests.rs`.
#[test]
fn mount_app_hosts_main_window_with_app_environment() {
    use waterui::window::Window;

    let mut app = ui()
        .theme(Material3::defaults())
        .viewport(200, 100)
        .scale_factor(2.0)
        .mount_app(|env| App::new(env).window(Window::new("", || text("Mounted app").body())));
    app.query().label("Mounted app").assert_exists();
    let snapshot = app.snapshot();
    assert_eq!(snapshot.width(), 400);
    assert_eq!(snapshot.height(), 200);
}

/// A `max_width` derived from the mounted window's `frame` must measure the
/// text against the width the mounted viewport produces — the wrap the
/// window runner gives the same tree (water-rs/hydrolysis#130). Mounting the
/// window's content inside a synthetic default window left the app's
/// `Window::frame` binding at its initial value, so the frame-derived cap
/// resolved stale: on a 320pt viewport the initial 800pt frame produced a
/// 200pt cap where the window runner's 80pt cap wraps the text to several
/// lines, and the semantic runtime rendered a single line clipped at the
/// cap's edge.
#[test]
fn max_width_derived_from_the_mounted_window_frame_wraps_text() {
    use waterui::layout::frame::Frame;
    use waterui::window::Window;

    const LONG: &str = "the quick brown fox jumps over the lazy dog, again and \
        again and again, until the sentence refuses to fit on one line";

    let frame = waterui::binding(Rect::new(Point::zero(), Size::new(800.0, 600.0)));
    let cap = frame.map(|f: Rect| f.size().width / 4.0);
    let window = Window::new("app", move || {
        Frame::new(text(LONG).body()).max_width(cap.clone())
    })
    .frame(&frame);
    let mut app = ui()
        .theme(Material3::defaults())
        .viewport(320, 900)
        .mount_app(move |env| App::new(env).window(window));

    let bounds = app.query().label(LONG).single().bounds();
    assert!(
        bounds.width() < 100.0,
        "the measured width must honour the frame-derived 80pt cap, not the stale 200pt one: {bounds:?}"
    );
    assert!(
        bounds.height() > 130.0,
        "the text must wrap to the lines an 80pt cap produces, not render one clipped line: {bounds:?}"
    );
}

/// `mount_app` must mount the application's own `Window` — the mount the
/// window runner performs — so the runtime writes `Window::frame` from the
/// viewport onto the app's binding at mount. Mounting the window's content
/// inside a synthetic default window leaves the app's `frame` at whatever
/// the app seeded regardless of the viewport, orphaning every signal derived
/// from it (water-rs/hydrolysis#128).
#[test]
fn mount_app_drives_the_app_window_frame_from_the_viewport() {
    use waterui::accessibility::AccessibilityGeometry;
    use waterui::window::Window;

    let frame = waterui::binding(Rect::new(Point::zero(), Size::new(800.0, 600.0)));
    // The label names its allocation (`docs/layout-spec.md` §7.2): a text
    // root otherwise reports its centred response, not the window's width.
    let window = Window::new("app", || {
        text("app content").a11y_geometry(AccessibilityGeometry::Allocation)
    })
    .frame(&frame);
    let mut app = ui()
        .theme(Material3::defaults())
        .viewport(320, 240)
        .mount_app(move |env| App::new(env).window(window));
    assert_eq!(
        frame.snapshot(),
        Rect::new(Point::zero(), Size::new(320.0, 240.0)),
        "the app's Window::frame must carry the mounted viewport"
    );
    let bounds = app.query().role(Role::LABEL).single().bounds();
    approx::assert_relative_eq!(bounds.width(), 320.0);
}

#[test]
fn mount_app_installs_window_handle_as_handler_state_and_honors_default_size() {
    use waterui::binding;
    use waterui::component::button;
    use waterui::window::{Window, WindowHandle, WindowState};

    let state = binding(WindowState::Normal);
    let window = Window::new("Controls", || {
        button("Maximize").action(|handle: WindowHandle| handle.maximize())
    })
    .state(&state)
    .default_size(Size::new(640.0, 480.0))
    .closable(false);

    let mut mounted = mount_app(
        move |env| App::new(env).window(window),
        Material3::defaults(),
    );
    assert_eq!(mounted.viewport(), (640, 480));
    mounted.query().role(Role::BUTTON).label("Maximize").tap();
    assert_eq!(state.snapshot(), WindowState::Maximized);
}

/// `mount_app` assembles host signals (`SystemColorScheme`, `ColorScheme`,
/// `ReduceMotion`), baseline tokens, `FontSettings`, and `style.install_tokens`
/// BEFORE calling `app(env)`. Overriding `Theme::color_scheme(Dark)` inside
/// `app(env)` re-derives tokens without clobbering `system_color_scheme`, which
/// keeps tracking live host appearance changes.
#[test]
fn mount_app_causal_env_assembly_supports_ambient_reads_and_override() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use waterui::ReduceMotion;
    use waterui::text::font::Body;
    use waterui::theme::color::{Background, Foreground};
    use waterui::theme::{
        ColorScheme, SystemColorScheme, Theme, current_color_scheme, system_color_scheme,
    };
    use waterui::window::Window;
    use waterui_core::resolve::Resolvable;

    let host_appearance = waterui::binding(ColorScheme::Light);
    let captured_system = Rc::new(RefCell::new(None));
    let captured_active = Rc::new(RefCell::new(None));
    let captured_system_in_app = Rc::clone(&captured_system);
    let captured_active_in_app = Rc::clone(&captured_active);

    let mut mounted = ui()
        .with(SystemColorScheme::new(host_appearance.clone()))
        .theme(Material3::defaults())
        .viewport(200, 100)
        .mount_app(move |mut env| {
            // (a) Read ambient tokens, fonts, and signals directly inside `app(env)` before `App::new`.
            assert_eq!(current_color_scheme(&env).snapshot(), ColorScheme::Light);
            assert_eq!(system_color_scheme(&env).snapshot(), ColorScheme::Light);
            let light_background = Background.resolve(&env).snapshot();
            let light_foreground = Foreground.resolve(&env).snapshot();
            assert!(Body.resolve(&env).snapshot().size() > 0.0);
            assert!(!ReduceMotion::is_reduced(&env));

            // (b) Override `Theme::color_scheme(Dark)` inside `app(env)`.
            env.install(Theme::new().color_scheme(ColorScheme::Dark));
            let dark_background = Background.resolve(&env).snapshot();
            let dark_foreground = Foreground.resolve(&env).snapshot();
            assert_ne!(
                light_background.components.map(f32::to_bits),
                dark_background.components.map(f32::to_bits),
                "`Background` must re-derive when `app(env)` installs `ColorScheme::Dark`"
            );
            assert_ne!(
                light_foreground.components.map(f32::to_bits),
                dark_foreground.components.map(f32::to_bits),
                "`Foreground` must re-derive when `app(env)` installs `ColorScheme::Dark`"
            );
            *captured_system_in_app.borrow_mut() = Some(system_color_scheme(&env));
            *captured_active_in_app.borrow_mut() = Some(current_color_scheme(&env));
            App::new(env).window(Window::new("", || text("Dark override").body()))
        });

    mounted.query().label("Dark override").assert_exists();
    let system = captured_system
        .borrow()
        .clone()
        .expect("captured system scheme");
    let active = captured_active
        .borrow()
        .clone()
        .expect("captured active scheme");
    assert_eq!(system.snapshot(), ColorScheme::Light);
    assert_eq!(active.snapshot(), ColorScheme::Dark);

    host_appearance.set(ColorScheme::Dark);
    assert_eq!(system.snapshot(), ColorScheme::Dark);
    assert_eq!(active.snapshot(), ColorScheme::Dark);

    host_appearance.set(ColorScheme::Light);
    assert_eq!(system.snapshot(), ColorScheme::Light);
    assert_eq!(active.snapshot(), ColorScheme::Dark);
}

/// An `app(env)` mounted via `mount_app` without a `ColorScheme` override tracks
/// live host OS appearance flips in place across `current_color_scheme`,
/// `system_color_scheme`, and resolved theme colors.
#[test]
fn mount_app_without_override_tracks_live_host_appearance() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use waterui::SignalExt as _;
    use waterui::theme::color::Background;
    use waterui::theme::{
        ColorScheme, SystemColorScheme, current_color_scheme, system_color_scheme,
    };
    use waterui::window::Window;
    use waterui_core::resolve::Resolvable;

    let host_appearance = waterui::binding(ColorScheme::Light);
    let captured = Rc::new(RefCell::new(None));
    let captured_in_app = Rc::clone(&captured);

    let mut mounted = ui()
        .with(SystemColorScheme::new(host_appearance.clone()))
        .theme(Material3::defaults())
        .viewport(200, 100)
        .mount_app(move |env| {
            let active = current_color_scheme(&env);
            let system = system_color_scheme(&env);
            let bg = Background.resolve(&env).computed();
            *captured_in_app.borrow_mut() = Some((active, system, bg));
            App::new(env).window(Window::new("", || text("Follows host").body()))
        });

    mounted.query().label("Follows host").assert_exists();
    let (active, system, bg) = captured.borrow().clone().expect("captured signals");
    let light_bg = bg.snapshot().components.map(f32::to_bits);
    assert_eq!(active.snapshot(), ColorScheme::Light);
    assert_eq!(system.snapshot(), ColorScheme::Light);

    host_appearance.set(ColorScheme::Dark);
    let dark_bg = bg.snapshot().components.map(f32::to_bits);
    assert_eq!(active.snapshot(), ColorScheme::Dark);
    assert_eq!(system.snapshot(), ColorScheme::Dark);
    assert_ne!(
        light_bg, dark_bg,
        "`Background` must follow host appearance in place"
    );

    host_appearance.set(ColorScheme::Light);
    assert_eq!(active.snapshot(), ColorScheme::Light);
    assert_eq!(system.snapshot(), ColorScheme::Light);
    assert_eq!(bg.snapshot().components.map(f32::to_bits), light_bg);
}

// Origin: waterui `testing/src/tests.rs`.
#[test]
fn ui_test_environment_builder_preserves_custom_theme() {
    let mut app = ui()
        .viewport(240, 120)
        .theme(Material3::defaults())
        .mount_offscreen(|| {
            vstack((text("Mounted theme").body(), text("Mounted theme").body()))
                .background(Srgb::BLACK)
                .install(white_foreground())
        });
    assert_eq!(
        app.query()
            .role(Role::LABEL)
            .label("Mounted theme")
            .all()
            .len(),
        2,
        "UiBuilder environment builder should keep mounted text semantics intact"
    );
    let snapshot = app.snapshot();
    assert_eq!(snapshot.width(), 240);
    assert_eq!(snapshot.height(), 120);
    assert_eq!(snapshot.rgba8().len(), 240 * 120 * 4);
}

#[test]
fn ui_builder_with_and_install_compose_additively() {
    struct ServiceA(&'static str);
    struct ServiceB(&'static str);
    struct PluginC(&'static str);
    struct PluginValue(&'static str);

    impl Plugin for PluginC {
        fn install(self, env: &mut Environment) {
            env.insert(PluginValue(self.0));
        }
    }

    struct ProbeView;

    impl View for ProbeView {
        fn body(self, env: &Environment) -> impl View {
            let a = env
                .get::<ServiceA>()
                .expect("ServiceA must stay installed")
                .0;
            let b = env
                .get::<ServiceB>()
                .expect("ServiceB must stay installed")
                .0;
            let c = env
                .get::<PluginValue>()
                .expect("PluginC value must stay installed")
                .0;
            text(format!("{a}:{b}:{c}")).body()
        }
    }

    let mut app = ui()
        .with(ServiceA("alpha"))
        .with(ServiceB("beta"))
        .install(PluginC("gamma"))
        .mount(|| ProbeView);
    app.query()
        .role(Role::LABEL)
        .label("alpha:beta:gamma")
        .assert_exists();
}

// Origin: waterui `testing/src/tests.rs`.
#[test]
fn smoke_text_color_snapshot_preserves_semantic_labels() {
    let mut app = ui()
        .viewport(240, 120)
        .theme(Material3::defaults())
        .mount_offscreen(|| {
            vstack((
                text("Explicit color").body().color(Srgb::WHITE),
                text("Explicit color").body().color(Srgb::WHITE),
            ))
            .background(Srgb::BLACK)
        });
    assert_eq!(
        app.query()
            .role(Role::LABEL)
            .label("Explicit color")
            .all()
            .len(),
        2,
        "explicit text color should not break semantic text exposure"
    );
}

// Origin: waterui `testing/src/tests.rs`.
#[test]
fn smoke_text_snapshot_preserves_semantic_labels() {
    let mut app = ui()
        .viewport(240, 120)
        .theme(Material3::defaults())
        .mount_offscreen(|| {
            vstack((
                text("Focused datum").body().foreground(Srgb::WHITE),
                text("Selected datum").body().foreground(Srgb::WHITE),
            ))
            .background(Srgb::BLACK)
        });
    app.query()
        .role(Role::LABEL)
        .label("Focused datum")
        .assert_exists();
    app.query()
        .role(Role::LABEL)
        .label("Selected datum")
        .assert_exists();
}

// Origin: waterui `testing/src/tests.rs`.
#[test]
fn ui_test_snapshot_renders_text_after_canvas() {
    let mut app = ui()
        .viewport(320, 320)
        .theme(Material3::defaults())
        .mount_offscreen(|| {
            vstack((
                Canvas::new(|cx| {
                    cx.fill(
                        Rect::new(Point::new(0.0, 0.0), Size::new(240.0, 180.0)),
                        Srgb::new(0.0, 0.85, 0.65).resolve(),
                    );
                })
                .size(240.0, 180.0)
                .a11y_role(waterui::accessibility::AccessibilityRole::Image)
                .a11y_label("Canvas layer"),
                text("W")
                    .font_size(48.0)
                    .color(Srgb::WHITE)
                    .body()
                    .padding_with(6.0)
                    .a11y_label("Letter W"),
            ))
            .spacing(6.0)
            .background(Srgb::BLACK)
        });
    app.query()
        .role(Role::IMAGE)
        .label("Canvas layer")
        .assert_exists();
    app.query()
        .role(Role::LABEL)
        .label("Letter W")
        .assert_exists();
    let snapshot = app.snapshot();
    assert_eq!(snapshot.width(), 320);
    assert_eq!(snapshot.height(), 320);
}

// Origin: waterui `testing/src/tests.rs`.
#[test]
fn smoke_canvas_snapshot_preserves_accessibility_metadata() {
    let mut app = ui()
        .viewport(96, 72)
        .theme(Material3::defaults())
        .mount_offscreen(|| {
            Canvas::new(|cx| {
                cx.fill(
                    Rect::new(Point::new(8.0, 8.0), Size::new(40.0, 24.0)),
                    Srgb::new(1.0, 0.0, 0.0).resolve(),
                );
            })
            .a11y_role(waterui::accessibility::AccessibilityRole::Image)
            .a11y_label("Canvas smoke")
        });
    app.query()
        .role(Role::IMAGE)
        .label("Canvas smoke")
        .assert_exists();
    let snapshot = app.snapshot();
    assert_eq!(snapshot.width(), 96);
    assert_eq!(snapshot.height(), 72);
}

// Origin: waterui `testing/src/tests.rs`.
#[test]
fn themed_builder_exposes_offscreen_perf_closure_api() {
    let report = ui()
        .viewport(96, 72)
        .theme(Material3::defaults())
        .perf_config(PerfConfig::new(1, 3, 1))
        .perf_with(
            || text("Measured").body(),
            |perf| {
                perf.measure("steady", |run| {
                    let _ = run.query().role(Role::LABEL).label("Measured").single();
                });
            },
        );

    let measurements = report.measurements();
    assert_eq!(measurements.len(), 1);
    assert_eq!(measurements[0].name(), "steady");
    let stats = measurements[0].stats();
    assert_eq!(stats.samples(), 3);
}

#[test]
fn perf_run_query_dispatches_in_measured_frame_and_can_fail_budget() {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use waterui::Binding;
    use waterui::prelude::stepper;
    use waterui_preview_protocol::bench::BenchBudgets;

    use crate::bench::enforce_budgets;

    let count = Binding::new(0_i32);
    let for_view = count.clone();
    let report = ui()
        .viewport(240, 120)
        .theme(Material3::defaults())
        .perf_config(PerfConfig::new(0, 3, 1))
        .perf_with(
            move || stepper("Count", &for_view),
            |perf| {
                perf.measure("increment", |run| {
                    run.query().label("Count").increment();
                });
            },
        );

    assert_eq!(count.snapshot(), 3);
    let stats = report.measurements()[0].stats();
    assert_eq!(stats.samples(), 3);
    assert_eq!(
        stats.rendered_frames(),
        3,
        "PerfRun::query().increment() should render inside every measured frame, got {stats:?}"
    );
    assert_eq!(
        stats.idle_frames(),
        0,
        "PerfRun::query().increment() must not leave idle frames, got {stats:?}"
    );
    assert!(
        stats.phases().rebuild.max > Duration::ZERO
            && stats.phases().scene_dispatch.max > Duration::ZERO,
        "PerfRun::query().increment() should execute scene dispatch/rebuild in the measured frame, got {stats:?}"
    );
    assert!(
        stats.scene_layers() > 1,
        "rendered stepper frames should record scene layers, got {stats:?}"
    );

    let tight = BenchBudgets::default().with_max_scene_layers(Some(1));
    let result = catch_unwind(AssertUnwindSafe(|| {
        enforce_budgets("waterui-testing", "counter_updates", tight, &report);
    }));
    assert!(
        result.is_err(),
        "a frame budget tighter than the measured frame's layers must fail"
    );
}

// Origin: waterui `testing/src/tests.rs`.
#[test]
fn themed_builder_default_perf_requests_redraw() {
    let report = ui()
        .viewport(96, 72)
        .theme(Material3::defaults())
        .perf_config(PerfConfig::new(1, 3, 1))
        .perf(|| text("Redraw measured").body());

    let measurements = report.measurements();
    assert_eq!(measurements.len(), 1);
    assert_eq!(measurements[0].name(), "steady-redraw");
    let stats = measurements[0].stats();
    assert_eq!(stats.samples(), 3);
    assert_eq!(stats.rebuilt_frames(), 0);
    assert!(
        stats.phases().render.p95 > Duration::ZERO,
        "default perf should measure real redraw frames"
    );
}

// Origin: waterui `testing/src/tests.rs`.
#[test]
fn ui_test_hover_drag_and_magnify_update_semantic_bounds() {
    use waterui::gesture::{DragEvent, DragGesture, MagnificationEvent, MagnificationGesture};
    use waterui::prelude::text;
    use waterui::{Binding, SignalExt as _, ViewExt as _, state};

    #[state]
    #[derive(Clone)]
    struct DragOffset(Binding<f32>);

    #[state]
    #[derive(Clone)]
    struct ZoomScale(Binding<f32>);

    #[state]
    #[derive(Clone)]
    struct HoverState(Binding<bool>);

    let offset = Binding::new(0.0_f32);
    let scale = Binding::new(1.0_f32);
    let hovered = Binding::new(false);

    let mut app = ui()
        .viewport(160, 160)
        .theme(Material3::defaults())
        .mount_offscreen({
            let offset = offset.clone();
            let scale = scale.clone();
            let hovered = hovered.clone();
            move || {
                let drag_offset_state = DragOffset(offset.clone());
                let zoom_scale_state = ZoomScale(scale.clone());
                let hover_state = HoverState(hovered.clone());
                let hovered_opacity = hovered
                    .clone()
                    .map(|hovered| if hovered { 1.0 } else { 0.68 });
                let surface = text("interactive canvas")
                    .padding()
                    .size(120.0, 120.0)
                    .offset(offset.clone(), 0.0)
                    .scale(scale.clone())
                    .opacity(hovered_opacity);
                surface
                    .gesture(
                        DragGesture::new(0.0),
                        |drag: DragEvent, DragOffset(offset): DragOffset| {
                            offset.set(drag.translation().x);
                        },
                    )
                    .state(&drag_offset_state)
                    .gesture(
                        MagnificationGesture::new(1.0),
                        |magnification: MagnificationEvent, ZoomScale(scale): ZoomScale| {
                            scale.set(magnification.scale());
                        },
                    )
                    .state(&zoom_scale_state)
                    .on_hover_enter(|HoverState(hovered): HoverState| hovered.set(true))
                    .on_hover_exit(|HoverState(hovered): HoverState| hovered.set(false))
                    .state(&hover_state)
            }
        });

    let initial_bounds = app.query().label("interactive canvas").single().bounds();
    assert!(initial_bounds.width() > 0.0 && initial_bounds.height() > 0.0);

    app.query().label("interactive canvas").hover();
    assert!(
        hovered.snapshot(),
        "hover should update the tracked binding"
    );

    let center_before_drag = app.query().label("interactive canvas").single().center();
    app.magnify_at(center_before_drag.0, center_before_drag.1, 1.2);
    assert!(
        (scale.snapshot() - 1.2).abs() < 0.001,
        "magnify should update the tracked scale binding"
    );

    app.query().label("interactive canvas").drag_by(24.0, 0.0);
    assert!(
        (offset.snapshot() - 24.0).abs() < 0.001,
        "drag should update the tracked offset binding"
    );

    let center_after_drag = app.query().label("interactive canvas").single().center();
    app.magnify_at(center_after_drag.0, center_after_drag.1, 1.4);
    assert!(
        (scale.snapshot() - 1.4).abs() < 0.001,
        "second magnify should update the tracked scale binding"
    );

    let updated_bounds = app.query().label("interactive canvas").single().bounds();
    assert!(
        updated_bounds.width() > initial_bounds.width(),
        "magnify should grow the accessible bounds width"
    );
    assert!(
        updated_bounds.height() > initial_bounds.height(),
        "magnify should grow the accessible bounds height"
    );
    assert!(
        updated_bounds.x() > initial_bounds.x(),
        "drag should move the accessible bounds horizontally"
    );
}

// Origin: waterui `testing/src/tests.rs`.
#[test]
fn ui_test_drains_local_tasks_through_headless_runtime() {
    use waterui::task::spawn_local;
    use waterui::{Binding, ViewExt as _};

    let status = Binding::new(String::from("idle"));
    let status_for_view = status.clone();

    let mut app = ui().theme(Material3::defaults()).mount_offscreen(move || {
        waterui::text!("{status_for_view}")
            .on_appear(|status: waterui::State<Binding<String>>| {
                spawn_local(async move {
                    status.set(String::from("ready"));
                })
                .detach();
            })
            .state(&status_for_view)
    });

    let deadline = std::time::Instant::now() + Duration::from_millis(200);
    while status.snapshot() != "ready" && std::time::Instant::now() < deadline {
        let _ = app.snapshot();
    }
    assert_eq!(
        status.snapshot().as_str(),
        "ready",
        "expected headless runtime to drain spawn_local task and update the binding"
    );
}

// ============================================================================
// Rendered-runtime behavior the semantic pipeline cannot express
// ============================================================================

// `GpuView` needs a GPU device, so these run only with the GPU painter.
#[cfg(feature = "gpu")]
use waterui::graphics::gpu::{Context as GpuContext, Frame as GpuFrame, wgpu};
#[cfg(feature = "gpu")]
use waterui::graphics::{GpuContent, GpuView};

/// A `GpuContent` that draws nothing until its `setup` has run — the
/// readiness flag distinguishes "the engine ran setup" from "a render slipped
/// in first", the property the async-setup regression exercised.
#[cfg(feature = "gpu")]
#[derive(Debug)]
struct DeferredClearRenderer {
    color: wgpu::Color,
    ready: Arc<AtomicBool>,
}

#[cfg(feature = "gpu")]
impl GpuContent for DeferredClearRenderer {
    type Params = ();

    fn setup(&mut self, _gpu: &GpuContext<'_>) {
        self.ready.store(true, Ordering::Relaxed);
    }

    fn render(&mut self, frame: &mut GpuFrame<'_>) {
        if !self.ready.load(Ordering::Relaxed) {
            return;
        }
        let mut encoder = frame
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("hydrolysis_deferred_gpu_surface_encoder"),
            });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("hydrolysis_deferred_gpu_surface_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: frame.view(),
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(self.color),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        frame.queue().submit([encoder.finish()]);
    }
}

/// A `GpuView` must reach the captured frame only after its `setup`
/// ran. Capturing the very first pumped frame photographs the surface before
/// any GPU content exists — the regression that made every GPU preview in the
/// book render as a flat background.
///
/// Origin: waterui `testing/src/tests.rs`; the style parameter replaced the
/// origin's `install_theme`/`install_m3` environment writes, which is where
/// the same install now happens.
#[cfg(feature = "gpu")]
#[test]
fn headless_capture_waits_for_gpu_setup() {
    let ready = Arc::new(AtomicBool::new(false));
    let ready_for_view = Arc::clone(&ready);
    let content = AnyViewBuilder::new(move || {
        AnyView::new(GpuView::new(DeferredClearRenderer {
            // Black is gamut-neutral: it survives the engine's linear-P3
            // presentation unchanged, where a saturated primary would
            // shift under the P3 → sRGB gamut map.
            color: wgpu::Color {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            },
            ready: Arc::clone(&ready_for_view),
        }))
    });

    let env = Environment::new();
    let mut runtime =
        hydrolysis::HeadlessRuntime::new_for_tests(env, content, 64, 64, Material3::defaults());

    // Pump until the frame settles, exactly as the preview runtime does.
    let mut settled = false;
    for _ in 0..64 {
        if !runtime.pump_at(false, std::time::Instant::now()).rebuilt() {
            settled = true;
            break;
        }
    }
    assert!(settled, "frame never settled");
    assert!(
        ready.load(Ordering::Relaxed),
        "GpuContent::setup must have run before the frame was presented"
    );

    let snapshot = runtime
        .pump_at(true, std::time::Instant::now())
        .into_snapshot()
        .expect("capture must produce a snapshot");
    let center = ((snapshot.width() as usize / 2)
        + (snapshot.height() as usize / 2) * snapshot.width() as usize)
        * 4;
    assert_eq!(
        &snapshot.rgba8()[center..center + 3],
        &[0, 0, 0],
        "the GpuView content must be present in the captured frame"
    );
}

/// A capture has to photograph the frame the pump just presented, not the
/// composite from the frame before it: the render encodes into the surface
/// texture and the readback copies that same texture on the same queue.
/// `screenshot` and `advance(screenshot: true)` both end in `pump_at(true)`;
/// after a visible state change the first capture must already show the new
/// state: the tree update carries it and the image is byte-identical to a
/// second capture taken once the frame has fully settled.
///
/// Origin: water-rs/hydrolysis#324 — `screenshot` returned the previous
/// composite, so a capture taken right after a state change showed the old
/// scene.
#[test]
fn capture_reads_the_current_frame() {
    let label = waterui::reactive::binding(waterui::Str::from("before"));
    let probe = label.clone();
    let content =
        AnyViewBuilder::new(move || AnyView::new(waterui::text::Text::computed(label.clone())));
    let mut runtime = hydrolysis::HeadlessRuntime::new_for_tests(
        Environment::new(),
        content,
        390,
        200,
        Material3::defaults(),
    );
    // Settle the mount the way a session's initial advance does.
    for _ in 0..64 {
        if !runtime.pump_at(false, std::time::Instant::now()).rebuilt() {
            break;
        }
    }
    let before = runtime
        .pump_at(true, std::time::Instant::now())
        .into_snapshot()
        .expect("capture must produce a snapshot");

    probe.set(waterui::Str::from("after"));

    let captured_outcome = runtime.pump_at(true, std::time::Instant::now());
    assert!(
        captured_outcome.tree_update().is_some_and(|update| update
            .nodes
            .iter()
            .any(|(_, node)| node.label() == Some("after"))),
        "the flushed tree must carry the new label"
    );
    let captured = captured_outcome
        .snapshot()
        .expect("capture must produce a snapshot");
    assert_ne!(
        captured.rgba8(),
        before.rgba8(),
        "the capture must show the new label, not the previous composite"
    );
    let settled = runtime
        .pump_at(true, std::time::Instant::now())
        .into_snapshot()
        .expect("capture must produce a snapshot");
    assert_eq!(
        captured.rgba8(),
        settled.rgba8(),
        "a settled capture is deterministic: the first capture must equal it"
    );
}

/// An app that never comes to rest still answers queries promptly.
///
/// An indeterminate indicator keeps the runtime unsettled forever, so a read
/// that waited for quiescence would spend its whole pump budget on every
/// query and still find the app busy. Reading waits on *unapplied* work
/// instead, which is a state the app does reach between changes.
///
/// Origin: waterui `testing/src/tests.rs`. The origin read the driver through
/// the mounted session's crate-private fields; the session's `runtime` is
/// crate-private on the split harness, so the same probes run on
/// `HeadlessRuntime` itself — the same rendered runtime the session wraps.
#[test]
fn a_perpetually_animating_app_is_never_settled_yet_stays_current() {
    let label = waterui::reactive::binding(waterui::Str::from("before"));
    let probe = label.clone();
    let content = AnyViewBuilder::new(move || {
        AnyView::new(vstack((
            waterui::component::progress::loading().label("Loading"),
            waterui::text::Text::computed(label.clone()),
        )))
    });
    let mut runtime = hydrolysis::HeadlessRuntime::new_for_tests(
        Environment::new(),
        content,
        390,
        844,
        Material3::defaults(),
    );

    // Mount: pump until the first tree update lands — the same frame a mounted
    // session's initial pump produces.
    let mut mounted = false;
    for _ in 0..64 {
        if runtime
            .pump_at(false, std::time::Instant::now())
            .tree_update()
            .is_some()
        {
            mounted = true;
            break;
        }
    }
    assert!(mounted, "initial pumps produced no accessibility tree");

    assert!(
        !runtime.is_settled(),
        "an indeterminate indicator keeps the runtime busy for as long as it is on screen"
    );
    assert!(
        !runtime.has_pending_semantic_update(),
        "busy is not the same as stale: with nothing unapplied the tree is current"
    );

    probe.set(waterui::Str::from("after"));
    assert!(
        runtime.has_pending_semantic_update(),
        "a signal change leaves an update the last flush did not apply"
    );

    // A pump flushes the pending update; the produced tree carries the new
    // label — what a query on the session would have answered.
    let mut saw_after = false;
    for _ in 0..64 {
        let outcome = runtime.pump_at(false, std::time::Instant::now());
        if let Some(update) = outcome.tree_update()
            && update
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some("after"))
        {
            saw_after = true;
            break;
        }
    }
    assert!(saw_after, "the flushed tree must carry the new label");
    assert!(
        !runtime.has_pending_semantic_update(),
        "reading the tree must have applied the update, not merely waited for it"
    );
}

/// A headless rendered runtime over `view`, pumped on the clock `at` until
/// its first tree update lands. Every later pump advances `at`, so animations
/// run on the frame clock rather than the wall clock.
fn mounted_runtime(
    view: impl Fn() -> AnyView + 'static,
    at: &mut std::time::Instant,
) -> hydrolysis::HeadlessRuntime {
    let mut runtime = hydrolysis::HeadlessRuntime::new_for_tests(
        Environment::new(),
        AnyViewBuilder::new(view),
        390,
        844,
        Material3::defaults(),
    );
    for _ in 0..64 {
        if runtime.pump_at(false, *at).tree_update().is_some() {
            return runtime;
        }
        *at += FRAME;
    }
    panic!("initial pumps produced no accessibility tree");
}

/// One frame at 60 Hz.
const FRAME: Duration = Duration::from_millis(16);

/// A linear indeterminate bar moves through repeat-forever operand keyframes
/// inside its recording. They keep the runtime busy while on screen, and are
/// the perpetual work `is_settled_except_perpetual` ignores.
#[test]
fn a_linear_indeterminate_progress_alone_is_perpetual_work() {
    let mut at = std::time::Instant::now();
    let mut runtime = mounted_runtime(
        || AnyView::new(waterui::component::progress::Progress::infinity().linear()),
        &mut at,
    );
    for _ in 0..8 {
        at += FRAME;
        let _ = runtime.pump_at(false, at);
    }
    assert!(
        !runtime.is_settled(),
        "a repeating operand track is scheduled work for as long as the bar is on screen"
    );
    assert!(
        runtime.is_settled_except_perpetual(),
        "nothing but repeat-forever work remains"
    );
}

/// Flipping a toggle runs the knob's spring as operand tracks inside the
/// recording: the runtime stays unsettled until the spring finishes.
#[test]
fn flipping_a_toggle_keeps_the_runtime_unsettled_until_the_knob_spring_finishes() {
    let on = waterui::reactive::binding(false);
    let flipped = on.clone();
    let mut at = std::time::Instant::now();
    let mut runtime = mounted_runtime(
        move || AnyView::new(waterui::component::toggle::toggle("Wi-Fi", &on).switch()),
        &mut at,
    );
    for _ in 0..8 {
        at += FRAME;
        let _ = runtime.pump_at(false, at);
    }
    assert!(runtime.is_settled(), "a switch at rest is settled");

    flipped.set(true);
    at += FRAME;
    let _ = runtime.pump_at(false, at);
    assert!(
        !runtime.is_settled(),
        "the knob spring is still running right after the flip"
    );
    let mut frames = 1;
    while !runtime.is_settled() {
        assert!(frames < 240, "the knob spring never finished");
        at += FRAME;
        let _ = runtime.pump_at(false, at);
        frames += 1;
    }
    assert!(
        frames > 3,
        "the spring takes several frames, not the one that applied the flip"
    );
}

#[test]
fn offscreen_frame_recording_samples_fixed_fps_across_pump_for() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut app = ui()
        .theme(Material3::defaults())
        .viewport(120, 80)
        .mount_offscreen(|| text("Recording").body());

    let recorded = Rc::new(RefCell::new(Vec::<(u32, u32, Duration)>::new()));
    let recorded_for_sink = Rc::clone(&recorded);
    app.start_frame_recording(30, move |snapshot, timestamp| {
        recorded_for_sink
            .borrow_mut()
            .push((snapshot.width(), snapshot.height(), timestamp));
    });
    app.pump_for(Duration::from_millis(100));
    app.finish_frame_recording();
    let count_after_finish = recorded.borrow().len();
    app.pump_for(Duration::from_millis(100));

    let frames = recorded.borrow();
    assert_eq!(
        frames.len(),
        count_after_finish,
        "pumps after finish_frame_recording must not emit extra frames"
    );
    assert_eq!(
        frames.len(),
        4,
        "30fps over 100ms must emit frames at 0, 33, 66, and 100ms, got {frames:?}"
    );
    assert_eq!(frames[0].2, Duration::ZERO);
    for &(w, h, _) in frames.iter() {
        assert_eq!((w, h), (120, 80));
    }
}

#[cfg(feature = "gpu")]
#[test]
fn offscreen_app_hdr_png_preserves_unclamped_linear_display_p3_headroom_and_cicp() {
    use std::io::Cursor;

    use png::{BitDepth, Decoder};
    use waterui::graphics::color::Color;

    use crate::CICP_DISPLAY_P3_PQ;

    let mut app = ui()
        .viewport(64, 48)
        .theme(Material3::defaults())
        .hdr(true)
        .mount_offscreen(|| Color::srgb(255, 255, 255).with_headroom(1.0));
    let hdr = app.snapshot_hdr();
    assert_eq!((hdr.width(), hdr.height()), (64, 48));
    assert!(
        hdr.max_channel() > 1.5,
        "Hydrolysis Rgba16Float LinearDisplayP3 capture must preserve >1.0 HDR values, got max_channel={}",
        hdr.max_channel()
    );
    assert!(
        hdr.max_edr_headroom() > 1.5,
        "HDR snapshot max_edr_headroom must exceed 1.5, got {}",
        hdr.max_edr_headroom()
    );

    let png_bytes = hdr.to_hdr_png().expect("encode 16-bit Display P3 PQ PNG");
    let reader = Decoder::new(Cursor::new(&png_bytes))
        .read_info()
        .expect("decode HDR PNG info");
    assert_eq!(reader.info().bit_depth, BitDepth::Sixteen);
    let cicp = reader
        .info()
        .coding_independent_code_points
        .expect("HDR PNG must carry Display P3 PQ cICP chunk");
    assert_eq!(
        [
            cicp.color_primaries,
            cicp.transfer_function,
            cicp.matrix_coefficients,
            u8::from(cicp.is_video_full_range_image),
        ],
        CICP_DISPLAY_P3_PQ
    );
}

#[test]
fn offscreen_app_hdr_snapshot_and_recording_preserve_edr_headroom() {
    use std::cell::RefCell;
    use std::rc::Rc;

    use waterui::graphics::color::Color;

    let mut app = ui()
        .theme(Material3::defaults())
        .viewport(48, 48)
        .hdr(true)
        .mount_offscreen(|| Color::srgb(255, 255, 255).with_headroom(1.0));

    let hdr = app.snapshot_hdr();
    assert_eq!((hdr.width(), hdr.height()), (48, 48));
    assert!(
        hdr.max_channel() > 1.5,
        "OffscreenApp::snapshot_hdr must preserve unclamped >1.0 HDR values, got max_channel={}",
        hdr.max_channel()
    );

    let recorded = Rc::new(RefCell::new(Vec::new()));
    app.start_hdr_frame_recording(20, {
        let recorded = Rc::clone(&recorded);
        move |frame, ts| {
            recorded.borrow_mut().push((frame.max_channel(), ts));
        }
    });
    app.pump_for(Duration::from_millis(100));
    app.finish_frame_recording();

    let frames = recorded.borrow();
    assert!(
        frames.len() >= 3,
        "20fps over 100ms must record at least 3 HDR frames, got {}",
        frames.len()
    );
    assert_eq!(frames[0].1, Duration::ZERO);
    for (index, &(peak, _)) in frames.iter().enumerate() {
        assert!(
            peak > 1.5,
            "recorded HDR frame {index} must preserve >1.0 EDR highlights, got peak={peak}"
        );
    }
}
