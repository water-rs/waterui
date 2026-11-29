//! Hydrolysis realization of [`Tooltip`]: hover, focus, and long-press plain
//! tooltips styled by [`TooltipLook`] on [`WidgetTheme`](crate::theme::WidgetTheme)
//! and placed through the window-clamped anchored-overlay pipeline.

use std::cell::RefCell;
use std::rc::Rc;

use hydrolysis_style::theme::InteractionFocusBinding;
use nami::watcher::BoxWatcherGuard;
use nami::{Binding, Signal as _, SignalExt as _, binding};
use waterui_accessibility::AccessibilityRole;
use waterui_backend_core::SlotView;
use waterui_controls::anchored_overlay::{
    AnchorEdge, AnchorPlacement, Clamp, Dismissal, EdgeAlignment,
};
use waterui_controls::theme::ForegroundOverride;
use waterui_controls::tooltip::Tooltip;
use waterui_core::backend::ChildSlot as _;
use waterui_core::dynamic::watch;
use waterui_core::env::Installed;
use waterui_core::handler::SharedAction;
use waterui_core::{Environment, Metadata, Str};
use waterui_interaction::gesture::{GestureObserver, LongPressGesture};
use waterui_layout::background::BackgroundView;
use waterui_layout::frame::Frame;
use waterui_layout::padding::Padding;
use waterui_shape::style::{Anchor, Scale};
use waterui_shape::{RoundedRectangle, ShapeExt as _};
use waterui_text::Text;

use crate::renderer::{
    AnchoredPresentations, HeldChild, HydrolysisRenderer, InteractionKey,
    RegisteredAnchoredOverlay, RenderContext, RenderNode, SemanticCore,
};
use crate::text::TextEngine;
use crate::theme::TooltipLook;

#[derive(Clone)]
struct TooltipVisibility {
    open: Binding<bool>,
    target_hovered: Binding<bool>,
    focused: Binding<bool>,
}

impl TooltipVisibility {
    fn new() -> Self {
        Self {
            open: binding(false),
            target_hovered: binding(false),
            focused: binding(false),
        }
    }

    fn set_target_hovered(&self, hovered: bool) {
        self.target_hovered.set(hovered);
        if hovered {
            self.open.set(true);
        } else if !self.focused.snapshot() {
            self.open.set(false);
        }
    }

    fn long_press(&self) {
        self.open.set(true);
    }

    fn set_focused(&self, focused: bool) {
        self.focused.set(focused);
        if focused {
            self.open.set(true);
        } else if !self.target_hovered.snapshot() {
            self.open.set(false);
        }
    }

    fn dismiss(&self) {
        self.focused.set(false);
        self.open.set(false);
    }
}

/// Node-owned state for a `.tooltip(...)` wrapper.
pub struct TooltipEffect<E: TextEngine> {
    tooltip: Tooltip,
    visibility: TooltipVisibility,
    placed_edge: Binding<AnchorEdge>,
    presentations: Rc<RefCell<AnchoredPresentations<E>>>,
    marker: Rc<()>,
    _focus_guard: BoxWatcherGuard,
    #[cfg(hydrolysis_cherenkov)]
    flush_fn: fn(&mut HydrolysisRenderer<E>, RenderContext, &Environment, &Self),
}

impl<E: TextEngine> TooltipEffect<E> {
    #[cfg(hydrolysis_cherenkov)]
    pub fn flush(
        &self,
        renderer: &mut HydrolysisRenderer<E>,
        ctx: RenderContext,
        env: &Environment,
    ) {
        (self.flush_fn)(renderer, ctx, env, self);
    }
}

/// Builds the retained node for `Metadata<Tooltip, HeldChild<E>>` at the
/// `NativeBackend::tooltip` dispatch point so unused tooltip code is dropped by
/// the linker.
pub fn build_tooltip_node<E: TextEngine>(
    tooltip: Tooltip,
    content: HeldChild<E>,
    env: &Environment,
    renderer: &mut SemanticCore<E>,
) -> RenderNode<E> {
    let visibility = TooltipVisibility::new();
    let focused = binding(false);
    let focus_guard = focused.watch({
        let visibility = visibility.clone();
        move |ctx| visibility.set_focused(ctx.into_value())
    });
    let focus_binding = InteractionFocusBinding::new(&focused).escape_action(SharedAction::new({
        let visibility = visibility.clone();
        move |_: Environment| visibility.dismiss()
    }));

    let press = visibility.clone();
    let interactive_target = Installed::new(
        Metadata::new(
            SlotView::new(content),
            GestureObserver::without_event(LongPressGesture::new(), move |_: Environment| {
                press.long_press();
            }),
        ),
        focus_binding,
    );

    let effect = TooltipEffect {
        tooltip,
        visibility,
        placed_edge: binding(AnchorEdge::Top),
        presentations: Rc::default(),
        marker: Rc::new(()),
        _focus_guard: focus_guard,
        #[cfg(hydrolysis_cherenkov)]
        flush_fn: flush_tooltip,
    };

    RenderNode::build_tooltip_wrapper(effect, interactive_target, env, renderer)
}

#[cfg(hydrolysis_cherenkov)]
fn flush_tooltip<E: TextEngine>(
    renderer: &mut HydrolysisRenderer<E>,
    ctx: RenderContext,
    env: &Environment,
    effect: &TooltipEffect<E>,
) {
    let enter = effect.visibility.clone();
    let exit = effect.visibility.clone();
    renderer.register_hover_enter_exit_target(
        InteractionKey::for_rc(&effect.marker, 0),
        ctx.bounds(),
        move |_| {
            enter.set_target_hovered(true);
            true
        },
        move |_| {
            exit.set_target_hovered(false);
            true
        },
    );

    let bounds = renderer.resolve_window_rect(ctx.bounds());
    let is_open = renderer.read_signal(&effect.visibility.open);
    let resolved = effect.tooltip.text().resolve(env);
    let styled = renderer.read_signal(&resolved.content());
    let plain = styled.to_plain();
    let presented = is_open && !plain.is_empty();
    let look = renderer.theme().tooltip(env);

    let placement = AnchorPlacement::default()
        .edge(AnchorEdge::Top)
        .alignment(EdgeAlignment::Center)
        .gap(look.anchor_gap)
        .flip(true)
        .clamp(Clamp::Window {
            margin: look.window_margin,
        });

    let tooltip_text = effect.tooltip.text().clone();
    let open = effect.visibility.open.clone();
    let placed = effect.placed_edge.clone();

    renderer.register_anchored_overlay(RegisteredAnchoredOverlay {
        anchor: bounds,
        placement,
        dismissal: Dismissal::OutsideInteraction,
        presented,
        is_presented: open.clone(),
        placed_edge: placed.clone(),
        env: env.clone(),
        builder: Rc::new(move || {
            build_tooltip_bubble::<E>(
                tooltip_text.clone(),
                plain.clone(),
                look.clone(),
                &open,
                &placed,
            )
        }),
        presentations: Rc::clone(&effect.presentations),
        marker: Rc::clone(&effect.marker),
        cover_trigger: false,
    });
}

#[cfg(hydrolysis_cherenkov)]
fn build_tooltip_bubble<E: TextEngine>(
    text: Text,
    accessibility_label: Str,
    look: TooltipLook,
    open: &Binding<bool>,
    placed: &Binding<AnchorEdge>,
) -> HeldChild<E> {
    let popup_scale = open
        .map(|is_open| if is_open { 1.0_f32 } else { 0.0_f32 })
        .with(look.animation.clone());

    let view = watch(placed.distinct(), move |edge| {
        let label_view = Installed::new(
            text.clone().font(look.font.clone()),
            ForegroundOverride::new(look.text_color.clone()),
        );
        let padded = Padding::new(look.padding.clone(), label_view);
        let framed = Frame::new(padded)
            .min_width(look.min_width)
            .max_width(look.max_width)
            .min_height(look.min_height);
        let surfaced = BackgroundView::new(
            framed,
            RoundedRectangle::new(look.corner_radius).fill(look.container_color.clone()),
        );
        let accessible = Metadata::new(
            Metadata::new(
                surfaced,
                waterui_accessibility::AccessibilityLabel::new(accessibility_label.clone()),
            ),
            AccessibilityRole::Group,
        );
        Metadata::new(
            accessible,
            Scale::uniform_from(popup_scale.clone(), tooltip_scale_origin(edge)),
        )
    });
    HeldChild::from_view(view)
}

#[cfg(hydrolysis_cherenkov)]
const fn tooltip_scale_origin(placed: AnchorEdge) -> Anchor {
    let x = match placed {
        AnchorEdge::Leading => 1.0,
        AnchorEdge::Trailing => 0.0,
        _ => 0.5,
    };
    let y = match placed {
        AnchorEdge::Top => 1.0,
        AnchorEdge::Bottom => 0.0,
        _ => 0.5,
    };
    Anchor::new(x, y)
}
