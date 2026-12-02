//! Hydrolysis realization of
//! [`ResizableSplitConfig`](waterui_layout::resizable_split::ResizableSplitConfig):
//! two or more panes separated by draggable dividers, per-pane minimum sizes,
//! resize cursor affordances, and AccessKit `Splitter` nodes.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

#[cfg(feature = "accessibility")]
use crate::renderer::AccessibilityActionTarget;
use crate::renderer::{
    HeldChild, HydroState, InteractionKey, PressSlot, RetainedSubview, SemanticCore, Track,
    TrackAction, WidgetRenderContext,
};
use crate::text::TextEngine;
use crate::theme::{SplitDividerLook, WidgetTheme};
#[cfg(feature = "accessibility")]
use accesskit::{
    Action as AccessibilityAction, Node as AccessibilityNode,
    Orientation as AccessibilityOrientation, Role as AccessibilityNodeRole,
};
use cherenkov_record::Draw as _;
use kurbo::{Affine, Point, Rect, RoundedRect};
use nami::{Binding, Signal as _, binding};
use waterui_core::Environment;
use waterui_core::layout::{ProposalSize, Size as LayoutSize, ViewDimensions};
use waterui_interaction::cursor::CursorStyle;
use waterui_layout::resizable_split::{
    ResizableSplitConfig, SplitDividerStyle, SplitOrientation, drag_split_divider,
    resolve_pane_extents, resolve_split_fractions,
};

struct SplitPaneState<E: TextEngine> {
    content: RetainedSubview<E>,
    min_size: f32,
}

/// Retained Hydrolysis render state for a [`ResizableSplitConfig`].
pub struct ResizableSplitRenderState<E: TextEngine> {
    orientation: SplitOrientation,
    divider_style: SplitDividerStyle,
    dividers: Binding<Vec<f32>>,
    panes: Vec<SplitPaneState<E>>,
    active_divider: Binding<Option<usize>>,
    last_available_extent: Rc<Cell<f32>>,
}

impl<E: TextEngine> ResizableSplitRenderState<E> {
    pub(crate) fn from_config(config: ResizableSplitConfig<HeldChild<E>>) -> Self {
        let (orientation, divider_style, dividers, panes) = config.into_parts();
        let panes = panes
            .into_iter()
            .map(|slot| SplitPaneState {
                content: RetainedSubview::held(slot.content),
                min_size: slot.min_size,
            })
            .collect();
        Self {
            orientation,
            divider_style,
            dividers,
            panes,
            active_divider: binding(None),
            last_available_extent: Rc::new(Cell::new(0.0)),
        }
    }

    pub(crate) fn prebuild_panes(&mut self, renderer: &mut SemanticCore<E>, env: &Environment) {
        for pane in &mut self.panes {
            pane.content.ensure_built(renderer, env);
        }
    }

    fn min_sizes(&self) -> Vec<f32> {
        self.panes.iter().map(|pane| pane.min_size).collect()
    }
}

pub fn measure_resizable_split_node<E: TextEngine>(
    state: &ResizableSplitRenderState<E>,
    proposal: ProposalSize,
    _hydro: &mut HydroState<E>,
    env: &Environment,
    theme: &Rc<dyn WidgetTheme>,
) -> ViewDimensions {
    let min_sizes = state.min_sizes();
    let thickness = theme.split_divider(state.divider_style, env).thickness;
    #[allow(clippy::cast_precision_loss)]
    let total_dividers = (min_sizes.len().saturating_sub(1) as f32) * thickness;
    let min_sum: f32 = min_sizes.iter().sum::<f32>() + total_dividers;

    let (width, height) = match state.orientation {
        SplitOrientation::Horizontal => (
            proposal.width.unwrap_or_else(|| min_sum.max(200.0)),
            proposal.height.unwrap_or(200.0),
        ),
        SplitOrientation::Vertical => (
            proposal.width.unwrap_or(200.0),
            proposal.height.unwrap_or_else(|| min_sum.max(200.0)),
        ),
    };
    ViewDimensions::new(LayoutSize::new(width.max(0.0), height.max(0.0)))
}

pub fn render_resizable_split_node<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<ResizableSplitRenderState<E>>>,
    env: &Environment,
) {
    let (orientation, divider_style, dividers_binding, active_binding, min_sizes, last_avail) = {
        let st = state.borrow();
        (
            st.orientation,
            st.divider_style,
            st.dividers.clone(),
            st.active_divider.clone(),
            st.min_sizes(),
            Rc::clone(&st.last_available_extent),
        )
    };
    let pane_count = min_sizes.len();
    if pane_count == 0 {
        return;
    }

    let current_dividers = ctx.renderer_mut().read_signal(&dividers_binding);
    let active_divider = ctx.renderer_mut().read_signal(&active_binding);
    let look = ctx.theme().split_divider(divider_style, env);

    let bounds = ctx.bounds;
    let total_extent = match orientation {
        SplitOrientation::Horizontal => crate::num_cast::f64_as_f32(bounds.width()),
        SplitOrientation::Vertical => crate::num_cast::f64_as_f32(bounds.height()),
    };
    let (pane_extents, fractions) =
        resolve_pane_extents(&current_dividers, &min_sizes, total_extent, look.thickness);
    #[allow(clippy::cast_precision_loss)]
    let divider_count = pane_count.saturating_sub(1) as f32;
    let available_extent = divider_count
        .mul_add(-look.thickness, total_extent)
        .max(0.0);
    last_avail.set(available_extent);

    let divider_rects = place_panes_and_collect_dividers(
        ctx,
        state,
        env,
        bounds,
        orientation,
        &pane_extents,
        f64::from(look.thickness),
    );

    let cursor_style = match orientation {
        SplitOrientation::Horizontal => CursorStyle::ResizeLeftRight,
        SplitOrientation::Vertical => CursorStyle::ResizeUpDown,
    };

    for (divider_index, divider_rect) in divider_rects.into_iter().enumerate() {
        let is_active = active_divider == Some(divider_index);
        draw_divider(ctx, &look, orientation, divider_rect, is_active);

        let hit_rect = divider_hit_rect(divider_rect, orientation, f64::from(look.hit_thickness));
        ctx.renderer_mut()
            .register_cursor_target(hit_rect, cursor_style);

        let initial_fraction = fractions.get(divider_index).copied().unwrap_or(0.5);
        register_divider_drag(
            ctx,
            state,
            hit_rect,
            orientation,
            divider_index,
            initial_fraction,
            available_extent,
            &dividers_binding,
            &active_binding,
            &min_sizes,
        );

        #[cfg(feature = "accessibility")]
        if !ctx.renderer_mut().is_accessibility_hidden(env) {
            register_divider_accessibility(
                ctx.renderer_mut(),
                Some(hit_rect),
                orientation,
                divider_index,
                fractions.len(),
                initial_fraction,
                available_extent,
                &dividers_binding,
                &min_sizes,
                env,
            );
        }
    }
}

fn place_panes_and_collect_dividers<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<ResizableSplitRenderState<E>>>,
    env: &Environment,
    bounds: Rect,
    orientation: SplitOrientation,
    pane_extents: &[f32],
    thickness: f64,
) -> Vec<Rect> {
    let pane_count = pane_extents.len();
    let mut cursor = match orientation {
        SplitOrientation::Horizontal => bounds.x0,
        SplitOrientation::Vertical => bounds.y0,
    };
    let mut divider_rects = Vec::with_capacity(pane_count.saturating_sub(1));
    let safe_area = ctx.safe_area_for(bounds);

    for (index, &extent) in pane_extents.iter().enumerate() {
        let extent_f64 = f64::from(extent);
        let pane_rect = match orientation {
            SplitOrientation::Horizontal => {
                Rect::new(cursor, bounds.y0, cursor + extent_f64, bounds.y1)
            }
            SplitOrientation::Vertical => {
                Rect::new(bounds.x0, cursor, bounds.x1, cursor + extent_f64)
            }
        };
        let pane_local = Rect::from_origin_size(Point::ZERO, pane_rect.size());
        let pane_proposal = ProposalSize::new(
            Some(crate::num_cast::f64_as_f32(pane_rect.width())),
            Some(crate::num_cast::f64_as_f32(pane_rect.height())),
        );
        let clip_key = crate::renderer::mount::ScopeKey {
            role: "split-pane",
            item: index as u64,
        };
        ctx.with_scope(clip_key, 1.0, pane_rect, |ctx| {
            let pane_ctx = ctx.child(Affine::translate((pane_rect.x0, pane_rect.y0)), pane_local);
            let mut st = state.borrow_mut();
            st.panes[index].content.place(
                ctx.renderer_mut(),
                pane_ctx,
                env,
                pane_proposal,
                pane_local,
                safe_area.clone(),
            );
        });
        cursor += extent_f64;

        if index + 1 < pane_count {
            let divider_rect = match orientation {
                SplitOrientation::Horizontal => {
                    Rect::new(cursor, bounds.y0, cursor + thickness, bounds.y1)
                }
                SplitOrientation::Vertical => {
                    Rect::new(bounds.x0, cursor, bounds.x1, cursor + thickness)
                }
            };
            divider_rects.push(divider_rect);
            cursor += thickness;
        }
    }
    divider_rects
}

fn divider_hit_rect(visual: Rect, orientation: SplitOrientation, hit_thickness: f64) -> Rect {
    let extra = ((hit_thickness
        - match orientation {
            SplitOrientation::Horizontal => visual.width(),
            SplitOrientation::Vertical => visual.height(),
        })
        * 0.5)
        .max(0.0);
    match orientation {
        SplitOrientation::Horizontal => visual.inflate(extra, 0.0),
        SplitOrientation::Vertical => visual.inflate(0.0, extra),
    }
}

fn draw_divider<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    look: &SplitDividerLook,
    orientation: SplitOrientation,
    rect: Rect,
    is_active: bool,
) {
    let fill = if is_active {
        look.active_fill.clone()
    } else {
        look.track_fill.clone()
    };
    let grip = look.grip_fill.clone();
    let grip_thickness = f64::from(look.grip_thickness);
    let grip_length = f64::from(look.grip_length);

    ctx.draw_context(|rec| {
        rec.fill(rect, fill);
        if let Some(grip_paint) = grip
            && grip_thickness > 0.0
            && grip_length > 0.0
        {
            let center = rect.center();
            let grip_rect = match orientation {
                SplitOrientation::Horizontal => {
                    let half_w = grip_thickness * 0.5;
                    let half_h = (grip_length * 0.5).min(rect.height() * 0.4);
                    Rect::new(
                        center.x - half_w,
                        center.y - half_h,
                        center.x + half_w,
                        center.y + half_h,
                    )
                }
                SplitOrientation::Vertical => {
                    let half_w = (grip_length * 0.5).min(rect.width() * 0.4);
                    let half_h = grip_thickness * 0.5;
                    Rect::new(
                        center.x - half_w,
                        center.y - half_h,
                        center.x + half_w,
                        center.y + half_h,
                    )
                }
            };
            rec.fill(
                RoundedRect::from_rect(grip_rect, grip_thickness * 0.5),
                grip_paint,
            );
        }
    });
}

#[expect(
    clippy::too_many_arguments,
    reason = "binds tracked pointer drag and keyboard fallback for a single split divider"
)]
fn register_divider_drag<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<ResizableSplitRenderState<E>>>,
    hit_rect: Rect,
    orientation: SplitOrientation,
    divider_index: usize,
    initial_fraction: f32,
    available_extent: f32,
    dividers: &Binding<Vec<f32>>,
    active_divider: &Binding<Option<usize>>,
    min_sizes: &[f32],
) {
    let press_slot = PressSlot {
        key: InteractionKey::for_rc(state, divider_index),
        modal: false,
        focus_binding: None,
        escape_action: None,
        slop: 0.0,
        cancel_distance: f64::INFINITY,
    };

    let track_dividers = dividers.clone();
    let track_active = active_divider.clone();
    let track_mins = min_sizes.to_vec();
    let drag_origin = Rc::new(Cell::new(None::<(f64, f32)>));
    let track: TrackAction = Rc::new(RefCell::new(move |step: Track| match step {
        Track::Begin(point) => {
            let axis = match orientation {
                SplitOrientation::Horizontal => point.x,
                SplitOrientation::Vertical => point.y,
            };
            let resolved =
                resolve_split_fractions(&track_dividers.snapshot(), &track_mins, available_extent);
            let start_frac = resolved
                .get(divider_index)
                .copied()
                .unwrap_or(initial_fraction);
            drag_origin.set(Some((axis, start_frac)));
            track_active.set(Some(divider_index));
        }
        Track::Move(point, _at) => {
            if available_extent <= 0.0 {
                return;
            }
            let Some((start_axis, start_frac)) = drag_origin.get() else {
                return;
            };
            let current_axis = match orientation {
                SplitOrientation::Horizontal => point.x,
                SplitOrientation::Vertical => point.y,
            };
            let delta = crate::num_cast::f64_as_f32(current_axis - start_axis) / available_extent;
            let proposed = start_frac + delta;
            let current = track_dividers.snapshot();
            let updated = drag_split_divider(
                &current,
                &track_mins,
                divider_index,
                proposed,
                available_extent,
            );
            if updated != current {
                track_dividers.set(updated);
            }
        }
        Track::Release { .. } | Track::Cancel => {
            drag_origin.set(None);
            if track_active.snapshot() == Some(divider_index) {
                track_active.set(None);
            }
        }
    }));

    let key_dividers = dividers.clone();
    let key_mins = min_sizes.to_vec();
    ctx.renderer_mut().register_tracked_pointer_target(
        hit_rect,
        press_slot,
        track,
        move |_renderer, _point, _env| {
            let current = key_dividers.snapshot();
            let resolved = resolve_split_fractions(&current, &key_mins, available_extent);
            let cur = resolved.get(divider_index).copied().unwrap_or(0.5);
            let next = drag_split_divider(
                &resolved,
                &key_mins,
                divider_index,
                cur + 0.05,
                available_extent,
            );
            if next == current {
                false
            } else {
                key_dividers.set(next);
                true
            }
        },
    );
}

#[cfg(feature = "accessibility")]
#[expect(
    clippy::too_many_arguments,
    reason = "emits an AccessKit Splitter node with range, percentage value, and adjustment target"
)]
fn register_divider_accessibility<E: TextEngine>(
    renderer: &mut SemanticCore<E>,
    bounds: Option<Rect>,
    orientation: SplitOrientation,
    divider_index: usize,
    divider_count: usize,
    fraction: f32,
    available_extent: f32,
    dividers: &Binding<Vec<f32>>,
    min_sizes: &[f32],
    env: &Environment,
) {
    let mut node = AccessibilityNode::new(AccessibilityNodeRole::Splitter);
    let label = if divider_count <= 1 {
        String::from("Split divider")
    } else {
        format!("Split divider {}", divider_index + 1)
    };
    node.set_label(label);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let percent = (fraction.clamp(0.0, 1.0) * 100.0).round() as u32;
    node.set_value(format!("{percent}%"));
    node.set_numeric_value(f64::from(fraction));
    node.set_min_numeric_value(0.0);
    node.set_max_numeric_value(1.0);
    node.set_numeric_value_step(0.05);
    node.set_orientation(match orientation {
        SplitOrientation::Horizontal => AccessibilityOrientation::Vertical,
        SplitOrientation::Vertical => AccessibilityOrientation::Horizontal,
    });
    node.add_action(AccessibilityAction::Focus);
    node.add_action(AccessibilityAction::Increment);
    node.add_action(AccessibilityAction::Decrement);
    node.add_action(AccessibilityAction::SetValue);

    let target = Some(AccessibilityActionTarget::SplitDivider {
        dividers: dividers.clone(),
        min_sizes: min_sizes.to_vec(),
        divider_index,
        available_extent,
    });
    match bounds {
        Some(bounds) => {
            let _ = renderer.register_accessibility_node(node, bounds, env, target);
        }
        None => {
            let _ = renderer.register_accessibility_node_semantic(node, env, target);
        }
    }
}

#[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
pub fn emit_resizable_split_accessibility<E: TextEngine>(
    renderer: &mut SemanticCore<E>,
    state: &Rc<RefCell<ResizableSplitRenderState<E>>>,
    env: &Environment,
) {
    if renderer.is_accessibility_hidden(env) {
        return;
    }
    let (orientation, dividers, min_sizes, available_extent) = {
        let st = state.borrow();
        (
            st.orientation,
            st.dividers.clone(),
            st.min_sizes(),
            st.last_available_extent.get(),
        )
    };
    let current = renderer.read_signal(&dividers);
    let fractions = resolve_split_fractions(&current, &min_sizes, available_extent);
    let pane_count = min_sizes.len();
    for index in 0..pane_count {
        {
            let mut st = state.borrow_mut();
            st.panes[index].content.emit_accessibility(renderer, env);
        }
        if let Some(&fraction) = fractions.get(index) {
            register_divider_accessibility(
                renderer,
                None,
                orientation,
                index,
                fractions.len(),
                fraction,
                available_extent,
                &dividers,
                &min_sizes,
                env,
            );
        }
    }
}
