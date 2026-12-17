//! Standalone reactive tab strip realization for Hydrolysis (water-rs/waterui#1358).
//!
//! Renders a horizontal strip decoupled from any content container:
//! - Optional pinned leading and trailing action views (e.g. a `"+"` button).
//! - Horizontally scrollable tab track between the pinned actions with wheel
//!   scrolling and automatic scroll-to-selected behavior.
//! - Per-tab icon, title, reactive badge, reactive enabled state, and reactive
//!   close affordance (`×`).
//! - Drag-to-reorder with a live insertion indicator when `on_move` is set.
//! - Theme-token driven appearance (no hard-coded colors) and full AccessKit
//!   `TabList` / `Tab` / close `Button` accessibility.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use cherenkov_record::Draw as _;
use kurbo::{Line, Point, Rect, RoundedRect, Stroke, Vec2};
use nami::watcher::BoxWatcherGuard;
use nami::{Binding, Computed, Signal, SignalExt as _};
use waterui_backend_core::navigation::tab::{TabItem, TabMove, TabsLayout};
use waterui_controls::badge::BadgeValue;
use waterui_controls::label::LabelDisplayMode;
use waterui_controls::theme::color::{
    Accent, Border, Foreground, MutedForeground, SelectionContainer, SelectionForeground, Surface,
    SurfaceVariant,
};
use waterui_controls::theme::{ForegroundOverride, install_font_signal};
use waterui_core::Environment;
use waterui_core::id::Id;
use waterui_core::layout::{ProposalSize, Size as LayoutSize, ViewDimensions};
use waterui_core::plugin::Plugin;
use waterui_core::resolve::Resolvable as _;
use waterui_core::views::AnyViewsSnapshot;
use waterui_graphics::color::Color;
use waterui_icon::IconSize;
use waterui_interaction::interaction::InteractionState;
use waterui_layout::scroll::Axis as ScrollAxis;
use waterui_text::font::Body;

#[cfg(feature = "accessibility")]
use accesskit::{
    Action as AccessibilityAction, Node as AccessibilityNode, Role as AccessibilityNodeRole,
};

use crate::num_cast::{f64_as_f32, i32_as_u32};
#[cfg(feature = "accessibility")]
use crate::renderer::AccessibilityActionTarget;
use crate::renderer::{
    Dirty, HeldChild, HydroState, HydrolysisRenderer, InteractionKey, RetainedSubview,
    SemanticCore, Track, TrackAction, WidgetRenderContext,
};
use crate::scroll::ScrollHandle;
use crate::text::TextEngine;
use crate::theme::WidgetTheme;
#[cfg(feature = "accessibility")]
use crate::widgets::util::widget_disabled;

const STRIP_MIN_HEIGHT: f64 = 36.0;
const STRIP_VERTICAL_PADDING: f64 = 4.0;
const STRIP_HORIZONTAL_PADDING: f64 = 6.0;
const ACTION_GAP: f64 = 6.0;
const TAB_GAP: f64 = 4.0;
const TAB_HORIZONTAL_PADDING: f64 = 10.0;
const TAB_MIN_WIDTH: f64 = 72.0;
const TAB_MAX_WIDTH: f64 = 240.0;
const TAB_CORNER_RADIUS: f64 = 6.0;
const TAB_ICON_SIZE: f32 = 14.0;
const TAB_ICON_LABEL_GAP: f64 = 6.0;
const CLOSE_BUTTON_SIZE: f64 = 18.0;
const CLOSE_BUTTON_GAP: f64 = 6.0;
const CLOSE_GLYPH_HALF: f64 = 3.5;
const INDICATOR_WIDTH: f64 = 2.0;
const WHEEL_LINE_STEP: f64 = 32.0;

struct StripTabState<E: TextEngine> {
    tag: Id,
    label: RetainedSubview<E>,
    icon: Option<RetainedSubview<E>>,
    badge: Option<Computed<BadgeValue>>,
    enabled: Computed<bool>,
    closable: Option<Computed<bool>>,
    on_close: Option<Rc<dyn Fn()>>,
}

impl<E: TextEngine> StripTabState<E> {
    fn from_item(tag: Id, item: TabItem<HeldChild<E>>) -> Self {
        let closable = item.closable().cloned();
        let on_close = item.on_close().cloned();
        let (label, icon, _content, badge, enabled, _role) = item.into_parts();
        Self {
            tag,
            label: RetainedSubview::held(label.build()),
            icon: icon.map(|slot| RetainedSubview::held(slot.build())),
            badge,
            enabled,
            closable,
            on_close,
        }
    }

    fn is_closable(&self, renderer: &mut SemanticCore<E>, has_strip_on_close: bool) -> bool {
        if self.on_close.is_none() && !has_strip_on_close {
            return false;
        }
        self.closable
            .as_ref()
            .is_none_or(|sig| renderer.read_signal(sig))
    }

    fn is_closable_snapshot(&self, has_strip_on_close: bool) -> bool {
        if self.on_close.is_none() && !has_strip_on_close {
            return false;
        }
        self.closable.as_ref().is_none_or(Signal::snapshot)
    }
}

#[derive(Clone, Copy)]
struct StripDragState {
    from_index: usize,
    target_index: usize,
}

#[derive(Clone, Copy)]
struct StripTabGeometry {
    tab: Rect,
    select: Rect,
    icon: Option<Rect>,
    label: Rect,
    close: Option<Rect>,
}

struct StripLayoutPlan {
    leading_rect: Option<Rect>,
    trailing_rect: Option<Rect>,
    track_rect: Rect,
    content_width: f64,
    tabs: Vec<StripTabGeometry>,
}

/// Retained render state for a standalone [`TabStrip`](waterui_backend_core::navigation::TabStrip).
pub struct TabStripRenderState<E: TextEngine> {
    selection: Binding<Id>,
    tabs: Vec<StripTabState<E>>,
    snapshot: Rc<RefCell<AnyViewsSnapshot<TabItem<HeldChild<E>>>>>,
    pending_selection: Cell<Option<Id>>,
    tabs_dirty: Rc<Cell<bool>>,
    leading: Option<RetainedSubview<E>>,
    trailing: Option<RetainedSubview<E>>,
    on_close: Option<Rc<dyn Fn(Id)>>,
    on_move: Option<Rc<dyn Fn(TabMove<Id>)>>,
    icon_size: Binding<f32>,
    scroll_offset: Rc<Cell<f64>>,
    scroll_handle: ScrollHandle,
    last_selected: Cell<Option<Id>>,
    drag_state: Rc<RefCell<Option<StripDragState>>>,
    owner_cell: std::rc::Weak<crate::renderer::NodeCell<E>>,
    _watch: BoxWatcherGuard,
}

impl<E: TextEngine> TabStripRenderState<E> {
    pub(crate) fn from_layout(
        layout: TabsLayout<HeldChild<E>>,
        renderer: &SemanticCore<E>,
    ) -> Self {
        let (selection, tabs, leading, trailing, on_close, on_move) = layout.into_strip_parts();
        let snapshot = Rc::new(RefCell::new(tabs.snapshot()));
        let tabs_dirty = Rc::new(Cell::new(true));
        let owner_cell = Rc::downgrade(
            &renderer
                .reader_cell()
                .unwrap_or_else(|| Rc::clone(renderer.root_cell())),
        );
        let watch = {
            let snapshot = Rc::clone(&snapshot);
            let tabs_dirty = Rc::clone(&tabs_dirty);
            let cell = owner_cell.clone();
            tabs.watch(.., move |ctx, _change| {
                tabs_dirty.set(true);
                *snapshot.borrow_mut() = ctx.into_value();
                if let Some(cell) = cell.upgrade() {
                    cell.mark(Dirty::STRUCTURE);
                }
            })
        };
        let mut state = Self {
            selection,
            tabs: Vec::new(),
            snapshot,
            pending_selection: Cell::new(None),
            tabs_dirty,
            leading: leading.map(RetainedSubview::held),
            trailing: trailing.map(RetainedSubview::held),
            on_close,
            on_move,
            icon_size: Binding::container(TAB_ICON_SIZE),
            scroll_offset: Rc::new(Cell::new(0.0)),
            scroll_handle: ScrollHandle::new(ScrollAxis::Horizontal, 0.0, 0.0, 0.0, 0.0, None),
            last_selected: Cell::new(None),
            drag_state: Rc::new(RefCell::new(None)),
            owner_cell,
            _watch: watch,
        };
        state.reconcile();
        state.flush_pending_selection();
        state
    }

    pub(crate) fn reconcile(&mut self) {
        if !self.tabs_dirty.replace(false) {
            return;
        }
        let snapshot = self.snapshot.borrow().clone();
        let current_selection = self
            .pending_selection
            .get()
            .unwrap_or_else(|| self.selection.snapshot());
        let old_selected_index = self
            .tabs
            .iter()
            .position(|tab| tab.tag == current_selection);

        let mut existing: Vec<Option<StripTabState<E>>> = core::mem::take(&mut self.tabs)
            .into_iter()
            .map(Some)
            .collect();
        let mut next = Vec::with_capacity(snapshot.len());
        for index in snapshot.range() {
            let Some(id) = snapshot.get_id(index) else {
                continue;
            };
            if let Some(slot) = existing
                .iter_mut()
                .find(|slot| slot.as_ref().is_some_and(|tab| tab.tag == id))
                && let Some(retained) = slot.take()
            {
                next.push(retained);
                continue;
            }
            if let Some(item) = snapshot.get_view(index) {
                next.push(StripTabState::from_item(id, item));
            }
        }
        self.tabs = next;

        if !self.tabs.is_empty() && !self.tabs.iter().any(|tab| tab.tag == current_selection) {
            let fallback = old_selected_index.map_or(0, |index| index.min(self.tabs.len() - 1));
            self.pending_selection.set(Some(self.tabs[fallback].tag));
        }
    }

    pub(crate) fn flush_pending_selection(&self) {
        if let Some(id) = self.pending_selection.take() {
            self.selection.set(id);
        }
    }

    pub(crate) fn prebuild_actions(&mut self, renderer: &mut SemanticCore<E>, env: &Environment) {
        self.reconcile();
        if let Some(leading) = &mut self.leading {
            leading.ensure_built(renderer, env);
        }
        if let Some(trailing) = &mut self.trailing {
            trailing.ensure_built(renderer, env);
        }
    }

    pub(crate) fn prepare_strip(
        &mut self,
        renderer: &mut HydrolysisRenderer<E>,
        env: &Environment,
    ) {
        self.reconcile();
        self.ensure_subviews_built(renderer, env);
        if let Some(leading) = &mut self.leading {
            leading.prepare_for_measure(renderer);
        }
        if let Some(trailing) = &mut self.trailing {
            trailing.prepare_for_measure(renderer);
        }
        for tab in &mut self.tabs {
            tab.label.prepare_for_measure(renderer);
            if let Some(icon) = &mut tab.icon {
                icon.prepare_for_measure(renderer);
            }
        }
    }

    fn ensure_subviews_built(&mut self, renderer: &mut SemanticCore<E>, env: &Environment) {
        if let Some(leading) = &mut self.leading {
            leading.ensure_built(renderer, env);
        }
        if let Some(trailing) = &mut self.trailing {
            trailing.ensure_built(renderer, env);
        }
        for tab in &mut self.tabs {
            let item_env = strip_tab_reactive_env(tab.tag, &self.selection, env);
            let label_env = strip_label_env(&item_env);
            let icon_env = strip_icon_env(&item_env, &self.icon_size);
            tab.label.ensure_built(renderer, &label_env);
            if let Some(icon) = &mut tab.icon {
                icon.ensure_built(renderer, &icon_env);
            }
        }
    }

    fn selected_index(&self, selected_id: Id) -> Option<usize> {
        let selected_id = self.pending_selection.get().unwrap_or(selected_id);
        self.tabs.iter().position(|tab| tab.tag == selected_id)
    }

    fn mark_paint_dirty(&self) {
        if let Some(cell) = self.owner_cell.upgrade() {
            cell.mark(Dirty::PAINT);
        }
    }

    fn badge_texts(
        &self,
        renderer: &mut SemanticCore<E>,
        env: &Environment,
    ) -> Vec<Option<String>> {
        self.tabs
            .iter()
            .map(|tab| {
                tab.badge
                    .as_ref()
                    .and_then(|signal| badge_text(&renderer.read_signal(signal), env))
            })
            .collect()
    }
}

fn badge_text(value: &BadgeValue, env: &Environment) -> Option<String> {
    match value {
        BadgeValue::Hidden | BadgeValue::Count(0) => None,
        BadgeValue::Dot => Some(String::from("new")),
        BadgeValue::Count(count) => Some(count.to_string()),
        BadgeValue::Text(text) => {
            let plain = text
                .resolve(env)
                .content()
                .snapshot()
                .to_plain()
                .to_string();
            (!plain.is_empty()).then_some(plain)
        }
    }
}

fn strip_tab_reactive_env(tag: Id, selection: &Binding<Id>, env: &Environment) -> Environment {
    let selected_color = Color::new(SelectionForeground);
    let unselected_color = Color::new(MutedForeground);
    let is_selected = selection.clone().map(move |id| id == tag).distinct();
    let fg = is_selected.map(move |selected| {
        if selected {
            selected_color.clone()
        } else {
            unselected_color.clone()
        }
    });
    let mut env = env.clone();
    ForegroundOverride::new(Color::from_signal(fg)).install(&mut env);
    env
}

fn strip_tab_paint_env(env: &Environment, selected: bool) -> Environment {
    let mut env = env.clone();
    let color = if selected {
        Color::new(SelectionForeground)
    } else {
        Color::new(MutedForeground)
    };
    ForegroundOverride::new(color).install(&mut env);
    env
}

fn strip_label_env(env: &Environment) -> Environment {
    let mut env = env.clone();
    env.insert(LabelDisplayMode::TitleOnly);
    let font = Computed::constant(Body.resolve(&env).snapshot());
    install_font_signal::<Body>(&mut env, font);
    env
}

fn strip_icon_env(env: &Environment, icon_size: &Binding<f32>) -> Environment {
    let mut env = env.clone();
    env.insert(IconSize::new(icon_size.clone()));
    env
}

fn resolve_token(
    renderer: &mut SemanticCore<impl TextEngine>,
    token: &impl waterui_core::resolve::Resolvable<Resolved = waterui_graphics::color::WorkingColor>,
    env: &Environment,
) -> waterui_graphics::color::WorkingColor {
    let signal = token.resolve(env).computed();
    renderer.read_signal(&signal)
}

fn measure_tab_natural_width(
    label_size: LayoutSize,
    icon_size: Option<LayoutSize>,
    closable: bool,
) -> f64 {
    let mut width = TAB_HORIZONTAL_PADDING.mul_add(2.0, f64::from(label_size.width));
    if let Some(icon) = icon_size {
        width += f64::from(icon.width) + TAB_ICON_LABEL_GAP;
    }
    if closable {
        width += CLOSE_BUTTON_GAP + CLOSE_BUTTON_SIZE;
    }
    width.clamp(TAB_MIN_WIDTH, TAB_MAX_WIDTH)
}

/// Measures a standalone [`TabStripRenderState`]: its natural width is the sum
/// of leading actions, all tabs, and trailing actions, while its height stays
/// compact to the strip itself (never filling the parent vertically).
pub fn measure_tab_strip_node<E: TextEngine>(
    state: &TabStripRenderState<E>,
    proposal: ProposalSize,
    hydro: &mut HydroState<E>,
    env: &Environment,
    theme: &Rc<dyn WidgetTheme>,
) -> ViewDimensions {
    let label_env = strip_label_env(env);
    let icon_env = strip_icon_env(env, &state.icon_size);
    let has_strip_close = state.on_close.is_some();

    let mut total_width = STRIP_HORIZONTAL_PADDING * 2.0;
    let mut max_height = STRIP_MIN_HEIGHT;

    if let Some(leading) = &state.leading {
        let size = leading.measure_built(hydro, env, theme);
        total_width += f64::from(size.width) + ACTION_GAP;
        max_height = max_height.max(STRIP_VERTICAL_PADDING.mul_add(2.0, f64::from(size.height)));
    }

    if !state.tabs.is_empty() {
        for (index, tab) in state.tabs.iter().enumerate() {
            if index > 0 {
                total_width += TAB_GAP;
            }
            let label_size = tab.label.measure_built(hydro, &label_env, theme);
            let icon_size = tab
                .icon
                .as_ref()
                .map(|icon| icon.measure_built(hydro, &icon_env, theme));
            let closable = tab.is_closable_snapshot(has_strip_close);
            total_width += measure_tab_natural_width(label_size, icon_size, closable);
            let content_h = f64::from(label_size.height)
                .max(icon_size.map_or(0.0, |s| f64::from(s.height)))
                .max(CLOSE_BUTTON_SIZE);
            let item_h = STRIP_VERTICAL_PADDING.mul_add(4.0, content_h);
            max_height = max_height.max(item_h);
        }
    }

    if let Some(trailing) = &state.trailing {
        let size = trailing.measure_built(hydro, env, theme);
        total_width += ACTION_GAP + f64::from(size.width);
        max_height = max_height.max(STRIP_VERTICAL_PADDING.mul_add(2.0, f64::from(size.height)));
    }

    ViewDimensions::new(LayoutSize::new(
        proposal.width.unwrap_or_else(|| f64_as_f32(total_width)),
        f64_as_f32(max_height),
    ))
}

fn layout_tab_geometry(
    cursor: f64,
    inner_y0: f64,
    inner_y1: f64,
    width: f64,
    label_size: LayoutSize,
    icon_size: Option<LayoutSize>,
    closable: bool,
) -> StripTabGeometry {
    let tab = Rect::new(cursor, inner_y0, cursor + width, inner_y1);
    let close = closable.then(|| {
        let cx1 = TAB_HORIZONTAL_PADDING.mul_add(-0.5, tab.x1);
        let cx0 = (cx1 - CLOSE_BUTTON_SIZE).max(tab.x0);
        let cy0 = (tab.height() - CLOSE_BUTTON_SIZE)
            .max(0.0)
            .mul_add(0.5, tab.y0);
        Rect::new(cx0, cy0, cx1, cy0 + CLOSE_BUTTON_SIZE)
    });
    let select_x1 = close.map_or(tab.x1, |r| (r.x0 - 2.0).max(tab.x0));
    let select = Rect::new(tab.x0, tab.y0, select_x1, tab.y1);

    let mut content_x = tab.x0 + TAB_HORIZONTAL_PADDING;
    let content_x1 = close.map_or(tab.x1 - TAB_HORIZONTAL_PADDING, |r| {
        (r.x0 - CLOSE_BUTTON_GAP).max(content_x)
    });

    let icon = icon_size.map(|size| {
        let iw = f64::from(size.width).min((content_x1 - content_x).max(0.0));
        let ih = f64::from(size.height).min(tab.height());
        let iy0 = (tab.height() - ih).mul_add(0.5, tab.y0);
        let rect = Rect::new(content_x, iy0, content_x + iw, iy0 + ih);
        content_x = (content_x + iw + TAB_ICON_LABEL_GAP).min(content_x1);
        rect
    });

    let lw = f64::from(label_size.width).min((content_x1 - content_x).max(0.0));
    let lh = f64::from(label_size.height).min(tab.height());
    let ly0 = (tab.height() - lh).mul_add(0.5, tab.y0);
    let label = Rect::new(content_x, ly0, content_x + lw, ly0 + lh);

    StripTabGeometry {
        tab,
        select,
        icon,
        label,
        close,
    }
}

fn plan_strip_layout<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &TabStripRenderState<E>,
    env: &Environment,
    selected_index: Option<usize>,
    selected_changed: bool,
    closable_flags: &[bool],
) -> StripLayoutPlan {
    let bounds = ctx.bounds;
    let theme = ctx.theme();
    let label_env = strip_label_env(env);
    let icon_env = strip_icon_env(env, &state.icon_size);

    let mut track_x0 = bounds.x0 + STRIP_HORIZONTAL_PADDING;
    let mut track_x1 = bounds.x1 - STRIP_HORIZONTAL_PADDING;
    let inner_y0 = bounds.y0 + STRIP_VERTICAL_PADDING;
    let inner_y1 = (bounds.y1 - STRIP_VERTICAL_PADDING).max(inner_y0);
    let inner_h = inner_y1 - inner_y0;

    let leading_rect = state.leading.as_ref().map(|leading| {
        let size = leading.measure_built(ctx.state_mut(), env, &theme);
        let w = f64::from(size.width).min((track_x1 - track_x0).max(0.0));
        let h = f64::from(size.height).min(inner_h);
        let y0 = (inner_h - h).mul_add(0.5, inner_y0);
        let rect = Rect::new(track_x0, y0, track_x0 + w, y0 + h);
        track_x0 = (track_x0 + w + ACTION_GAP).min(track_x1);
        rect
    });

    let trailing_rect = state.trailing.as_ref().map(|trailing| {
        let size = trailing.measure_built(ctx.state_mut(), env, &theme);
        let w = f64::from(size.width).min((track_x1 - track_x0).max(0.0));
        let h = f64::from(size.height).min(inner_h);
        let y0 = (inner_h - h).mul_add(0.5, inner_y0);
        let x0 = (track_x1 - w).max(track_x0);
        let rect = Rect::new(x0, y0, x0 + w, y0 + h);
        track_x1 = (x0 - ACTION_GAP).max(track_x0);
        rect
    });

    let track_rect = Rect::new(track_x0, inner_y0, track_x1.max(track_x0), inner_y1);

    let mut measured = Vec::with_capacity(state.tabs.len());
    let mut content_width = 0.0;
    for (index, tab) in state.tabs.iter().enumerate() {
        if index > 0 {
            content_width += TAB_GAP;
        }
        let label_size = tab.label.measure_built(ctx.state_mut(), &label_env, &theme);
        let icon_size = tab
            .icon
            .as_ref()
            .map(|icon| icon.measure_built(ctx.state_mut(), &icon_env, &theme));
        let closable = closable_flags.get(index).copied().unwrap_or(false);
        let width = measure_tab_natural_width(label_size, icon_size, closable);
        measured.push((width, label_size, icon_size, closable));
        content_width += width;
    }

    let max_scroll = (content_width - track_rect.width()).max(0.0);
    let mut scroll_offset = state.scroll_offset.get().clamp(0.0, max_scroll);

    if selected_changed && let Some(sel_idx) = selected_index {
        let mut cursor = 0.0;
        for (i, (w, _, _, _)) in measured.iter().enumerate() {
            if i == sel_idx {
                let tab_left = cursor;
                let tab_right = cursor + *w;
                if tab_left < scroll_offset {
                    scroll_offset = tab_left;
                } else if tab_right > scroll_offset + track_rect.width() {
                    scroll_offset = (tab_right - track_rect.width()).clamp(0.0, max_scroll);
                }
                break;
            }
            cursor += *w + TAB_GAP;
        }
    }
    state.scroll_offset.set(scroll_offset);

    let mut tabs = Vec::with_capacity(measured.len());
    let mut cursor = track_rect.x0 - scroll_offset;
    for (width, label_size, icon_size, closable) in measured {
        tabs.push(layout_tab_geometry(
            cursor, inner_y0, inner_y1, width, label_size, icon_size, closable,
        ));
        cursor += width + TAB_GAP;
    }

    StripLayoutPlan {
        leading_rect,
        trailing_rect,
        track_rect,
        content_width,
        tabs,
    }
}

/// Renders a standalone [`TabStripRenderState`]: chrome background, pinned
/// leading/trailing actions, clipped scrollable tab track, per-tab close
/// affordances, drag-to-reorder indicator, and accessibility tree.
#[allow(clippy::too_many_lines)]
pub fn render_tab_strip_node<E: TextEngine>(
    ctx: &mut WidgetRenderContext<'_, E>,
    state: &Rc<RefCell<TabStripRenderState<E>>>,
    env: &Environment,
) {
    let (selection, relocation) = {
        let mut st = state.borrow_mut();
        st.reconcile();
        st.ensure_subviews_built(ctx.renderer_mut(), env);
        (st.selection.clone(), st.pending_selection.take())
    };
    if let Some(id) = relocation {
        selection.set(id);
    }

    let selected_id = ctx.renderer_mut().read_signal(&selection);
    let selected_changed =
        state.borrow().last_selected.replace(Some(selected_id)) != Some(selected_id);
    let selected_index = state.borrow().selected_index(selected_id);
    let has_strip_close = state.borrow().on_close.is_some();

    let (tags, enabled_flags, closable_flags, badges) = {
        let st = state.borrow();
        let tags: Vec<Id> = st.tabs.iter().map(|tab| tab.tag).collect();
        let enabled_flags: Vec<bool> = st
            .tabs
            .iter()
            .map(|tab| ctx.renderer_mut().read_signal(&tab.enabled))
            .collect();
        let closable_flags: Vec<bool> = st
            .tabs
            .iter()
            .map(|tab| tab.is_closable(ctx.renderer_mut(), has_strip_close))
            .collect();
        let badges: Vec<BadgeValue> = st
            .tabs
            .iter()
            .map(|tab| {
                tab.badge
                    .as_ref()
                    .map_or(BadgeValue::Hidden, |b| ctx.renderer_mut().read_signal(b))
            })
            .collect();
        (tags, enabled_flags, closable_flags, badges)
    };

    let plan = {
        let st = state.borrow();
        plan_strip_layout(
            ctx,
            &st,
            env,
            selected_index,
            selected_changed,
            &closable_flags,
        )
    };

    // Paint strip surface and bottom separator from theme tokens.
    let strip_bg = resolve_token(ctx.renderer_mut(), &SurfaceVariant, env);
    let border_color = resolve_token(ctx.renderer_mut(), &Border, env);
    let selected_bg = resolve_token(ctx.renderer_mut(), &Surface, env);
    let hover_bg = resolve_token(ctx.renderer_mut(), &SelectionContainer, env);
    let close_fg = resolve_token(ctx.renderer_mut(), &MutedForeground, env);
    let selected_close_fg = resolve_token(ctx.renderer_mut(), &Foreground, env);
    let accent_color = resolve_token(ctx.renderer_mut(), &Accent, env);

    let bounds = ctx.bounds;
    ctx.draw_context(|draw| {
        draw.fill(bounds, strip_bg);
        let separator = Rect::new(
            bounds.x0,
            (bounds.y1 - 1.0).max(bounds.y0),
            bounds.x1,
            bounds.y1,
        );
        draw.fill(separator, border_color);
    });

    // Place pinned leading actions.
    if let Some(leading_rect) = plan.leading_rect {
        let render_ctx = ctx.render_context();
        let mut st = state.borrow_mut();
        if let Some(leading) = &mut st.leading {
            let area = ctx.safe_area_for(leading_rect);
            leading.place(
                ctx.renderer_mut(),
                render_ctx,
                env,
                ProposalSize::new(
                    Some(f64_as_f32(leading_rect.width())),
                    Some(f64_as_f32(leading_rect.height())),
                ),
                leading_rect,
                area,
            );
        }
    }

    // Register horizontal wheel scroll target over the tab track when overflowing.
    let max_scroll = (plan.content_width - plan.track_rect.width()).max(0.0);
    if max_scroll > 0.0 {
        let (scroll_handle, scroll_offset, owner_cell) = {
            let st = state.borrow();
            (
                st.scroll_handle.clone(),
                Rc::clone(&st.scroll_offset),
                st.owner_cell.clone(),
            )
        };
        ctx.renderer_mut().register_scroll_target(
            plan.track_rect,
            scroll_handle,
            move |dx, dy, is_line| {
                let raw = if dx.abs() > f32::EPSILON { dx } else { dy };
                if raw.abs() <= f32::EPSILON {
                    return false;
                }
                let step = if is_line {
                    f64::from(raw) * WHEEL_LINE_STEP
                } else {
                    f64::from(raw)
                };
                let prev = scroll_offset.get();
                let next = (prev - step).clamp(0.0, max_scroll);
                if (next - prev).abs() <= f64::EPSILON {
                    return false;
                }
                scroll_offset.set(next);
                if let Some(cell) = owner_cell.upgrade() {
                    cell.mark(Dirty::PAINT);
                }
                true
            },
        );
    }

    // Emit accessibility for the tab list (tabs + per-tab close buttons) in rendered space.
    #[cfg(feature = "accessibility")]
    if !ctx.renderer_mut().is_accessibility_hidden(env) {
        emit_strip_tab_list_a11y(
            ctx.renderer_mut(),
            state,
            Some((plan.track_rect, &plan.tabs)),
            &selection,
            selected_index,
            &closable_flags,
            env,
        );
    }

    // Paint and register interactive targets inside the clipped tab track.
    let all_tab_rects: Vec<Rect> = plan.tabs.iter().map(|g| g.tab).collect();
    let on_move = state.borrow().on_move.clone();
    let drag_state = Rc::clone(&state.borrow().drag_state);
    let strip_on_close = state.borrow().on_close.clone();

    ctx.with_scope(
        crate::renderer::mount::ScopeKey {
            role: "tab_strip_track",
            item: 0,
        },
        1.0,
        plan.track_rect,
        |ctx| {
            for (index, geom) in plan.tabs.iter().enumerate() {
                // Skip tabs completely outside the visible horizontal viewport.
                if geom.tab.x1 < plan.track_rect.x0 || geom.tab.x0 > plan.track_rect.x1 {
                    continue;
                }
                let tab_id = tags[index];
                let is_selected = Some(index) == selected_index;
                let enabled = enabled_flags[index];
                let tab_key = InteractionKey::for_rc(state, i32_as_u32(i32::from(tab_id)) as usize);
                let (flags, press_slot, _) =
                    ctx.renderer_mut()
                        .bind_interaction_target(tab_key, geom.select, env);

                let tab_shape = RoundedRect::from_rect(geom.tab, TAB_CORNER_RADIUS);
                if is_selected {
                    ctx.draw_context(|draw| {
                        draw.fill(tab_shape, selected_bg);
                        draw.stroke(tab_shape, Stroke::new(1.0), border_color);
                        let indicator = Rect::new(
                            geom.tab.x0 + TAB_CORNER_RADIUS,
                            (geom.tab.y1 - INDICATOR_WIDTH).max(geom.tab.y0),
                            geom.tab.x1 - TAB_CORNER_RADIUS,
                            geom.tab.y1,
                        );
                        if indicator.width() > 0.0 {
                            draw.fill(indicator, accent_color);
                        }
                    });
                } else if flags.intersects(InteractionState::HOVERED | InteractionState::PRESSED) {
                    ctx.draw_context(|draw| {
                        draw.fill(tab_shape, hover_bg);
                    });
                }

                if enabled {
                    let selection_binding = selection.clone();
                    if let Some(on_move) = &on_move {
                        let track = strip_tab_reorder_track(
                            Rc::clone(state),
                            Rc::clone(&drag_state),
                            index,
                            tags.clone(),
                            all_tab_rects.clone(),
                            selection_binding.clone(),
                            Rc::clone(on_move),
                            press_slot.slop,
                        );
                        ctx.renderer_mut().register_tracked_pointer_target(
                            geom.select,
                            press_slot,
                            track,
                            move |_renderer, _point, _env| {
                                if selection_binding.snapshot() != tab_id {
                                    selection_binding.set(tab_id);
                                }
                                true
                            },
                        );
                    } else {
                        ctx.renderer_mut().register_interactive_pointer_target(
                            geom.select,
                            press_slot,
                            move |_renderer, _point, _env| {
                                if selection_binding.snapshot() != tab_id {
                                    selection_binding.set(tab_id);
                                }
                                true
                            },
                        );
                    }
                }

                // Place icon + label suppressed from emitting duplicate a11y nodes.
                #[cfg(feature = "accessibility")]
                ctx.renderer_mut().push_accessibility_suppression();
                let render_ctx = ctx.render_context();
                let item_env = strip_tab_paint_env(env, is_selected);
                let item_label_env = strip_label_env(&item_env);
                let mut st = state.borrow_mut();
                let item_icon_env = strip_icon_env(&item_env, &st.icon_size);
                if let (Some(icon), Some(icon_rect)) = (&mut st.tabs[index].icon, geom.icon) {
                    let area = ctx.safe_area_for(icon_rect);
                    icon.place(
                        ctx.renderer_mut(),
                        render_ctx,
                        &item_icon_env,
                        ProposalSize::UNSPECIFIED,
                        icon_rect,
                        area,
                    );
                }
                if geom.label.width() > 0.0 && geom.label.height() > 0.0 {
                    let area = ctx.safe_area_for(geom.label);
                    st.tabs[index].label.place(
                        ctx.renderer_mut(),
                        render_ctx,
                        &item_label_env,
                        ProposalSize::UNSPECIFIED,
                        geom.label,
                        area,
                    );
                }
                drop(st);
                if !badges[index].is_hidden() {
                    let anchor = geom.icon.unwrap_or(geom.label);
                    crate::widgets::layout::badge::draw_badge_indicator(
                        ctx,
                        anchor,
                        &badges[index],
                        env,
                    );
                }
                #[cfg(feature = "accessibility")]
                ctx.renderer_mut().pop_accessibility_suppression();

                // Paint & wire close button (`×`) when closable.
                if let Some(close_rect) = geom.close {
                    let close_slot = (i32_as_u32(i32::from(tab_id)) as usize) ^ 0x434c_4f53;
                    let close_key = InteractionKey::for_rc(state, close_slot);
                    let (close_flags, _, _) = ctx
                        .renderer_mut()
                        .bind_interaction_target(close_key, close_rect, env);
                    let cx = f64::midpoint(close_rect.x0, close_rect.x1);
                    let cy = f64::midpoint(close_rect.y0, close_rect.y1);
                    let glyph_color =
                        if is_selected || close_flags.contains(InteractionState::HOVERED) {
                            selected_close_fg
                        } else {
                            close_fg
                        };
                    ctx.draw_context(|draw| {
                        if close_flags
                            .intersects(InteractionState::HOVERED | InteractionState::PRESSED)
                        {
                            draw.fill(
                                RoundedRect::from_rect(close_rect, close_rect.height() * 0.5),
                                hover_bg,
                            );
                        }
                        draw.stroke(
                            Line::new(
                                Point::new(cx - CLOSE_GLYPH_HALF, cy - CLOSE_GLYPH_HALF),
                                Point::new(cx + CLOSE_GLYPH_HALF, cy + CLOSE_GLYPH_HALF),
                            ),
                            Stroke::new(1.5),
                            glyph_color,
                        );
                        draw.stroke(
                            Line::new(
                                Point::new(cx + CLOSE_GLYPH_HALF, cy - CLOSE_GLYPH_HALF),
                                Point::new(cx - CLOSE_GLYPH_HALF, cy + CLOSE_GLYPH_HALF),
                            ),
                            Stroke::new(1.5),
                            glyph_color,
                        );
                    });

                    let item_on_close = state.borrow().tabs[index].on_close.clone();
                    let strip_close = strip_on_close.clone();
                    ctx.renderer_mut()
                        .register_pointer_click_target(close_rect, move |_, _, _| {
                            if let Some(cb) = &item_on_close {
                                cb();
                            } else if let Some(cb) = &strip_close {
                                cb(tab_id);
                            }
                            true
                        });
                }
            }

            // Draw live insertion indicator during drag-to-reorder.
            if let Some(drag) = *drag_state.borrow()
                && drag.target_index != drag.from_index
                && let Some(target_rect) = all_tab_rects.get(drag.target_index)
            {
                let x = if drag.target_index < drag.from_index {
                    TAB_GAP.mul_add(-0.5, target_rect.x0)
                } else {
                    TAB_GAP.mul_add(0.5, target_rect.x1)
                };
                let bar = Rect::new(
                    INDICATOR_WIDTH.mul_add(-0.5, x),
                    plan.track_rect.y0 + 2.0,
                    INDICATOR_WIDTH.mul_add(0.5, x),
                    plan.track_rect.y1 - 2.0,
                );
                ctx.draw_context(|draw| {
                    draw.fill(bar, accent_color);
                });
            }
        },
    );

    // Place pinned trailing actions.
    if let Some(trailing_rect) = plan.trailing_rect {
        let render_ctx = ctx.render_context();
        let mut st = state.borrow_mut();
        if let Some(trailing) = &mut st.trailing {
            let area = ctx.safe_area_for(trailing_rect);
            trailing.place(
                ctx.renderer_mut(),
                render_ctx,
                env,
                ProposalSize::new(
                    Some(f64_as_f32(trailing_rect.width())),
                    Some(f64_as_f32(trailing_rect.height())),
                ),
                trailing_rect,
                area,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn strip_tab_reorder_track<E: TextEngine>(
    state: Rc<RefCell<TabStripRenderState<E>>>,
    drag_state: Rc<RefCell<Option<StripDragState>>>,
    from_index: usize,
    tags: Vec<Id>,
    tab_rects: Vec<Rect>,
    selection: Binding<Id>,
    on_move: Rc<dyn Fn(TabMove<Id>)>,
    slop: f64,
) -> TrackAction {
    let start = Cell::new(None::<Point>);
    let dragging = Cell::new(false);
    let tab_id = tags[from_index];
    Rc::new(RefCell::new(move |step: Track| match step {
        Track::Begin(point) => {
            start.set(Some(point));
            dragging.set(false);
        }
        Track::Move(point, _at) => {
            let Some(origin) = start.get() else {
                return;
            };
            let delta = Vec2::new(point.x - origin.x, point.y - origin.y);
            if !dragging.get() && delta.x.abs() > slop {
                dragging.set(true);
            }
            if dragging.get() {
                let target_index = compute_reorder_target(&tab_rects, from_index, point.x);
                let prev = *drag_state.borrow();
                let next = StripDragState {
                    from_index,
                    target_index,
                };
                if prev.is_none_or(|p| p.target_index != next.target_index) {
                    *drag_state.borrow_mut() = Some(next);
                    state.borrow().mark_paint_dirty();
                }
            }
        }
        Track::Release { within_reach, .. } => {
            start.set(None);
            if dragging.replace(false) {
                let finished = drag_state.borrow_mut().take();
                state.borrow().mark_paint_dirty();
                if let Some(drag) = finished
                    && drag.target_index != drag.from_index
                    && let Some(&target_id) = tags.get(drag.target_index)
                {
                    on_move(TabMove::new(
                        tab_id,
                        target_id,
                        drag.from_index,
                        drag.target_index,
                    ));
                }
            } else if within_reach && selection.snapshot() != tab_id {
                selection.set(tab_id);
            }
        }
        Track::Cancel => {
            start.set(None);
            if dragging.replace(false) {
                *drag_state.borrow_mut() = None;
                state.borrow().mark_paint_dirty();
            }
        }
    }))
}

/// Computes the post-removal destination slot index when dragging `from_index`
/// to horizontal coordinate `pointer_x`.
pub fn compute_reorder_target(tab_rects: &[Rect], from_index: usize, pointer_x: f64) -> usize {
    let mut target = 0usize;
    for (index, rect) in tab_rects.iter().enumerate() {
        if index == from_index {
            continue;
        }
        let midpoint = f64::midpoint(rect.x0, rect.x1);
        if pointer_x >= midpoint {
            target += 1;
        }
    }
    target.min(tab_rects.len().saturating_sub(1))
}

#[cfg(feature = "accessibility")]
#[allow(clippy::too_many_lines)]
fn emit_strip_tab_list_a11y<E: TextEngine>(
    renderer: &mut SemanticCore<E>,
    owner: &Rc<RefCell<TabStripRenderState<E>>>,
    rendered_geometry: Option<(Rect, &[StripTabGeometry])>,
    selection: &Binding<Id>,
    selected_index: Option<usize>,
    closable_flags: &[bool],
    env: &Environment,
) {
    let disabled = renderer.read_signal(&widget_disabled(env));
    let mut tab_list = AccessibilityNode::new(SemanticCore::<E>::resolve_accessibility_role(
        env,
        AccessibilityNodeRole::TabList,
    ));
    if let Some(label) = renderer.resolve_accessibility_label(env, None) {
        tab_list.set_label(label);
    }

    let (entries, strip_on_close) = {
        let st = owner.borrow();
        let badges = st.badge_texts(renderer, env);
        let entries: Vec<_> = st
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| {
                let label = tab.label.accessibility_label(renderer);
                (
                    tab.tag,
                    InteractionKey::for_rc(owner, i32_as_u32(i32::from(tab.tag)) as usize),
                    label,
                    Some(index) == selected_index,
                    badges[index].clone(),
                    closable_flags.get(index).copied().unwrap_or(false),
                    tab.on_close.clone(),
                )
            })
            .collect();
        (entries, st.on_close.clone())
    };

    for (index, (tag, key, default_label, is_selected, badge, closable, item_on_close)) in
        entries.into_iter().enumerate()
    {
        let mut tab_node = AccessibilityNode::new(SemanticCore::<E>::resolve_accessibility_role(
            env,
            AccessibilityNodeRole::Tab,
        ));
        let resolved_label = renderer.resolve_accessibility_label(env, default_label);
        if let Some(label) = &resolved_label {
            tab_node.set_label(label.clone());
        }
        tab_node.set_selected(is_selected);
        if let Some(badge) = badge {
            tab_node.set_value(badge);
        }
        tab_node.add_action(AccessibilityAction::Focus);
        if disabled {
            tab_node.set_disabled();
        } else {
            tab_node.add_action(AccessibilityAction::Click);
        }
        let tab_a11y_key = i64::from(i32::from(tag));
        let target = (!disabled).then(|| AccessibilityActionTarget::PickerSelect {
            selection: selection.clone(),
            target: tag,
        });
        let tab_node_id = match rendered_geometry {
            Some((_, tabs)) => renderer.register_accessibility_child_node_with_key(
                tab_a11y_key,
                tab_node,
                tabs[index].select,
                env,
                target,
            ),
            None => renderer.register_accessibility_child_node_with_key_semantic(
                tab_a11y_key,
                tab_node,
                env,
                target,
            ),
        };
        if let Some(tab_node_id) = tab_node_id {
            tab_list.push_child(tab_node_id);
            renderer.register_accessibility_focus_link(&key, tab_node_id);
        }

        if closable {
            let mut close_node = AccessibilityNode::new(AccessibilityNodeRole::Button);
            let close_label = resolved_label.as_deref().map_or_else(
                || String::from("Close tab"),
                |title| format!("Close {title}"),
            );
            close_node.set_label(close_label);
            close_node.add_action(AccessibilityAction::Focus);
            if disabled {
                close_node.set_disabled();
            } else {
                close_node.add_action(AccessibilityAction::Click);
            }
            let close_a11y_key = (i64::from(i32::from(tag)) << 1) ^ 0x5a5a_0001;
            let strip_close = strip_on_close.clone();
            let close_target = (!disabled).then(|| AccessibilityActionTarget::Activate {
                action: Rc::new(RefCell::new(
                    move |_: &mut SemanticCore<E>, _: &Environment| {
                        if let Some(cb) = &item_on_close {
                            cb();
                        } else if let Some(cb) = &strip_close {
                            cb(tag);
                        }
                        true
                    },
                )),
            });
            let close_node_id = match rendered_geometry {
                Some((_, tabs)) => tabs[index].close.and_then(|rect| {
                    renderer.register_accessibility_child_node_with_key(
                        close_a11y_key,
                        close_node,
                        rect,
                        env,
                        close_target,
                    )
                }),
                None => renderer.register_accessibility_child_node_with_key_semantic(
                    close_a11y_key,
                    close_node,
                    env,
                    close_target,
                ),
            };
            if let Some(close_node_id) = close_node_id {
                tab_list.push_child(close_node_id);
            }
        }
    }

    match rendered_geometry {
        Some((track_rect, _)) => {
            let _ = renderer.register_accessibility_node(tab_list, track_rect, env, None);
        }
        None => {
            let _ = renderer.register_accessibility_node_semantic(tab_list, env, None);
        }
    }
}

/// Emits the semantic-walk accessibility tree for a standalone [`TabStripRenderState`]:
/// leading actions, `TabList` (tabs + close buttons), and trailing actions.
#[cfg(feature = "accessibility")]
#[cfg(hydrolysis_cherenkov)]
pub fn emit_tab_strip_accessibility<E: TextEngine>(
    renderer: &mut SemanticCore<E>,
    state: &Rc<RefCell<TabStripRenderState<E>>>,
    env: &Environment,
) {
    let relocation = {
        let mut st = state.borrow_mut();
        st.reconcile();
        st.ensure_subviews_built(renderer, env);
        st.pending_selection.take()
    };
    if let Some(id) = relocation {
        let selection = state.borrow().selection.clone();
        selection.set(id);
    }

    {
        let mut st = state.borrow_mut();
        if let Some(leading) = &mut st.leading {
            leading.emit_accessibility(renderer, env);
        }
    }

    let (selection, selected_index, closable_flags) = {
        let st = state.borrow();
        let selected_id = renderer.read_signal(&st.selection);
        let has_strip = st.on_close.is_some();
        let closable_flags: Vec<bool> = st
            .tabs
            .iter()
            .map(|tab| tab.is_closable(renderer, has_strip))
            .collect();
        (
            st.selection.clone(),
            st.selected_index(selected_id),
            closable_flags,
        )
    };
    if !renderer.is_accessibility_hidden(env) {
        emit_strip_tab_list_a11y(
            renderer,
            state,
            None,
            &selection,
            selected_index,
            &closable_flags,
            env,
        );
    }

    {
        let mut st = state.borrow_mut();
        if let Some(trailing) = &mut st.trailing {
            trailing.emit_accessibility(renderer, env);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_reorder_target_matches_post_removal_insertion_indices() {
        let rects = [
            Rect::new(0.0, 0.0, 100.0, 32.0),   // mid 50
            Rect::new(100.0, 0.0, 200.0, 32.0), // mid 150
            Rect::new(200.0, 0.0, 300.0, 32.0), // mid 250
        ];
        // Dragging tab 0 rightwards across tab 1 and tab 2.
        assert_eq!(compute_reorder_target(&rects, 0, 120.0), 0);
        assert_eq!(compute_reorder_target(&rects, 0, 160.0), 1);
        assert_eq!(compute_reorder_target(&rects, 0, 260.0), 2);
        // Dragging tab 2 leftwards across tab 1 and tab 0.
        assert_eq!(compute_reorder_target(&rects, 2, 160.0), 2);
        assert_eq!(compute_reorder_target(&rects, 2, 140.0), 1);
        assert_eq!(compute_reorder_target(&rects, 2, 40.0), 0);
    }
}
