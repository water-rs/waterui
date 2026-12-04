#[cfg(feature = "accessibility")]
use crate::renderer::RenderContext;
use crate::renderer::live_progress::LiveProgressParts;
use crate::renderer::{HeldChild, HydroState, RetainedSubview, WidgetRenderContext};
use crate::theme::{
    IndicatorLook, LinearProgressLook, ProgressControl, ProgressSpec, SpecTint, WidgetTheme,
};
#[cfg(feature = "accessibility")]
use accesskit::{Node as AccessibilityNode, Role as AccessibilityNodeRole};
use kurbo::{Rect, Vec2};
use nami::{Binding, Computed, Signal};
use std::any::Any;
use std::cell::RefCell;
use std::rc::Rc;
use waterui_controls::progress::{ProgressConfig, ProgressStyle};
use waterui_core::Environment;
use waterui_core::contract_violation;
use waterui_core::layout::Size as LayoutSize;
use waterui_core::layout::{LayoutDirection, ProposalSize, ViewDimensions};
use waterui_layout::layout_direction;

/// A progress indicator's look: the theme's linear bar, or the indicator it
/// draws in a square.
#[derive(Clone)]
enum ProgressLook {
    Linear(LinearProgressLook),
    Indicator(IndicatorLook),
}

impl ProgressLook {
    /// The look `theme` gives an indicator of `spec` in `env`.
    fn resolve(theme: &Rc<dyn WidgetTheme>, spec: &ProgressSpec, env: &Environment) -> Self {
        match spec.style() {
            ProgressStyle::Linear => Self::Linear(theme.linear_progress(spec, env)),
            ProgressStyle::Circular => Self::Indicator(theme.circular_progress(spec, env)),
            ProgressStyle::Loading => Self::Indicator(theme.loading_indicator(spec, env)),
            style => {
                contract_violation!(
                    "hydrolysis ProgressStyle variant {style:?} is not implemented; the indicator is drawn as a linear bar"
                );
                Self::Linear(theme.linear_progress(spec, env))
            }
        }
    }

    /// The heights of the label band and the value-label band an indicator
    /// of `style` reserves, when it is `determinate` and its labels measure
    /// `labels`: a label with no extent is no label, loading indicators draw
    /// no visible text labels, and only a determinate indicator draws a value
    /// label. Measurement and rendering both place the bands from this.
    fn bands(
        style: ProgressStyle,
        determinate: bool,
        labels: (LayoutSize, LayoutSize),
    ) -> (Option<f32>, Option<f32>) {
        if matches!(style, ProgressStyle::Loading) {
            return (None, None);
        }
        (extent(labels.0), extent(labels.1).filter(|_| determinate))
    }

    /// The bands `spec` reserves, from the heights of the labels it has.
    fn spec_bands(
        spec: &ProgressSpec,
        labels: (LayoutSize, LayoutSize),
    ) -> (Option<f32>, Option<f32>) {
        (
            spec.label().then_some(labels.0.height),
            spec.value_label().then_some(labels.1.height),
        )
    }

    /// The size an indicator of this look measures with the given bands and
    /// measured label sizes.
    fn size(
        &self,
        (label, value_label): (Option<f32>, Option<f32>),
        labels: (LayoutSize, LayoutSize),
    ) -> LayoutSize {
        match self {
            Self::Linear(look) => {
                let label_w = if label.is_some() { labels.0.width } else { 0.0 };
                let value_w = if value_label.is_some() {
                    labels.1.width
                } else {
                    0.0
                };
                let width = look.minimum_width().max(label_w).max(value_w);
                let layout = look.layout(width, label, value_label);
                LayoutSize::new(width, layout.height)
            }
            Self::Indicator(look) => {
                let label_w = if label.is_some() && look.get_label_spacing().is_some() {
                    labels.0.width
                } else {
                    0.0
                };
                let value_w = if value_label.is_some() && look.get_value_label_spacing().is_some() {
                    labels.1.width
                } else {
                    0.0
                };
                let width = crate::num_cast::f64_as_f32(look.control().size().width)
                    .max(label_w)
                    .max(value_w);
                let layout = look.layout(width, label, value_label);
                LayoutSize::new(width, layout.height)
            }
        }
    }
}

/// The height of a label of `size`, or `None` when it has no extent: the
/// indicator has no such label.
fn extent(size: LayoutSize) -> Option<f32> {
    (size.width > 0.0 || size.height > 0.0).then_some(size.height)
}

/// The spec of the indicator `style` is in `env`: `determinate` when its
/// value is a number, with a label and a value label when they have an
/// extent.
fn progress_spec(
    style: ProgressStyle,
    four_color: bool,
    determinate: bool,
    labels: (LayoutSize, LayoutSize),
    env: &Environment,
) -> ProgressSpec {
    // A loading indicator is indeterminate by construction.
    let determinate = determinate && !matches!(style, ProgressStyle::Loading);
    let (label, value_label) = ProgressLook::bands(style, determinate, labels);
    ProgressSpec::new(
        style,
        determinate,
        layout_direction(env).snapshot(),
        SpecTint::resolve(env),
    )
    .with_label(label.is_some())
    .with_value_label(value_label.is_some())
    .with_four_color(four_color)
}

/// The retained render state of a progress indicator. Its `label`/`value_label`
/// are move-only `AnyView`s (they cannot be re-dispatched twice), so the
/// persistent `Widget` node holds them as [`RetainedSubview`]s built once and
/// re-flushed each frame. The look the theme gave, and the parts recorded
/// from it, are held across renders while the indicator's spec and frame stay
/// the same; the `value` moves the parts' operands and re-renders nothing.
pub struct ProgressRenderState<E: crate::text::TextEngine> {
    label: RetainedSubview<E>,
    value_label: RetainedSubview<E>,
    value: Computed<f64>,
    style: ProgressStyle,
    four_color: bool,
    /// Whether the value is a number. It changes only when the value
    /// turns indeterminate or back, so reading it re-renders the indicator
    /// exactly then.
    determinate: Binding<bool>,
    /// Keeps `determinate` following `value`.
    _determinacy: Box<dyn Any>,
    look: Option<(ProgressSpec, ProgressLook)>,
    parts: Option<LiveProgressParts>,
}

impl<E: crate::text::TextEngine> ProgressRenderState<E> {
    /// The label a progress view contributes to a node naming itself from
    /// its content: its label, else its value label.
    #[cfg(feature = "accessibility")]
    pub(crate) fn contributed_label(
        &self,
        renderer: &mut crate::renderer::SemanticCore<E>,
        _env: &Environment,
    ) -> Option<String> {
        self.label
            .accessibility_label(renderer)
            .or_else(|| self.value_label.accessibility_label(renderer))
    }

    pub(crate) fn from_config(config: ProgressConfig<HeldChild<E>>) -> Self {
        let (label, value_label, value, style, four_color) = config.into_parts();
        let determinate = Binding::container(value.snapshot().is_finite());
        let determinacy = value.watch({
            let determinate = determinate.clone();
            move |context| {
                let finite = context.value().is_finite();
                if determinate.snapshot() != finite {
                    determinate.set(finite);
                }
            }
        });
        Self {
            label: RetainedSubview::held(label),
            value_label: RetainedSubview::held(value_label),
            value,
            style,
            four_color,
            determinate,
            _determinacy: Box::new(determinacy),
            look: None,
            parts: None,
        }
    }

    /// Eagerly build the label sub-views (the measure path has no renderer).
    pub(crate) fn prebuild_labels(
        &mut self,
        renderer: &mut crate::renderer::SemanticCore<E>,
        env: &Environment,
    ) {
        self.label.ensure_built(renderer, env);
        self.value_label.ensure_built(renderer, env);
    }

    pub(crate) fn prepare(
        &mut self,
        renderer: &mut crate::renderer::HydrolysisRenderer<E>,
        _env: &Environment,
    ) {
        self.label.prepare_for_measure(renderer);
        self.value_label.prepare_for_measure(renderer);
    }

    /// Consume the label sub-views' layout-dirty marks: their measured sizes
    /// feed the indicator's, so an enclosing retained sub-view must see them
    /// (water-rs/waterui#1957).
    pub(crate) fn take_layout_dirty(&mut self) -> bool {
        self.label.take_layout_dirty_if_built() | self.value_label.take_layout_dirty_if_built()
    }

    /// The look for `spec` in `env`: the one already held when the spec is
    /// unchanged, otherwise requested again.
    fn look(
        &mut self,
        theme: &Rc<dyn WidgetTheme>,
        spec: ProgressSpec,
        env: &Environment,
    ) -> &ProgressLook {
        if self.held(&spec).is_none() {
            let look = ProgressLook::resolve(theme, &spec, env);
            self.look = Some((spec, look));
        }
        &self.look.as_ref().expect("the look was just ensured").1
    }

    fn held(&self, spec: &ProgressSpec) -> Option<&ProgressLook> {
        self.look
            .as_ref()
            .filter(|(held, _)| held == spec)
            .map(|(_, look)| look)
    }

    /// The look for `spec` in `env` without holding it: the held one, or a
    /// fresh one for a measurement ahead of the render that holds it.
    fn peek(
        &self,
        theme: &Rc<dyn WidgetTheme>,
        spec: &ProgressSpec,
        env: &Environment,
    ) -> ProgressLook {
        self.held(spec)
            .cloned()
            .unwrap_or_else(|| ProgressLook::resolve(theme, spec, env))
    }
}

/// Emits a progress indicator's accessibility node, named by `default_label`
/// — the label its retained label sub-view derives now — unless the
/// environment names it.
#[cfg(feature = "accessibility")]
pub fn progress_accessibility<E: crate::text::TextEngine>(
    renderer: &mut crate::renderer::SemanticCore<E>,
    ctx: Option<RenderContext>,
    default_label: Option<String>,
    value: &Computed<f64>,
    env: &Environment,
) {
    let mut node = AccessibilityNode::new(
        crate::renderer::SemanticCore::<E>::resolve_accessibility_role(
            env,
            AccessibilityNodeRole::ProgressIndicator,
        ),
    );
    let resolved = renderer.resolve_accessibility_label(env, default_label);
    if let Some(resolved) = resolved {
        node.set_label(resolved);
    }
    if let Some(value) = renderer.resolve_accessibility_value(env, None) {
        node.set_value(value);
    }
    node.set_min_numeric_value(0.0);
    node.set_max_numeric_value(1.0);
    let current = renderer.read_signal(value);
    if current.is_finite() {
        node.set_numeric_value(current.clamp(0.0, 1.0));
    }
    let _ = renderer.register_accessibility_leaf(ctx, node, env, None);
}

/// Measures a retained progress leaf from its [`ProgressRenderState`], reading
/// the label sizes from its already-built [`RetainedSubview`]s so layout and
/// render agree on which bands the indicator reserves.
pub fn measure_progress_node<E: crate::text::TextEngine>(
    render_state: &ProgressRenderState<E>,
    _proposal: ProposalSize,
    state: &mut HydroState<E>,
    env: &Environment,
    theme: &Rc<dyn crate::theme::WidgetTheme>,
) -> ViewDimensions {
    let determinate = state.measure_signal(&render_state.determinate);
    let labels = (
        render_state.label.measure_built(state, env, theme),
        render_state.value_label.measure_built(state, env, theme),
    );
    let spec = progress_spec(
        render_state.style,
        render_state.four_color,
        determinate,
        labels,
        env,
    );
    ViewDimensions::new(
        render_state
            .peek(theme, &spec, env)
            .size(ProgressLook::spec_bands(&spec, labels), labels),
    )
}

/// Renders a retained progress leaf every flush: emits a11y (unless hidden) then
/// the indicator + labels. The value moves the indicator's operands directly;
/// the node renders again only for what the accessibility node and the
/// look's spec read.
pub fn render_progress_node<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<ProgressRenderState<E>>>,
    env: &Environment,
) {
    #[cfg(feature = "accessibility")]
    if !ctx.renderer_mut().is_accessibility_hidden(env) {
        let render_ctx = ctx.render_context();
        let (default_label, value) = {
            let progress = state.borrow();
            (
                progress.label.accessibility_label(ctx.renderer_mut()),
                progress.value.clone(),
            )
        };
        progress_accessibility(
            ctx.renderer_mut(),
            Some(render_ctx),
            default_label,
            &value,
            env,
        );
    }
    render_progress_parts(ctx, state, env);
}

pub fn render_progress_parts<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<ProgressRenderState<E>>>,
    env: &Environment,
) {
    let theme = ctx.theme();
    let mut progress = state.borrow_mut();
    let determinate = {
        let signal = progress.determinate.clone();
        ctx.renderer_mut().read_signal(&signal)
    };
    let labels = (
        progress.label.measure_intrinsic(ctx.renderer_mut(), env),
        progress
            .value_label
            .measure_intrinsic(ctx.renderer_mut(), env),
    );
    let spec = progress_spec(
        progress.style,
        progress.four_color,
        determinate,
        labels,
        env,
    );
    let direction = spec.direction();
    let (label_height, value_label_height) = ProgressLook::spec_bands(&spec, labels);
    let look = progress.look(&theme, spec, env).clone();
    let origin = Vec2::new(ctx.bounds.x0, ctx.bounds.y0);
    let (control, frame): (&ProgressControl, Rect) = match &look {
        ProgressLook::Linear(linear) => {
            let layout = linear.layout(
                crate::num_cast::f64_as_f32(ctx.bounds.width()),
                label_height,
                value_label_height,
            );
            // The labels' semantics are merged into the indicator's own
            // node by `progress_accessibility`, so the sub-views flush
            // visual-only.
            if let Some(band) = layout.label {
                let rect = align_label_in_band(band + origin, labels.0, direction);
                place_label(ctx, &mut progress.label, rect, env);
            }
            if let Some(band) = layout.value_label {
                let rect = align_label_in_band(band + origin, labels.1, direction);
                place_label(ctx, &mut progress.value_label, rect, env);
            }
            (linear.control(), layout.bar + origin)
        }
        ProgressLook::Indicator(indicator) => {
            let layout = indicator.layout(
                crate::num_cast::f64_as_f32(ctx.bounds.width()),
                label_height,
                value_label_height,
            );
            if layout.label.is_none() && layout.value_label.is_none() {
                (indicator.control(), indicator.frame(ctx.bounds))
            } else {
                if let Some(band) = layout.label {
                    let rect = align_label_in_band(band + origin, labels.0, direction);
                    place_label(ctx, &mut progress.label, rect, env);
                }
                if let Some(band) = layout.value_label {
                    let rect = align_label_in_band(band + origin, labels.1, direction);
                    place_label(ctx, &mut progress.value_label, rect, env);
                }
                (indicator.control(), layout.indicator + origin)
            }
        }
    };
    // The parts read the value through its signal: a value change moves
    // their operands and records nothing.
    let value = progress.value.clone();
    let parts = LiveProgressParts::ensure(&mut progress.parts, control, frame, &value).clone();
    let render_ctx = ctx.render_context();
    parts.push(ctx.renderer_mut(), render_ctx);
}

/// Aligns a measured label leading-first inside `band` (mirrored to the
/// trailing edge in right-to-left layout) and centres it vertically within
/// the band's height.
fn align_label_in_band(band: Rect, measured: LayoutSize, direction: LayoutDirection) -> Rect {
    let width = f64::from(measured.width).min(band.width()).max(0.0);
    let height = f64::from(measured.height).min(band.height()).max(0.0);
    let (x0, x1) = match direction {
        LayoutDirection::LeftToRight => (band.x0, band.x0 + width),
        LayoutDirection::RightToLeft => (band.x1 - width, band.x1),
    };
    let y0 = (band.height() - height).mul_add(0.5, band.y0);
    Rect::new(x0, y0, x1, y0 + height)
}

/// Places a retained label sub-view in `band`, visual-only.
fn place_label<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    label: &mut RetainedSubview<E>,
    band: Rect,
    env: &Environment,
) {
    let render_ctx = ctx.render_context();
    let area = ctx.safe_area_for(band);
    ctx.renderer_mut()
        .with_suppressed_accessibility(|renderer| {
            label.place(
                renderer,
                render_ctx,
                env,
                ProposalSize::UNSPECIFIED,
                band,
                area,
            );
        });
}

/// Emits a retained progress indicator's accessibility node for the semantic
/// walk — the same node `progress_accessibility` registers, with no bounds.
/// The label and value-label sub-views flush visual-only, so there is nothing
/// else to emit.
#[cfg(feature = "accessibility")]
#[cfg(hydrolysis_cherenkov)]
pub fn emit_progress_accessibility<E: crate::text::TextEngine>(
    renderer: &mut crate::renderer::SemanticCore<E>,
    state: &Rc<RefCell<ProgressRenderState<E>>>,
    env: &Environment,
) {
    if renderer.is_accessibility_hidden(env) {
        return;
    }
    let (default_label, value) = {
        let progress = state.borrow();
        (
            progress.label.accessibility_label(renderer),
            progress.value.clone(),
        )
    };
    progress_accessibility(renderer, None, default_label, &value, env);
}

#[cfg(test)]
mod tests {
    use super::{ProgressLook, align_label_in_band};
    use kurbo::Rect;
    use waterui_controls::progress::ProgressStyle;
    use waterui_core::layout::{LayoutDirection, Size as LayoutSize};

    #[test]
    fn align_label_in_band_aligns_leading_and_mirrors_in_rtl() {
        let band = Rect::new(12.0, 4.0, 312.0, 24.0);
        let measured = LayoutSize::new(60.0, 14.0);

        assert_eq!(
            align_label_in_band(band, measured, LayoutDirection::LeftToRight),
            Rect::new(12.0, 7.0, 72.0, 21.0)
        );
        assert_eq!(
            align_label_in_band(band, measured, LayoutDirection::RightToLeft),
            Rect::new(252.0, 7.0, 312.0, 21.0)
        );
        assert_eq!(
            align_label_in_band(
                band,
                LayoutSize::new(500.0, 14.0),
                LayoutDirection::LeftToRight
            ),
            Rect::new(12.0, 7.0, 312.0, 21.0)
        );
    }

    #[test]
    fn progress_bands_include_circular_labels_and_omit_loading_labels() {
        let labels = (LayoutSize::new(80.0, 16.0), LayoutSize::new(30.0, 14.0));
        assert_eq!(
            ProgressLook::bands(ProgressStyle::Linear, true, labels),
            (Some(16.0), Some(14.0))
        );
        assert_eq!(
            ProgressLook::bands(ProgressStyle::Circular, true, labels),
            (Some(16.0), Some(14.0))
        );
        assert_eq!(
            ProgressLook::bands(ProgressStyle::Circular, false, labels),
            (Some(16.0), None)
        );
        assert_eq!(
            ProgressLook::bands(ProgressStyle::Loading, false, labels),
            (None, None)
        );
    }
}
