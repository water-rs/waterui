//! A gradient of drifting, noise-driven colour bands, animated as a shader paint.

use nami::{Computed, SignalExt as _};
use waterui_color::{Color, Working, WorkingColor, working::from_linear_srgb};
use waterui_core::reactive::signal::IntoComputed;
use waterui_core::{Environment, Str, View};
use waterui_signal::IntoSignalF32;

use crate::shader;

const DEFAULT_PALETTE_SRGB: [[f32; 3]; 4] = [
    [0.05, 0.08, 0.18],
    [0.12, 0.30, 0.52],
    [0.45, 0.28, 0.60],
    [0.95, 0.96, 1.00],
];

/// An animated, smooth flowing gradient: noise-driven colour bands that
/// drift with the engine's frame clock.
///
/// Honors [`ReduceMotion`](waterui_structural_transition::ReduceMotion) by
/// default: when reduced motion is active, the gradient holds still on a
/// static frame and stops requesting perpetual redraws.
///
/// # Layout Behavior
///
/// Stretches on both axes; constrain it with `.frame()`.
#[derive(Debug, Clone)]
pub struct FlowingGradient {
    palette: [Color; 4],
    speed: Computed<f32>,
    label: Computed<Option<Str>>,
    value: Computed<Option<Str>>,
}

impl Default for FlowingGradient {
    fn default() -> Self {
        Self {
            palette: DEFAULT_PALETTE_SRGB
                .map(|rgb| Color::from(Working(from_linear_srgb(rgb, 1.0)))),
            speed: Computed::constant(1.0),
            label: Computed::constant(None),
            value: Computed::constant(None),
        }
    }
}

impl FlowingGradient {
    /// Creates a flowing gradient with the default deep-indigo/violet/ice
    /// palette and unit animation speed.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the four colour stops interpolated across the flowing noise field.
    #[must_use]
    pub fn palette<C: Into<Color>>(mut self, colors: [C; 4]) -> Self {
        self.palette = colors.map(Into::into);
        self
    }

    /// Sets the animation speed multiplier on the frame clock (must be `>= 0.0`).
    ///
    /// A speed of `0.0` holds the gradient still without requesting frames.
    /// A negative or non-finite value triggers a contract violation and falls
    /// back to `0.0`.
    #[must_use]
    pub fn speed(mut self, speed: impl IntoSignalF32) -> Self {
        self.speed = speed
            .into_signal_f32()
            .map(|value| super::checked_speed("FlowingGradient", value))
            .computed();
        self
    }

    /// The accessible name the gradient offers. An app's own `.a11y_label(…)`
    /// overrides it.
    #[must_use]
    pub fn offered_label(mut self, label: impl IntoComputed<Option<Str>>) -> Self {
        self.label = label.into_computed();
        self
    }

    /// The accessible value the gradient offers. An app's own `.a11y_value(…)`
    /// overrides it.
    #[must_use]
    pub fn offered_value(mut self, value: impl IntoComputed<Option<Str>>) -> Self {
        self.value = value.into_computed();
        self
    }
}

fn color_channels(color: &Computed<WorkingColor>) -> [Computed<f32>; 3] {
    [
        color.map(|c| c.components[0]).computed(),
        color.map(|c| c.components[1]).computed(),
        color.map(|c| c.components[2]).computed(),
    ]
}

impl View for FlowingGradient {
    fn body(self, env: &Environment) -> impl View {
        let resolved: [Computed<WorkingColor>; 4] = self.palette.map(|color| color.resolve(env));
        let reduce_motion = crate::host::reduce_motion(env);
        let effective_speed = self
            .speed
            .zip(&reduce_motion)
            .map(|(speed, reduced)| if reduced { 0.0 } else { speed })
            .computed();
        let continuous = effective_speed.map(|speed| speed > 0.0).computed();

        let mut view = shader!("flowing.wgsl")
            .continuous(continuous)
            .offered_label(self.label)
            .offered_value(self.value);
        for color in &resolved {
            let [red, green, blue] = color_channels(color);
            view = view
                .param(red)
                .and_then(|v| v.param(green))
                .and_then(|v| v.param(blue))
                .expect("flowing gradient uses 13 shader params, well within SHADER_MAX_PARAMS");
        }
        view.param(effective_speed)
            .expect("flowing gradient uses 13 shader params, well within SHADER_MAX_PARAMS")
    }
}
