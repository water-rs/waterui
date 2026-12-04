//! The `toggle` leaf: `Native<ToggleConfig>` rendered through the kit's
//! switch/checkbox row.
//!
//! Mirrors `WuiToggle`: the `toggle` `Binding<bool>` drives `set_on` with the
//! watcher metadata's animation, the control's action writes user edits back
//! into the binding, `Disabled` pushes `set_enabled`, and the label renders
//! as a mounted child beside the control. The payload's style arrives
//! resolved — [`ToggleStyle::resolve`] reads the environment and the
//! backend's installed platform default — and picks
//! the control; the payload's stretch axis picks how the row fills its
//! offer (`docs/layout-spec.md` §3, §6).

use nami::Signal;
use nami::watcher::Metadata;
#[cfg(target_os = "macos")]
use waterui_animation::animation::ChangeAnimation;
use waterui_controls::ControlSize;
use waterui_controls::toggle::{ToggleConfig, ToggleStyle};
use waterui_core::layout::{
    LayoutError, ProposalSize, Rect, ResolvedExtent, Size, StretchAxis, SubView, ViewDimensions,
};
use waterui_interaction::interaction::Disabled;

#[cfg(target_os = "ios")]
use crate::components::button_chrome;
use crate::components::control_size::platform_control_size;
use crate::contract::{Held, Mounted, NativeLeaf};

#[cfg(target_os = "macos")]
mod platform {
    pub(super) use cocoa_ui::appkit::toggle::{Kind, StateChange, Toggle};
}

#[cfg(target_os = "ios")]
mod platform {
    pub(super) use cocoa_ui::uikit::toggle::{Kind, StateChange, Toggle};
}

use crate::contract::RenderContext;
use platform::{Kind, StateChange, Toggle};

/// The control a resolved style draws. The native payload never carries
/// `Automatic`: [`ToggleStyle::resolve`] replaces it with the environment
/// or platform default before the backend sees the config.
///
/// An unresolved `Automatic` or a style the backend does not know is a
/// contract violation of the framework above; the switch is drawn.
fn kind(style: ToggleStyle) -> Kind {
    match style {
        ToggleStyle::Switch => Kind::Switch,
        ToggleStyle::Checkbox => Kind::Checkbox,
        ToggleStyle::Automatic => {
            waterui_core::contract_violation!(
                "the toggle payload reached the backend with an unresolved Automatic style; \
                 the switch is drawn"
            );
            Kind::Switch
        }
        _ => {
            waterui_core::contract_violation!(
                "unsupported WaterUI toggle style; the switch is drawn"
            );
            Kind::Switch
        }
    }
}

/// The `StateChange` the metadata asks for, `withCrossDissolveAnimation`'s
/// table: a change that names no animation or disables it writes directly,
/// and any named animation plays — a switch slides, a checkbox cross-fades
/// for the seconds the table gives.
#[cfg(target_os = "ios")]
fn state_change(metadata: &Metadata) -> StateChange {
    crate::animation::cross_dissolve_duration(metadata).map_or(StateChange::Immediate, |seconds| {
        StateChange::Dissolve { seconds }
    })
}

/// The `StateChange` the metadata asks for, `withPlatformAnimation`'s table:
/// a bezier becomes an implicit group under its curve, a spring an implicit
/// group lasting the spring's settling duration.
#[cfg(target_os = "macos")]
#[expect(
    clippy::cast_possible_truncation,
    reason = "CAMediaTimingFunction stores f32 control points"
)]
fn state_change(metadata: &Metadata) -> StateChange {
    use cocoa_ui::core_animation::Timing;

    let Some(animation) = ChangeAnimation::of(metadata).animation() else {
        return StateChange::Immediate;
    };
    let playback = crate::animation::timing(&animation);
    let speed = playback.effective_speed();
    match playback.timing {
        Timing::Curve { curve, duration } => StateChange::Implicit {
            seconds: duration.max(0.0) / speed,
            control_points: if animation.is_default() {
                None
            } else {
                Some((
                    curve.x1 as f32,
                    curve.y1 as f32,
                    curve.x2 as f32,
                    curve.y2 as f32,
                ))
            },
        },
        Timing::Spring(_) => StateChange::Implicit {
            seconds: playback.cycle_duration().unwrap_or(0.0) / speed,
            control_points: None,
        },
    }
}

/// The toggle row's layout face, measured from the control's intrinsic size
/// plus a live read of the label child. A switch with a visible label is
/// `Horizontal` and answers the proposed width; a checkbox or a hidden label
/// is `None` and answers the row's intrinsic size.
struct ToggleSubView {
    /// The kit row; its `control_size` is the control's share of a measure.
    toggle: Toggle,
    /// The payload's `NativeView::stretch_axis` — the one statement of the
    /// rule, read once at install.
    stretch: StretchAxis,
    /// The mounted label, measured under an unspecified proposal each time —
    /// natively hosted children measure against their ideal, not their frame.
    label: Mounted,
}

impl core::fmt::Debug for ToggleSubView {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ToggleSubView").finish_non_exhaustive()
    }
}

impl SubView for ToggleSubView {
    fn resolve_extent(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        ResolvedExtent::centred(bounds, self.measure(proposal).size)
    }

    // Measured points come back in f64; `ViewDimensions` speaks f32 — the
    // narrowing is the layout contract.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "the layout contract is f32; measured points always fit"
    )]
    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        let label = self
            .label
            .layout()
            .measure(ProposalSize::new(None, None))
            .size;
        let control = self.toggle.control_size();
        let has_label = label.width > 0.0 && label.height > 0.0;
        // `row_size` is the kit's single definition of the row's
        // composition — the same arithmetic `set_label`'s constraints
        // place.
        let (intrinsic_width, height) = if has_label {
            let row = self.toggle.row_size(cocoa_ui::geometry::Size::new(
                f64::from(label.width),
                f64::from(label.height),
            ));
            (row.width as f32, row.height as f32)
        } else {
            (control.width as f32, control.height as f32)
        };
        let width = match (self.stretch, proposal.width) {
            (StretchAxis::Horizontal, Some(proposed)) if proposed.is_finite() => {
                proposed.max(intrinsic_width)
            }
            _ => intrinsic_width,
        };
        ViewDimensions::new(Size::new(width, height))
    }

    fn stretch_axis(&self) -> StretchAxis {
        self.stretch
    }

    fn priority(&self) -> i32 {
        0
    }
}

/// The `toggle` realization: `Native<ToggleConfig>`
/// maps to a kit row whose binding, enabled state, and accessibility name
/// stay live through watchers.
pub fn realize_toggle_config(config: ToggleConfig<Held>, ctx: &RenderContext<'_>) -> NativeLeaf {
    let mtm = ctx.mtm();
    let stretch = waterui_core::NativeView::stretch_axis(&config);
    let (label, binding, style, size, mixed) = config.into_parts();
    let toggle_kind = kind(style);
    let is_checkbox = matches!(toggle_kind, Kind::Checkbox);
    let toggle = Toggle::new(mtm, toggle_kind, binding.snapshot());
    if is_checkbox && mixed.snapshot() {
        toggle.set_state(binding.snapshot(), true, StateChange::Immediate);
    }
    // `Toggle`'s documented default size is `Small`; the mapping is
    // relative to it, so a bare toggle draws at the platform's regular
    // size like a bare `NSSwitch` or checkbox. `AppKit` honours every
    // size on the switch and the checkbox; `UIKit` draws one size at
    // every control size, so the platform fixes the size on iOS and
    // `set_control_size` ignores the value there.
    toggle.set_control_size(platform_control_size(size, ControlSize::Small));
    let disabled = Disabled::resolve(ctx.env(), false);

    // The label's spoken name lands on the control; the visual label
    // leaves the accessibility tree — `WuiControlAccessibility`'s split.
    let accessibility_label = label.accessibility_label();

    // The label renders as a mounted child of the row's container.
    let child_env = crate::components::accessibility_metadata::child_env(ctx.env());
    let child = ctx.with_env(&child_env).realize(label.build());
    let mounted = child.mount(toggle.container());
    toggle.set_label(mounted.view());
    cocoa_ui::view::hide_from_accessibility(mounted.view());

    let mut leaf = NativeLeaf::new(
        toggle.container(),
        ToggleSubView {
            toggle: toggle.clone(),
            stretch,
            label: mounted,
        },
    );

    // Signal → control, under the watcher metadata's animation.
    leaf.watch(&binding, {
        let toggle = toggle.clone();
        let mixed = mixed.clone();
        move |ctx| {
            let is_mixed = is_checkbox && mixed.snapshot();
            toggle.set_state(*ctx.value(), is_mixed, state_change(ctx.metadata()));
        }
    });

    if is_checkbox {
        leaf.watch(&mixed, {
            let toggle = toggle.clone();
            let binding = binding.clone();
            move |ctx| {
                toggle.set_state(
                    binding.snapshot(),
                    *ctx.value(),
                    state_change(ctx.metadata()),
                );
            }
        });
    }

    // Control → binding: user edits write back through the action.
    // Activating a mixed checkbox resolves to `true` (`on`) rather than
    // cycling through `Off -> Mixed -> On`.
    leaf.keep(toggle.on_change({
        let toggle = toggle.clone();
        let mixed = mixed.clone();
        move |_| {
            if is_checkbox && mixed.snapshot() {
                binding.set(true);
                toggle.set_state(binding.snapshot(), mixed.snapshot(), StateChange::Immediate);
            } else {
                binding.set(toggle.is_on());
            }
        }
    }));

    leaf.bind(&disabled, {
        let toggle = toggle.clone();
        move |is_disabled| toggle.set_enabled(!is_disabled)
    });

    // The tint colours the on state: a switch's track, a checkbox's
    // glyph. `AppKit` has no per-control tint for `NSSwitch` or the
    // checkbox `NSButton` (`contentTintColor` touches borderless
    // buttons only, `bezelColor` bordered ones), so they draw with the
    // application's accent colour there.
    #[cfg(target_os = "ios")]
    leaf.bind(&button_chrome::tint_signal(ctx.env()), {
        let toggle = toggle.clone();
        move |color| toggle.set_tint(&button_chrome::platform_color(&color))
    });

    let control = cocoa_ui::view::retain_base(toggle.control());
    leaf.bind(&accessibility_label, move |styled| {
        let plain = cocoa_ui::text::strip_bidi_controls(&styled.to_plain());
        cocoa_ui::view::set_accessibility_label(&control, &plain);
    });

    leaf
}

#[cfg(test)]
mod tests {
    use core::time::Duration;

    use waterui_animation::animation::{Animation, NoAnimation};

    use super::*;

    #[test]
    fn kind_maps_resolved_styles_like_the_swift_table() {
        use crate::dispatch;
        use waterui_core::Environment;
        use waterui_core::plugin::Plugin as _;

        let mut default_env = Environment::new();
        dispatch::install(&mut default_env);
        #[cfg(target_os = "macos")]
        let default_kind = Kind::Checkbox;
        #[cfg(target_os = "ios")]
        let default_kind = Kind::Switch;

        assert_eq!(
            kind(ToggleStyle::Automatic.resolve(&default_env)),
            default_kind
        );
        assert_eq!(
            kind(ToggleStyle::Switch.resolve(&default_env)),
            Kind::Switch
        );
        assert_eq!(
            kind(ToggleStyle::Checkbox.resolve(&default_env)),
            Kind::Checkbox
        );

        let mut switch_env = default_env.clone();
        ToggleStyle::Switch.install(&mut switch_env);
        assert_eq!(
            kind(ToggleStyle::Automatic.resolve(&switch_env)),
            Kind::Switch
        );

        let mut checkbox_env = default_env;
        ToggleStyle::Checkbox.install(&mut checkbox_env);
        assert_eq!(
            kind(ToggleStyle::Automatic.resolve(&checkbox_env)),
            Kind::Checkbox
        );
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "unresolved Automatic style")
    )]
    fn kind_draws_a_switch_for_an_unresolved_automatic_style() {
        assert_eq!(kind(ToggleStyle::Automatic), Kind::Switch);
    }

    /// A change that disables animation writes directly, even when an
    /// animation is attached too.
    #[test]
    fn state_change_snaps_when_animation_is_disabled() {
        let disabled = Metadata::new().with(Animation::default()).with(NoAnimation);
        let StateChange::Immediate = state_change(&disabled) else {
            panic!("a change that disables animation must write immediately");
        };
    }

    #[cfg(target_os = "ios")]
    #[test]
    fn state_change_maps_animation_metadata() {
        let StateChange::Immediate = state_change(&Metadata::new()) else {
            panic!("absent animation must write immediately");
        };
        let table: [(Animation, f64); 3] = [
            (Animation::default(), 0.25),
            (
                Animation::bezier(Duration::from_millis(300), 0.0, 0.0, 1.0, 1.0),
                0.3,
            ),
            (Animation::spring(170.0, 15.0), 0.15),
        ];
        for (animation, expected) in table {
            let StateChange::Dissolve { seconds } = state_change(&Metadata::new().with(animation))
            else {
                panic!("a present animation must animate");
            };
            assert_eq!(seconds.to_bits(), expected.to_bits());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn state_change_maps_animation_metadata() {
        type Row = (Animation, f64, Option<(f32, f32, f32, f32)>);
        let StateChange::Immediate = state_change(&Metadata::new()) else {
            panic!("absent animation must write immediately");
        };
        let table: [Row; 3] = [
            (Animation::default(), 0.25, None),
            (
                Animation::bezier(Duration::from_millis(300), 0.0, 0.0, 1.0, 1.0),
                0.3,
                Some((0.0, 0.0, 1.0, 1.0)),
            ),
            (
                Animation::spring(170.0, 15.0),
                // The spring runs for its own settling duration.
                Animation::spring(170.0, 15.0).duration().as_secs_f64(),
                None,
            ),
        ];
        for (animation, expected_seconds, expected_points) in table {
            let StateChange::Implicit {
                seconds,
                control_points,
            } = state_change(&Metadata::new().with(animation))
            else {
                panic!("a present animation must animate implicitly");
            };
            assert_eq!(seconds.to_bits(), expected_seconds.to_bits());
            assert_eq!(control_points, expected_points);
        }
    }
}
