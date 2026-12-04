use crate::renderer::chrome::{ChromeContent, LiveChromeParts};
#[cfg(feature = "accessibility")]
use crate::renderer::{AccessibilityActionTarget, SemanticCore};
use crate::renderer::{
    HeldChild, HydroState, HydrolysisRenderer, RenderContext, RetainedSubview, WidgetRenderContext,
};
use crate::theme::{MenuPickerLook, PickerSpec, SpecTint};
#[cfg(feature = "accessibility")]
use accesskit::{
    Action as AccessibilityAction, Node as AccessibilityNode, Role as AccessibilityNodeRole,
};
use nami::watcher::BoxWatcherGuard;
use nami::{Binding, Signal as _};
use std::cell::RefCell;
use std::rc::Rc;
use waterui_controls::ControlSize;
use waterui_core::Environment;
use waterui_core::layout::{HorizontalAlignment, ProposalSize, Size as LayoutSize, ViewDimensions};
use waterui_form::picker::date::DatePickerConfig;
use waterui_interaction::interaction::InteractionState;
use waterui_layout::layout_direction;
use waterui_text::styled::StyledStr;

use crate::widgets::controls::button::label_styled;
use crate::widgets::controls::field_look::field_look;
#[cfg(feature = "accessibility")]
use crate::widgets::util::widget_disabled;
use crate::widgets::util::{inset_rect, mirrored_in};

/// The request a date picker's field makes of the theme: a field of the
/// picker's resolved [`ControlSize`], in the layout direction and tint of `env`.
pub fn date_picker_spec(size: ControlSize, env: &Environment) -> PickerSpec {
    PickerSpec::new(
        size,
        layout_direction(env).snapshot(),
        SpecTint::resolve(env),
    )
}

/// The retained render state of a date picker: the cloneable [`DatePickerConfig`]
/// drives the field + accessibility, and its main label is held as a
/// [`RetainedSubview`] built once and re-flushed each frame so reactive label
/// content stays live.
pub struct DatePickerRenderState<E: crate::text::TextEngine> {
    config: DatePickerConfig<HeldChild<E>>,
    _range_watch: BoxWatcherGuard,
    label_view: RetainedSubview<E>,
    /// The field's look, held while its spec is.
    look: Option<(PickerSpec, MenuPickerLook)>,
    /// The field's live chrome.
    parts: Option<LiveChromeParts>,
    /// The state the field last reported, which feeds the chrome.
    report: Binding<InteractionState>,
}

impl<E: crate::text::TextEngine> DatePickerRenderState<E> {
    /// The label this control contributes to a node naming itself from its
    /// content: its own label.
    #[cfg(feature = "accessibility")]
    pub(crate) fn contributed_label(
        &self,
        renderer: &mut crate::renderer::SemanticCore<E>,
        env: &Environment,
    ) -> Option<String> {
        renderer.accessibility_label_from_label(self.config.label(), env)
    }

    pub(crate) fn from_config(config: DatePickerConfig<HeldChild<E>>) -> Self {
        let range_watch = config.watch_range_clamp();
        Self {
            label_view: RetainedSubview::held(config.label().build()),
            config,
            _range_watch: range_watch,
            look: None,
            parts: None,
            report: Binding::container(InteractionState::empty()),
        }
    }

    /// Eagerly build the label sub-view (the measure path has only
    /// `&mut HydroState`, no renderer, so it must be built before then).
    pub(crate) fn prebuild(
        &mut self,
        renderer: &mut crate::renderer::SemanticCore<E>,
        env: &Environment,
    ) {
        let label_env = crate::renderer::control_label_env(env);
        self.label_view.ensure_built(renderer, &label_env);
    }

    pub(crate) fn prepare(
        &mut self,
        renderer: &mut crate::renderer::HydrolysisRenderer<E>,
        _env: &Environment,
    ) {
        self.label_view.prepare_for_measure(renderer);
    }

    /// Consume the label sub-view's layout-dirty marks: its measured size
    /// feeds the picker's, so an enclosing retained sub-view must see them
    /// (water-rs/waterui#1957).
    pub(crate) fn take_layout_dirty(&mut self) -> bool {
        self.label_view.take_layout_dirty_if_built()
    }
}

/// Emits a date picker's accessibility node from its config. Shared by the dispatch
/// path ([`Native<DatePickerConfig>::accessibility`]) and the retained `Widget`-node
/// path so both produce the same a11y tree.
// empty when the accessibility feature is off
#[cfg_attr(not(feature = "accessibility"), allow(clippy::missing_const_for_fn))]
pub fn date_picker_accessibility<E: crate::text::TextEngine, S>(
    renderer: &mut crate::renderer::SemanticCore<E>,
    ctx: Option<RenderContext>,
    date_picker: &DatePickerConfig<S>,
    env: &Environment,
    focus_keys: &[crate::renderer::InteractionKey],
) {
    #[cfg(feature = "accessibility")]
    {
        let disabled = renderer.read_signal(&widget_disabled(env));
        let range_snapshot = renderer.read_signal(date_picker.range());
        let value = date_picker.ty().format_value(
            renderer
                .read_signal(date_picker.value())
                .clamp(*range_snapshot.start(), *range_snapshot.end()),
        );
        let default_label = Some(value.clone());
        let mut node = AccessibilityNode::new(
            crate::renderer::SemanticCore::<E>::resolve_accessibility_role(
                env,
                AccessibilityNodeRole::ComboBox,
            ),
        );
        let label = renderer.resolve_accessibility_label(env, default_label);
        if let Some(label) = label {
            node.set_label(label);
        }
        // The formatted date is the default value; an explicit `.a11y_value`
        // wins the same way `.a11y_label` wins the name.
        if let Some(value) = renderer.resolve_accessibility_value(env, Some(value)) {
            node.set_value(value);
        }
        node.add_action(AccessibilityAction::Focus);
        if disabled {
            node.set_disabled();
        } else {
            node.add_action(AccessibilityAction::Click);
            node.add_action(AccessibilityAction::SetValue);
        }
        let origin = ctx.map(|ctx| {
            crate::widgets::util::popup_anchor(renderer.resolve_window_rect(ctx.bounds()))
        });
        if let Some(node_id) = renderer.register_accessibility_leaf(
            ctx,
            node,
            env,
            (!disabled).then(|| {
                let value = date_picker.value().clone();
                let range = date_picker.range().clone();
                let ty = date_picker.ty();
                let popup_value = value.clone();
                let popup_range = range.clone();
                // The popup opens in the picker's own environment layered over
                // the dispatch's (water-rs/hydrolysis#140).
                let picker_env = env.clone();
                AccessibilityActionTarget::DatePicker {
                    value,
                    range,
                    ty,
                    open_popup: Rc::new(RefCell::new(
                        move |renderer: &mut SemanticCore<E>, env: &Environment| {
                            let env = picker_env.layered_on(env);
                            match origin {
                                Some(origin) => {
                                    renderer.show_date_picker(
                                        popup_value.clone(),
                                        popup_range.clone(),
                                        ty,
                                        origin,
                                        &env,
                                    );
                                }
                                None => {
                                    renderer.activate_date_picker(
                                        popup_value.clone(),
                                        popup_range.clone(),
                                        ty,
                                        &env,
                                    );
                                }
                            }
                            true
                        },
                    )),
                }
            }),
        ) {
            for key in focus_keys {
                renderer.register_accessibility_focus_link(key, node_id);
            }
        }
    }
    #[cfg(not(feature = "accessibility"))]
    {
        let _ = (renderer, ctx, date_picker, env, focus_keys);
    }
}

/// Measures a retained date-picker leaf from its [`DatePickerRenderState`],
/// reading the label size from its already-built [`RetainedSubview`] so layout
/// and render agree.
pub fn measure_date_picker_node<E: crate::text::TextEngine>(
    render_state: &DatePickerRenderState<E>,
    _proposal: ProposalSize,
    state: &mut HydroState<E>,
    env: &Environment,
    theme: &Rc<dyn crate::theme::WidgetTheme>,
) -> ViewDimensions {
    let config = &render_state.config;
    let metrics = theme
        .menu_picker(&date_picker_spec(config.size(), env), env)
        .layout();
    let label_floor = f64::from(
        field_look(theme, config.size(), env)
            .metrics()
            .label_height(),
    );
    let label_size = render_state.label_view.measure_built(state, env, theme);
    let has_label = label_size.width > 0.0 || label_size.height > 0.0;
    let label_height = if has_label {
        f64::from(label_size.height).max(label_floor)
    } else {
        0.0
    };
    let range = state.measure_signal(config.range());
    let current = state
        .measure_signal(config.value())
        .clamp(*range.start(), *range.end());
    let candidates = [
        config.ty().format_value(*range.start()),
        config.ty().format_value(current),
        config.ty().format_value(*range.end()),
    ];
    let mut field_text_width: f64 = 0.0;
    let mut field_text_height: f64 = 0.0;
    for candidate in candidates {
        let size = HydrolysisRenderer::measure_text_intrinsic_size(
            state,
            StyledStr::plain(candidate),
            env,
        );
        field_text_width = field_text_width.max(f64::from(size.width));
        field_text_height = field_text_height.max(f64::from(size.height));
    }
    let field_width = (f64::from(metrics.horizontal_inset).mul_add(2.0, field_text_width)
        + f64::from(metrics.indicator_space))
    .max(f64::from(metrics.min_width));
    let field_height = f64::from(metrics.vertical_inset)
        .mul_add(2.0, field_text_height)
        .max(f64::from(metrics.min_height));
    let width = f64::from(label_size.width).max(field_width);
    let height = label_height + field_height;
    ViewDimensions::new(LayoutSize::new(
        crate::num_cast::f64_as_f32(width),
        crate::num_cast::f64_as_f32(height),
    ))
}

/// Renders a retained date-picker leaf every flush: emits a11y (unless hidden)
/// then the field chrome + value + tap target, reading the value signal each frame.
pub fn render_date_picker_node<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<DatePickerRenderState<E>>>,
    env: &Environment,
) {
    let hidden = ctx.renderer_mut().is_accessibility_hidden(env);
    if !hidden {
        let render_ctx = ctx.render_context();
        date_picker_accessibility(
            ctx.renderer_mut(),
            Some(render_ctx),
            &state.borrow().config,
            env,
            &[crate::renderer::InteractionKey::for_rc(state, 0)],
        );
    }
    render_date_picker_parts(ctx, state, env);
}

/// Places a date picker's label sub-view across the top of the node's bounds
/// and returns the height it takes (zero for a picker without a label), at
/// least `min_height` when drawn.
fn place_date_picker_label<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &mut DatePickerRenderState<E>,
    env: &Environment,
    min_height: f64,
) -> f64 {
    let label_size = state.label_view.measure_intrinsic(ctx.renderer_mut(), env);
    let has_label = label_size.width > 0.0 || label_size.height > 0.0;
    if !has_label {
        return 0.0;
    }
    let label_height = f64::from(label_size.height).max(min_height);
    if label_height > 0.0 {
        let label_bounds = kurbo::Rect::new(
            ctx.bounds.x0,
            ctx.bounds.y0,
            ctx.bounds.x1,
            (ctx.bounds.y0 + label_height).min(ctx.bounds.y1),
        );
        let render_ctx = ctx.render_context();
        let label_area = ctx.safe_area_for(label_bounds);
        state.label_view.place(
            ctx.renderer_mut(),
            render_ctx,
            env,
            ProposalSize::UNSPECIFIED,
            label_bounds,
            label_area,
        );
    }
    label_height
}

/// Where the formatted value draws inside the field: inset by the input
/// metrics and short of the dropdown indicator. The look draws the field left
/// to right, with the indicator at its right end; a right-to-left layout
/// reflects the field's content.
fn date_picker_value_bounds(
    field_bounds: kurbo::Rect,
    horizontal_inset: f64,
    vertical_inset: f64,
    indicator_space: f64,
    env: &Environment,
) -> kurbo::Rect {
    let inset = inset_rect(field_bounds, horizontal_inset, vertical_inset);
    let text_bounds = kurbo::Rect::new(
        inset.x0,
        inset.y0,
        (inset.x1 - indicator_space).max(inset.x0),
        inset.y1,
    );
    if layout_direction(env).snapshot().is_right_to_left() {
        mirrored_in(text_bounds, field_bounds)
    } else {
        text_bounds
    }
}

pub fn render_date_picker_parts<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<DatePickerRenderState<E>>>,
    env: &Environment,
) {
    let interaction_key = crate::renderer::InteractionKey::for_rc(state, 0);
    let theme = ctx.theme();
    let mut state = state.borrow_mut();
    let size = state.config.size();
    let spec = date_picker_spec(size, env);
    if state.look.as_ref().is_none_or(|(held, _)| *held != spec) {
        let look = theme.menu_picker(&spec, env);
        state.look = Some((spec, look));
        state.parts = None;
    }
    let look = state
        .look
        .as_ref()
        .map(|(_, look)| look.clone())
        .expect("the look was just ensured");
    let metrics = look.layout();
    // The value/range/ty are read from the retained config; the label is a retained
    // node sub-view re-flushed at its rect (reactive content stays live).
    let value_binding = state.config.value().clone();
    let range = state.config.range().clone();
    let ty = state.config.ty();
    let label_height = place_date_picker_label(
        ctx,
        &mut state,
        env,
        f64::from(field_look(&theme, size, env).metrics().label_height()),
    );

    let field_bounds = kurbo::Rect::new(
        ctx.bounds.x0,
        ctx.bounds.y0 + label_height,
        ctx.bounds.x1,
        ctx.bounds.y1,
    );
    if field_bounds.width() <= 0.0 || field_bounds.height() <= 0.0 {
        return;
    }

    // Reading the value and range through `read_signal` watches them (registers a
    // retained-refresh watcher), so a value or range change schedules a frame and this
    // persistent node re-renders the new formatted value.
    let current_range = ctx.renderer_mut().read_signal(&range);
    let value = ty.format_value(
        ctx.renderer_mut()
            .read_signal(&value_binding)
            .clamp(*current_range.start(), *current_range.end()),
    );

    let chrome = look.chrome().clone();
    let hit_bounds = chrome.target(field_bounds);
    let (_, press_slot, handles) = ctx.renderer_mut().bind_live_chrome_target(
        interaction_key.clone(),
        hit_bounds,
        env,
        false,
        &chrome,
    );
    let flags = ctx
        .renderer_mut()
        .reported_interaction_state(&interaction_key);
    if state.report.snapshot() != flags {
        state.report.set(flags);
    }
    let report = state.report.clone();
    let parts = LiveChromeParts::ensure(
        &mut state.parts,
        &chrome,
        &ChromeContent::default(),
        field_bounds,
        flags,
        env,
        &report,
    )
    .clone();
    handles.attach_live(Rc::clone(parts.chrome()));
    let render_ctx = ctx.render_context();
    parts.push_below(ctx.renderer_mut(), render_ctx);
    let content_scoped = parts.open_content_effect(ctx.renderer_mut(), render_ctx);
    let text_bounds = date_picker_value_bounds(
        field_bounds,
        f64::from(metrics.horizontal_inset),
        f64::from(metrics.vertical_inset),
        f64::from(metrics.indicator_space),
        env,
    );
    ctx.render_styled_text(
        label_styled(look.get_value(), StyledStr::plain(value)),
        HorizontalAlignment::Leading,
        env,
        text_bounds,
    );
    parts.close_content_effect(ctx.renderer_mut(), content_scoped);
    let render_ctx = ctx.render_context();
    parts.push_above(ctx.renderer_mut(), render_ctx);

    // The popup anchors in window space at the field's bottom edge.
    let origin =
        crate::widgets::util::popup_anchor(ctx.renderer_mut().resolve_window_rect(field_bounds));
    // The popup opens in the picker's environment layered over the
    // dispatch's (water-rs/hydrolysis#140).
    let picker_env = env.clone();
    ctx.renderer_mut().register_interactive_pointer_target(
        hit_bounds,
        press_slot,
        move |renderer, _point, env| {
            let env = picker_env.layered_on(env);
            renderer.show_date_picker(value_binding.clone(), range.clone(), ty, origin, &env)
        },
    );
}

/// Emits a retained date picker's accessibility nodes for the semantic walk:
/// the field node `date_picker_accessibility` registers, plus the label
/// sub-view — it flushes unsuppressed in the rendered path, so it emits its
/// own nodes here too.
#[cfg(feature = "accessibility")]
#[cfg(hydrolysis_cherenkov)]
pub fn emit_date_picker_accessibility<E: crate::text::TextEngine>(
    renderer: &mut crate::renderer::SemanticCore<E>,
    state: &Rc<RefCell<DatePickerRenderState<E>>>,
    env: &Environment,
) {
    let hidden = renderer.is_accessibility_hidden(env);
    let interaction_key = crate::renderer::InteractionKey::for_rc(state, 0);
    let mut state = state.borrow_mut();
    if !hidden {
        date_picker_accessibility(renderer, None, &state.config, env, &[interaction_key]);
    }
    let label_env = crate::renderer::strip_control_accessibility_env(env);
    state.label_view.emit_accessibility(renderer, &label_env);
}
