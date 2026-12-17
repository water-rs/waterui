//! A [`UITableView`] subclass with a data-source/delegate bridge and its
//! cell and header-footer companions.
//!
//! [`TableView`] keeps the single column layout a grouped list wants —
//! `.insetGrouped` style, fixed directional margins, estimated heights, and
//! class-based reuse of [`TableCell`] and [`TableHeaderFooterView`]. All
//! `UITableView` protocol callbacks forward into a [`TableSource`] handler
//! the consumer installs, so selection, editing (commit-delete plus the
//! swipe-to-delete affordance), and row moving stay on the caller's side of
//! the abstraction.
//!
//! [`TableCell`] mounts one content view pinned inside per-row insets,
//! applies the selected background and accessibility trait itself, and fires
//! an `on_layout` hook from `layoutSubviews` so the consumer can push
//! placement proposals and resolve the separator's leading inset after
//! layout.
//!
//! # Safety
//!
//! `unsafe` here subclasses `UITableView`, `UITableViewCell`, and
//! `UITableViewHeaderFooterView`, calls `super`, and forwards `UIKit`
//! callbacks into stored `Rc` handlers. Those callbacks arrive on the main
//! thread — the classes are `MainThreadOnly` — and [`crate::callback`]
//! catches panics so none unwind into `UIKit`. Dequeued views are
//! downcast-checked rather than cast blindly, and the swipe-action block
//! copies `UIKit` arguments before use.

use std::any::Any;
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;

use block2::RcBlock;
use core::ptr::NonNull;
use objc2::rc::{Retained, Weak};
use objc2::runtime::Bool;
use objc2::runtime::ProtocolObject;
use objc2::{
    ClassType, DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send,
};
use objc2_core_foundation::{CGFloat, CGRect};
use objc2_foundation::{NSArray, NSIndexPath, NSInteger, NSObjectProtocol, NSString};
use objc2_ui_kit::{
    NSDirectionalEdgeInsets, NSIndexPathUIKitAdditions, NSLayoutConstraint,
    NSObjectUIAccessibility, UIAccessibilityTraitSelected, UIColor, UIContextualAction,
    UIContextualActionStyle, UIEdgeInsets, UIImage, UIListContentConfiguration, UIScrollView,
    UIScrollViewDelegate, UISwipeActionsConfiguration, UITableView, UITableViewAutomaticDimension,
    UITableViewCell, UITableViewCellAccessoryType, UITableViewCellEditingStyle,
    UITableViewCellSelectionStyle, UITableViewCellSeparatorStyle, UITableViewCellStyle,
    UITableViewDataSource, UITableViewDelegate, UITableViewHeaderFooterView,
    UITableViewRowAnimation, UITableViewScrollPosition, UITableViewSeparatorInsetReference,
    UITableViewStyle, UIView,
};

use crate::EdgeInsets;
use crate::action::ActionTarget;
use crate::callback::guarded;
use crate::geometry::{IndexPath, Point};
use crate::response::{ReportsResponse, ResponseGeometry};
use crate::scroll_flight::{FlightPlan, ScrollFlight};
use crate::uikit::disclosure::{DisclosureButton, attach_label_click};
use crate::uikit::gesture::GestureAttachment;
use crate::uikit::keyboard::KeyboardTracking;

/// Visual presentation style for a `UIKit` [`TableView`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TableStyle {
    /// Edge-to-edge rows (`UITableViewStyle::Plain`).
    Plain,
    /// Horizontally inset rows (`UITableViewStyle::Plain` with inset margins).
    Inset,
    /// Rounded inset cards per section (`UITableViewStyle::InsetGrouped`).
    #[default]
    InsetGrouped,
    /// Full-width grouped bands (`UITableViewStyle::Grouped`).
    Grouped,
    /// Sidebar presentation (`UITableViewStyle::InsetGrouped` with clear
    /// background, sidebar headers, no separators, and rounded pill selection).
    Sidebar,
}

impl TableStyle {
    const fn uikit_style(self) -> UITableViewStyle {
        match self {
            Self::Plain | Self::Inset => UITableViewStyle::Plain,
            Self::InsetGrouped | Self::Sidebar => UITableViewStyle::InsetGrouped,
            Self::Grouped => UITableViewStyle::Grouped,
        }
    }

    /// Whether this style uses grouped section layout (`InsetGrouped`,
    /// `Grouped`, or `Sidebar`).
    #[must_use]
    pub const fn is_grouped(self) -> bool {
        !matches!(self, Self::Plain | Self::Inset)
    }
}

/// Whether a header-footer view presents a section's header or footer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionKind {
    /// The section header shown above the rows.
    Header,
    /// The section footer shown below the rows.
    Footer,
}

/// Logical horizontal edge of a row that reveals swipe actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwipeEdge {
    /// Leading edge (revealed by swiping right in LTR).
    Leading,
    /// Trailing edge (revealed by swiping left in LTR).
    Trailing,
}

/// One swipe action item presented through `UISwipeActionsConfiguration`.
pub struct SwipeActionItem {
    /// Button title displayed for the action.
    pub title: String,
    /// Optional icon image (SF Symbol or rendered template image).
    pub image: Option<Retained<UIImage>>,
    /// Optional background tint colour; `None` keeps `UIKit`'s default for the style.
    pub background_color: Option<Retained<UIColor>>,
    /// Whether the action uses `UIContextualActionStyle::Destructive`.
    pub destructive: bool,
    /// Invoked when the user taps or full-swipes this action.
    pub handler: Rc<dyn Fn()>,
}

impl fmt::Debug for SwipeActionItem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SwipeActionItem")
            .field("title", &self.title)
            .field("has_image", &self.image.is_some())
            .field("has_background_color", &self.background_color.is_some())
            .field("destructive", &self.destructive)
            .finish_non_exhaustive()
    }
}

/// Swipe actions configuration returned by [`TableSource::swipe_actions`].
#[derive(Debug)]
pub struct SwipeActionsConfig {
    /// Ordered actions starting closest to the swiped edge (`actions[0]` is
    /// the full-swipe default when `allows_full_swipe` is `true`).
    pub actions: Vec<SwipeActionItem>,
    /// Whether swiping past the full-swipe threshold fires `actions[0]`.
    pub allows_full_swipe: bool,
}

/// The data source and delegate a [`TableView`] forwards `UIKit` callbacks
/// into.
///
/// Coordinates arrive as [`IndexPath`], a two-component `(section, row)`
/// pair.
pub trait TableSource: 'static {
    /// The number of sections the table shows.
    fn sections(&self, table: &TableView) -> usize;

    /// The number of rows `section` shows.
    fn rows_in_section(&self, table: &TableView, section: usize) -> usize;

    /// `UIKit` wants a configured cell for `index`.
    fn configure_cell(&self, table: &TableView, cell: &TableCell, index: IndexPath);

    /// `UIKit` wants a configured header/footer for `section`; return
    /// whether `view` should be shown.
    fn configure_header_footer(
        &self,
        table: &TableView,
        view: &TableHeaderFooterView,
        kind: SectionKind,
        section: usize,
    ) -> bool;

    /// The height `index`'s row takes.
    fn row_height(&self, table: &TableView, index: IndexPath) -> f64;

    /// The height `section`'s header takes. `f64::NAN` (the default) maps
    /// to `UITableViewAutomaticDimension`.
    fn section_header_height(&self, table: &TableView, section: usize) -> f64 {
        let _ = (table, section);
        f64::NAN
    }

    /// The height `section`'s footer takes. `f64::NAN` (the default) maps
    /// to `UITableViewAutomaticDimension`.
    fn section_footer_height(&self, table: &TableView, section: usize) -> f64 {
        let _ = (table, section);
        f64::NAN
    }

    /// Whether `index`'s row may enter the delete affordance — both the
    /// edit-mode minus control and the trailing swipe action consult it.
    /// The default reports no row deletable.
    fn is_row_deletable(&self, table: &TableView, index: IndexPath) -> bool {
        let _ = (table, index);
        false
    }

    /// `index`'s row was deleted through editing or the swipe affordance.
    fn delete_row(&self, table: &TableView, index: IndexPath) {
        let _ = (table, index);
    }

    /// Custom swipe actions for `index`'s row on `edge`. Returning `None` lets
    /// `TableView` fall back to `is_row_deletable` on [`SwipeEdge::Trailing`]
    /// and disables swiping on [`SwipeEdge::Leading`].
    fn swipe_actions(
        &self,
        table: &TableView,
        index: IndexPath,
        edge: SwipeEdge,
    ) -> Option<SwipeActionsConfig> {
        let _ = (table, index, edge);
        None
    }

    /// Whether `index`'s row participates in move reordering. The default
    /// reports no row movable.
    fn can_move_row(&self, table: &TableView, index: IndexPath) -> bool {
        let _ = (table, index);
        false
    }

    /// Clamps a proposed reorder destination to the range the row at `from`
    /// is allowed to move within. The default accepts `proposed`.
    fn target_move_index_path(
        &self,
        table: &TableView,
        from: IndexPath,
        proposed: IndexPath,
    ) -> IndexPath {
        let _ = (table, from);
        proposed
    }

    /// `UIKit` moved the row at `from` to `to`.
    fn move_row(&self, table: &TableView, from: IndexPath, to: IndexPath) {
        let _ = (table, from, to);
    }

    /// Whether `index`'s row may become selected — `UIKit` consults it
    /// through `tableView:willSelectRowAtIndexPath:` before pointer and
    /// keyboard selection apply. The default allows every row.
    fn should_select(&self, table: &TableView, index: IndexPath) -> bool {
        let _ = (table, index);
        true
    }

    /// `index`'s row became selected by the user.
    fn did_select_row(&self, table: &TableView, index: IndexPath);

    /// `index`'s row became deselected by the user.
    fn did_deselect_row(&self, table: &TableView, index: IndexPath);
}

impl fmt::Debug for dyn TableSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableSource").finish_non_exhaustive()
    }
}

/// A hook slot the [`TableView`] invokes on scroll or layout callbacks.
type TableHandler = RefCell<Option<Rc<dyn Fn(&TableView)>>>;

/// The per-instance state [`TableView`] stores.
pub struct TableViewIvars {
    source: RefCell<Option<Rc<dyn TableSource>>>,
    /// The presentation style the table was initialized with.
    style: TableStyle,
    /// The scroll animation state: at most one flight per surface.
    flight: Rc<ScrollFlight>,
    /// The keyboard tracking (§7.1 scroll surfaces): the covered band's
    /// depth becomes the bottom content inset in the surface's own layout
    /// pass, read from the window's keyboard region; the focus observers
    /// scroll a focused field clear of the keyboard region.
    keyboard: Rc<KeyboardTracking>,
    /// The hook `scrollViewDidScroll:` fires on every offset change —
    /// user-, flight- or programmatic-driven alike.
    scroll: TableHandler,
    /// The hook `layoutSubviews` fires after the system layout: bounds,
    /// content-size and inset changes all land here.
    layout: TableHandler,
    /// How the list was placed as a leaf, and its response rectangle.
    geometry: ResponseGeometry,
}

impl TableViewIvars {
    /// The state for one instance; `mtm` binds the frame clock to the
    /// main thread.
    fn new(mtm: MainThreadMarker, style: TableStyle) -> Self {
        Self {
            source: RefCell::new(None),
            style,
            flight: ScrollFlight::new(mtm),
            keyboard: Rc::new(KeyboardTracking::new()),
            scroll: RefCell::new(None),
            layout: RefCell::new(None),
            geometry: ResponseGeometry::default(),
        }
    }

    fn source(&self) -> Option<Rc<dyn TableSource>> {
        self.source.borrow().clone()
    }
}

impl fmt::Debug for TableViewIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableViewIvars")
            .field("source", &self.source.borrow().is_some())
            .finish_non_exhaustive()
    }
}

/// Translates a source's `f64::NAN` into `UITableViewAutomaticDimension`.
trait NanOrAutomatic {
    fn or_nan_to_automatic(self) -> CGFloat;
}

impl NanOrAutomatic for f64 {
    fn or_nan_to_automatic(self) -> CGFloat {
        if self.is_nan() {
            // SAFETY: reading an extern `CGFloat` constant is side-effect
            // free.
            unsafe { UITableViewAutomaticDimension }
        } else {
            self
        }
    }
}

const CELL_REUSE_IDENTIFIER: &str = "CocoaUiTableCell";
const HEADER_REUSE_IDENTIFIER: &str = "CocoaUiTableSectionHeader";
const FOOTER_REUSE_IDENTIFIER: &str = "CocoaUiTableSectionFooter";

fn index_path(index: IndexPath) -> Retained<NSIndexPath> {
    NSIndexPath::indexPathForRow_inSection(index.row.cast_signed(), index.section.cast_signed())
}

fn table_index(index_path: &NSIndexPath) -> IndexPath {
    IndexPath {
        section: index_path.section().cast_unsigned(),
        row: index_path.row().cast_unsigned(),
    }
}

define_class!(
    // SAFETY: `UITableView`'s designated initializer is
    // `initWithFrame:style:`, which `TableView::new` calls, and the class
    // does not implement `Drop`.
    #[unsafe(super(UITableView))]
    #[thread_kind = MainThreadOnly]
    #[name = "CocoaUiTableView"]
    #[ivars = TableViewIvars]
    /// A single-column `.insetGrouped` table whose data source and delegate
    /// forward into a [`TableSource`].
    pub struct TableView;

    unsafe impl NSObjectProtocol for TableView {}

    // SAFETY: `UITableView`'s scroll-view delegate methods are all optional.
    unsafe impl UIScrollViewDelegate for TableView {
        /// A drag is the user's scroll: it takes over from a programmatic
        /// animation in flight, halting it where it carried the offset.
        /// `UIKit`'s own `animated:` scroll already yields to a drag
        /// natively; a clocked flight needs the explicit stop.
        #[unsafe(method(scrollViewWillBeginDragging:))]
        fn scroll_view_will_begin_dragging(&self, _scroll_view: &UIScrollView) {
            guarded("TableView scrollViewWillBeginDragging", || {
                self.ivars().flight.cancel();
            });
        }

        /// Every offset change reaches the scroll hook — drags, the
        /// flight's own `contentOffset` writes, animated jumps alike.
        #[unsafe(method(scrollViewDidScroll:))]
        fn scroll_view_did_scroll(&self, _scroll_view: &UIScrollView) {
            guarded("TableView scrollViewDidScroll", || {
                // Clone the handler out of the cell before invoking: the
                // handler may replace or clear the slot itself.
                let handler = self.ivars().scroll.borrow().clone();
                if let Some(handler) = handler {
                    handler(self);
                }
            });
        }
    }

    // SAFETY: `UITableViewDataSource`'s required methods are implemented and
    // every supplied method forwards to the installed `TableSource`.
    unsafe impl UITableViewDataSource for TableView {
        #[unsafe(method(numberOfSectionsInTableView:))]
        fn number_of_sections(&self, _table_view: &UITableView) -> NSInteger {
            let sections = guarded("uikit::table::source.sections", || {
                self.ivars()
                    .source()
                    .map_or(0, |source| source.sections(self))
            });
            sections.cast_signed()
        }

        #[unsafe(method(tableView:numberOfRowsInSection:))]
        fn number_of_rows(&self, _table_view: &UITableView, section: NSInteger) -> NSInteger {
            let rows = guarded("uikit::table::source.rows_in_section", || {
                self.ivars().source().map_or(0, |source| {
                    source.rows_in_section(self, section.cast_unsigned())
                })
            });
            rows.cast_signed()
        }

        #[unsafe(method_id(tableView:cellForRowAtIndexPath:))]
        fn cell_for_row(
            &self,
            _table_view: &UITableView,
            index_path: &NSIndexPath,
        ) -> Retained<UITableViewCell> {
            let cell = self.dequeue_cell(index_path);
            guarded("uikit::table::source.configure_cell", || {
                if let Some(source) = self.ivars().source() {
                    source.configure_cell(self, &cell, table_index(index_path));
                }
            });
            cell.into_super()
        }

        #[unsafe(method(tableView:canEditRowAtIndexPath:))]
        fn can_edit_row(&self, _table_view: &UITableView, index_path: &NSIndexPath) -> Bool {
            let deletable = guarded("uikit::table::source.is_row_deletable", || {
                self.ivars()
                    .source()
                    .is_some_and(|source| source.is_row_deletable(self, table_index(index_path)))
            });
            Bool::new(deletable)
        }

        #[unsafe(method(tableView:canMoveRowAtIndexPath:))]
        fn can_move_row(&self, _table_view: &UITableView, index_path: &NSIndexPath) -> Bool {
            let movable = guarded("uikit::table::source.can_move_row", || {
                self.ivars()
                    .source()
                    .is_some_and(|source| source.can_move_row(self, table_index(index_path)))
            });
            Bool::new(movable)
        }

        #[unsafe(method(tableView:commitEditingStyle:forRowAtIndexPath:))]
        fn commit_editing_style(
            &self,
            _table_view: &UITableView,
            editing_style: UITableViewCellEditingStyle,
            index_path: &NSIndexPath,
        ) {
            if editing_style != UITableViewCellEditingStyle::Delete {
                return;
            }
            guarded("uikit::table::source.delete_row", || {
                if let Some(source) = self.ivars().source() {
                    source.delete_row(self, table_index(index_path));
                }
            });
        }

        #[unsafe(method(tableView:moveRowAtIndexPath:toIndexPath:))]
        fn move_row(
            &self,
            _table_view: &UITableView,
            source_index_path: &NSIndexPath,
            destination_index_path: &NSIndexPath,
        ) {
            guarded("uikit::table::source.move_row", || {
                if let Some(source) = self.ivars().source() {
                    source.move_row(
                        self,
                        table_index(source_index_path),
                        table_index(destination_index_path),
                    );
                }
            });
        }
    }

    // SAFETY: `UITableViewDelegate`'s methods are all optional; the supplied
    // ones forward to the installed `TableSource`.
    unsafe impl UITableViewDelegate for TableView {
        #[unsafe(method_id(tableView:viewForHeaderInSection:))]
        fn view_for_header(
            &self,
            _table_view: &UITableView,
            section: NSInteger,
        ) -> Option<Retained<UIView>> {
            self.header_footer(SectionKind::Header, section)
                .map(|view| view.into_super().into_super())
        }

        #[unsafe(method_id(tableView:viewForFooterInSection:))]
        fn view_for_footer(
            &self,
            _table_view: &UITableView,
            section: NSInteger,
        ) -> Option<Retained<UIView>> {
            self.header_footer(SectionKind::Footer, section)
                .map(|view| view.into_super().into_super())
        }

        #[unsafe(method(tableView:heightForRowAtIndexPath:))]
        fn height_for_row(&self, _table_view: &UITableView, index_path: &NSIndexPath) -> CGFloat {
            guarded("uikit::table::source.row_height", || {
                self.ivars().source().map_or(0.0, |source| {
                    source.row_height(self, table_index(index_path))
                })
            })
        }

        #[unsafe(method(tableView:heightForHeaderInSection:))]
        fn height_for_header(&self, _table_view: &UITableView, section: NSInteger) -> CGFloat {
            guarded("uikit::table::source.section_header_height", || {
                self.ivars()
                    .source()
                    .map_or(f64::NAN, |source| {
                        source.section_header_height(self, section.cast_unsigned())
                    })
                    .or_nan_to_automatic()
            })
        }

        #[unsafe(method(tableView:heightForFooterInSection:))]
        fn height_for_footer(&self, _table_view: &UITableView, section: NSInteger) -> CGFloat {
            guarded("uikit::table::source.section_footer_height", || {
                self.ivars()
                    .source()
                    .map_or(f64::NAN, |source| {
                        source.section_footer_height(self, section.cast_unsigned())
                    })
                    .or_nan_to_automatic()
            })
        }

        #[unsafe(method(tableView:editingStyleForRowAtIndexPath:))]
        fn editing_style_for_row(
            &self,
            _table_view: &UITableView,
            index_path: &NSIndexPath,
        ) -> UITableViewCellEditingStyle {
            let deletable = guarded("uikit::table::source.is_row_deletable", || {
                self.ivars()
                    .source()
                    .is_some_and(|source| source.is_row_deletable(self, table_index(index_path)))
            });
            if deletable {
                UITableViewCellEditingStyle::Delete
            } else {
                UITableViewCellEditingStyle::None
            }
        }

        #[unsafe(method_id(tableView:leadingSwipeActionsConfigurationForRowAtIndexPath:))]
        fn leading_swipe_actions(
            &self,
            _table_view: &UITableView,
            index_path: &NSIndexPath,
        ) -> Option<Retained<UISwipeActionsConfiguration>> {
            let idx = table_index(index_path);
            let config = guarded("uikit::table::source.swipe_actions(leading)", || {
                self.ivars()
                    .source()
                    .and_then(|source| source.swipe_actions(self, idx, SwipeEdge::Leading))
            });
            config.and_then(|cfg| self.build_swipe_configuration(cfg))
        }

        #[unsafe(method_id(tableView:trailingSwipeActionsConfigurationForRowAtIndexPath:))]
        fn trailing_swipe_actions(
            &self,
            _table_view: &UITableView,
            index_path: &NSIndexPath,
        ) -> Option<Retained<UISwipeActionsConfiguration>> {
            let idx = table_index(index_path);
            let custom = guarded("uikit::table::source.swipe_actions(trailing)", || {
                self.ivars()
                    .source()
                    .and_then(|source| source.swipe_actions(self, idx, SwipeEdge::Trailing))
            });
            custom.map_or_else(
                || {
                    let deletable = guarded("uikit::table::source.is_row_deletable", || {
                        self.ivars()
                            .source()
                            .is_some_and(|source| source.is_row_deletable(self, idx))
                    });
                    deletable.then(|| self.swipe_configuration(idx))
                },
                |cfg| self.build_swipe_configuration(cfg),
            )
        }

        #[unsafe(method_id(tableView:targetIndexPathForMoveFromRowAtIndexPath:toProposedIndexPath:))]
        fn target_index_path_for_move(
            &self,
            _table_view: &UITableView,
            source_index_path: &NSIndexPath,
            proposed_destination_index_path: &NSIndexPath,
        ) -> Retained<NSIndexPath> {
            let target = guarded("uikit::table::source.target_move_index_path", || {
                let from = table_index(source_index_path);
                let proposed = table_index(proposed_destination_index_path);
                self.ivars().source().map_or(proposed, |source| {
                    source.target_move_index_path(self, from, proposed)
                })
            });
            index_path(target)
        }

        #[unsafe(method_id(tableView:willSelectRowAtIndexPath:))]
        fn will_select_row(
            &self,
            _table_view: &UITableView,
            path: &NSIndexPath,
        ) -> Option<Retained<NSIndexPath>> {
            guarded("uikit::table::source.should_select", || {
                let index = table_index(path);
                self.ivars()
                    .source()
                    .is_some_and(|source| source.should_select(self, index))
                    .then(|| index_path(index))
            })
        }

        #[unsafe(method(tableView:didSelectRowAtIndexPath:))]
        fn did_select_row(&self, _table_view: &UITableView, index_path: &NSIndexPath) {
            guarded("uikit::table::source.did_select_row", || {
                if let Some(source) = self.ivars().source() {
                    source.did_select_row(self, table_index(index_path));
                }
            });
        }

        #[unsafe(method(tableView:didDeselectRowAtIndexPath:))]
        fn did_deselect_row(&self, _table_view: &UITableView, index_path: &NSIndexPath) {
            guarded("uikit::table::source.did_deselect_row", || {
                if let Some(source) = self.ivars().source() {
                    source.did_deselect_row(self, table_index(index_path));
                }
            });
        }
    }

    impl TableView {
        /// A view that moves to another window or leaves its window lands
        /// the flight it was running — a parked flight's clock ticks only
        /// for the window it armed on.
        #[unsafe(method(didMoveToWindow))]
        fn did_move_to_window(&self) {
            guarded("TableView didMoveToWindow", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), didMoveToWindow] };
                self.ivars().flight.land();
                self.ivars().keyboard.clear();
                if self.window().is_some() {
                    self.ivars().keyboard.attach(self, self.mtm());
                    // Re-entering a window whose keyboard moved while the
                    // view was out of the tree — a popped page's surface —
                    // recomputes the contribution on the next pass.
                    self.mark_keyboard();
                }
            });
        }

        /// Commits the list's response geometry, keeps `UIKit`'s layout —
        /// cells and separators — then recomputes the keyboard inset and
        /// the focused-field clearance from the window's keyboard region
        /// (§7.1). The commit opens the pass: resolving the response
        /// measures the table's own content, which must not re-enter
        /// `UIKit` from inside its layout.
        #[unsafe(method(layoutSubviews))]
        fn layout_subviews_override(&self) {
            guarded("TableView layoutSubviews", || {
                self.ivars().geometry.commit(self);
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), layoutSubviews] };
                self.ivars().keyboard.apply_layout(self);
                // Clone the handler out of the cell before invoking: the
                // handler may replace or clear the slot itself.
                let handler = self.ivars().layout.borrow().clone();
                if let Some(handler) = handler {
                    handler(self);
                }
            });
        }

        /// The response rectangle, or what `.a11y_geometry` names, once
        /// the list's placement committed one.
        #[unsafe(method(accessibilityFrame))]
        fn accessibility_frame_override(&self) -> CGRect {
            guarded("TableView accessibilityFrame", || {
                self.ivars()
                    .geometry
                    .accessibility_frame(self)
                    // SAFETY: see the module safety note.
                    .unwrap_or_else(|| unsafe { msg_send![super(self), accessibilityFrame] })
            })
        }

        /// Any frame change — a parent's layout pass translating or
        /// resizing the surface — marks the surface for its own pass:
        /// `UIKit` invalidates layout on a bounds change but not on a
        /// bare translate, and the keyboard contribution reads the
        /// window position, which a translate changes.
        /// SAFETY: see the module safety note.
        #[unsafe(method(setFrame:))]
        fn set_frame_override(&self, frame: CGRect) {
            guarded("TableView setFrame:", || {
                let changed = self.frame() != frame;
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), setFrame: frame] };
                if changed {
                    self.setNeedsLayout();
                }
            });
        }

        /// The kit scroll-surface marker — only `ScrollView` and
        /// `TableView` answer it, so a `UIScrollView` that is not one of
        /// ours (`UITextView`) never counts as a scroll surface (§7.1).
        /// SAFETY: see the module safety note.
        #[unsafe(method(cocoaUiIsScrollSurface))]
        fn is_scroll_surface_override(&self) -> bool {
            true
        }

    }
);

/// The cell whose self-size is the platform's row floor. On iPhone and
/// iPad a bare cell already reports the list row floor (52 pt on iOS 27),
/// and the stock `cell` content configuration overshoots it by its text
/// line (53 pt). Mac Catalyst's bare cell keeps the legacy 44 pt minimum,
/// and there the configured cell carries the convention instead (51.5 pt,
/// #3723).
fn stock_cell(mtm: MainThreadMarker) -> Retained<TableCell> {
    let cell = TableCell::new(mtm);
    if cfg!(target_abi = "macabi") {
        let configuration = UIListContentConfiguration::cellConfiguration(mtm);
        configuration.setText(Some(&NSString::from_str("Row")));
        cell.setContentConfiguration(Some(ProtocolObject::from_ref(&*configuration)));
    }
    cell
}

impl ReportsResponse for TableView {
    fn response_geometry(&self) -> &ResponseGeometry {
        &self.ivars().geometry
    }
}

impl TableView {
    /// The window's keyboard region marked this surface for a region
    /// change — the next layout pass recomputes the keyboard
    /// contribution, and the mark itself queues that pass. Called by
    /// the region's whole-window walk and by `didMoveToWindow` on
    /// re-entry.
    pub(crate) fn mark_keyboard(&self) {
        self.ivars().keyboard.mark();
        self.setNeedsLayout();
    }

    /// Creates a table styled `.insetGrouped` with fixed 16-point horizontal
    /// directional margins, `fromCellEdges` separator references, and the
    /// estimated heights a plain grouped row takes.
    #[must_use]
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        Self::with_style(mtm, TableStyle::InsetGrouped)
    }

    /// Creates a table with the given presentation [`TableStyle`].
    #[must_use]
    pub fn with_style(mtm: MainThreadMarker, style: TableStyle) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TableViewIvars::new(mtm, style));
        // SAFETY: `initWithFrame:style:` is the designated initializer.
        let this: Retained<Self> = unsafe {
            msg_send![super(this), initWithFrame: CGRect::ZERO, style: style.uikit_style()]
        };
        this.setCellLayoutMarginsFollowReadableWidth(false);
        let mut margins = this.directionalLayoutMargins();
        match style {
            TableStyle::Plain => {
                margins.leading = 16.0;
                margins.trailing = 16.0;
                this.setBackgroundColor(Some(&UIColor::systemBackgroundColor()));
                this.setSeparatorStyle(UITableViewCellSeparatorStyle::SingleLine);
                this.setSectionHeaderTopPadding(0.0);
            }
            TableStyle::Inset => {
                margins.leading = 20.0;
                margins.trailing = 20.0;
                this.setBackgroundColor(Some(&UIColor::systemBackgroundColor()));
                this.setSeparatorStyle(UITableViewCellSeparatorStyle::SingleLine);
                this.setSectionHeaderTopPadding(0.0);
            }
            TableStyle::InsetGrouped | TableStyle::Grouped => {
                margins.leading = 16.0;
                margins.trailing = 16.0;
                this.setSeparatorStyle(UITableViewCellSeparatorStyle::SingleLine);
            }
            TableStyle::Sidebar => {
                margins.leading = 12.0;
                margins.trailing = 12.0;
                this.setBackgroundColor(Some(&UIColor::clearColor()));
                this.setSeparatorStyle(UITableViewCellSeparatorStyle::None);
            }
        }
        this.setDirectionalLayoutMargins(margins);
        this.setSeparatorInsetReference(UITableViewSeparatorInsetReference::FromCellEdges);
        // SAFETY: `TableCell` and `TableHeaderFooterView` are the classes the
        // identifiers dequeue.
        unsafe {
            this.registerClass_forCellReuseIdentifier(
                Some(TableCell::class()),
                &NSString::from_str(CELL_REUSE_IDENTIFIER),
            );
            this.registerClass_forHeaderFooterViewReuseIdentifier(
                Some(TableHeaderFooterView::class()),
                &NSString::from_str(HEADER_REUSE_IDENTIFIER),
            );
            this.registerClass_forHeaderFooterViewReuseIdentifier(
                Some(TableHeaderFooterView::class()),
                &NSString::from_str(FOOTER_REUSE_IDENTIFIER),
            );
        }
        this.setEstimatedSectionHeaderHeight(28.0);
        this.setEstimatedSectionFooterHeight(24.0);
        this.setEstimatedRowHeight(44.0);
        this.setDataSource(Some(ProtocolObject::from_ref(&*this)));
        // SAFETY: `TableView` implements `UITableViewDelegate`.
        unsafe { this.setDelegate(Some(ProtocolObject::from_ref(&*this))) };
        this
    }

    /// The presentation style this table was created with.
    #[must_use]
    pub fn table_style(&self) -> TableStyle {
        self.ivars().style
    }

    /// Installs the data source and delegate handler.
    pub fn set_source(&self, source: Rc<dyn TableSource>) {
        self.ivars().source.replace(Some(source));
    }

    /// The row insets a stock list cell takes, from
    /// `UIListContentConfiguration.cell()`'s layout margins.
    #[must_use]
    pub fn theme_row_insets(mtm: MainThreadMarker) -> EdgeInsets {
        let margins = UIListContentConfiguration::cellConfiguration(mtm).directionalLayoutMargins();
        EdgeInsets {
            top: margins.top,
            bottom: margins.bottom,
            left: margins.leading,
            right: margins.trailing,
        }
    }

    /// The default height a stock `UITableViewCell` reports — the minimum a
    /// row takes when `min_row_height` is unset, measured the way a live
    /// table's self-sizing pass measures it: `sizeThatFits` on a detached
    /// cell reports a point less than `systemLayoutSizeFittingSize`, the
    /// measurement `UITableView` actually applies. [`stock_cell`] picks the
    /// cell that carries each platform's own floor (#3723).
    #[must_use]
    pub fn stock_row_height(&self) -> f64 {
        crate::view::fitting_size(&stock_cell(self.mtm())).height
    }

    /// The table's directional layout margins.
    pub fn directional_margins(&self) -> NSDirectionalEdgeInsets {
        self.directionalLayoutMargins()
    }

    /// The width the table's bounds offer a row.
    pub fn bounds_width(&self) -> f64 {
        self.bounds().size.width
    }

    /// Whether the table is in a window.
    pub fn in_window(&self) -> bool {
        self.window().is_some()
    }

    /// `sectionHeaderTopPadding` (iOS 15+): the padding between the
    /// adjusted top inset and the first section's header. Only applies to
    /// `.plain` tables — a no-op on `.insetGrouped`.
    pub fn set_section_header_top_padding(&self, padding: f64) {
        self.setSectionHeaderTopPadding(padding);
    }

    /// `tableHeaderView`: a real view laid out before the first section.
    /// A nil header leaves a ~1 pt top reserve on grouped tables that the
    /// anonymous-section suppression cannot reclaim — an explicit
    /// near-zero-height header removes it (#3913).
    pub fn set_table_header_view(&self, header: &UIView) {
        self.setTableHeaderView(Some(header));
    }

    /// Enters or leaves editing mode.
    pub fn set_editing(&self, editing: bool, animated: bool) {
        self.setEditing_animated(editing, animated);
    }

    /// Whether rows accept taps as selection.
    pub fn set_allows_selection(&self, allows: bool) {
        self.setAllowsSelection(allows);
    }

    /// Whether several rows may stay selected at once.
    pub fn set_allows_multiple_selection(&self, allows: bool) {
        self.setAllowsMultipleSelection(allows);
    }

    /// Re-reads every cell, header, footer, and height.
    pub fn reload_data(&self) {
        self.reloadData();
    }

    /// Applies `deletes`, `inserts` and `moves` as one animated batch —
    /// `.automatic` when `animated`, `.none` otherwise. `claimed_inserts`
    /// names rows whose own structural transition replaces the row
    /// animation: they always insert with `.none`. Batch-update indexing:
    /// `deletes` and each move's source name rows before the batch,
    /// `inserts`, `claimed_inserts` and each move's destination name rows
    /// after it.
    pub fn apply_row_updates(
        &self,
        deletes: &[IndexPath],
        inserts: &[IndexPath],
        claimed_inserts: &[IndexPath],
        moves: &[(IndexPath, IndexPath)],
        animated: bool,
    ) {
        let animation = if animated {
            UITableViewRowAnimation::Automatic
        } else {
            UITableViewRowAnimation::None
        };
        let delete_array = NSArray::from_retained_slice(
            &deletes.iter().map(|i| index_path(*i)).collect::<Vec<_>>(),
        );
        let insert_array = NSArray::from_retained_slice(
            &inserts.iter().map(|i| index_path(*i)).collect::<Vec<_>>(),
        );
        let claimed_array = NSArray::from_retained_slice(
            &claimed_inserts
                .iter()
                .map(|i| index_path(*i))
                .collect::<Vec<_>>(),
        );
        let move_paths: Vec<_> = moves
            .iter()
            .map(|(from, to)| (index_path(*from), index_path(*to)))
            .collect();
        let table = self.retain();
        let updates = RcBlock::new(move || {
            table.deleteRowsAtIndexPaths_withRowAnimation(&delete_array, animation);
            table.insertRowsAtIndexPaths_withRowAnimation(&insert_array, animation);
            table.insertRowsAtIndexPaths_withRowAnimation(
                &claimed_array,
                UITableViewRowAnimation::None,
            );
            for (from, to) in &move_paths {
                table.moveRowAtIndexPath_toIndexPath(from, to);
            }
        });
        // `performBatchUpdates` invokes `updates` synchronously, so the
        // captured `NSArray`s stay alive for the whole batch.
        self.performBatchUpdates_completion(Some(&updates), None);
    }

    /// The rows `UIKit` reports selected.
    pub fn selected_index_paths(&self) -> Vec<IndexPath> {
        self.indexPathsForSelectedRows()
            .map_or_else(Vec::new, |paths| {
                paths.iter().map(|p| table_index(&p)).collect()
            })
    }

    /// Reloads `indexes` — `UIKit` re-asks each row's data in place.
    pub fn reload_rows(&self, indexes: &[IndexPath], animated: bool) {
        let animation = if animated {
            UITableViewRowAnimation::Automatic
        } else {
            UITableViewRowAnimation::None
        };
        let paths = NSArray::from_retained_slice(
            &indexes.iter().map(|i| index_path(*i)).collect::<Vec<_>>(),
        );
        self.reloadRowsAtIndexPaths_withRowAnimation(&paths, animation);
    }

    /// The index path `cell` is placed at, if it is on screen.
    #[must_use]
    pub fn index_path_for_cell(&self, cell: &TableCell) -> Option<IndexPath> {
        self.indexPathForCell(cell).map(|p| table_index(&p))
    }

    /// Selects `index` without scrolling to it.
    pub fn select_row(&self, index: IndexPath, animated: bool) {
        self.selectRowAtIndexPath_animated_scrollPosition(
            Some(&index_path(index)),
            animated,
            UITableViewScrollPosition::None,
        );
    }

    /// Deselects `index`.
    pub fn deselect_row(&self, index: IndexPath, animated: bool) {
        self.deselectRowAtIndexPath_animated(&index_path(index), animated);
    }

    /// Scrolls `index`'s row to the top of the visible rect — unanimated,
    /// or with `UIKit`'s native animated row scroll. Either write takes
    /// over from a flight in progress.
    pub fn scroll_to_row(&self, index: IndexPath, animated: bool) {
        self.ivars().flight.cancel();
        self.scrollToRowAtIndexPath_atScrollPosition_animated(
            &index_path(index),
            UITableViewScrollPosition::Top,
            animated,
        );
    }

    /// The viewport's top edge in content coordinates: the content offset
    /// past the adjusted top inset.
    #[must_use]
    pub fn viewport_top(&self) -> f64 {
        self.contentOffset().y + self.adjustedContentInset().top
    }

    /// The bottom edge of `index`'s row in content coordinates — by
    /// estimate for a row not measured yet.
    #[must_use]
    pub fn row_bottom(&self, index: IndexPath) -> f64 {
        let rect = self.rectForRowAtIndexPath(&index_path(index));
        rect.origin.y + rect.size.height
    }

    /// The content offset that puts `index`'s row top edge at the adjusted
    /// inset top, clamped inside the scrollable range, so a row in the
    /// last screenful resolves to the document's end, matching the range
    /// `scrollToRowAtIndexPath` would clamp to.
    fn row_top_offset(&self, index: IndexPath) -> Point {
        self.layoutIfNeeded();
        let top = self.rectForRowAtIndexPath(&index_path(index)).origin.y
            - self.adjustedContentInset().top;
        ScrollFlight::uikit_clamped(self, Point::new(self.contentOffset().x, top))
    }

    /// Drives the scroll from its current offset to `index`'s row along
    /// `progress` — elapsed seconds to eased fraction — for `duration`
    /// seconds, writing `contentOffset` each display tick so
    /// `scrollViewDidScroll:` observers and lazily loaded rows track the
    /// flight. `UIKit`'s own animation or flick deceleration is frozen
    /// first so it does not fight the clocked writes. The row's offset
    /// re-resolves each tick — `rectForRowAtIndexPath` estimates rows
    /// until they materialize, so the flight chases the corrected
    /// geometry — and the last tick lands through `scroll_to_row`, the
    /// jump itself, so landing equals the jump by construction. A later
    /// request or the user's drag ends it early.
    pub fn animate_scroll_to_row(
        &self,
        index: IndexPath,
        duration: f64,
        progress: Rc<dyn Fn(f64) -> f64>,
    ) {
        ScrollFlight::freeze_scroll(self);
        let from: Point = self.contentOffset().into();
        let resolve = {
            let weak = Weak::from_retained(&self.retain());
            Rc::new(move || {
                let Some(this) = weak.load() else {
                    // The flight lives in the surface's ivars — it cannot
                    // outlive the surface it resolves for.
                    unreachable!("the flight dies with its surface");
                };
                this.row_top_offset(index)
            })
        };
        let land = ScrollFlight::landing(self, move |this: &Self| this.scroll_to_row(index, false));
        self.ivars().flight.begin(
            self,
            from,
            FlightPlan {
                to: resolve,
                land,
                duration,
                progress,
                write: ScrollFlight::uikit_write(self),
            },
        );
    }

    /// Whether a scroll animation is in flight — the native test suite's
    /// probe.
    #[cfg(feature = "native-test")]
    #[must_use]
    pub fn scroll_animation_in_flight(&self) -> bool {
        self.ivars().flight.in_flight()
    }

    /// Installs a stepped clock on this surface's scroll flights and
    /// returns it — the native test suite's hand on flight time. Call it
    /// before the surface's first flight.
    #[cfg(feature = "native-test")]
    #[must_use]
    pub fn install_manual_scroll_clock(&self) -> Rc<crate::native_test::ManualScrollClock> {
        self.ivars().flight.install_manual_clock()
    }

    /// Runs `handler` whenever the scroll position changes, replacing the
    /// previous handler — `scrollViewDidScroll:` covers drags, flights and
    /// animated jumps alike.
    pub fn on_scroll(&self, handler: impl Fn(&Self) + 'static) {
        self.ivars().scroll.replace(Some(Rc::new(handler)));
    }

    /// Runs `handler` after every `UIKit` layout pass — where bounds,
    /// content-size and inset changes land — replacing the previous
    /// handler.
    pub fn set_layout_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.ivars().layout.replace(Some(Rc::new(handler)));
    }

    /// Lays out subviews immediately.
    pub fn layout_if_needed(&self) {
        self.layoutIfNeeded();
    }

    fn dequeue_cell(&self, index_path: &NSIndexPath) -> Retained<TableCell> {
        let cell = self.dequeueReusableCellWithIdentifier_forIndexPath(
            &NSString::from_str(CELL_REUSE_IDENTIFIER),
            index_path,
        );
        let cell = cell
            .downcast::<TableCell>()
            .expect("registered cell class is TableCell");
        cell.set_table_style(self.ivars().style);
        cell
    }

    fn header_footer(
        &self,
        kind: SectionKind,
        section: NSInteger,
    ) -> Option<Retained<TableHeaderFooterView>> {
        let identifier = match kind {
            SectionKind::Header => HEADER_REUSE_IDENTIFIER,
            SectionKind::Footer => FOOTER_REUSE_IDENTIFIER,
        };
        let view = self
            .dequeueReusableHeaderFooterViewWithIdentifier(&NSString::from_str(identifier))?
            .downcast::<TableHeaderFooterView>()
            .expect("registered header-footer class is TableHeaderFooterView");
        let shown = guarded("uikit::table::source.configure_header_footer", || {
            self.ivars().source().is_some_and(|source| {
                source.configure_header_footer(self, &view, kind, section.cast_unsigned())
            })
        });
        shown.then_some(view)
    }

    fn build_swipe_configuration(
        &self,
        cfg: SwipeActionsConfig,
    ) -> Option<Retained<UISwipeActionsConfiguration>> {
        if cfg.actions.is_empty() {
            return None;
        }
        let mtm = self.mtm();
        let mut actions = Vec::with_capacity(cfg.actions.len());
        for item in cfg.actions {
            let handler = Rc::clone(&item.handler);
            let block = RcBlock::new(
                move |_action: NonNull<UIContextualAction>,
                      _view: NonNull<UIView>,
                      completion: NonNull<block2::DynBlock<dyn Fn(Bool)>>| {
                    guarded("uikit::table::swipe_action", || {
                        handler();
                    });
                    // SAFETY: `completion` is a live block `UIKit` handed the
                    // action; it stays valid for this call.
                    unsafe { completion.as_ref() }.call((Bool::YES,));
                },
            );
            let style = if item.destructive {
                UIContextualActionStyle::Destructive
            } else {
                UIContextualActionStyle::Normal
            };
            let title = (!item.title.is_empty()).then(|| NSString::from_str(&item.title));
            // SAFETY: `handler` takes a block the call copies, so the stack
            // block may be dropped once the call returns.
            let action = unsafe {
                UIContextualAction::contextualActionWithStyle_title_handler(
                    style,
                    title.as_deref(),
                    RcBlock::as_ptr(&block).cast(),
                    mtm,
                )
            };
            if let Some(image) = item.image {
                action.setImage(Some(&image));
            }
            if let Some(color) = item.background_color {
                action.setBackgroundColor(Some(&color));
            }
            actions.push(action);
        }
        let array = NSArray::from_retained_slice(&actions);
        let configuration = UISwipeActionsConfiguration::configurationWithActions(&array, mtm);
        configuration.setPerformsFirstActionWithFullSwipe(cfg.allows_full_swipe);
        Some(configuration)
    }

    fn swipe_configuration(&self, index: IndexPath) -> Retained<UISwipeActionsConfiguration> {
        let mtm = self.mtm();
        let this = self.retain();
        let block = RcBlock::new(
            move |_action: NonNull<UIContextualAction>,
                  _view: NonNull<UIView>,
                  completion: NonNull<block2::DynBlock<dyn Fn(Bool)>>| {
                guarded("uikit::table::source.delete_row", || {
                    if let Some(source) = this.ivars().source() {
                        source.delete_row(&this, index);
                    }
                });
                // SAFETY: `completion` is a live block UIKit handed the
                // action; it stays valid for this call.
                unsafe { completion.as_ref() }.call((Bool::YES,));
            },
        );
        // SAFETY: `handler` takes a block the call copies, so the stack
        // block may be dropped once the call returns.
        let action = unsafe {
            UIContextualAction::contextualActionWithStyle_title_handler(
                UIContextualActionStyle::Destructive,
                Some(&NSString::from_str("Delete")),
                RcBlock::as_ptr(&block).cast(),
                mtm,
            )
        };
        let actions = NSArray::from_retained_slice(&[action]);
        UISwipeActionsConfiguration::configurationWithActions(&actions, mtm)
    }
}

impl crate::teardown::HandlerSlots for TableView {
    /// Drops every installed handler — the release boundary of the view's
    /// owner, which reaches it through a [`crate::HandlerTeardown`] guard
    /// the owner keeps.
    ///
    /// Each slot answers `None` afterwards, so a callback `UIKit` delivers
    /// to this view does nothing by construction rather than reaching
    /// state the owner released, and the handlers no longer keep that
    /// state alive: source, scroll, layout — the flight is cancelled and
    /// the keyboard observers cleared so the center no longer holds the
    /// view's entries.
    fn clear_handlers(&self) {
        let ivars = self.ivars();
        ivars.source.replace(None);
        ivars.scroll.replace(None);
        ivars.layout.replace(None);
        ivars.flight.cancel();
        ivars.keyboard.clear();
    }
}

/// A hook a [`TableCell`] fires back into its consumer.
type TableCellHandler = Rc<dyn Fn(&TableCell)>;

/// The per-instance state [`TableCell`] stores.
#[derive(Default)]
pub struct TableCellIvars {
    content: RefCell<Option<Retained<UIView>>>,
    constraints: RefCell<Vec<Retained<NSLayoutConstraint>>>,
    on_layout: RefCell<Option<TableCellHandler>>,
    on_activate: RefCell<Option<TableCellHandler>>,
    payload: RefCell<Option<Box<dyn Any>>>,
    table_style: std::cell::Cell<TableStyle>,
}

impl fmt::Debug for TableCellIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableCellIvars")
            .field("content", &self.content.borrow().is_some())
            .finish_non_exhaustive()
    }
}

define_class!(
    // SAFETY: `UITableViewCell`'s designated initializer for reuse pools is
    // `initWithStyle:reuseIdentifier:`, which `TableCell::new` calls, and the
    // class does not implement `Drop`.
    #[unsafe(super(UITableViewCell))]
    #[thread_kind = MainThreadOnly]
    #[name = "CocoaUiTableCell"]
    #[ivars = TableCellIvars]
    /// A cell mounting one content view inside per-row insets.
    pub struct TableCell;

    unsafe impl NSObjectProtocol for TableCell {}

    impl TableCell {
        #[unsafe(method(layoutSubviews))]
        fn layout_subviews(&self) {
            // SAFETY: the super implementation keeps the cell's chrome laid
            // out before the content hook runs.
            let _: () = unsafe { msg_send![super(self), layoutSubviews] };
            let handler = self.cell_ivars().on_layout.borrow().clone();
            if let Some(handler) = handler {
                guarded("uikit::table::cell.on_layout", || handler(self));
            }
        }

        #[unsafe(method(prepareForReuse))]
        fn prepare_for_reuse(&self) {
            // SAFETY: the super implementation performs the system's reuse
            // bookkeeping before the payload drops.
            let _: () = unsafe { msg_send![super(self), prepareForReuse] };
            self.cell_ivars().payload.take();
        }

        #[unsafe(method(setSelected:animated:))]
        fn set_selected(&self, selected: bool, animated: bool) {
            // SAFETY: the super implementation applies the system's own
            // selected chrome (none, since selection style is `.none`).
            let _: () = unsafe { msg_send![super(self), setSelected: selected, animated: animated] };
            self.apply_selected(selected);
        }

        #[unsafe(method(accessibilityActivate))]
        fn accessibility_activate(&self) -> Bool {
            let handler = self.cell_ivars().on_activate.borrow().clone();
            Bool::new(guarded("uikit::table::cell.on_activate", || {
                handler.is_some_and(|handler| {
                    handler(self);
                    true
                })
            }))
        }
    }
);

impl TableCell {
    /// The cell's ivars, lazily marking `objc2`'s drop flag for reuse-pool
    /// cells: `dequeueReusableCellWithIdentifier:` creates them through
    /// `+alloc` and `initWithStyle:reuseIdentifier:` without `set_ivars`, so
    /// the flag reads `Allocated` — a state `ivars()` panics on under debug
    /// assertions. The zero-filled storage is already a valid
    /// `TableCellIvars` (every field is `None`/empty), so the flag only
    /// needs marking.
    fn cell_ivars(&self) -> &TableCellIvars {
        lazy_ivars(self)
    }

    /// Creates a reuse-pool cell.
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TableCellIvars::default());
        // SAFETY: `initWithStyle:reuseIdentifier:` is the reuse-pool
        // designated initializer.
        let this: Retained<Self> = unsafe {
            msg_send![super(this), initWithStyle: UITableViewCellStyle::Default, reuseIdentifier: Option::<&NSString>::None]
        };
        this.setSelectionStyle(UITableViewCellSelectionStyle::None);
        this.setBackgroundColor(Some(&UIColor::secondarySystemGroupedBackgroundColor()));
        this
    }

    /// Mounts `content` inside the cell's `contentView`, pinned `insets`
    /// inward. `shows_disclosure` toggles the disclosure-indicator accessory.
    pub fn configure(&self, content: &UIView, insets: EdgeInsets, shows_disclosure: bool) {
        let ivars = self.cell_ivars();
        if let Some(old) = ivars.content.replace(Some(content.retain())) {
            old.removeFromSuperview();
        }
        NSLayoutConstraint::deactivateConstraints(
            &NSArray::from_retained_slice(&ivars.constraints.take()),
            self.mtm(),
        );

        let content_view = self.contentView();
        content_view.addSubview(content);
        content.setTranslatesAutoresizingMaskIntoConstraints(false);
        let constraints = vec![
            content
                .leadingAnchor()
                .constraintEqualToAnchor_constant(&content_view.leadingAnchor(), insets.left),
            content
                .topAnchor()
                .constraintEqualToAnchor_constant(&content_view.topAnchor(), insets.top),
            content
                .trailingAnchor()
                .constraintEqualToAnchor_constant(&content_view.trailingAnchor(), -insets.right),
            content
                .bottomAnchor()
                .constraintEqualToAnchor_constant(&content_view.bottomAnchor(), -insets.bottom),
        ];
        NSLayoutConstraint::activateConstraints(
            &NSArray::from_retained_slice(&constraints),
            self.mtm(),
        );
        ivars.constraints.replace(constraints);
        self.setAccessoryType(if shows_disclosure {
            UITableViewCellAccessoryType::DisclosureIndicator
        } else {
            UITableViewCellAccessoryType::None
        });
        self.setNeedsLayout();
    }

    /// The mounted content view.
    pub fn content(&self) -> Option<Retained<UIView>> {
        self.cell_ivars().content.borrow().clone()
    }

    /// Stores `value` in the cell; the previous payload is dropped — and
    /// `prepareForReuse` drops it — so watchers the consumer stores here
    /// release with the reuse.
    pub fn set_payload(&self, value: Box<dyn Any>) {
        *self.cell_ivars().payload.borrow_mut() = Some(value);
    }

    /// Installs the hook `layoutSubviews` fires after the system layout —
    /// where placement proposals and separator insets get resolved.
    pub fn set_layout_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.cell_ivars().on_layout.replace(Some(Rc::new(handler)));
    }

    /// Installs the hook `accessibilityActivate` fires; a cell with a hook
    /// reports it handled the activation.
    pub fn set_activate_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.cell_ivars()
            .on_activate
            .replace(Some(Rc::new(handler)));
    }

    /// The separator's inset.
    pub fn set_separator_inset(&self, inset: EdgeInsets) {
        self.setSeparatorInset(UIEdgeInsets {
            top: inset.top,
            left: inset.left,
            bottom: inset.bottom,
            right: inset.right,
        });
    }

    /// Flags that layout changed mid-pass (a placement proposal arrived).
    pub fn layout_subtree_if_needed(&self) {
        self.layoutIfNeeded();
    }

    /// Sets the enclosing table's presentation style and refreshes the cell's
    /// chrome accordingly.
    pub fn set_table_style(&self, style: TableStyle) {
        self.cell_ivars().table_style.set(style);
        let layer = self.layer();
        if style == TableStyle::Sidebar {
            layer.setCornerRadius(10.0);
            layer.setMasksToBounds(true);
        } else {
            layer.setCornerRadius(0.0);
            layer.setMasksToBounds(false);
        }
        self.apply_selected(self.isSelected());
    }

    fn apply_selected(&self, selected: bool) {
        let style = self.cell_ivars().table_style.get();
        let background = match (style, selected) {
            (TableStyle::Sidebar, true) => UIColor::secondarySystemFillColor(),
            (TableStyle::Sidebar, false) => UIColor::clearColor(),
            (
                TableStyle::Plain
                | TableStyle::Inset
                | TableStyle::InsetGrouped
                | TableStyle::Grouped,
                true,
            ) => UIColor::systemGray4Color(),
            (TableStyle::Plain | TableStyle::Inset, false) => UIColor::systemBackgroundColor(),
            (TableStyle::InsetGrouped | TableStyle::Grouped, false) => {
                UIColor::secondarySystemGroupedBackgroundColor()
            }
        };
        self.setBackgroundColor(Some(&background));
        // SAFETY: the extern statics hold Apple's fixed trait bitmasks.
        let selected_trait = unsafe { UIAccessibilityTraitSelected };
        let mut traits = self.accessibilityTraits(self.mtm());
        if selected {
            traits |= selected_trait;
        } else {
            traits &= !selected_trait;
        }
        self.setAccessibilityTraits(traits, self.mtm());
    }
}

/// The per-instance state [`TableHeaderFooterView`] stores.
#[derive(Default)]
pub struct TableHeaderFooterViewIvars {
    payload: RefCell<Option<Box<dyn Any>>>,
    disclosure: RefCell<Option<Retained<DisclosureButton>>>,
    disclosure_constraints: RefCell<Vec<Retained<NSLayoutConstraint>>>,
    disclosure_target: RefCell<Option<ActionTarget>>,
    label_click: RefCell<Option<GestureAttachment>>,
}

impl fmt::Debug for TableHeaderFooterViewIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableHeaderFooterViewIvars")
            .field("payload", &self.payload.borrow().is_some())
            .field("disclosure", &self.disclosure.borrow().is_some())
            .field(
                "disclosure_constraints",
                &self.disclosure_constraints.borrow().len(),
            )
            .field(
                "disclosure_target",
                &self.disclosure_target.borrow().is_some(),
            )
            .field("label_click", &self.label_click.borrow().is_some())
            .finish()
    }
}

define_class!(
    // SAFETY: `UITableViewHeaderFooterView`'s reuse initializer is
    // `initWithReuseIdentifier:`, which `TableHeaderFooterView::new` calls,
    // and the class does not implement `Drop`.
    #[unsafe(super(UITableViewHeaderFooterView))]
    #[thread_kind = MainThreadOnly]
    #[name = "CocoaUiTableHeaderFooterView"]
    #[ivars = TableHeaderFooterViewIvars]
    /// A header/footer whose text is applied through a
    /// `UIListContentConfiguration`.
    pub struct TableHeaderFooterView;

    unsafe impl NSObjectProtocol for TableHeaderFooterView {}

    impl TableHeaderFooterView {
        #[unsafe(method(prepareForReuse))]
        fn prepare_for_reuse(&self) {
            // SAFETY: the super implementation restores default state.
            let _: () = unsafe { msg_send![super(self), prepareForReuse] };
            self.clear_collapsible();
            self.view_ivars().payload.take();
        }
    }
);

impl TableHeaderFooterView {
    /// The view's ivars, lazily marking `objc2`'s drop flag for reuse-pool
    /// views: `dequeueReusableHeaderFooterViewWithIdentifier:` creates them
    /// through `+alloc` and `initWithReuseIdentifier:` without `set_ivars`.
    /// The zero-filled storage is already a valid
    /// `TableHeaderFooterViewIvars`, so the flag only needs marking.
    fn view_ivars(&self) -> &TableHeaderFooterViewIvars {
        lazy_ivars(self)
    }

    /// Creates a reuse-pool view.
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TableHeaderFooterViewIvars::default());
        // SAFETY: `initWithReuseIdentifier:` is the reuse-pool designated
        // initializer.
        unsafe { msg_send![super(this), initWithReuseIdentifier: Option::<&NSString>::None] }
    }

    /// Applies `text` as the header- or footer-styled content configuration.
    pub fn set_text(&self, text: &NSString, kind: SectionKind) {
        let mtm = self.mtm();
        let configuration = match kind {
            SectionKind::Header => UIListContentConfiguration::headerConfiguration(mtm),
            SectionKind::Footer => UIListContentConfiguration::footerConfiguration(mtm),
        };
        configuration.setText(Some(text));
        self.setContentConfiguration(Some(ProtocolObject::from_ref(&*configuration)));
        if let Some(disclosure) = self.view_ivars().disclosure.borrow().as_ref() {
            disclosure.set_accessibility_label(&text.to_string());
        }
    }

    /// Removes any mounted disclosure affordance (used on reuse or for
    /// non-collapsible headers/footers).
    pub fn clear_collapsible(&self) {
        let ivars = self.view_ivars();
        if let Some(old) = ivars.disclosure.borrow_mut().take() {
            old.removeFromSuperview();
        }
        NSLayoutConstraint::deactivateConstraints(
            &NSArray::from_retained_slice(&ivars.disclosure_constraints.replace(Vec::new())),
            self.mtm(),
        );
        ivars.disclosure_target.replace(None);
        ivars.label_click.replace(None);
    }

    /// Mounts a native `UIKit` disclosure chevron button on this header and
    /// wires tapping the header or button to `on_toggle`.
    pub fn set_collapsible(&self, expanded: bool, label: &str, on_toggle: impl Fn(bool) + 'static) {
        self.clear_collapsible();
        let mtm = self.mtm();
        let button = DisclosureButton::new(mtm, expanded);
        button.set_tint(&UIColor::secondaryLabelColor());
        button.set_accessibility_label(label);
        button.setTranslatesAutoresizingMaskIntoConstraints(false);
        let content_view = self.contentView();
        content_view.addSubview(&button);
        let constraints = vec![
            button
                .trailingAnchor()
                .constraintEqualToAnchor_constant(&content_view.trailingAnchor(), -12.0),
            button
                .centerYAnchor()
                .constraintEqualToAnchor(&content_view.centerYAnchor()),
        ];
        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&constraints), mtm);
        let target = button.on_change({
            let weak = Weak::from_retained(&button);
            move |_| {
                if let Some(btn) = weak.load() {
                    let next = btn.is_expanded();
                    btn.set_expanded(next);
                    on_toggle(next);
                }
            }
        });
        let label_click = attach_label_click(&content_view, button.clone());
        let ivars = self.view_ivars();
        ivars.disclosure_constraints.replace(constraints);
        ivars.disclosure_target.replace(Some(target));
        ivars.label_click.replace(Some(label_click));
        ivars.disclosure.replace(Some(button));
    }

    /// Updates the mounted disclosure chevron's visual and accessibility state.
    pub fn set_expanded(&self, expanded: bool) {
        if let Some(disclosure) = self.view_ivars().disclosure.borrow().as_ref() {
            disclosure.set_expanded(expanded);
        }
    }

    /// The mounted disclosure button on a collapsible header, if any.
    #[must_use]
    pub fn disclosure_button(&self) -> Option<Retained<DisclosureButton>> {
        self.view_ivars().disclosure.borrow().clone()
    }

    /// Stores `value` in the view; the previous payload is dropped — and
    /// `prepareForReuse` drops the current one, so watchers the consumer
    /// stores here are released when the cell is recycled.
    pub fn set_payload(&self, value: Box<dyn Any>) {
        *self.view_ivars().payload.borrow_mut() = Some(value);
    }
}

/// The ivars of a `define_class` type the `UIKit` reuse pool can create:
/// `+alloc` zero-fills the storage — already a valid `Default`-shaped ivar
/// state for `Option`/`Vec`/`Cell` fields — while `objc2`'s `drop_flag`
/// still reads `Allocated`, which `ivars()` panics on under debug
/// assertions. This marks it `InitializedIvars` once, then reads the
/// storage at the `ivars` ivar's offset.
fn lazy_ivars<T>(this: &T) -> &T::Ivars
where
    T: ClassType + DefinedClass,
{
    let cls = T::class();
    let ivars_offset = cls
        .instance_variable(c"ivars")
        .expect("objc2 stores DefinedClass ivars under the `ivars` ivar")
        .offset();
    if let Some(flag) = cls.instance_variable(c"drop_flag") {
        // SAFETY: `drop_flag` is objc2's one-byte ivar-state marker at a
        // valid in-object offset; `0x00` is `Allocated` and `0x0f` is
        // `InitializedIvars`. The zero-filled storage is already a valid
        // `T::Ivars`, so marking it records what is already true.
        unsafe {
            let slot = std::ptr::from_ref::<T>(this)
                .cast::<u8>()
                .offset(flag.offset())
                .cast_mut();
            if *slot == 0x00 {
                *slot = 0x0f;
            }
        }
    }
    // SAFETY: the `ivars` ivar is the storage `#[ivars = T::Ivars]`
    // registers, so the offset addresses a correctly aligned `T::Ivars`;
    // freshly allocated objects hold it zero-filled — a valid ivar state
    // for `Option`/`Vec`/`Cell` fields — and `set_ivars` objects hold it
    // initialized.
    unsafe {
        &*std::ptr::from_ref::<T>(this)
            .cast::<u8>()
            .offset(ivars_offset)
            .cast::<T::Ivars>()
    }
}
