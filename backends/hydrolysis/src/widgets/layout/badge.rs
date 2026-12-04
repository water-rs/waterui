use nami::{Computed, Signal};
use std::cell::RefCell;
use std::rc::Rc;
use waterui_controls::badge::{BadgeConfig, BadgeValue};
use waterui_core::Environment;
use waterui_core::layout::{HorizontalAlignment, ProposalSize, ViewDimensions};
use waterui_text::styled::StyledStr;

use crate::renderer::{
    HeldChild, HydroState, HydrolysisRenderer, RenderContext, RetainedSubview, WidgetRenderContext,
};
use crate::theme::BadgeLook;
#[cfg(feature = "accessibility")]
use accesskit::{Node as AccessibilityNode, Role as AccessibilityNodeRole};

/// The retained render state of a badge. The wrapped `content` is a move-only
/// `AnyView` (built once from the config's `AnyViewBuilder`), so the persistent
/// `Widget` node holds it as a [`RetainedSubview`] built once and re-flushed each
/// frame; the `value` is read through `read_signal` so a change schedules a frame
/// and the indicator re-renders.
pub struct BadgeRenderState<E: crate::text::TextEngine> {
    value: Computed<BadgeValue>,
    content: RetainedSubview<E>,
}

impl<E: crate::text::TextEngine> BadgeRenderState<E> {
    pub(crate) fn from_config(config: BadgeConfig<HeldChild<E>>) -> Self {
        let BadgeConfig { value, content, .. } = config;
        Self {
            value,
            content: RetainedSubview::held(content),
        }
    }

    /// Eagerly build the content sub-view (the measure path has only `&mut
    /// HydroState`, no renderer, so it must be built before then).
    pub(crate) fn prebuild_content(
        &mut self,
        renderer: &mut crate::renderer::SemanticCore<E>,
        env: &Environment,
    ) {
        self.content.ensure_built(renderer, env);
    }

    pub(crate) fn prepare(&mut self, renderer: &mut HydrolysisRenderer<E>, _env: &Environment) {
        self.content.prepare_for_measure(renderer);
    }

    /// Consume the content sub-view's layout-dirty marks: its measured size
    /// feeds the badge's, so an enclosing retained sub-view must see them
    /// (water-rs/waterui#1957).
    pub(crate) fn take_layout_dirty(&mut self) -> bool {
        self.content.take_layout_dirty_if_built()
    }
}

fn badge_pill_label(text: &str, look: &BadgeLook) -> StyledStr {
    StyledStr::plain(text.to_owned())
        .font(look.label_font().clone())
        .foreground(look.label_color().clone())
}

/// Resolves the spoken/pill string carried by `value`, or `None` when `value`
/// is hidden or a dot.
pub fn badge_accessibility_text<E: crate::text::TextEngine>(
    value: &BadgeValue,
    renderer: &mut crate::renderer::SemanticCore<E>,
    env: &Environment,
) -> Option<String> {
    match value {
        BadgeValue::Hidden | BadgeValue::Count(0) | BadgeValue::Dot => None,
        BadgeValue::Count(count) => Some(count.to_string()),
        BadgeValue::Text(text) => {
            let content = text.resolve(env).content();
            Some(renderer.read_signal(&content).to_plain().to_string())
        }
    }
}

/// Measures a retained badge leaf from its [`BadgeRenderState`]: the badge sizes
/// itself to its wrapped content, mirroring the dispatch path's `dimensions`.
pub fn measure_badge_node<E: crate::text::TextEngine>(
    state: &BadgeRenderState<E>,
    _proposal: ProposalSize,
    hydro: &mut HydroState<E>,
    env: &Environment,
    theme: &Rc<dyn crate::theme::WidgetTheme>,
) -> ViewDimensions {
    ViewDimensions::new(state.content.measure_built(hydro, env, theme))
}

/// Renders a retained badge leaf every flush: flushes the content sub-view (whose
/// own dispatch drives accessibility — badge a11y is render-driven) then draws the
/// indicator overlay from the live `value` signal.
pub fn render_badge_node<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<BadgeRenderState<E>>>,
    env: &Environment,
) {
    render_badge_parts(ctx, state, env);
}

pub fn render_badge_parts<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<BadgeRenderState<E>>>,
    env: &Environment,
) {
    let bounds = ctx.bounds;
    {
        let render_ctx = ctx.render_context();
        let mut state = state.borrow_mut();
        let content_area = ctx.safe_area_for(bounds);
        state.content.place(
            ctx.renderer_mut(),
            render_ctx,
            env,
            ProposalSize::UNSPECIFIED,
            bounds,
            content_area,
        );
    }

    let value = {
        let signal = state.borrow().value.clone();
        ctx.renderer_mut().read_signal(&signal)
    };
    draw_badge_indicator(ctx, bounds, &value, env);
}

/// Draws the badge indicator for `value` anchored on `anchor`: hidden and
/// `Count(0)` draw nothing, `Dot` draws the theme's small dot, and nonzero
/// counts or text draw the large pill. Shared by the badge widget and by tab
/// items, which anchor it on their icon.
pub fn draw_badge_indicator<E: crate::text::TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    anchor: kurbo::Rect,
    value: &BadgeValue,
    env: &Environment,
) {
    if value.is_hidden() {
        return;
    }
    let look = ctx.theme().badge(env);
    let metrics = look.metrics();

    // Measure before placing: the badge's leading edge sits `offset_x` inside
    // the content's trailing edge — mirrored to the leading edge in RTL — and
    // its bottom edge overlaps the top edge by `offset_y`, matching
    // `BadgedBox` in Compose.
    let pill_text = badge_accessibility_text(value, ctx.renderer_mut(), env);
    let large = pill_text.map(|text| {
        let label = badge_pill_label(&text, &look);
        let text_size = HydrolysisRenderer::measure_text_dimensions(
            ctx.state_mut(),
            label.clone(),
            HorizontalAlignment::Center,
            env,
            None,
            Some(1),
        )
        .size;
        (text, label, text_size)
    });

    let (badge_width, badge_height, offset_x, offset_y) = match &large {
        None => (
            f64::from(metrics.small_size()),
            f64::from(metrics.small_size()),
            f64::from(metrics.small_offset_x()),
            f64::from(metrics.small_offset_y()),
        ),
        Some((_, _, text_size)) => {
            let large_size = f64::from(metrics.large_size());
            (
                f64::from(
                    metrics
                        .large_horizontal_padding()
                        .mul_add(2.0, text_size.width)
                        .max(metrics.large_size()),
                ),
                large_size,
                f64::from(metrics.large_offset_x()),
                f64::from(metrics.large_offset_y()),
            )
        }
    };

    let x0 = if waterui_layout::layout_direction(env)
        .snapshot()
        .is_right_to_left()
    {
        anchor.x0 + offset_x - badge_width
    } else {
        anchor.x1 - offset_x
    };
    let y0 = anchor.y0 + offset_y - badge_height;
    let rect = kurbo::Rect::new(x0, y0, x0 + badge_width, y0 + badge_height);

    let Some((raw_text, label, text_size)) = large else {
        ctx.draw_context(|draw| {
            look.record_small(&mut *draw, rect);
        });
        return;
    };
    ctx.draw_context(|draw| {
        look.record_large(&mut *draw, rect);
    });

    // The pill indicator is vector-drawn, so it must emit its own semantic
    // node — otherwise the badge value is invisible to assistive technology.
    #[cfg(feature = "accessibility")]
    {
        let mut node = AccessibilityNode::new(AccessibilityNodeRole::Label);
        node.set_label(raw_text);
        let node_bounds = rect;
        let _ = ctx
            .renderer_mut()
            .register_accessibility_node(node, node_bounds, env, None);
    }
    #[cfg(not(feature = "accessibility"))]
    let _ = raw_text;

    let text_height = f64::from(text_size.height);
    let text_rect = kurbo::Rect::new(
        rect.x0,
        (rect.height() - text_height).mul_add(0.5, rect.y0),
        rect.x1,
        rect.y1,
    );
    let text_ctx = RenderContext::new(ctx.local, text_rect);
    ctx.renderer_mut()
        .render_styled_text(text_ctx, label, HorizontalAlignment::Center, env);
}

/// Emits a retained badge's accessibility nodes for the semantic walk: the
/// wrapped content's subtree (unsuppressed in the rendered path), then the
/// pill indicator's `Label` node — a vector-drawn badge value is otherwise
/// invisible to assistive technology.
#[cfg(feature = "accessibility")]
#[cfg(hydrolysis_cherenkov)]
pub fn emit_badge_accessibility<E: crate::text::TextEngine>(
    renderer: &mut crate::renderer::SemanticCore<E>,
    state: &Rc<RefCell<BadgeRenderState<E>>>,
    env: &Environment,
) {
    let hidden = renderer.is_accessibility_hidden(env);
    let mut state = state.borrow_mut();
    state.content.emit_accessibility(renderer, env);
    if hidden {
        return;
    }
    let value = {
        let signal = state.value.clone();
        renderer.read_signal(&signal)
    };
    if let Some(label) = badge_accessibility_text(&value, renderer, env) {
        let mut node = AccessibilityNode::new(AccessibilityNodeRole::Label);
        node.set_label(label);
        let _ = renderer.register_accessibility_node_semantic(node, env, None);
    }
}
