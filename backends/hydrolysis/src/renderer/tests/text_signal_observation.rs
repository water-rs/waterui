//! Offscreen headless tests verifying that `Text` observes every run's
//! resolved font, foreground colour, background colour, theme font slot, theme
//! foreground colour, locale, and layout direction signals (water-rs/waterui#1595).

use core::time::Duration;
use std::time::Instant;

use accesskit::{Rect, Role, TreeUpdate};
use nami::{Binding, Signal as _};
use waterui::ViewExt as _;
use waterui::component::text;
use waterui_controls::theme;
use waterui_core::handler::AnyViewBuilder;
use waterui_core::layout::{HorizontalAlignment, LayoutDirection};
use waterui_core::{AnyView, Environment};
use waterui_graphics::color::Color;
use waterui_layout::stack::vstack;
use waterui_locale::locales;
use waterui_text::Text;
use waterui_text::font::{Body, Font, FontFamily, FontWeight, ResolvedFont};
use waterui_text::styled::{Style as TextStyle, StyledStr};

use super::{MinimalTestTheme, test_environment};
use crate::HeadlessRuntime;

const WINDOW_WIDTH: u32 = 360;
const WINDOW_HEIGHT: u32 = 160;

fn runtime_in(env: Environment, builder: AnyViewBuilder<AnyView>) -> HeadlessRuntime {
    HeadlessRuntime::new_for_tests(
        env,
        builder,
        WINDOW_WIDTH,
        WINDOW_HEIGHT,
        MinimalTestTheme::default(),
    )
}

fn settle(runtime: &mut HeadlessRuntime, at: &mut Instant) {
    for _ in 0..32 {
        *at += Duration::from_millis(16);
        let _ = runtime.pump_at(false, *at);
        if runtime.is_settled() && !runtime.has_pending_semantic_update() {
            return;
        }
    }
    panic!("headless runtime failed to settle");
}

fn snapshot_at(runtime: &mut HeadlessRuntime, at: &mut Instant) -> Vec<u8> {
    *at += Duration::from_millis(16);
    runtime
        .pump_at(true, *at)
        .into_snapshot()
        .expect("headless snapshot capture must succeed")
        .rgba8()
        .to_vec()
}

fn reference_snapshot(env: Environment, builder: AnyViewBuilder<AnyView>) -> Vec<u8> {
    let mut reference = runtime_in(env, builder);
    let mut at = Instant::now();
    settle(&mut reference, &mut at);
    snapshot_at(&mut reference, &mut at)
}

/// Incremental partial-damage redraws and fresh full-frame renders can differ
/// by 1 LSB in 8-bit sRGB after `Rgba16Float` blending on Metal.
fn assert_matches_reference(actual: &[u8], expected: &[u8]) {
    assert_eq!(actual.len(), expected.len());
    let mut worst = 0u8;
    let mut worst_byte = 0usize;
    let mut differing_bytes = 0usize;
    for (idx, (&a, &b)) in actual.iter().zip(expected).enumerate() {
        let delta = a.abs_diff(b);
        if delta > 0 {
            differing_bytes += 1;
            if delta > worst {
                worst = delta;
                worst_byte = idx;
            }
        }
    }
    assert!(
        worst <= 1,
        "snapshot diverges from static reference: max_delta={worst} at byte {worst_byte} \
         (got={}, expected={}), differing_bytes={differing_bytes}",
        actual[worst_byte],
        expected[worst_byte],
    );
}

fn text_bounds(runtime: &mut HeadlessRuntime, label: &str) -> Rect {
    let updates: Vec<TreeUpdate> = runtime.accessibility_tree().into_iter().collect();
    updates
        .iter()
        .rev()
        .find_map(|update| {
            update.nodes.iter().find_map(|(_, node)| {
                if node.role() == Role::Label && node.label() == Some(label) {
                    node.bounds()
                } else {
                    None
                }
            })
        })
        .unwrap_or_else(|| panic!("expected Label accessibility node `{label}` with bounds"))
}

fn assert_layout_wakeup(runtime: &mut HeadlessRuntime, at: &mut Instant, reason: &str) {
    assert!(!runtime.is_settled(), "{reason}");
    *at += Duration::from_millis(16);
    let pump = runtime.pump_at(false, *at);
    assert!(!pump.rebuilt());
    assert!(pump.profile().counters().frame_work().layout_calls > 0);
    assert!(
        pump.profile()
            .counters()
            .frame_work()
            .recorded_view_contents
            > 0
    );
}

#[test]
fn run_font_metric_signals_wake_relayout_and_redraw() {
    let size = Binding::f32(14.0);
    let line_height = Binding::f32(18.0);
    let letter_spacing = Binding::f32(0.0);

    let make_view = {
        let size = size.clone();
        let line_height = line_height.clone();
        let letter_spacing = letter_spacing.clone();
        move || {
            AnyView::new(
                text("iiii MMMM").font(
                    Font::default()
                        .font_size(size.clone())
                        .line_height(line_height.clone())
                        .letter_spacing(letter_spacing.clone()),
                ),
            )
        }
    };

    let mut runtime = runtime_in(test_environment(), AnyViewBuilder::new(make_view.clone()));
    let mut at = Instant::now();
    settle(&mut runtime, &mut at);

    // Font size change wakes, re-layouts (wider), and matches static reference.
    let initial_bounds = text_bounds(&mut runtime, "iiii MMMM");
    let initial_pixels = snapshot_at(&mut runtime, &mut at);
    settle(&mut runtime, &mut at);

    size.set(32.0);
    assert_layout_wakeup(
        &mut runtime,
        &mut at,
        "mutating a run font size signal must wake the runtime",
    );
    let resized_bounds = text_bounds(&mut runtime, "iiii MMMM");
    assert!(
        resized_bounds.width() > initial_bounds.width() + 20.0,
        "font size increase must widen text bounds: before={initial_bounds:?}, after={resized_bounds:?}"
    );
    let resized_pixels = snapshot_at(&mut runtime, &mut at);
    assert_ne!(resized_pixels, initial_pixels);
    assert_matches_reference(
        &resized_pixels,
        &reference_snapshot(test_environment(), AnyViewBuilder::new(make_view.clone())),
    );

    // Line height change wakes, re-layouts (taller), and matches static reference.
    settle(&mut runtime, &mut at);
    let before_height_bounds = text_bounds(&mut runtime, "iiii MMMM");
    line_height.set(52.0);
    assert_layout_wakeup(
        &mut runtime,
        &mut at,
        "mutating a run line_height signal must wake the runtime",
    );
    let after_height_bounds = text_bounds(&mut runtime, "iiii MMMM");
    assert!(
        after_height_bounds.height() > before_height_bounds.height() + 10.0,
        "line_height increase must grow text height: before={before_height_bounds:?}, after={after_height_bounds:?}"
    );
    let taller_pixels = snapshot_at(&mut runtime, &mut at);
    assert_matches_reference(
        &taller_pixels,
        &reference_snapshot(test_environment(), AnyViewBuilder::new(make_view.clone())),
    );

    // Letter spacing change wakes, re-layouts (wider), and matches static reference.
    settle(&mut runtime, &mut at);
    let before_tracking_bounds = text_bounds(&mut runtime, "iiii MMMM");
    letter_spacing.set(6.0);
    assert_layout_wakeup(
        &mut runtime,
        &mut at,
        "mutating a run letter_spacing signal must wake the runtime",
    );
    let after_tracking_bounds = text_bounds(&mut runtime, "iiii MMMM");
    assert!(
        after_tracking_bounds.width() > before_tracking_bounds.width() + 20.0,
        "letter_spacing increase must widen text bounds: before={before_tracking_bounds:?}, after={after_tracking_bounds:?}"
    );
    let tracked_pixels = snapshot_at(&mut runtime, &mut at);
    assert_ne!(tracked_pixels, taller_pixels);
    assert_matches_reference(
        &tracked_pixels,
        &reference_snapshot(test_environment(), AnyViewBuilder::new(make_view)),
    );
}

#[test]
fn run_font_face_signals_wake_relayout_and_redraw() {
    let weight = Binding::container(FontWeight::Normal);
    let bold = Binding::bool(false);
    let family = Binding::container(FontFamily::from("Roboto"));

    let make_view = {
        let weight = weight.clone();
        let bold = bold.clone();
        let family = family.clone();
        move || {
            AnyView::new(
                text("iiii MMMM").font(
                    Font::default()
                        .font_size(28.0)
                        .weight(weight.clone())
                        .bold(bold.clone())
                        .family(family.clone()),
                ),
            )
        }
    };

    let mut runtime = runtime_in(test_environment(), AnyViewBuilder::new(make_view.clone()));
    let mut at = Instant::now();
    settle(&mut runtime, &mut at);
    let normal_pixels = snapshot_at(&mut runtime, &mut at);
    settle(&mut runtime, &mut at);

    // Weight change wakes, re-layouts, and redraws matching static reference.
    weight.set(FontWeight::Black);
    assert_layout_wakeup(
        &mut runtime,
        &mut at,
        "mutating a run weight signal must wake the runtime",
    );
    let heavy_pixels = snapshot_at(&mut runtime, &mut at);
    assert_ne!(heavy_pixels, normal_pixels);
    assert_matches_reference(
        &heavy_pixels,
        &reference_snapshot(test_environment(), AnyViewBuilder::new(make_view.clone())),
    );

    // Bold change (from Light base so bold trait shifts weight) wakes, re-layouts, and redraws.
    weight.set(FontWeight::Light);
    settle(&mut runtime, &mut at);
    let light_pixels = snapshot_at(&mut runtime, &mut at);
    settle(&mut runtime, &mut at);
    bold.set(true);
    assert_layout_wakeup(
        &mut runtime,
        &mut at,
        "mutating a run bold signal must wake the runtime",
    );
    let bold_pixels = snapshot_at(&mut runtime, &mut at);
    assert_ne!(bold_pixels, light_pixels);
    assert_matches_reference(
        &bold_pixels,
        &reference_snapshot(test_environment(), AnyViewBuilder::new(make_view.clone())),
    );

    // Family change (`Roboto` -> `Inter`) wakes, re-layouts, and redraws.
    settle(&mut runtime, &mut at);
    family.set(FontFamily::from("Inter"));
    assert_layout_wakeup(
        &mut runtime,
        &mut at,
        "mutating a run family signal must wake the runtime",
    );
    let mono_pixels = snapshot_at(&mut runtime, &mut at);
    assert_ne!(mono_pixels, bold_pixels);
    assert_matches_reference(
        &mono_pixels,
        &reference_snapshot(test_environment(), AnyViewBuilder::new(make_view)),
    );
}

#[test]
fn run_foreground_color_signal_wakes_and_redraws_without_relayout() {
    let fg = Binding::container(Color::srgb(220, 20, 20));
    let make_view = {
        let fg = fg.clone();
        move || {
            let mut styled = StyledStr::empty();
            styled.push(
                "Foreground",
                TextStyle::new()
                    .font(Font::default().font_size(28.0))
                    .foreground(Color::from_signal(fg.clone())),
            );
            AnyView::new(Text::new(styled))
        }
    };

    let mut runtime = runtime_in(test_environment(), AnyViewBuilder::new(make_view.clone()));
    let mut at = Instant::now();
    settle(&mut runtime, &mut at);
    let before = snapshot_at(&mut runtime, &mut at);
    settle(&mut runtime, &mut at);
    assert!(runtime.is_settled());

    fg.set(Color::srgb(20, 180, 40));
    assert!(
        !runtime.is_settled(),
        "mutating a run foreground colour signal must wake the runtime"
    );
    at += Duration::from_millis(16);
    let pump = runtime.pump_at(false, at);
    assert!(!pump.rebuilt());
    assert!(
        pump.profile()
            .counters()
            .frame_work()
            .recorded_view_contents
            > 0
    );
    assert_eq!(
        pump.profile().counters().frame_work().layout_calls,
        0,
        "paint-only foreground colour change must not trigger layout"
    );

    let after = snapshot_at(&mut runtime, &mut at);
    assert_ne!(after, before);
    assert_matches_reference(
        &after,
        &reference_snapshot(test_environment(), AnyViewBuilder::new(make_view)),
    );
}

#[test]
fn run_background_color_signal_wakes_and_redraws_without_relayout() {
    let bg = Binding::container(Color::srgb(20, 60, 220));
    let make_view = {
        let bg = bg.clone();
        move || {
            let mut styled = StyledStr::empty();
            styled.push(
                "Background",
                TextStyle::new()
                    .font(Font::default().font_size(28.0))
                    .background(Color::from_signal(bg.clone())),
            );
            AnyView::new(Text::new(styled))
        }
    };

    let mut runtime = runtime_in(test_environment(), AnyViewBuilder::new(make_view.clone()));
    let mut at = Instant::now();
    settle(&mut runtime, &mut at);
    let before = snapshot_at(&mut runtime, &mut at);
    settle(&mut runtime, &mut at);
    assert!(runtime.is_settled());

    bg.set(Color::srgb(240, 210, 20));
    assert!(
        !runtime.is_settled(),
        "mutating a run background colour signal must wake the runtime"
    );
    at += Duration::from_millis(16);
    let pump = runtime.pump_at(false, at);
    assert!(!pump.rebuilt());
    assert!(
        pump.profile()
            .counters()
            .frame_work()
            .recorded_view_contents
            > 0
    );
    assert_eq!(
        pump.profile().counters().frame_work().layout_calls,
        0,
        "paint-only background colour change must not trigger layout"
    );

    let after = snapshot_at(&mut runtime, &mut at);
    assert_ne!(after, before);
    assert_matches_reference(
        &after,
        &reference_snapshot(test_environment(), AnyViewBuilder::new(make_view)),
    );
}

#[test]
fn theme_body_font_slot_signal_wakes_relayouts_and_redraws() {
    let body_font = Binding::container(ResolvedFont::new(14.0, FontWeight::Normal));
    let make_env = || {
        let mut env = test_environment();
        theme::install_font_signal::<Body>(&mut env, body_font.clone().into());
        env
    };
    let make_view = || AnyView::new(text("Theme Body"));

    let mut runtime = runtime_in(make_env(), AnyViewBuilder::new(make_view));
    let mut at = Instant::now();
    settle(&mut runtime, &mut at);
    let before_bounds = text_bounds(&mut runtime, "Theme Body");
    let before_pixels = snapshot_at(&mut runtime, &mut at);
    settle(&mut runtime, &mut at);
    assert!(runtime.is_settled());

    body_font.set(ResolvedFont::new(32.0, FontWeight::Bold));
    assert!(
        !runtime.is_settled(),
        "mutating the theme Body font slot must wake the runtime"
    );
    at += Duration::from_millis(16);
    let pump = runtime.pump_at(false, at);
    assert!(!pump.rebuilt());
    assert!(pump.profile().counters().frame_work().layout_calls > 0);
    assert!(
        pump.profile()
            .counters()
            .frame_work()
            .recorded_view_contents
            > 0
    );

    let after_bounds = text_bounds(&mut runtime, "Theme Body");
    assert!(
        after_bounds.width() > before_bounds.width() + 20.0
            && after_bounds.height() > before_bounds.height() + 10.0,
        "theme Body font change must re-layout text bounds: before={before_bounds:?}, after={after_bounds:?}"
    );
    let after_pixels = snapshot_at(&mut runtime, &mut at);
    assert_ne!(after_pixels, before_pixels);
    assert_matches_reference(
        &after_pixels,
        &reference_snapshot(make_env(), AnyViewBuilder::new(make_view)),
    );
}

#[test]
fn theme_foreground_color_slot_signal_wakes_and_redraws_without_relayout() {
    let base_env = test_environment();
    let fg_slot = Binding::container(Color::srgb(220, 20, 20).resolve(&base_env).snapshot());
    let make_env = || {
        let mut env = test_environment();
        theme::install_color_signal::<theme::color::Foreground>(&mut env, fg_slot.clone().into());
        env
    };
    let make_view = || AnyView::new(text("Theme Color").font(Font::default().font_size(28.0)));

    let mut runtime = runtime_in(make_env(), AnyViewBuilder::new(make_view));
    let mut at = Instant::now();
    settle(&mut runtime, &mut at);
    let before = snapshot_at(&mut runtime, &mut at);
    settle(&mut runtime, &mut at);
    assert!(runtime.is_settled());

    fg_slot.set(Color::srgb(20, 120, 230).resolve(&base_env).snapshot());
    assert!(
        !runtime.is_settled(),
        "mutating the theme Foreground colour slot must wake the runtime"
    );
    at += Duration::from_millis(16);
    let pump = runtime.pump_at(false, at);
    assert!(!pump.rebuilt());
    assert!(
        pump.profile()
            .counters()
            .frame_work()
            .recorded_view_contents
            > 0
    );
    assert_eq!(
        pump.profile().counters().frame_work().layout_calls,
        0,
        "paint-only theme Foreground colour change must not trigger layout"
    );

    let after = snapshot_at(&mut runtime, &mut at);
    assert_ne!(after, before);
    assert_matches_reference(
        &after,
        &reference_snapshot(make_env(), AnyViewBuilder::new(make_view)),
    );
}

#[test]
fn container_multi_run_text_observes_second_run_font_and_colors() {
    let second_size = Binding::f32(14.0);
    let second_foreground = Binding::container(Color::srgb(200, 30, 30));
    let second_background = Binding::container(Color::srgb(20, 40, 200));

    let make_view = {
        let second_size = second_size.clone();
        let second_foreground = second_foreground.clone();
        let second_background = second_background.clone();
        move || {
            let mut styled = StyledStr::empty();
            styled.push("lead ", TextStyle::new());
            styled.push(
                "tail",
                TextStyle::new()
                    .font(Font::default().font_size(second_size.clone()))
                    .foreground(Color::from_signal(second_foreground.clone()))
                    .background(Color::from_signal(second_background.clone())),
            );
            AnyView::new(vstack((Text::new(styled), text("below"))))
        }
    };

    let mut runtime = runtime_in(test_environment(), AnyViewBuilder::new(make_view.clone()));
    let mut at = Instant::now();
    settle(&mut runtime, &mut at);
    let before_below = text_bounds(&mut runtime, "below");
    let before_pixels = snapshot_at(&mut runtime, &mut at);
    settle(&mut runtime, &mut at);

    // Growing the second run's font pushes the sibling below down via container re-layout.
    second_size.set(36.0);
    assert_layout_wakeup(
        &mut runtime,
        &mut at,
        "mutating the second run's font must wake the runtime",
    );
    let after_below = text_bounds(&mut runtime, "below");
    assert!(
        after_below.y0 > before_below.y0 + 10.0,
        "second run font resize must re-layout enclosing VStack: before={before_below:?}, after={after_below:?}"
    );
    let resized_pixels = snapshot_at(&mut runtime, &mut at);
    assert_ne!(resized_pixels, before_pixels);
    assert_matches_reference(
        &resized_pixels,
        &reference_snapshot(test_environment(), AnyViewBuilder::new(make_view.clone())),
    );

    // Changing the second run's colours wakes and repaints without re-layout.
    settle(&mut runtime, &mut at);
    second_foreground.set(Color::srgb(20, 200, 60));
    second_background.set(Color::srgb(240, 220, 40));
    assert!(!runtime.is_settled());
    at += Duration::from_millis(16);
    let pump = runtime.pump_at(false, at);
    assert!(!pump.rebuilt());
    assert!(
        pump.profile()
            .counters()
            .frame_work()
            .recorded_view_contents
            > 0
    );
    assert_eq!(pump.profile().counters().frame_work().layout_calls, 0);
    let recolored_pixels = snapshot_at(&mut runtime, &mut at);
    assert_ne!(recolored_pixels, resized_pixels);
    assert_matches_reference(
        &recolored_pixels,
        &reference_snapshot(test_environment(), AnyViewBuilder::new(make_view)),
    );
}

#[test]
fn locale_and_layout_direction_signals_wake_relayout_and_redraw() {
    let locale = Binding::container(locales::EN_US);
    let direction = Binding::container(LayoutDirection::LeftToRight);
    let make_env = || {
        let mut env = test_environment();
        env.insert(locale.clone());
        env.insert(direction.clone());
        env
    };
    let make_view = || {
        AnyView::new(
            text("short\nlonger second line")
                .font(Font::default().font_size(24.0))
                .text_align(HorizontalAlignment::Leading)
                .width(300.0),
        )
    };

    let mut runtime = runtime_in(make_env(), AnyViewBuilder::new(make_view));
    let mut at = Instant::now();
    settle(&mut runtime, &mut at);
    let ltr_pixels = snapshot_at(&mut runtime, &mut at);
    settle(&mut runtime, &mut at);
    assert!(runtime.is_settled());

    locale.set(locales::ZH_TW);
    assert!(
        !runtime.is_settled(),
        "mutating the locale binding must wake the runtime"
    );
    at += Duration::from_millis(16);
    let pump = runtime.pump_at(false, at);
    assert!(!pump.rebuilt());
    assert!(pump.profile().counters().frame_work().layout_calls > 0);
    settle(&mut runtime, &mut at);

    direction.set(LayoutDirection::RightToLeft);
    assert!(
        !runtime.is_settled(),
        "mutating the layout_direction binding must wake the runtime"
    );
    at += Duration::from_millis(16);
    let pump = runtime.pump_at(false, at);
    assert!(!pump.rebuilt());
    assert!(pump.profile().counters().frame_work().layout_calls > 0);
    let rtl_pixels = snapshot_at(&mut runtime, &mut at);
    assert_ne!(rtl_pixels, ltr_pixels);
    assert_matches_reference(
        &rtl_pixels,
        &reference_snapshot(make_env(), AnyViewBuilder::new(make_view)),
    );
}
