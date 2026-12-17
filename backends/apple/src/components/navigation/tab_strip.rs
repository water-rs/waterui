//! Standalone [`TabStrip`](waterui_backend_core::navigation::TabStrip)
//! realization on `AppKit` (macOS) and `UIKit` (iOS).
//!
//! Renders a horizontal strip with pinned optional leading and trailing action
//! subviews and a horizontally scrollable middle track of native platform tab
//! buttons, optional per-tab close buttons, and drag-to-reorder pan gestures.

use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;

use cocoa_ui::action::ActionTarget;
use cocoa_ui::gesture::{ButtonMask, GestureState};
use cocoa_ui::{
    MainThreadMarker, PlatformView, Point as KitPoint, Rect as KitRect, Retained, Size as KitSize,
    view,
};
use nami::Signal as _;
use waterui_backend_core::navigation::TabsLayout;
use waterui_backend_core::navigation::tab::{TabItem, TabMove};
use waterui_controls::badge::BadgeValue;
use waterui_core::Environment;
use waterui_core::id::Id;
use waterui_core::layout::{
    LayoutError, ProposalSize, Rect, ResolvedExtent, Size, StretchAxis, SubView, ViewDimensions,
};

use super::extract_title_text;
use crate::contract::{Held, KeepAlive, NativeLeaf, RenderContext};

#[cfg(target_os = "macos")]
const STRIP_MIN_HEIGHT: f32 = 36.0;
#[cfg(target_os = "ios")]
const STRIP_MIN_HEIGHT: f32 = 40.0;

const STRIP_HORIZONTAL_PADDING: f64 = 6.0;
const STRIP_VERTICAL_PADDING: f64 = 4.0;
const STRIP_VERTICAL_PADDING_F32: f32 = 4.0;
const ACTION_GAP: f64 = 6.0;
const TAB_GAP: f64 = 4.0;
const TAB_MIN_WIDTH: f64 = 72.0;
const TAB_MAX_WIDTH: f64 = 240.0;
const TAB_EXTRA_PADDING: f64 = 20.0;
const CLOSE_BUTTON_SIZE: f64 = 20.0;
const CLOSE_BUTTON_GAP: f64 = 4.0;

#[cfg(target_os = "macos")]
mod platform {
    pub(super) use cocoa_ui::appkit::{Button, HostView, ScrollView, gesture};
    pub(super) type OwnedButton = cocoa_ui::Retained<Button>;
}

#[cfg(target_os = "ios")]
mod platform {
    pub(super) use cocoa_ui::action::ControlEvents;
    pub(super) use cocoa_ui::uikit::{Button, HostView, ScrollView, gesture};
    pub(super) type OwnedButton = Button;
}

use platform::{Button, HostView, OwnedButton, ScrollView};

#[cfg(target_os = "macos")]
fn button_view(button: &OwnedButton) -> &PlatformView {
    button
}

#[cfg(target_os = "ios")]
fn button_view(button: &OwnedButton) -> &PlatformView {
    button.as_ref()
}

#[cfg(target_os = "macos")]
fn style_select_button(button: &OwnedButton, selected: bool, _mtm: MainThreadMarker) {
    button.set_bordered(selected);
}

#[cfg(target_os = "ios")]
fn style_select_button(button: &OwnedButton, selected: bool, mtm: MainThreadMarker) {
    let chrome = if selected {
        cocoa_ui::uikit::button::Chrome::Gray
    } else {
        cocoa_ui::uikit::button::Chrome::Plain
    };
    button.set_chrome(chrome, mtm);
}

#[cfg(target_os = "macos")]
fn configure_close_button(button: &OwnedButton, label: &str, _mtm: MainThreadMarker) {
    button.set_bordered(false);
    let description = format!("Close {label}");
    if !button.set_symbol("xmark", &description) {
        button.set_title("×");
        button.set_accessibility_label(Some(&description));
    }
}

#[cfg(target_os = "ios")]
fn configure_close_button(button: &OwnedButton, _label: &str, mtm: MainThreadMarker) {
    button.set_chrome(cocoa_ui::uikit::button::Chrome::Plain, mtm);
    button.set_title("×");
}

#[cfg(target_os = "macos")]
fn wire_button_action(
    button: &OwnedButton,
    handler: impl Fn(MainThreadMarker) + 'static,
) -> ActionTarget {
    ActionTarget::new(button.control(), handler)
}

#[cfg(target_os = "ios")]
fn wire_button_action(
    button: &OwnedButton,
    handler: impl Fn(MainThreadMarker) + 'static,
) -> ActionTarget {
    ActionTarget::new(
        button.control(),
        platform::ControlEvents::TOUCH_UP_INSIDE,
        handler,
    )
}

#[cfg(target_os = "macos")]
fn track_container(scroll: &ScrollView) -> Retained<PlatformView> {
    scroll
        .document_view()
        .expect("AppKit ScrollView has a document view")
}

#[cfg(target_os = "ios")]
fn track_container(scroll: &ScrollView) -> Retained<PlatformView> {
    let base: &PlatformView = scroll;
    view::retain_base(base)
}

#[cfg(target_os = "macos")]
fn set_scroll_content_size(scroll: &ScrollView, width: f64, height: f64) {
    scroll.set_document_extent(KitSize::new(width, height));
}

#[cfg(target_os = "ios")]
fn set_scroll_content_size(scroll: &ScrollView, width: f64, height: f64) {
    scroll.set_content_extent(KitSize::new(width, height));
}

#[cfg(target_os = "macos")]
fn scroll_offset_x(scroll: &ScrollView) -> f64 {
    scroll.content_offset().x
}

#[cfg(target_os = "ios")]
fn scroll_offset_x(scroll: &ScrollView) -> f64 {
    scroll.content_offset().x
}

#[cfg(target_os = "macos")]
fn set_scroll_offset_x(scroll: &ScrollView, x: f64) {
    scroll.scroll_to(KitPoint::new(x, 0.0));
}

#[cfg(target_os = "ios")]
fn set_scroll_offset_x(scroll: &ScrollView, x: f64) {
    scroll.set_content_offset(KitPoint::new(x, 0.0), false);
}

fn format_tab_title(base: &str, badge: Option<&BadgeValue>, env: &Environment) -> String {
    match badge {
        None | Some(BadgeValue::Hidden | BadgeValue::Count(0)) => base.to_string(),
        Some(BadgeValue::Dot) => format!("{base} •"),
        Some(BadgeValue::Count(count)) => format!("{base} ({count})"),
        Some(BadgeValue::Text(text)) => {
            let suffix = text
                .resolve(env)
                .content()
                .snapshot()
                .to_plain()
                .to_string();
            if suffix.is_empty() {
                base.to_string()
            } else {
                format!("{base} ({suffix})")
            }
        }
    }
}

struct StripFace {
    height: f32,
}

impl SubView for StripFace {
    fn resolve_extent(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        ResolvedExtent::centred(bounds, self.measure(proposal).size)
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        ViewDimensions::new(Size::new(proposal.width.unwrap_or(0.0), self.height))
    }

    fn stretch_axis(&self) -> StretchAxis {
        StretchAxis::Horizontal
    }

    fn priority(&self) -> i32 {
        0
    }
}

struct MountedStripTab {
    id: Id,
    container: Retained<HostView>,
    select_button: OwnedButton,
    close_button: Option<OwnedButton>,
    closable_override: Option<nami::Computed<bool>>,
    has_item_close: bool,
    frame_x0: f64,
    frame_x1: f64,
    _keep: KeepAlive,
}

impl MountedStripTab {
    fn is_closable(&self, has_strip_close: bool) -> bool {
        if !self.has_item_close && !has_strip_close {
            return false;
        }
        self.closable_override
            .as_ref()
            .is_none_or(nami::Signal::snapshot)
    }

    fn natural_width(&self, has_strip_close: bool) -> f64 {
        let mut width =
            view::fitting_size(button_view(&self.select_button)).width + TAB_EXTRA_PADDING;
        if self.is_closable(has_strip_close) {
            width += CLOSE_BUTTON_GAP + CLOSE_BUTTON_SIZE;
        }
        width.clamp(TAB_MIN_WIDTH, TAB_MAX_WIDTH)
    }
}

fn compute_reorder_target(mounted: &[MountedStripTab], from_index: usize, pointer_x: f64) -> usize {
    let mut target = 0usize;
    for (index, tab) in mounted.iter().enumerate() {
        if index == from_index {
            continue;
        }
        let midpoint = f64::midpoint(tab.frame_x0, tab.frame_x1);
        if pointer_x >= midpoint {
            target += 1;
        }
    }
    target.min(mounted.len().saturating_sub(1))
}

fn wire_reorder_gesture(
    id: Id,
    container: &HostView,
    on_move: &Rc<dyn Fn(TabMove<Id>)>,
    mounted: &Rc<RefCell<Vec<MountedStripTab>>>,
    track: &Retained<PlatformView>,
    keep: &mut KeepAlive,
) {
    let on_move = Rc::clone(on_move);
    let mounted = Rc::clone(mounted);
    let track_ref = track.clone();
    let attachment =
        platform::gesture::pan(container, ButtonMask::PRIMARY, move |state, recognizer| {
            if state != GestureState::Ended {
                return;
            }
            let point_x = recognizer.locationInView(Some(&track_ref)).x;
            let move_event = {
                let list = mounted.borrow();
                let Some(from_index) = list.iter().position(|tab| tab.id == id) else {
                    return;
                };
                let target_index = compute_reorder_target(&list, from_index, point_x);
                if target_index == from_index {
                    return;
                }
                let Some(target) = list.get(target_index) else {
                    return;
                };
                TabMove::new(id, target.id, from_index, target_index)
            };
            on_move(move_event);
        });
    keep.keep(attachment);
}

#[allow(clippy::too_many_arguments)]
fn mount_close_button(
    id: Id,
    mtm: MainThreadMarker,
    base_label: &str,
    container: &HostView,
    closable_override: Option<&nami::Computed<bool>>,
    item_on_close: Option<Rc<dyn Fn()>>,
    strip_on_close: Option<&Rc<dyn Fn(Id)>>,
    relayout: &Rc<dyn Fn()>,
    keep: &mut KeepAlive,
) -> OwnedButton {
    let close_btn = Button::new(mtm);
    configure_close_button(&close_btn, base_label, mtm);
    let initially_closable = closable_override.is_none_or(nami::Signal::snapshot);
    view::set_hidden(button_view(&close_btn), !initially_closable);
    view::add_subview(container, button_view(&close_btn));

    let strip_close = strip_on_close.cloned();
    let close_target = wire_button_action(&close_btn, move |_| {
        if let Some(cb) = &item_on_close {
            cb();
        } else if let Some(cb) = &strip_close {
            cb(id);
        }
    });
    keep.keep(close_target);

    if let Some(closable_sig) = closable_override {
        let close_view = view::retain_base(button_view(&close_btn));
        let relayout = Rc::clone(relayout);
        keep.keep(closable_sig.watch(move |ctx| {
            view::set_hidden(&close_view, !ctx.into_value());
            relayout();
        }));
    }
    close_btn
}

#[allow(clippy::too_many_arguments)]
fn mount_strip_tab(
    id: Id,
    item: TabItem<Held>,
    mtm: MainThreadMarker,
    renderer: &crate::contract::Renderer,
    env: &Environment,
    selection: &nami::Binding<Id>,
    strip_on_close: Option<&Rc<dyn Fn(Id)>>,
    strip_on_move: Option<&Rc<dyn Fn(TabMove<Id>)>>,
    mounted: &Rc<RefCell<Vec<MountedStripTab>>>,
    track: &Retained<PlatformView>,
    relayout: &Rc<dyn Fn()>,
) -> MountedStripTab {
    let closable_override = item.closable().cloned();
    let item_on_close = item.on_close().cloned();
    let has_item_close = item_on_close.is_some();
    let (label_slot, _icon, _content, badge, enabled, _role) = item.into_parts();

    let label_leaf = renderer.realize(label_slot.build());
    let base_label = extract_title_text(label_leaf.view()).unwrap_or_default();

    let container = HostView::new(mtm, KitRect::ZERO);
    let mut keep = KeepAlive::default();
    keep.keep(label_leaf);

    let select_button = Button::new(mtm);
    let initial_badge = badge.as_ref().map(nami::Signal::snapshot);
    let initial_title = format_tab_title(&base_label, initial_badge.as_ref(), env);
    select_button.set_title(&initial_title);
    select_button.set_enabled(enabled.snapshot());
    style_select_button(&select_button, selection.snapshot() == id, mtm);
    view::add_subview(&container, button_view(&select_button));

    let select_target = wire_button_action(&select_button, {
        let selection = selection.clone();
        move |_| {
            if selection.snapshot() != id {
                selection.set(id);
            }
        }
    });
    keep.keep(select_target);

    // Watch reactive enabled state.
    {
        let select_btn = select_button.clone();
        let relayout = Rc::clone(relayout);
        keep.keep(enabled.watch(move |ctx| {
            select_btn.set_enabled(ctx.into_value());
            relayout();
        }));
    }

    // Watch reactive badge state.
    if let Some(badge_sig) = badge {
        let select_btn = select_button.clone();
        let title_base = base_label.clone();
        let env_clone = env.clone();
        let relayout = Rc::clone(relayout);
        keep.keep(badge_sig.watch(move |ctx| {
            let title = format_tab_title(&title_base, Some(&ctx.into_value()), &env_clone);
            select_btn.set_title(&title);
            relayout();
        }));
    }

    let has_any_close = has_item_close || strip_on_close.is_some();
    let close_button = has_any_close.then(|| {
        mount_close_button(
            id,
            mtm,
            &base_label,
            &container,
            closable_override.as_ref(),
            item_on_close,
            strip_on_close,
            relayout,
            &mut keep,
        )
    });

    if let Some(on_move) = strip_on_move {
        wire_reorder_gesture(id, &container, on_move, mounted, track, &mut keep);
    }

    MountedStripTab {
        id,
        container,
        select_button,
        close_button,
        closable_override,
        has_item_close,
        frame_x0: 0.0,
        frame_x1: 0.0,
        _keep: keep,
    }
}

/// Realizes a standalone [`TabsLayout`] (`is_strip_only() == true`) as a native
/// horizontal tab strip on macOS (`AppKit`) or iOS (`UIKit`).
#[allow(clippy::too_many_lines)]
pub(super) fn realize_tab_strip(layout: TabsLayout<Held>, ctx: &RenderContext<'_>) -> NativeLeaf {
    let mtm = ctx.mtm();
    let renderer = ctx.renderer();
    let env = ctx.env().clone();
    let (selection, tabs, leading, trailing, on_close, on_move) = layout.into_strip_parts();
    let has_strip_close = on_close.is_some();

    let host = HostView::new(mtm, KitRect::ZERO);
    let scroll = ScrollView::new(mtm, false, true);
    let track = track_container(&scroll);
    view::add_subview(&host, &scroll);

    let leading_leaf = leading.map(|held| {
        let leaf = renderer.realize(held);
        view::add_subview(&host, leaf.view());
        leaf
    });
    let trailing_leaf = trailing.map(|held| {
        let leaf = renderer.realize(held);
        view::add_subview(&host, leaf.view());
        leaf
    });

    let mut strip_height = STRIP_MIN_HEIGHT;
    if let Some(leaf) = &leading_leaf {
        let size = leaf.layout().measure(ProposalSize::UNSPECIFIED).size;
        strip_height = strip_height.max(STRIP_VERTICAL_PADDING_F32.mul_add(2.0, size.height));
    }
    if let Some(leaf) = &trailing_leaf {
        let size = leaf.layout().measure(ProposalSize::UNSPECIFIED).size;
        strip_height = strip_height.max(STRIP_VERTICAL_PADDING_F32.mul_add(2.0, size.height));
    }

    let mounted: Rc<RefCell<Vec<MountedStripTab>>> = Rc::new(RefCell::new(Vec::new()));
    let relayout: Rc<dyn Fn()> = {
        let host = host.clone();
        Rc::new(move || host.set_needs_layout())
    };

    let reconcile = {
        let mounted = Rc::clone(&mounted);
        let selection = selection.clone();
        let relayout = Rc::clone(&relayout);
        Rc::new(
            move |snapshot: &waterui_core::views::AnyViewsSnapshot<TabItem<Held>>| {
                let mut existing: Vec<Option<MountedStripTab>> =
                    mounted.borrow_mut().drain(..).map(Some).collect();
                let mut next = Vec::with_capacity(snapshot.len());
                for index in snapshot.range() {
                    let Some(id) = snapshot.get_id(index) else {
                        continue;
                    };
                    if let Some(slot) = existing
                        .iter_mut()
                        .find(|slot| slot.as_ref().is_some_and(|tab| tab.id == id))
                        && let Some(retained) = slot.take()
                    {
                        next.push(retained);
                        continue;
                    }
                    if let Some(item) = snapshot.get_view(index) {
                        let tab = mount_strip_tab(
                            id,
                            item,
                            mtm,
                            &renderer,
                            &env,
                            &selection,
                            on_close.as_ref(),
                            on_move.as_ref(),
                            &mounted,
                            &track,
                            &relayout,
                        );
                        view::add_subview(&track, &tab.container);
                        next.push(tab);
                    }
                }
                for removed in existing.into_iter().flatten() {
                    view::remove_from_superview(&removed.container);
                }
                let current_sel = selection.snapshot();
                let needs_fallback =
                    !next.is_empty() && !next.iter().any(|tab| tab.id == current_sel);
                let fallback_id = needs_fallback.then(|| next[0].id);
                *mounted.borrow_mut() = next;
                if let Some(new_id) = fallback_id {
                    selection.set(new_id);
                }
                relayout();
            },
        )
    };

    reconcile(&tabs.snapshot());

    let mut keep = KeepAlive::default();
    keep.keep(mounted.clone());
    keep.keep(scroll.clone());

    // Watch tab collection membership changes.
    keep.keep(tabs.watch(.., move |ctx, _change| {
        reconcile(&ctx.into_value());
    }));

    // Watch selection changes to update tab chrome & auto-scroll selected tab into view.
    {
        let mounted = Rc::clone(&mounted);
        let scroll = scroll.clone();
        keep.keep(selection.watch(move |ctx| {
            let selected_id = ctx.into_value();
            let list = mounted.borrow();
            let mut selected_span = None;
            for tab in list.iter() {
                let is_sel = tab.id == selected_id;
                style_select_button(&tab.select_button, is_sel, mtm);
                if is_sel {
                    selected_span = Some((tab.frame_x0, tab.frame_x1));
                }
            }
            if let Some((x0, x1)) = selected_span {
                let viewport_w = view::bounds(&scroll).size.width;
                let cur_x = scroll_offset_x(&scroll);
                if x0 < cur_x {
                    set_scroll_offset_x(&scroll, x0);
                } else if x1 > cur_x + viewport_w && viewport_w > 0.0 {
                    set_scroll_offset_x(&scroll, (x1 - viewport_w).max(0.0));
                }
            }
            drop(list);
            relayout();
        }));
    }

    let leading_view = leading_leaf
        .as_ref()
        .map(|leaf| view::retain_base(leaf.view()));
    let leading_layout = leading_leaf.as_ref().map(|leaf| {
        let size = leaf.layout().measure(ProposalSize::UNSPECIFIED).size;
        (f64::from(size.width), f64::from(size.height))
    });
    let trailing_view = trailing_leaf
        .as_ref()
        .map(|leaf| view::retain_base(leaf.view()));
    let trailing_layout = trailing_leaf.as_ref().map(|leaf| {
        let size = leaf.layout().measure(ProposalSize::UNSPECIFIED).size;
        (f64::from(size.width), f64::from(size.height))
    });
    if let Some(leaf) = leading_leaf {
        keep.keep(leaf);
    }
    if let Some(leaf) = trailing_leaf {
        keep.keep(leaf);
    }

    host.set_layout_handler({
        let mounted = Rc::clone(&mounted);
        move |host| {
            let bounds = view::bounds(host);
            let inner_y0 = STRIP_VERTICAL_PADDING;
            let inner_h = STRIP_VERTICAL_PADDING
                .mul_add(-2.0, bounds.size.height)
                .max(0.0);
            let mut track_x0 = STRIP_HORIZONTAL_PADDING;
            let mut track_x1 = (bounds.size.width - STRIP_HORIZONTAL_PADDING).max(track_x0);

            if let (Some(lv), Some((lw, lh))) = (&leading_view, leading_layout) {
                let w = lw.min((track_x1 - track_x0).max(0.0));
                let h = lh.min(inner_h);
                let y = (inner_h - h).mul_add(0.5, inner_y0);
                view::set_frame(lv, KitRect::new(track_x0, y, w, h));
                track_x0 = (track_x0 + w + ACTION_GAP).min(track_x1);
            }

            if let (Some(tv), Some((tw, th))) = (&trailing_view, trailing_layout) {
                let w = tw.min((track_x1 - track_x0).max(0.0));
                let h = th.min(inner_h);
                let y = (inner_h - h).mul_add(0.5, inner_y0);
                let x = (track_x1 - w).max(track_x0);
                view::set_frame(tv, KitRect::new(x, y, w, h));
                track_x1 = (x - ACTION_GAP).max(track_x0);
            }

            let track_w = (track_x1 - track_x0).max(0.0);
            view::set_frame(&scroll, KitRect::new(track_x0, inner_y0, track_w, inner_h));

            let mut list = mounted.borrow_mut();
            let mut cursor = 0.0;
            for (index, tab) in list.iter_mut().enumerate() {
                if index > 0 {
                    cursor += TAB_GAP;
                }
                let closable = tab.is_closable(has_strip_close);
                let width = tab.natural_width(has_strip_close);
                tab.frame_x0 = cursor;
                tab.frame_x1 = cursor + width;
                view::set_frame(&tab.container, KitRect::new(cursor, 0.0, width, inner_h));
                if closable && let Some(close_btn) = &tab.close_button {
                    let close_x = (width - CLOSE_BUTTON_SIZE - 2.0).max(0.0);
                    let close_y = (inner_h - CLOSE_BUTTON_SIZE).max(0.0) * 0.5;
                    let select_w = (close_x - CLOSE_BUTTON_GAP).max(0.0);
                    view::set_frame(
                        button_view(&tab.select_button),
                        KitRect::new(0.0, 0.0, select_w, inner_h),
                    );
                    view::set_frame(
                        button_view(close_btn),
                        KitRect::new(close_x, close_y, CLOSE_BUTTON_SIZE, CLOSE_BUTTON_SIZE),
                    );
                } else {
                    view::set_frame(
                        button_view(&tab.select_button),
                        KitRect::new(0.0, 0.0, width, inner_h),
                    );
                }
                cursor += width;
            }
            drop(list);
            set_scroll_content_size(&scroll, cursor.max(track_w), inner_h);
        }
    });

    let mut leaf = NativeLeaf::new(
        &*host,
        StripFace {
            height: strip_height,
        },
    );
    leaf.keep(keep);
    leaf
}
