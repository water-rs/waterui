//! Hydrolysis realization of [`PagerConfig`](waterui_layout::pager::PagerConfig):
//! horizontal page snapping with spring physics, theme-styled page indicator dots,
//! reactive identity-keyed reconciliation, and accessible page adjustment.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::Duration;

#[cfg(feature = "accessibility")]
use crate::renderer::AccessibilityActionTarget;
use crate::renderer::{
    HeldChild, HydroState, HydrolysisRenderer, InteractionKey, PressSlot, RetainedSubview,
    SemanticCore, Track, TrackAction, WidgetRenderContext,
};
use crate::scroll::ScrollHandle;
use crate::text::TextEngine;
use crate::theme::{PagerIndicatorLook, PagerIndicatorMetrics, WidgetTheme};
#[cfg(feature = "accessibility")]
use accesskit::{
    Action as AccessibilityAction, Node as AccessibilityNode, Role as AccessibilityNodeRole,
};
use cherenkov_record::{Draw as _, Paint};
use kurbo::{Affine, Point, Rect, RoundedRect};
use nami::watcher::BoxWatcherGuard;
use nami::{Binding, Signal as _, binding};
use waterui_animation::animation::Animation;
use waterui_core::Environment;
use waterui_core::contract_violation;
use waterui_core::id::Id;
use waterui_core::layout::{ProposalSize, Size as LayoutSize, ViewDimensions};
use waterui_core::views::AnyViewsSnapshot;
use waterui_frame_rate::FrameRate;
use waterui_layout::pager::PagerConfig;
use waterui_layout::scroll::Axis as ScrollAxis;

/// Drag slop before a horizontal pointer gesture claims a pager swipe.
const PAGER_DRAG_SLOP: f64 = 6.0;
/// Maximum rubber-band overscroll past the first or last page, as a fraction of viewport width.
const OVERSCROLL_FRACTION: f64 = 0.25;
/// Fling velocity threshold in logical points per second that commits a page turn
/// even when the drag distance is below `snap_threshold`.
const FLING_VELOCITY_PX_PER_SEC: f64 = 320.0;
/// Animation discriminator for the pager's horizontal visual page coordinate.
const PAGER_POSITION_ANIM_SLOT: usize = 0x5041_4745;

struct PagerPageState<E: TextEngine> {
    id: Id,
    content: RetainedSubview<E>,
}

/// Retained Hydrolysis render state for a [`PagerConfig`].
pub struct PagerRenderState<E: TextEngine> {
    selection: Binding<Id>,
    pages: Vec<PagerPageState<E>>,
    snapshot: Rc<RefCell<AnyViewsSnapshot<HeldChild<E>>>>,
    pending_selection: Cell<Option<Id>>,
    pages_dirty: Rc<Cell<bool>>,
    show_page_indicator: bool,
    drag_offset_px: Binding<f64>,
    scroll_accum_px: Rc<Cell<f64>>,
    scroll_handle: ScrollHandle,
    last_selected_id: Option<Id>,
    last_selected_index: Option<usize>,
    _watch: BoxWatcherGuard,
}

impl<E: TextEngine> PagerRenderState<E> {
    pub(crate) fn from_config(
        config: PagerConfig<HeldChild<E>>,
        renderer: &SemanticCore<E>,
    ) -> Self {
        let (selection, pages, show_page_indicator) = config.into_parts();
        let snapshot = Rc::new(RefCell::new(pages.snapshot()));
        let pages_dirty = Rc::new(Cell::new(true));
        let cell = Rc::downgrade(
            &renderer
                .reader_cell()
                .unwrap_or_else(|| Rc::clone(renderer.root_cell())),
        );
        let watch = {
            let snapshot = Rc::clone(&snapshot);
            let pages_dirty = Rc::clone(&pages_dirty);
            pages.watch(.., move |ctx, _change| {
                pages_dirty.set(true);
                *snapshot.borrow_mut() = ctx.into_value();
                if let Some(cell) = cell.upgrade() {
                    cell.mark(crate::renderer::Dirty::STRUCTURE);
                }
            })
        };
        let mut state = Self {
            selection,
            pages: Vec::new(),
            snapshot,
            pending_selection: Cell::new(None),
            pages_dirty,
            show_page_indicator,
            drag_offset_px: binding(0.0),
            scroll_accum_px: Rc::new(Cell::new(0.0)),
            scroll_handle: ScrollHandle::new(ScrollAxis::Horizontal, 0.0, 0.0, 0.0, 0.0, None),
            last_selected_id: None,
            last_selected_index: None,
            _watch: watch,
        };
        state.reconcile();
        state.flush_pending_selection();
        state
    }

    /// Reconciles mounted pages by [`Id`], keeping retained subviews for
    /// surviving pages and queuing a selection relocation when the active page
    /// was removed.
    fn reconcile(&mut self) {
        if !self.pages_dirty.replace(false) {
            return;
        }
        let snapshot = self.snapshot.borrow().clone();
        let selected = self
            .pending_selection
            .get()
            .unwrap_or_else(|| self.selection.snapshot());
        let old_index = self.pages.iter().position(|page| page.id == selected);
        let mut old: BTreeMap<Id, PagerPageState<E>> =
            self.pages.drain(..).map(|page| (page.id, page)).collect();
        let mut pages = Vec::with_capacity(snapshot.len());
        for index in 0..snapshot.len() {
            let Some(id) = snapshot.get_id(index) else {
                contract_violation!(
                    "hydrolysis Pager: page {index} has no id within snapshot range; skipping"
                );
                continue;
            };
            let page = if let Some(page) = old.remove(&id) {
                page
            } else {
                let Some(child) = snapshot.get_view(index) else {
                    contract_violation!(
                        "hydrolysis Pager: page {index} failed to materialize; skipping"
                    );
                    continue;
                };
                PagerPageState {
                    id,
                    content: RetainedSubview::held(child),
                }
            };
            pages.push(page);
        }
        self.pages = pages;
        if let Some(old_index) = old_index
            && !self.pages.is_empty()
            && !self.pages.iter().any(|page| page.id == selected)
        {
            let index = old_index.min(self.pages.len() - 1);
            self.pending_selection.set(Some(self.pages[index].id));
        }
    }

    pub(crate) fn flush_pending_selection(&self) {
        if let Some(id) = self.pending_selection.take() {
            self.selection.set(id);
        }
    }

    pub(crate) fn prebuild_pages(&mut self, renderer: &mut SemanticCore<E>, env: &Environment) {
        self.reconcile();
        for page in &mut self.pages {
            page.content.ensure_built(renderer, env);
        }
    }

    pub(crate) fn prepare_pages(
        &mut self,
        renderer: &mut HydrolysisRenderer<E>,
        env: &Environment,
    ) {
        self.reconcile();
        for page in &mut self.pages {
            page.content.ensure_built(renderer, env);
            page.content.prepare_for_measure(renderer);
        }
    }

    pub(crate) fn take_layout_dirty(&mut self) -> bool {
        let mut dirty = self.pages_dirty.get();
        for page in &mut self.pages {
            dirty |= page.content.take_layout_dirty();
        }
        dirty
    }

    fn selected_index(&self, selected_id: Id) -> Option<usize> {
        if self.pages.is_empty() {
            return None;
        }
        self.pages
            .iter()
            .position(|page| page.id == selected_id)
            .or(Some(0))
    }

    fn page_ids(&self) -> Vec<Id> {
        self.pages.iter().map(|page| page.id).collect()
    }
}

/// Measures a pager: claims finite offered dimensions, or falls back to the
/// maximum measured size across its pages.
pub fn measure_pager_node<E: TextEngine>(
    state: &PagerRenderState<E>,
    proposal: ProposalSize,
    hydro: &mut HydroState<E>,
    env: &Environment,
    theme: &Rc<dyn WidgetTheme>,
) -> ViewDimensions {
    let mut max_width: f32 = 0.0;
    let mut max_height: f32 = 0.0;
    for page in &state.pages {
        let size = page
            .content
            .measure_built_with_proposal(hydro, env, theme, proposal);
        max_width = max_width.max(size.width);
        max_height = max_height.max(size.height);
    }
    ViewDimensions::new(LayoutSize::new(
        proposal.width.unwrap_or(max_width),
        proposal.height.unwrap_or(max_height),
    ))
}

/// Renders a pager node: handles horizontal drag/wheel snapping with spring
/// physics, draws visible pages clipped to the viewport, draws the styled page
/// indicator, and emits accessibility nodes.
pub fn render_pager_node<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<PagerRenderState<E>>>,
    env: &Environment,
) {
    let (selection, drag_offset_binding, show_indicator, page_ids, relocation) = {
        let mut st = state.borrow_mut();
        st.reconcile();
        for page in &mut st.pages {
            page.content.ensure_built(ctx.renderer_mut(), env);
        }
        (
            st.selection.clone(),
            st.drag_offset_px.clone(),
            st.show_page_indicator,
            st.page_ids(),
            st.pending_selection.take(),
        )
    };
    if let Some(id) = relocation {
        selection.set(id);
    }

    let selected_id = ctx.renderer_mut().read_signal(&selection);
    let drag_offset_px = ctx.renderer_mut().read_signal(&drag_offset_binding);
    let page_count = page_ids.len();
    let Some(selected_index) = state.borrow().selected_index(selected_id) else {
        return;
    };

    let bounds = ctx.bounds;
    let width = bounds.width().max(1.0);
    let rtl = waterui_layout::layout_direction(env)
        .snapshot()
        .is_right_to_left();
    let dir_sign = if rtl { -1.0 } else { 1.0 };

    let look = ctx.theme().pager_indicator(env);
    let visual_page = sample_visual_page(
        ctx,
        state,
        selected_id,
        selected_index,
        page_count,
        drag_offset_px,
        width,
        dir_sign,
        &look,
    );

    if page_count > 1 {
        register_pager_input(
            ctx,
            state,
            bounds,
            &page_ids,
            selected_index,
            width,
            dir_sign,
            look.metrics().snap_threshold(),
            &selection,
            &drag_offset_binding,
        );
    }

    render_visible_pages(ctx, state, env, bounds, visual_page, width, dir_sign);

    if show_indicator {
        let indicator_rect = indicator_container_rect(bounds, page_count, look.metrics());
        #[cfg(feature = "accessibility")]
        if !ctx.renderer_mut().is_accessibility_hidden(env) {
            register_pager_indicator_accessibility(
                ctx.renderer_mut(),
                Some(indicator_rect),
                &selection,
                &page_ids,
                selected_index,
                env,
            );
        }
        if page_count > 1 {
            draw_and_bind_indicator(
                ctx,
                &look,
                indicator_rect,
                &page_ids,
                selected_index,
                &selection,
                env,
            );
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "computes the live animated page coordinate from current state, drag delta, and theme motion"
)]
fn sample_visual_page<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<PagerRenderState<E>>>,
    selected_id: Id,
    selected_index: usize,
    page_count: usize,
    drag_offset_px: f64,
    width: f64,
    dir_sign: f64,
    look: &PagerIndicatorLook,
) -> f64 {
    let max_page = crate::num_cast::usize_as_f64(page_count.saturating_sub(1));
    let is_dragging = drag_offset_px.abs() > f64::EPSILON;
    let raw_target = if is_dragging {
        let delta_pages = -(drag_offset_px * dir_sign) / width;
        (crate::num_cast::usize_as_f64(selected_index) + delta_pages)
            .clamp(-OVERSCROLL_FRACTION, max_page + OVERSCROLL_FRACTION)
    } else {
        crate::num_cast::usize_as_f64(selected_index)
    };

    let identity_shifted_only = {
        let mut st = state.borrow_mut();
        let shifted = st.last_selected_id == Some(selected_id)
            && st.last_selected_index != Some(selected_index);
        st.last_selected_id = Some(selected_id);
        st.last_selected_index = Some(selected_index);
        shifted
    };

    let animation = if is_dragging || identity_shifted_only {
        Animation::linear(Duration::ZERO)
    } else {
        look.snap_animation().clone()
    };
    let key = crate::animation::AnimationKey::renderer_local_scalar_with_discriminator(
        Rc::as_ptr(state) as usize,
        PAGER_POSITION_ANIM_SLOT,
    );
    let sampled = ctx.renderer_mut().sample_scalar_animation(
        key,
        crate::num_cast::f64_as_f32(raw_target),
        animation,
        FrameRate::FAST,
    );
    f64::from(sampled)
}

#[expect(
    clippy::too_many_arguments,
    reason = "registers horizontal swipe tracking and wheel/trackpad paging targets on the viewport"
)]
fn register_pager_input<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<PagerRenderState<E>>>,
    bounds: Rect,
    page_ids: &[Id],
    selected_index: usize,
    width: f64,
    dir_sign: f64,
    snap_threshold: f32,
    selection: &Binding<Id>,
    drag_offset_binding: &Binding<f64>,
) {
    let press_slot = PressSlot {
        key: InteractionKey::for_rc(state, 0),
        modal: false,
        focus_binding: None,
        escape_action: None,
        slop: PAGER_DRAG_SLOP,
        cancel_distance: f64::INFINITY,
    };
    let track = pager_drag_track(
        page_ids.to_vec(),
        selected_index,
        width,
        dir_sign,
        f64::from(snap_threshold),
        drag_offset_binding.clone(),
        selection.clone(),
    );
    let keyboard_ids = page_ids.to_vec();
    let keyboard_selection = selection.clone();
    ctx.renderer_mut().register_tracked_pointer_target(
        bounds,
        press_slot,
        track,
        move |_renderer, _point, _env| {
            let current = keyboard_ids
                .iter()
                .position(|id| *id == keyboard_selection.snapshot())
                .unwrap_or(0);
            let next = (current + 1) % keyboard_ids.len();
            select_page(&keyboard_selection, keyboard_ids[next])
        },
    );

    let (scroll_handle, scroll_accum_px) = {
        let st = state.borrow();
        (st.scroll_handle.clone(), Rc::clone(&st.scroll_accum_px))
    };
    let wheel_ids = page_ids.to_vec();
    let wheel_selection = selection.clone();
    ctx.renderer_mut().register_scroll_target(
        bounds,
        scroll_handle,
        move |dx, _dy, is_line_delta| {
            if dx.abs() <= f32::EPSILON {
                return false;
            }
            let step_px = if is_line_delta {
                f64::from(dx) * width
            } else {
                f64::from(dx)
            };
            let accum = step_px.mul_add(-dir_sign, scroll_accum_px.get());
            let threshold = width * 0.5;
            if accum.abs() < threshold {
                scroll_accum_px.set(accum);
                return false;
            }
            scroll_accum_px.set(0.0);
            let delta: isize = if accum > 0.0 { 1 } else { -1 };
            let current = wheel_ids
                .iter()
                .position(|id| *id == wheel_selection.snapshot())
                .unwrap_or(0);
            #[expect(
                clippy::cast_possible_wrap,
                clippy::cast_sign_loss,
                reason = "target index is clamped within 0..wheel_ids.len()"
            )]
            let target =
                (current as isize + delta).clamp(0, (wheel_ids.len() - 1) as isize) as usize;
            select_page(&wheel_selection, wheel_ids[target])
        },
    );
}

fn pager_drag_track(
    page_ids: Vec<Id>,
    selected_index: usize,
    width: f64,
    dir_sign: f64,
    snap_threshold: f64,
    drag_offset_px: Binding<f64>,
    selection: Binding<Id>,
) -> TrackAction {
    let start = Cell::new(None::<Point>);
    let last_sample = Cell::new(None::<(f64, crate::time::Instant)>);
    let velocity_x = Cell::new(0.0_f64);
    let dragging = Cell::new(false);
    Rc::new(RefCell::new(move |step: Track| match step {
        Track::Begin(point) => {
            start.set(Some(point));
            last_sample.set(None);
            velocity_x.set(0.0);
            dragging.set(false);
        }
        Track::Move(point, at) => {
            let Some(origin) = start.get() else {
                return;
            };
            let dx = point.x - origin.x;
            let dy = point.y - origin.y;
            if !dragging.get() && dx.abs() > PAGER_DRAG_SLOP && dx.abs() >= dy.abs() {
                dragging.set(true);
            }
            if let Some((prev_x, prev_at)) = last_sample.replace(Some((point.x, at))) {
                let dt = at.saturating_duration_since(prev_at).as_secs_f64();
                if dt > 1e-4 {
                    velocity_x.set((point.x - prev_x) / dt);
                }
            }
            if dragging.get() {
                let max_forward = width * (1.0 + OVERSCROLL_FRACTION);
                drag_offset_px.set(dx.clamp(-max_forward, max_forward));
            }
        }
        Track::Release { .. } => {
            start.set(None);
            last_sample.set(None);
            let vx = velocity_x.replace(0.0);
            if dragging.replace(false) {
                let offset = drag_offset_px.snapshot();
                drag_offset_px.set(0.0);
                let target = pager_snap_index(
                    selected_index,
                    offset * dir_sign,
                    vx * dir_sign,
                    width,
                    snap_threshold,
                    page_ids.len(),
                );
                if let Some(id) = page_ids.get(target).copied() {
                    let _ = select_page(&selection, id);
                }
            }
        }
        Track::Cancel => {
            start.set(None);
            last_sample.set(None);
            velocity_x.set(0.0);
            dragging.set(false);
            if drag_offset_px.snapshot().to_bits() != 0.0_f64.to_bits() {
                drag_offset_px.set(0.0);
            }
        }
    }))
}

/// Computes the page index a drag settles on given horizontal displacement and velocity.
#[must_use]
pub fn pager_snap_index(
    current: usize,
    drag_dx: f64,
    velocity_x: f64,
    page_width: f64,
    snap_threshold: f64,
    count: usize,
) -> usize {
    if count <= 1 || page_width <= 0.0 {
        return 0;
    }
    let fraction = -drag_dx / page_width;
    let step: isize = if fraction >= snap_threshold || velocity_x <= -FLING_VELOCITY_PX_PER_SEC {
        1
    } else if fraction <= -snap_threshold || velocity_x >= FLING_VELOCITY_PX_PER_SEC {
        -1
    } else {
        0
    };
    #[expect(
        clippy::cast_possible_wrap,
        clippy::cast_sign_loss,
        reason = "target index is clamped within 0..count"
    )]
    let target = (current as isize + step).clamp(0, (count - 1) as isize) as usize;
    target
}

fn render_visible_pages<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<PagerRenderState<E>>>,
    env: &Environment,
    bounds: Rect,
    visual_page: f64,
    width: f64,
    dir_sign: f64,
) {
    let clip_key = crate::renderer::mount::ScopeKey {
        role: "pager-clip",
        item: 0,
    };
    let page_proposal = ProposalSize::new(
        Some(crate::num_cast::f64_as_f32(bounds.width())),
        Some(crate::num_cast::f64_as_f32(bounds.height())),
    );
    let page_local = Rect::from_origin_size(Point::ZERO, bounds.size());
    let safe_area = ctx.safe_area_for(bounds);
    ctx.with_scope(clip_key, 1.0, bounds, |ctx| {
        let count = state.borrow().pages.len();
        for index in 0..count {
            let rel = crate::num_cast::usize_as_f64(index) - visual_page;
            if rel.abs() >= 1.0 + 1e-3 {
                continue;
            }
            let x_offset = rel * width * dir_sign;
            let page_ctx = ctx.child(
                Affine::translate((bounds.x0 + x_offset, bounds.y0)),
                page_local,
            );
            let mut st = state.borrow_mut();
            st.pages[index].content.place(
                ctx.renderer_mut(),
                page_ctx,
                env,
                page_proposal,
                page_local,
                safe_area.clone(),
            );
        }
    });
}

fn indicator_container_rect(
    bounds: Rect,
    page_count: usize,
    metrics: PagerIndicatorMetrics,
) -> Rect {
    let dot_size = f64::from(metrics.dot_size());
    let active_width = f64::from(metrics.active_dot_width()).max(dot_size);
    let spacing = f64::from(metrics.dot_spacing());
    let pad_x = f64::from(metrics.padding_x());
    let pad_y = f64::from(metrics.padding_y());
    let bottom_inset = f64::from(metrics.bottom_inset());

    let dots_width = if page_count == 0 {
        0.0
    } else {
        let inactive_count = crate::num_cast::usize_as_f64(page_count.saturating_sub(1));
        inactive_count.mul_add(dot_size + spacing, active_width)
    };
    let width = pad_x.mul_add(2.0, dots_width);
    let height = pad_y.mul_add(2.0, dot_size);
    let x0 = (bounds.width() - width).mul_add(0.5, bounds.x0);
    let y0 = (bounds.y1 - bottom_inset - height).max(bounds.y0);
    Rect::new(x0, y0, x0 + width, y0 + height)
}

fn draw_and_bind_indicator<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    look: &PagerIndicatorLook,
    container: Rect,
    page_ids: &[Id],
    selected_index: usize,
    selection: &Binding<Id>,
    env: &Environment,
) {
    let metrics = look.metrics();
    let active_color = ctx
        .renderer_mut()
        .read_signal(&look.active_color().resolve(env));
    let inactive_color = ctx
        .renderer_mut()
        .read_signal(&look.inactive_color().resolve(env));
    let backdrop_color = look
        .backdrop_color()
        .map(|color| ctx.renderer_mut().read_signal(&color.resolve(env)));

    let dot_size = f64::from(metrics.dot_size());
    let active_width = f64::from(metrics.active_dot_width()).max(dot_size);
    let spacing = f64::from(metrics.dot_spacing());
    let pad_x = f64::from(metrics.padding_x());
    let pad_y = f64::from(metrics.padding_y());

    let mut dot_rects = Vec::with_capacity(page_ids.len());
    let mut cursor_x = container.x0 + pad_x;
    let dot_y0 = container.y0 + pad_y;
    for index in 0..page_ids.len() {
        let w = if index == selected_index {
            active_width
        } else {
            dot_size
        };
        dot_rects.push(Rect::new(cursor_x, dot_y0, cursor_x + w, dot_y0 + dot_size));
        cursor_x += w + spacing;
    }

    ctx.draw_context(|rec| {
        if let Some(bg) = backdrop_color {
            rec.fill(
                RoundedRect::from_rect(container, container.height() * 0.5),
                Paint::Solid(bg),
            );
        }
        for (index, rect) in dot_rects.iter().enumerate() {
            let color = if index == selected_index {
                active_color
            } else {
                inactive_color
            };
            rec.fill(
                RoundedRect::from_rect(*rect, dot_size * 0.5),
                Paint::Solid(color),
            );
        }
    });

    for (index, (dot_rect, &page_id)) in dot_rects.into_iter().zip(page_ids.iter()).enumerate() {
        if index == selected_index {
            continue;
        }
        let target_selection = selection.clone();
        let hit_rect = dot_rect.inflate(spacing * 0.5, pad_y);
        ctx.renderer_mut()
            .register_pointer_click_target(hit_rect, move |_renderer, _point, _env| {
                select_page(&target_selection, page_id)
            });
    }
}

fn select_page(selection: &Binding<Id>, target: Id) -> bool {
    if selection.snapshot() == target {
        return false;
    }
    selection.set(target);
    true
}

#[cfg(feature = "accessibility")]
fn register_pager_indicator_accessibility<E: TextEngine>(
    renderer: &mut SemanticCore<E>,
    bounds: Option<Rect>,
    selection: &Binding<Id>,
    page_ids: &[Id],
    selected_index: usize,
    env: &Environment,
) {
    let mut node = AccessibilityNode::new(AccessibilityNodeRole::Slider);
    node.set_label(String::from("Page indicator"));
    let page_number = selected_index + 1;
    let page_count = page_ids.len();
    node.set_value(format!("Page {page_number} of {page_count}"));
    node.set_numeric_value(crate::num_cast::usize_as_f64(page_number));
    node.set_min_numeric_value(1.0);
    node.set_max_numeric_value(crate::num_cast::usize_as_f64(page_count.max(1)));
    node.set_numeric_value_step(1.0);
    node.add_action(AccessibilityAction::Focus);
    let target = if page_count > 1 {
        node.add_action(AccessibilityAction::Increment);
        node.add_action(AccessibilityAction::Decrement);
        node.add_action(AccessibilityAction::SetValue);
        Some(AccessibilityActionTarget::PagerIndicator {
            selection: selection.clone(),
            pages: page_ids.to_vec(),
        })
    } else {
        None
    };
    match bounds {
        Some(bounds) => {
            let _ = renderer.register_accessibility_node(node, bounds, env, target);
        }
        None => {
            let _ = renderer.register_accessibility_node_semantic(node, env, target);
        }
    }
}

/// Emits a pager's accessibility tree for the semantic walk: the active page's
/// subtree plus the adjustable page indicator node when shown.
#[cfg(feature = "accessibility")]
#[cfg(hydrolysis_cherenkov)]
pub fn emit_pager_accessibility<E: TextEngine>(
    renderer: &mut SemanticCore<E>,
    state: &Rc<RefCell<PagerRenderState<E>>>,
    env: &Environment,
) {
    let (selection, show_indicator, page_ids, relocation) = {
        let mut st = state.borrow_mut();
        st.reconcile();
        st.prebuild_pages(renderer, env);
        (
            st.selection.clone(),
            st.show_page_indicator,
            st.page_ids(),
            st.pending_selection.take(),
        )
    };
    if let Some(id) = relocation {
        selection.set(id);
    }
    let selected_id = renderer.read_signal(&selection);
    let Some(selected_index) = state.borrow().selected_index(selected_id) else {
        return;
    };
    state.borrow_mut().pages[selected_index]
        .content
        .emit_accessibility(renderer, env);
    if show_indicator && !renderer.is_accessibility_hidden(env) {
        register_pager_indicator_accessibility(
            renderer,
            None,
            &selection,
            &page_ids,
            selected_index,
            env,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::pager_snap_index;

    #[test]
    fn snap_index_commits_past_threshold_and_on_fling() {
        assert_eq!(pager_snap_index(0, -140.0, 0.0, 300.0, 0.35, 3), 1);
        assert_eq!(pager_snap_index(0, -80.0, 0.0, 300.0, 0.35, 3), 0);
        assert_eq!(pager_snap_index(0, -20.0, -400.0, 300.0, 0.35, 3), 1);
        assert_eq!(pager_snap_index(2, -200.0, -500.0, 300.0, 0.35, 3), 2);
        assert_eq!(pager_snap_index(1, 140.0, 0.0, 300.0, 0.35, 3), 0);
        assert_eq!(pager_snap_index(0, 200.0, 500.0, 300.0, 0.35, 3), 0);
    }
}
