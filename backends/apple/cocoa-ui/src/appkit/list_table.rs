//! The `AppKit` table: an `NSScrollView` wrapping an `NSTableView` whose
//! data source and delegate are the scroll view itself.
//!
//! [`TableView`] is the leaf surface a list renders into. The wrapped
//! [`InnerTable`] (`table_view()`) holds a single `content` column and
//! answers the `NSTableViewDataSource`/`NSTableViewDelegate` callbacks by
//! forwarding to the [`TableSource`] the consumer installs; the scroll view
//! owns the scroll chrome (vertical scroller, autohide, content insets)
//! and is flipped so document space is top-left origin. `InnerTable` also
//! bounds the accessibility rows it vends to realized or selected rows so
//! an assistive tree walk cannot materialize every row of a large list.
//!
//! [`TableRowView`] is the `NSTableRowView` that draws a hairline separator
//! under a row when its consumer installs a separator handler, and answers
//! `isEmphasized` from the key state of the window it is in — pointer
//! clicks on a table's rows go to the row content, not to first responder,
//! so selection emphasis has to read the window directly.
//!
//! [`RowContainer`] is the per-row cell view: it mounts one content view
//! inside insets and can present an inline delete button.
//!
//! `TableView` answers `cocoaUiIsSidebarContent` as a KVC-read/write pair
//! (`setCocoaUiIsSidebarContent:`) so a Swift-side owner can tell the table
//! it draws a sidebar's contents — the translucent material behind it means
//! the table must paint no background and take the source-list row chrome.
//!
//! # Safety
//!
//! `unsafe` here subclasses `NSScrollView`/`NSTableRowView`/`NSView`, calls
//! `super`, forwards `AppKit` callbacks into the stored `Rc` handlers, and
//! builds `NSPasteboardItem`s for drags. The superclasses are main-thread
//! classes and every class is marked `MainThreadOnly`; every override guards
//! the handler call with [`crate::callback::guarded`].

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::ptr::NonNull;
use std::rc::Rc;

use block2::RcBlock;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send};
use objc2_app_kit::{
    NSAccessibilityIndexAttribute, NSAccessibilityRoleAttribute, NSAccessibilityRowRole,
    NSBezelStyle, NSBezierPath, NSButton, NSColor, NSControlTextEditingDelegate, NSDragOperation,
    NSDraggingInfo, NSFont, NSImage, NSLayoutConstraint, NSPasteboardItem, NSPasteboardType,
    NSPasteboardWriting, NSRectFill, NSScrollView, NSTableColumn, NSTableRowActionEdge,
    NSTableRowView, NSTableView, NSTableViewAnimationOptions, NSTableViewDataSource,
    NSTableViewDelegate, NSTableViewDropOperation, NSTableViewRowAction, NSTableViewRowActionStyle,
    NSTableViewSelectionHighlightStyle, NSTableViewStyle, NSTextField, NSView,
};
use objc2_foundation::{
    NSArray, NSIndexSet, NSInteger, NSMutableIndexSet, NSNotFound, NSNotification,
    NSObjectProtocol, NSPoint, NSRange, NSRect, NSSize, NSString,
};

use crate::ActionTarget;
use crate::appkit::disclosure::{DisclosureButton, attach_label_click};
use crate::appkit::gesture::GestureAttachment;
use crate::callback::guarded;
use crate::geometry::{EdgeInsets, Point};
use crate::notification::NotificationObserver;
use crate::response::{ReportsResponse, ResponseGeometry};
use crate::scroll_flight::{FlightPlan, ScrollFlight};

/// The table's content-bearing column identifier.
const COLUMN_IDENTIFIER: &str = "content";

/// The space the list gains between its top safe-area edge and the first
/// row — `SwiftUI`'s breathing room above the first row, which scrolls
/// away with the rows. A list opening on a section header puts the gap
/// below that header instead (see [`TableView::TOP_GAP`]).
const TOP_GAP: f64 = 10.0;

/// Logical horizontal edge of a row that reveals trackpad swipe actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwipeEdge {
    /// Leading edge (`NSTableRowActionEdge::Leading`).
    Leading,
    /// Trailing edge (`NSTableRowActionEdge::Trailing`).
    Trailing,
}

/// One row swipe action presented through `NSTableViewRowAction`.
pub struct SwipeActionItem {
    /// Title shown on the action button.
    pub title: String,
    /// Optional icon image shown alongside the title.
    pub image: Option<Retained<NSImage>>,
    /// Optional background tint colour; `None` keeps `AppKit`'s default for the style.
    pub background_color: Option<Retained<NSColor>>,
    /// Whether the action uses `NSTableViewRowActionStyle::Destructive`.
    pub destructive: bool,
    /// Invoked when the user triggers this row action.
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

/// The data the wrapped `NSTableView` reads rows from — the list's model.
///
/// All methods are called on the main thread. `rows`, `view_for_row`,
/// `row_view` and `row_height` are asked by `AppKit` during tiling and must
/// answer cheaply; `view_for_row` is where a row's view materializes.
pub trait TableSource {
    /// The number of rows (flat entries) the table currently presents.
    fn rows(&self, table: &TableView) -> usize;

    /// The cell view for `row`, or `None` for an empty row.
    fn view_for_row(&self, table: &TableView, row: usize) -> Option<Retained<NSView>>;

    /// The row view (background/separator chrome) for `row`; `None` takes
    /// `AppKit`'s default.
    fn row_view(&self, table: &TableView, row: usize) -> Option<Retained<TableRowView>> {
        let _ = (table, row);
        None
    }

    /// The height `row` reports.
    fn row_height(&self, table: &TableView, row: usize) -> f64;

    /// Whether `row` draws as a group row.
    fn is_group_row(&self, table: &TableView, row: usize) -> bool {
        let _ = (table, row);
        false
    }

    /// Whether `row` is content an assistive client may see. A row that
    /// only reserves space answers `false` and is left out of the table's
    /// accessibility rows and children.
    fn is_accessibility_element(&self, table: &TableView, row: usize) -> bool {
        let _ = (table, row);
        true
    }

    /// Whether a pointer click may select `row`.
    fn should_select(&self, table: &TableView, row: usize) -> bool {
        let _ = (table, row);
        true
    }

    /// The table's selection changed.
    fn selection_did_change(&self, table: &TableView) {
        let _ = table;
    }

    /// The drag payload `row` contributes, or `None` when the row is not
    /// draggable. The string is written to the pasteboard under the first
    /// registered drag type.
    fn dragged_payload(&self, table: &TableView, row: usize) -> Option<String> {
        let _ = (table, row);
        None
    }

    /// Whether a drop landing above `row` (`on_row == false`) or on it with
    /// `payload` is acceptable.
    fn validate_drop(&self, table: &TableView, row: usize, on_row: bool, payload: &str) -> bool {
        let _ = (table, row, on_row, payload);
        false
    }

    /// The drop landed on `row` carrying `payload`; return whether it was
    /// accepted.
    fn accept_drop(&self, table: &TableView, row: usize, payload: &str) -> bool {
        let _ = (table, row, payload);
        false
    }

    /// Native trackpad swipe actions for `row` on `edge`
    /// (`tableView:rowActionsForRow:edge:`). Defaults to none.
    fn swipe_actions(
        &self,
        table: &TableView,
        row: usize,
        edge: SwipeEdge,
    ) -> Vec<SwipeActionItem> {
        let _ = (table, row, edge);
        Vec::new()
    }
}

/// Visual presentation style for an `AppKit` [`TableView`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TableStyle {
    /// Platform default (`NSTableViewStyle::FullWidth`).
    #[default]
    Automatic,
    /// Edge-to-edge rows (`NSTableViewStyle::Plain`).
    Plain,
    /// Horizontally inset rows (`NSTableViewStyle::Inset`).
    Inset,
    /// Grouped sections presented as rounded, horizontally inset cards.
    InsetGrouped,
    /// Grouped sections separated into full-width bands.
    Grouped,
    /// Source-list sidebar (`NSTableViewStyle::SourceList`, clear background,
    /// unemphasised selection pill).
    Sidebar,
}

/// Which corners of a [`TableRowView`] round when drawing an inset-grouped card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum RowCardPosition {
    /// No card surface (regular row).
    #[default]
    None,
    /// Sole row in its section — all four corners round.
    Single,
    /// First row in a multi-row section — top corners round.
    First,
    /// Interior row in a multi-row section — square corners.
    Middle,
    /// Last row in a multi-row section — bottom corners round.
    Last,
}

/// The handler [`TableView`] calls after `AppKit` lays it out.
type LayoutHandler = Rc<dyn Fn(&TableView)>;
/// The handler [`TableView`] calls when it moves between windows.
type WindowHandler = Rc<dyn Fn(&TableView)>;

/// The per-instance state [`TableView`] stores.
pub struct TableViewIvars {
    /// The installed row provider.
    source: RefCell<Option<Rc<dyn TableSource>>>,
    /// The wrapped `NSTableView`.
    table: RefCell<Option<Retained<NSTableView>>>,
    /// The drag types `set_drag_types` registered, in order.
    drag_types: RefCell<Vec<Retained<NSString>>>,
    /// Post-layout hook (column-width tracking).
    layout: RefCell<Option<LayoutHandler>>,
    /// Window-attach hook (key-state observation).
    window: RefCell<Option<WindowHandler>>,
    /// The active table presentation style.
    style: Cell<TableStyle>,
    /// The scroll animation state: at most one flight per surface.
    flight: Rc<ScrollFlight>,
    /// Ends a flight when the user's live scroll reports a bounds change.
    live_scroll: RefCell<Vec<NotificationObserver>>,
    /// How the list was placed as a leaf, and its response rectangle.
    geometry: ResponseGeometry,
}

impl TableViewIvars {
    /// The state for one instance; `mtm` binds the frame clock to the
    /// main thread.
    fn new(mtm: MainThreadMarker) -> Self {
        Self {
            source: RefCell::new(None),
            table: RefCell::new(None),
            drag_types: RefCell::new(Vec::new()),
            layout: RefCell::new(None),
            window: RefCell::new(None),
            style: Cell::new(TableStyle::Automatic),
            flight: ScrollFlight::new(mtm),
            live_scroll: RefCell::new(Vec::new()),
            geometry: ResponseGeometry::default(),
        }
    }
}

impl fmt::Debug for TableViewIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableViewIvars")
            .field("source", &self.source.borrow().is_some())
            .field("style", &self.style.get())
            .finish_non_exhaustive()
    }
}

impl TableViewIvars {
    /// The installed source, if any.
    fn source(&self) -> Option<Rc<dyn TableSource>> {
        self.source.borrow().as_ref().cloned()
    }
}

/// The per-instance state [`InnerTable`] stores — none: the accessibility
/// overrides read `NSTableView`'s own realized-row and selection state.
pub struct InnerTableIvars {}

define_class!(
    // SAFETY: `NSTableView`'s designated initializer is `initWithFrame:`,
    // which `InnerTable::new` calls, and the class does not implement `Drop`.
    #[unsafe(super(NSTableView))]
    #[name = "CocoaUiListInnerTable"]
    #[thread_kind = MainThreadOnly]
    #[ivars = InnerTableIvars]
    /// The `NSTableView` a [`TableView`] wraps.
    ///
    /// `AppKit` vends an `NSTableRow` accessibility proxy for every row in
    /// the table, realized or not, and an unrealized row's cell child
    /// materializes the row when an assistive client asks that child for
    /// children — the mock resolves through
    /// `viewAtColumn:row:makeIfNecessary:YES`. On a 200,000-row list a
    /// bounded accessibility walk then realizes every row and times out
    /// (water-rs/waterui#1489). The overrides bound the rows they vend:
    /// the generic children queries keep only realized rows, so a tree
    /// walk cannot reach an unrealized row's cell; `accessibilityRows`
    /// keeps realized and selected rows so the row model and selection
    /// remain readable; and `accessibilitySelectedRows` is left alone
    /// because `AppKit` builds its proxies independently — a selected row
    /// stays reportable without being walkable.
    pub struct InnerTable;

    unsafe impl NSObjectProtocol for InnerTable {}

    impl InnerTable {
        // SAFETY: see the module safety note.
        #[unsafe(method_id(accessibilityRows))]
        fn accessibility_rows_override(&self) -> Option<Retained<NSArray>> {
            // SAFETY: `super` answers the table's own row proxies.
            let rows: Option<Retained<NSArray>> =
                unsafe { msg_send![super(self), accessibilityRows] };
            rows.map(|rows| self.exposed_elements(&rows, true))
        }

        // SAFETY: see the module safety note.
        #[unsafe(method_id(accessibilityChildren))]
        fn accessibility_children_override(&self) -> Option<Retained<NSArray>> {
            // SAFETY: `super` answers the table's own children.
            let children: Option<Retained<NSArray>> =
                unsafe { msg_send![super(self), accessibilityChildren] };
            children.map(|children| self.exposed_elements(&children, false))
        }

        // SAFETY: see the module safety note.
        #[unsafe(method_id(accessibilityChildrenInNavigationOrder))]
        fn accessibility_children_in_navigation_order_override(
            &self,
        ) -> Option<Retained<NSArray>> {
            // SAFETY: `super` answers the table's own children.
            let children: Option<Retained<NSArray>> = unsafe {
                msg_send![super(self), accessibilityChildrenInNavigationOrder]
            };
            children.map(|children| self.exposed_elements(&children, false))
        }
    }
);

impl InnerTable {
    /// Creates the wrapped table; `TableView::new` wires the column, data
    /// source and delegate.
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(InnerTableIvars {});
        // SAFETY: `initWithFrame:` is `NSTableView`'s designated initializer.
        unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] }
    }

    /// `elements` minus the `AXRow` elements for rows an assistive walk
    /// must not reach, because reaching an unrealized row's cell child
    /// would materialize it. `keep_selected` retains selected-but-unrealized
    /// rows: the row model keeps selection reachable, while the generic
    /// children list — what a recursive tree walk descends — does not.
    fn exposed_elements(&self, elements: &NSArray, keep_selected: bool) -> Retained<NSArray> {
        let exposed: Vec<Retained<AnyObject>> = elements
            .to_vec()
            .into_iter()
            .filter(|element| {
                row_index(element).is_none_or(|row| self.exposes_row(row, keep_selected))
            })
            .collect();
        NSArray::from_retained_slice(&exposed)
    }

    /// Whether `row` stays visible to assistive clients: a realized row is
    /// already materialized, and — under `keep_selected` — a selected row
    /// remains reachable so selection can be read and moved.
    fn exposes_row(&self, row: NSInteger, keep_selected: bool) -> bool {
        row >= 0
            && row < self.numberOfRows()
            && self.is_content_row(row)
            && (self.rowViewAtRow_makeIfNecessary(row, false).is_some()
                || (keep_selected && self.isRowSelected(row)))
    }

    /// Whether the table's source counts `row` as content rather than
    /// reserved space.
    fn is_content_row(&self, row: NSInteger) -> bool {
        let Some(table) = self
            .enclosingScrollView()
            .and_then(|scroll| scroll.downcast::<TableView>().ok())
        else {
            return true;
        };
        table
            .ivars()
            .source()
            .is_none_or(|source| source.is_accessibility_element(&table, row.cast_unsigned()))
    }
}

/// The row index an accessibility element proxies, or `None` when the
/// element is not an `AXRow` (a column element, a header, a scroller).
fn row_index(element: &AnyObject) -> Option<NSInteger> {
    // SAFETY: `accessibilityAttributeValue:` is the informal `NSObject`
    // category's generic attribute getter and answers `nil` for attributes
    // the element does not vend. `NSTableRow` proxies implement the legacy
    // attribute getters, not the modern `accessibilityRole` /
    // `accessibilityIndex` selectors, so the attributes are queried
    // directly.
    let role: Option<Retained<AnyObject>> =
        unsafe { msg_send![element, accessibilityAttributeValue: NSAccessibilityRoleAttribute] };
    let is_row = role
        .and_then(|role| role.downcast::<NSString>().ok())
        // SAFETY: the role attribute constant is a plain `NSString` static.
        .is_some_and(|role| role.isEqualToString(unsafe { NSAccessibilityRowRole }));
    if !is_row {
        return None;
    }
    // SAFETY: the same generic getter, for the row's index attribute.
    let index: Option<Retained<AnyObject>> =
        unsafe { msg_send![element, accessibilityAttributeValue: NSAccessibilityIndexAttribute] };
    index.and_then(|index| {
        // SAFETY: the index attribute is vended as an `NSNumber`.
        let index: NSInteger = unsafe { msg_send![&*index, integerValue] };
        (index >= 0).then_some(index)
    })
}

define_class!(
    // SAFETY: `NSScrollView`'s designated initializer is `initWithFrame:`,
    // which `TableView::new` calls, and the class does not implement `Drop`.
    #[unsafe(super(NSScrollView))]
    #[name = "CocoaUiListTableView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = TableViewIvars]
    /// A scroll view hosting a single-column `NSTableView` that sources its
    /// rows from an installed [`TableSource`].
    pub struct TableView;

    unsafe impl NSObjectProtocol for TableView {}

    // SAFETY: every `NSControlTextEditingDelegate` method is optional; the
    // table has no editable text cells.
    unsafe impl NSControlTextEditingDelegate for TableView {}

    // SAFETY: `NSTableViewDataSource`'s required `numberOfRowsInTableView`
    // is answered from the installed source; the optional drag methods are
    // answered the same way, and the pasteboard item is built locally.
    unsafe impl NSTableViewDataSource for TableView {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, _table_view: &NSTableView) -> NSInteger {
            self.ivars()
                .source()
                .map_or(0, |source| source.rows(self).cast_signed())
        }

        #[unsafe(method_id(tableView:pasteboardWriterForRow:))]
        fn pasteboard_writer(
            &self,
            _table_view: &NSTableView,
            row: NSInteger,
        ) -> Option<Retained<ProtocolObject<dyn NSPasteboardWriting>>> {
            let item = self
                .ivars()
                .source()
                .and_then(|source| source.dragged_payload(self, row.cast_unsigned()))
                .and_then(|payload| {
                    let drag_types = self.ivars().drag_types.borrow();
                    drag_types.first().map(|drag_type| {
                        let item = NSPasteboardItem::new();
                        item.setString_forType(&NSString::from_str(&payload), drag_type);
                        item
                    })
                });
            item.map(ProtocolObject::from_retained)
        }

        #[unsafe(method(tableView:validateDrop:proposedRow:proposedDropOperation:))]
        fn validate_drop(
            &self,
            _table_view: &NSTableView,
            info: &ProtocolObject<dyn NSDraggingInfo>,
            row: NSInteger,
            drop_operation: NSTableViewDropOperation,
        ) -> NSDragOperation {
            let Some(source) = self.ivars().source() else {
                return NSDragOperation::None;
            };
            let Some(payload) = self.drag_payload(info) else {
                return NSDragOperation::None;
            };
            let on_row = drop_operation == NSTableViewDropOperation::On;
            if source.validate_drop(self, row.cast_unsigned(), on_row, &payload) {
                NSDragOperation::Move
            } else {
                NSDragOperation::None
            }
        }

        #[unsafe(method(tableView:acceptDrop:row:dropOperation:))]
        fn accept_drop(
            &self,
            _table_view: &NSTableView,
            info: &ProtocolObject<dyn NSDraggingInfo>,
            row: NSInteger,
            _drop_operation: NSTableViewDropOperation,
        ) -> Bool {
            let Some(source) = self.ivars().source() else {
                return Bool::NO;
            };
            let Some(payload) = self.drag_payload(info) else {
                return Bool::NO;
            };
            Bool::new(source.accept_drop(self, row.cast_unsigned(), &payload))
        }
    }

    // SAFETY: `NSTableViewDelegate` methods only forward to the installed
    // source; the returned views are the ones the source built.
    unsafe impl NSTableViewDelegate for TableView {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        fn view_for_row(
            &self,
            _table_view: &NSTableView,
            _column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<NSView>> {
            self.ivars()
                .source()
                .and_then(|source| source.view_for_row(self, row.cast_unsigned()))
        }

        #[unsafe(method_id(tableView:rowViewForRow:))]
        fn row_view_for_row(
            &self,
            _table_view: &NSTableView,
            row: NSInteger,
        ) -> Option<Retained<NSTableRowView>> {
            self.ivars().source().and_then(|source| {
                source
                    .row_view(self, row.cast_unsigned())
                    .map(Retained::into_super)
            })
        }

        #[unsafe(method(tableView:heightOfRow:))]
        fn height_of_row(&self, _table_view: &NSTableView, row: NSInteger) -> f64 {
            self.ivars()
                .source()
                .map_or(0.0, |source| source.row_height(self, row.cast_unsigned()))
        }

        #[unsafe(method(tableView:isGroupRow:))]
        fn is_group_row(&self, _table_view: &NSTableView, row: NSInteger) -> bool {
            self.ivars()
                .source()
                .is_some_and(|source| source.is_group_row(self, row.cast_unsigned()))
        }

        #[unsafe(method(tableView:shouldSelectRow:))]
        fn should_select_row(&self, _table_view: &NSTableView, row: NSInteger) -> bool {
            self.ivars()
                .source()
                .is_some_and(|source| source.should_select(self, row.cast_unsigned()))
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_did_change(&self, _notification: &NSNotification) {
            guarded("TableView selectionDidChange", || {
                if let Some(source) = self.ivars().source() {
                    source.selection_did_change(self);
                }
            });
        }

        #[unsafe(method_id(tableView:rowActionsForRow:edge:))]
        fn row_actions_for_row(
            &self,
            table_view: &NSTableView,
            row: NSInteger,
            edge: NSTableRowActionEdge,
        ) -> Retained<NSArray<NSTableViewRowAction>> {
            let swipe_edge = match edge {
                NSTableRowActionEdge::Leading => SwipeEdge::Leading,
                _ => SwipeEdge::Trailing,
            };
            let items = guarded("TableView rowActionsForRow", || {
                self.ivars().source().map_or_else(Vec::new, |source| {
                    source.swipe_actions(self, row.cast_unsigned(), swipe_edge)
                })
            });
            let mut actions = Vec::with_capacity(items.len());
            for item in items {
                let handler = Rc::clone(&item.handler);
                let table = table_view.retain();
                let block = RcBlock::new(
                    move |_action: NonNull<NSTableViewRowAction>, _row: NSInteger| {
                        guarded("TableView rowAction handler", || {
                            handler();
                            table.setRowActionsVisible(false);
                        });
                    },
                );
                let style = if item.destructive {
                    NSTableViewRowActionStyle::Destructive
                } else {
                    NSTableViewRowActionStyle::Regular
                };
                let action = NSTableViewRowAction::rowActionWithStyle_title_handler(
                    style,
                    &NSString::from_str(&item.title),
                    &block,
                );
                if let Some(image) = item.image {
                    action.setImage(Some(&image));
                }
                if let Some(color) = item.background_color {
                    action.setBackgroundColor(Some(&color));
                }
                actions.push(action);
            }
            NSArray::from_retained_slice(&actions)
        }
    }

    impl TableView {
        /// Flipped document space: the table's origin is its top edge.
        #[unsafe(method(isFlipped))]
        fn is_flipped_override(&self) -> bool {
            true
        }

        /// Keeps `AppKit`'s resize, counted as the flight's own writes: it
        /// re-tiles the clip and resizes the table with it, and the clip's
        /// re-clamp to the new document frame is `AppKit`'s correction,
        /// never the user's scroll.
        #[unsafe(method(setFrameSize:))]
        fn set_frame_size_override(&self, new_size: NSSize) {
            guarded("TableView setFrameSize", || {
                self.ivars().flight.own_writes(|| {
                    // SAFETY: see the module safety note.
                    let _: () = unsafe { msg_send![super(self), setFrameSize: new_size] };
                });
            });
        }

        /// Commits the list's response geometry, insets the rows by the
        /// safe area and the list's top gap, keeps `AppKit`'s layout — its
        /// clip corrections counted as the flight's own writes — then
        /// reports it so the consumer can track the content width onto the
        /// column. The commit opens the pass: resolving the response
        /// measures the table's own content, which must not re-enter
        /// `AppKit` from inside its layout.
        #[unsafe(method(layout))]
        fn layout_override(&self) {
            guarded("TableView layout", || {
                self.ivars().geometry.commit(self);
                self.ivars().flight.own_writes(|| {
                    super::scroll::layout_with_safe_area_insets(self, self.top_gap(), || {
                        // SAFETY: see the module safety note.
                        let _: () = unsafe { msg_send![super(self), layout] };
                    });
                });
                if let Some(handler) = self.ivars().layout.borrow().as_ref().cloned() {
                    handler(self);
                }
            });
        }

        /// The response rectangle, or what `.a11y_geometry` names, once
        /// the list's placement committed one.
        #[unsafe(method(accessibilityFrame))]
        fn accessibility_frame_override(&self) -> NSRect {
            guarded("TableView accessibilityFrame", || {
                self.ivars()
                    .geometry
                    .accessibility_frame(self)
                    // SAFETY: see the module safety note.
                    .unwrap_or_else(|| unsafe { msg_send![super(self), accessibilityFrame] })
            })
        }

        /// Window changes swap the consumer's key-state observation and
        /// land a flight the window the clock armed on no longer hosts.
        #[unsafe(method(viewDidMoveToWindow))]
        fn view_did_move_to_window(&self) {
            guarded("TableView viewDidMoveToWindow", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), viewDidMoveToWindow] };
                self.ivars().flight.land();
                if let Some(handler) = self.ivars().window.borrow().as_ref().cloned() {
                    handler(self);
                }
            });
        }

        // SAFETY: exposed as a KVC pair so a Swift owner can restyle the
        // table for sidebar contents without knowing this class.
        #[unsafe(method(cocoaUiIsSidebarContent))]
        fn cocoa_ui_is_sidebar_content(&self) -> bool {
            self.is_sidebar()
        }

        // SAFETY: see above — `setValue:forKey:` resolves this setter for
        // the `cocoaUiIsSidebarContent` key.
        #[unsafe(method(setCocoaUiIsSidebarContent:))]
        fn set_cocoa_ui_is_sidebar_content(&self, sidebar: bool) {
            self.set_sidebar(sidebar);
        }
    }
);

impl ReportsResponse for TableView {
    fn response_geometry(&self) -> &ResponseGeometry {
        &self.ivars().geometry
    }
}

impl TableView {
    /// The breathing room above the list's first row, in points — the
    /// platform list's top inset. A list that opens on a section header
    /// seats the header at the very top and leaves the gap to its source
    /// (a spacer row below the header), as `SwiftUI`'s sectioned list does.
    pub const TOP_GAP: f64 = TOP_GAP;

    /// Extracts the string drag payload from `info` using the table's first
    /// registered drag type.
    fn drag_payload(&self, info: &ProtocolObject<dyn NSDraggingInfo>) -> Option<String> {
        let drag_types = self.ivars().drag_types.borrow();
        let drag_type = drag_types.first()?;
        let items = info.draggingPasteboard().pasteboardItems()?;
        items
            .firstObject()?
            .stringForType(drag_type)
            .map(|text| text.to_string())
    }

    /// The gap this table insets its content by: [`Self::TOP_GAP`], or
    /// none when a non-sidebar list's first row is a group row.
    fn top_gap(&self) -> f64 {
        let opens_on_group_row = !self.is_sidebar()
            && self
                .ivars()
                .source()
                .is_some_and(|source| source.rows(self) > 0 && source.is_group_row(self, 0));
        if opens_on_group_row { 0.0 } else { TOP_GAP }
    }

    /// A list-shaped table: one `content` column, no header, `fullWidth`
    /// rows, zero intercell spacing, text-background fill, autohiding
    /// vertical scroller, and content inset by the safe area plus a top
    /// gap that scrolls away.
    #[must_use]
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TableViewIvars::new(mtm));
        // SAFETY: standard `NSScrollView` init on a main-thread class.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        this.setContentView(&super::scroll::FlightClipView::new(
            mtm,
            &this.ivars().flight,
        ));

        let table = InnerTable::new(mtm);
        let column = NSTableColumn::initWithIdentifier(
            NSTableColumn::alloc(mtm),
            &NSString::from_str(COLUMN_IDENTIFIER),
        );
        table.addTableColumn(&column);
        table.setHeaderView(None);
        // SAFETY: `this` implements both protocols; the table stores its
        // data source and delegate weakly, as `AppKit` documents.
        unsafe {
            table.setDataSource(Some(ProtocolObject::from_ref(&*this)));
            table.setDelegate(Some(ProtocolObject::from_ref(&*this)));
        }
        table.setStyle(NSTableViewStyle::FullWidth);
        table.setIntercellSpacing(NSSize::ZERO);
        table.setBackgroundColor(&NSColor::textBackgroundColor());
        table.setSelectionHighlightStyle(NSTableViewSelectionHighlightStyle::Regular);

        this.setDocumentView(Some(&table));
        this.setHasVerticalScroller(true);
        this.setAutohidesScrollers(true);
        this.setDrawsBackground(false);
        // `-layout` insets the rows by the safe area and the list's gap.
        this.setAutomaticallyAdjustsContentInsets(false);
        this.ivars().table.replace(Some(table.into_super()));
        this.ivars()
            .live_scroll
            .replace(this.ivars().flight.watch_user_scroll(&this, mtm));
        this
    }

    /// The wrapped `NSTableView` — selection, row reload and drop-target
    /// calls go through it.
    ///
    /// # Panics
    ///
    /// Never after construction; the table is installed by `new`.
    #[must_use]
    pub fn table_view(&self) -> Retained<NSTableView> {
        self.ivars()
            .table
            .borrow()
            .as_ref()
            .expect("TableView table installed at construction")
            .clone()
    }

    /// Installs the row provider the delegate methods forward to.
    pub fn set_source(&self, source: Rc<dyn TableSource>) {
        self.ivars().source.replace(Some(source));
    }

    /// Registers `types` as drop targets and makes `types[0]` the pasteboard
    /// type drag payloads are written under; also enables gap feedback.
    pub fn set_drag_types(&self, types: &[&str]) {
        let types: Vec<Retained<NSString>> = types.iter().map(|t| NSString::from_str(t)).collect();
        let pasteboard_types: Vec<Retained<NSPasteboardType>> = types.clone();
        let array = NSArray::from_retained_slice(&pasteboard_types);
        self.table_view().registerForDraggedTypes(&array);
        self.ivars().drag_types.replace(types);
    }

    /// Applies `style` to the wrapped `NSTableView` and scroll chrome.
    pub fn set_style(&self, style: TableStyle) {
        self.ivars().style.set(style);
        let table = self.table_view();
        match style {
            TableStyle::Automatic => {
                table.setBackgroundColor(&NSColor::textBackgroundColor());
                table.setStyle(NSTableViewStyle::FullWidth);
            }
            TableStyle::Plain => {
                table.setBackgroundColor(&NSColor::textBackgroundColor());
                table.setStyle(NSTableViewStyle::Plain);
            }
            TableStyle::Inset => {
                table.setBackgroundColor(&NSColor::textBackgroundColor());
                table.setStyle(NSTableViewStyle::Inset);
            }
            TableStyle::InsetGrouped => {
                table.setBackgroundColor(&NSColor::windowBackgroundColor());
                table.setStyle(NSTableViewStyle::Inset);
            }
            TableStyle::Grouped => {
                table.setBackgroundColor(&NSColor::windowBackgroundColor());
                table.setStyle(NSTableViewStyle::FullWidth);
            }
            TableStyle::Sidebar => {
                table.setBackgroundColor(&NSColor::clearColor());
                table.setStyle(NSTableViewStyle::SourceList);
            }
        }
        self.setDrawsBackground(false);
        table.reloadData();
    }

    /// The active presentation style.
    #[must_use]
    pub fn style(&self) -> TableStyle {
        self.ivars().style.get()
    }

    /// Whether the table draws sidebar chrome (`clear` background,
    /// `sourceList` style). Readable from KVC as `cocoaUiIsSidebarContent`.
    pub fn set_sidebar(&self, sidebar: bool) {
        self.set_style(if sidebar {
            TableStyle::Sidebar
        } else {
            TableStyle::Automatic
        });
    }

    /// The size `AppKit` reports this view wants — the `fittingSize` the
    /// leaf measures through.
    #[must_use]
    pub fn fitting(&self) -> crate::Size {
        self.fittingSize().into()
    }

    /// Whether the table is drawing sidebar chrome.
    #[must_use]
    pub fn is_sidebar(&self) -> bool {
        self.ivars().style.get() == TableStyle::Sidebar
    }

    /// Reloads every row's data and layout.
    pub fn reload_data(&self) {
        self.table_view().reloadData();
    }

    /// Runs `handler` after every `AppKit` layout pass, replacing the
    /// previous handler.
    pub fn set_layout_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.ivars().layout.replace(Some(Rc::new(handler)));
    }

    /// Runs `handler` each time the view moves between windows, replacing
    /// the previous handler.
    pub fn set_window_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.ivars().window.replace(Some(Rc::new(handler)));
    }

    /// Marks the view as needing layout on the next pass.
    pub fn set_needs_layout(&self) {
        self.setNeedsLayout(true);
    }

    /// Runs any pending layout immediately.
    pub fn layout_if_needed(&self) {
        self.layoutSubtreeIfNeeded();
    }
}

/// The handler [`TableRowView`] asks for the separator's horizontal span.
type SeparatorHandler = Rc<dyn Fn(&TableRowView) -> (f64, f64)>;

/// The per-instance state [`TableRowView`] stores.
#[derive(Default)]
pub struct TableRowViewIvars {
    /// `(leading, trailing)` insets for the hairline; `None` draws none.
    separator: RefCell<Option<SeparatorHandler>>,
    /// Whether the hairline paints — a section's last member draws none.
    shows_separator: Cell<bool>,
    /// Card corner shape when the enclosing list uses [`TableStyle::InsetGrouped`].
    card_position: Cell<RowCardPosition>,
    /// Whether unselected rows fill a grouped content band (`TableStyle::Grouped`).
    grouped_surface: Cell<bool>,
}

impl fmt::Debug for TableRowViewIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TableRowViewIvars")
            .field("separator", &self.separator.borrow().is_some())
            .field("card_position", &self.card_position.get())
            .field("grouped_surface", &self.grouped_surface.get())
            .finish_non_exhaustive()
    }
}

/// Builds a rounded path for a flipped `NSTableRowView` card segment:
/// `min_y` is the top edge, `max_y` is the bottom edge.
fn card_row_path(rect: NSRect, position: RowCardPosition, radius: f64) -> Retained<NSBezierPath> {
    let r = radius
        .min(rect.size.width * 0.5)
        .min(rect.size.height * 0.5);
    match position {
        RowCardPosition::Single => {
            NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(rect, r, r)
        }
        RowCardPosition::Middle | RowCardPosition::None => NSBezierPath::bezierPathWithRect(rect),
        RowCardPosition::First | RowCardPosition::Last => {
            let x0 = rect.origin.x;
            let y0 = rect.origin.y;
            let x1 = x0 + rect.size.width;
            let y1 = y0 + rect.size.height;
            let round_top = position == RowCardPosition::First;
            let round_bottom = position == RowCardPosition::Last;
            let rt = if round_top { r } else { 0.0 };
            let rb = if round_bottom { r } else { 0.0 };
            let path = NSBezierPath::bezierPath();
            path.moveToPoint(NSPoint::new(x0 + rt, y0));
            path.lineToPoint(NSPoint::new(x1 - rt, y0));
            if rt > 0.0 {
                path.appendBezierPathWithArcFromPoint_toPoint_radius(
                    NSPoint::new(x1, y0),
                    NSPoint::new(x1, y0 + rt),
                    rt,
                );
            }
            path.lineToPoint(NSPoint::new(x1, y1 - rb));
            if rb > 0.0 {
                path.appendBezierPathWithArcFromPoint_toPoint_radius(
                    NSPoint::new(x1, y1),
                    NSPoint::new(x1 - rb, y1),
                    rb,
                );
            }
            path.lineToPoint(NSPoint::new(x0 + rb, y1));
            if rb > 0.0 {
                path.appendBezierPathWithArcFromPoint_toPoint_radius(
                    NSPoint::new(x0, y1),
                    NSPoint::new(x0, y1 - rb),
                    rb,
                );
            }
            path.lineToPoint(NSPoint::new(x0, y0 + rt));
            if rt > 0.0 {
                path.appendBezierPathWithArcFromPoint_toPoint_radius(
                    NSPoint::new(x0, y0),
                    NSPoint::new(x0 + rt, y0),
                    rt,
                );
            }
            path.closePath();
            path
        }
    }
}

define_class!(
    // SAFETY: `NSTableRowView`'s designated initializer is
    // `initWithFrame:`, which `TableRowView::new` calls, and the class does
    // not implement `Drop`.
    #[unsafe(super(NSTableRowView))]
    #[name = "CocoaUiTableRowView"]
    #[thread_kind = MainThreadOnly]
    #[ivars = TableRowViewIvars]
    #[derive(Debug)]
    /// A table row view that draws a hairline separator along its bottom
    /// edge when a separator handler is installed, and optional grouped or
    /// inset-grouped card chrome.
    pub struct TableRowView;

    unsafe impl NSObjectProtocol for TableRowView {}

    impl TableRowView {
        /// Selection emphasis follows the window's key state: the table
        /// never takes first responder (clicks go to the row content), yet
        /// a selected row in a key window shows the accent highlight — but
        /// never in a source-list table, whose sidebar selection is the
        /// unemphasised pill the platform draws for a list that cannot
        /// take focus.
        #[unsafe(method(isEmphasized))]
        fn is_emphasized(&self) -> bool {
            // SAFETY: see the module safety note — the row view walks only
            // live `NSView` ancestors.
            let mut ancestor = unsafe { self.superview() };
            let source_list = loop {
                let Some(view) = ancestor else {
                    break false;
                };
                if let Some(table) = view.downcast_ref::<NSTableView>() {
                    break table.style() == NSTableViewStyle::SourceList;
                }
                // SAFETY: see the module safety note.
                ancestor = unsafe { view.superview() };
            };
            !source_list && self.window().is_some_and(|window| window.isKeyWindow())
        }

        /// Draws the unselected row surface: inset-grouped card fill, grouped
        /// section band fill, or `AppKit`'s default background.
        #[unsafe(method(drawBackgroundInRect:))]
        fn draw_background_in_rect(&self, dirty_rect: NSRect) {
            let card = self.ivars().card_position.get();
            if card != RowCardPosition::None {
                let bounds = self.bounds();
                // Inset horizontally to align with `NSTableViewStyle::Inset`'s
                // 10 pt outer margin so card edges hug the inset row content.
                let inset = 10.0;
                let card_rect = NSRect::new(
                    NSPoint::new(bounds.origin.x + inset, bounds.origin.y),
                    NSSize::new(
                        inset.mul_add(-2.0, bounds.size.width).max(0.0),
                        bounds.size.height,
                    ),
                );
                let path = card_row_path(card_rect, card, 10.0);
                NSColor::controlBackgroundColor().setFill();
                path.fill();
                return;
            }
            if self.ivars().grouped_surface.get() {
                NSColor::controlBackgroundColor().setFill();
                NSRectFill(dirty_rect);
                return;
            }
            // SAFETY: see the module safety note.
            let _: () = unsafe { msg_send![super(self), drawBackgroundInRect: dirty_rect] };
        }

        /// Keeps `AppKit`'s row fill, then paints the hairline inside the
        /// span the separator handler reports.
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, dirty_rect: NSRect) {
            // SAFETY: see the module safety note.
            let _: () = unsafe { msg_send![super(self), drawRect: dirty_rect] };
            if !self.ivars().shows_separator.get() {
                return;
            }
            let Some(handler) = self.ivars().separator.borrow().as_ref().cloned() else {
                return;
            };
            let (leading, trailing) = handler(self);
            let bounds = self.bounds();
            let hairline = 1.0 / self.window().map_or(1.0, |w| w.backingScaleFactor());
            let inset = leading.min(bounds.size.width);
            let width = (bounds.size.width - inset - trailing).max(0.0);
            // The row view is flipped: maxY is the row's bottom edge, which
            // is where a boundary separator belongs.
            let rect = NSRect::new(
                NSPoint::new(inset, bounds.origin.y + bounds.size.height - hairline),
                NSSize::new(width, hairline),
            );
            NSColor::separatorColor().setFill();
            NSRectFill(rect);
        }
    }
);

impl TableRowView {
    /// An empty row view.
    #[must_use]
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TableRowViewIvars::default());
        // SAFETY: standard `NSTableRowView` init on a main-thread class.
        unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] }
    }

    /// Installs the handler `drawRect:` asks for the separator's `(leading,
    /// trailing)` insets; installing one draws the hairline, removing it
    /// draws none.
    pub fn set_separator_handler(&self, handler: Option<SeparatorHandler>) {
        self.ivars().separator.replace(handler);
        self.setNeedsDisplay(true);
    }

    /// Whether the row paints its separator. A changed answer marks the
    /// row dirty so a gained or lost hairline redraws.
    pub fn set_shows_separator(&self, shows: bool) {
        if self.ivars().shows_separator.replace(shows) != shows {
            self.setNeedsDisplay(true);
        }
    }

    /// Sets the card corner position for [`TableStyle::InsetGrouped`] rows.
    pub fn set_card_position(&self, position: RowCardPosition) {
        if self.ivars().card_position.replace(position) != position {
            self.setNeedsDisplay(true);
        }
    }

    /// Sets whether the row fills a grouped section band surface.
    pub fn set_grouped_surface(&self, grouped: bool) {
        if self.ivars().grouped_surface.replace(grouped) != grouped {
            self.setNeedsDisplay(true);
        }
    }
}

/// An inline delete button a [`RowContainer`] presents: its title and the
/// closure a press fires.
pub struct DeleteButton {
    /// The button's title.
    pub title: String,
    /// What a press fires.
    pub handler: Box<dyn Fn()>,
}

impl fmt::Debug for DeleteButton {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeleteButton")
            .field("title", &self.title)
            .finish_non_exhaustive()
    }
}

/// The handler [`RowContainer`] runs after every `AppKit` layout pass.
type RowLayoutHandler = Rc<dyn Fn(&RowContainer)>;

/// The per-instance state [`RowContainer`] stores.
#[derive(Default)]
pub struct RowContainerIvars {
    /// The mounted content view.
    content: RefCell<Option<Retained<NSView>>>,
    /// The constraints pinning the content (and button) into the row.
    constraints: RefCell<Vec<Retained<NSLayoutConstraint>>>,
    /// The delete button while it is shown.
    delete_button: RefCell<Option<Retained<NSButton>>>,
    /// The button's action target; lives as long as the button does.
    delete_target: RefCell<Option<crate::ActionTarget>>,
    /// Called after every `AppKit` layout pass on the row.
    layout: RefCell<Option<RowLayoutHandler>>,
    /// Whatever the consumer keeps alive with the row (mounted leaf,
    /// watcher guards).
    payload: RefCell<Option<Box<dyn Any>>>,
}

impl fmt::Debug for RowContainerIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RowContainerIvars")
            .field("content", &self.content.borrow().is_some())
            .field("delete_button", &self.delete_button.borrow().is_some())
            .finish_non_exhaustive()
    }
}

define_class!(
    // SAFETY: `NSView`'s designated initializer is `initWithFrame:`, which
    // `RowContainer::new` calls, and the class does not implement `Drop`.
    #[unsafe(super(NSView))]
    #[name = "CocoaUiTableRowContainer"]
    #[thread_kind = MainThreadOnly]
    #[ivars = RowContainerIvars]
    #[derive(Debug)]
    /// A row's cell view: one content view pinned inside insets, optionally
    /// followed by an inline delete button.
    pub struct RowContainer;

    unsafe impl NSObjectProtocol for RowContainer {}

    impl RowContainer {
        /// A resize marks the row for a fresh layout pass, where the
        /// layout handler sees the constraint-resolved content slot.
        #[unsafe(method(setFrameSize:))]
        fn set_frame_size(&self, new_size: NSSize) {
            guarded("RowContainer setFrameSize", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), setFrameSize: new_size] };
                self.setNeedsLayout(true);
            });
        }

        /// Keeps `AppKit`'s layout, then reports it so the consumer can
        /// track the content slot's width.
        #[unsafe(method(layout))]
        fn layout_override(&self) {
            guarded("RowContainer layout", || {
                // SAFETY: see the module safety note.
                let _: () = unsafe { msg_send![super(self), layout] };
                if let Some(handler) = self.ivars().layout.borrow().as_ref().cloned() {
                    handler(self);
                }
            });
        }
    }
);

impl RowContainer {
    /// An empty row container.
    #[must_use]
    pub fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(RowContainerIvars::default());
        // SAFETY: standard `NSView` init on a main-thread class.
        unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] }
    }

    /// Mounts `content` pinned inside `insets`. When `delete` is `Some`, an
    /// inline delete button with its `title` sits after the content (which
    /// then takes no trailing inset) and `handler` fires on press.
    pub fn configure(
        &self,
        mtm: MainThreadMarker,
        content: &NSView,
        insets: EdgeInsets,
        delete: Option<DeleteButton>,
    ) {
        let ivars = self.ivars();
        if let Some(old) = ivars.content.borrow_mut().take() {
            old.removeFromSuperview();
        }
        if let Some(old) = ivars.delete_button.borrow_mut().take() {
            old.removeFromSuperview();
        }
        ivars.delete_target.replace(None);
        NSLayoutConstraint::deactivateConstraints(&NSArray::from_retained_slice(
            &ivars.constraints.replace(Vec::new()),
        ));

        content.setTranslatesAutoresizingMaskIntoConstraints(false);
        self.addSubview(content);
        ivars.content.replace(Some(content.retain()));

        let mut constraints = vec![
            content
                .leadingAnchor()
                .constraintEqualToAnchor_constant(&self.leadingAnchor(), insets.left),
            content
                .topAnchor()
                .constraintEqualToAnchor_constant(&self.topAnchor(), insets.top),
            content
                .bottomAnchor()
                .constraintEqualToAnchor_constant(&self.bottomAnchor(), -insets.bottom),
        ];

        if let Some(delete) = delete {
            let DeleteButton { title, handler } = delete;
            // SAFETY: `target`/`action` are `None`, so the button stores no
            // pointer that could dangle.
            let button = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(&title),
                    None,
                    None,
                    mtm,
                )
            };
            // SAFETY: `.inline` is deprecated in favor of accessory bar styles, but
            // it is the bezel a list row's delete control takes.
            #[allow(deprecated)]
            button.setBezelStyle(NSBezelStyle::Inline);
            button.setTranslatesAutoresizingMaskIntoConstraints(false);
            self.addSubview(&button);
            ivars.delete_button.replace(Some(button.clone()));
            constraints.extend([
                content
                    .trailingAnchor()
                    .constraintEqualToAnchor_constant(&button.leadingAnchor(), -8.0),
                button
                    .trailingAnchor()
                    .constraintEqualToAnchor_constant(&self.trailingAnchor(), -8.0),
                button
                    .centerYAnchor()
                    .constraintEqualToAnchor(&self.centerYAnchor()),
            ]);
            ivars
                .delete_target
                .replace(Some(crate::ActionTarget::new(&button, move |_| handler())));
        } else {
            constraints.push(
                content
                    .trailingAnchor()
                    .constraintEqualToAnchor_constant(&self.trailingAnchor(), -insets.right),
            );
        }

        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&constraints));
        ivars.constraints.replace(constraints);
    }

    /// Runs `handler` after every `AppKit` layout pass, replacing the
    /// previous handler.
    pub fn set_layout_handler(&self, handler: impl Fn(&Self) + 'static) {
        self.ivars().layout.replace(Some(Rc::new(handler)));
    }

    /// Stores `value` in the row; the previous payload is dropped.
    pub fn set_payload(&self, value: Box<dyn Any>) {
        self.ivars().payload.replace(Some(value));
    }

    /// The content view currently mounted, if any.
    #[must_use]
    pub fn content(&self) -> Option<Retained<NSView>> {
        self.ivars().content.borrow().as_ref().cloned()
    }
}

fn index_set(indexes: &[usize]) -> Retained<NSIndexSet> {
    let set = NSMutableIndexSet::new();
    for &index in indexes {
        set.addIndex(index);
    }
    set.into_super()
}

impl TableView {
    /// Applies one update block — `.effectFade` when `animated`, no
    /// animation otherwise. `AppKit` applies each edit against the rows the
    /// previous one left, so the block runs in that order: `deletes` are
    /// removed (indexes before the block), then each `(from, to)` of `moves`
    /// moves a row within the remaining rows, then `inserts` go in at their
    /// final positions (indexes after the block).
    ///
    /// # Panics
    ///
    /// Panics if a move names a row index past `NSInteger::MAX`.
    pub fn apply_row_updates(
        &self,
        deletes: &[usize],
        moves: &[(usize, usize)],
        inserts: &[usize],
        claimed_inserts: &[usize],
        animated: bool,
    ) {
        let animation = if animated {
            NSTableViewAnimationOptions::EffectFade
        } else {
            NSTableViewAnimationOptions::EffectNone
        };
        let table = self.table_view();
        table.beginUpdates();
        table.removeRowsAtIndexes_withAnimation(&index_set(deletes), animation);
        for &(from, to) in moves {
            table.moveRowAtIndex_toIndex(
                from.try_into()
                    .expect("a table row index fits in NSInteger"),
                to.try_into().expect("a table row index fits in NSInteger"),
            );
        }
        table.insertRowsAtIndexes_withAnimation(&index_set(inserts), animation);
        // Rows whose own structural transition replaces the row animation
        // insert with no effect.
        table.insertRowsAtIndexes_withAnimation(
            &index_set(claimed_inserts),
            NSTableViewAnimationOptions::EffectNone,
        );
        table.endUpdates();
    }

    /// The flat row indexes `AppKit` reports selected, ascending.
    #[must_use]
    pub fn selected_rows(&self) -> Vec<usize> {
        let indexes = self.table_view().selectedRowIndexes();
        let mut rows = Vec::with_capacity(indexes.count());
        let mut index = indexes.firstIndex();
        while index != NSNotFound.cast_unsigned() {
            rows.push(index);
            index = indexes.indexGreaterThanIndex(index);
        }
        rows
    }

    /// Makes `rows` the selection: deselects each selected row not in it,
    /// then extends the selection by it.
    pub fn set_selected_rows(&self, rows: &[usize]) {
        let table = self.table_view();
        let wanted: std::collections::BTreeSet<usize> = rows.iter().copied().collect();
        for row in self.selected_rows() {
            if !wanted.contains(&row) {
                table.deselectRow(row.cast_signed());
            }
        }
        table.selectRowIndexes_byExtendingSelection(&index_set(rows), true);
    }

    /// Whether `row` is selected.
    #[must_use]
    pub fn is_row_selected(&self, row: usize) -> bool {
        self.table_view().isRowSelected(row.cast_signed())
    }

    /// How many flat rows the table holds.
    #[must_use]
    pub fn row_count(&self) -> usize {
        self.table_view().numberOfRows().cast_unsigned()
    }

    /// The frame `row` occupies in table coordinates.
    #[must_use]
    pub fn rect_of_row(&self, row: usize) -> NSRect {
        self.table_view().rectOfRow(row.cast_signed())
    }

    /// Tells the table to re-ask heights for `rows`.
    pub fn note_height_changed(&self, rows: std::ops::Range<usize>) {
        let set = NSIndexSet::indexSetWithIndexesInRange(NSRange::new(rows.start, rows.len()));
        self.table_view().noteHeightOfRowsWithIndexesChanged(&set);
    }

    /// Jumps the clip to `point` in document coordinates, superseding any
    /// scroll animation in flight.
    fn scroll_to(&self, point: Point) {
        self.ivars().flight.jump_to(self, point);
    }

    /// The clip position that puts `row`'s top edge at the inset content
    /// edge — below the window toolbar the table's `contentInsets` carry
    /// ([`layout_with_safe_area_insets`](super::scroll::layout_with_safe_area_insets)),
    /// not at the clip's own top. `rectOfRow` is exact (the table answers
    /// `heightOfRow` for every row), and the clip's constraint clamps it,
    /// so a last-screenful row lands at the document's end rather than
    /// past it.
    fn row_top(&self, row: usize) -> Point {
        self.layoutSubtreeIfNeeded();
        let inset = EdgeInsets::from(self.contentInsets());
        ScrollFlight::constrained(
            &self.contentView(),
            Point::new(-inset.left, self.rect_of_row(row).origin.y - inset.top),
        )
    }

    /// The viewport's top edge in document coordinates: the clip's bounds
    /// origin.
    #[must_use]
    pub fn viewport_top(&self) -> f64 {
        self.contentView().bounds().origin.y
    }

    /// The bottom edge of table row `row` in document coordinates.
    #[must_use]
    pub fn row_bottom(&self, row: usize) -> f64 {
        let rect = self.rect_of_row(row);
        rect.origin.y + rect.size.height
    }

    /// Scrolls `row`'s top edge to the clip's top, unanimated.
    pub fn scroll_row_to_top(&self, row: usize) {
        let top = self.row_top(row);
        self.scroll_to(top);
    }

    /// The system's animated scroll to `row`'s top edge — the `AppKit`
    /// counterpart of `UIKit`'s `scrollToRowAtIndexPath:atScrollPosition:animated:`.
    /// `boundsOrigin` through the clip's `animator()` proxy writes the
    /// model per frame, so bounds observers track the flight.
    pub fn scroll_row_to_top_animated(&self, row: usize) {
        let top = self.row_top(row);
        let clip = self.contentView();
        self.ivars()
            .flight
            .scroll_context(&clip, top, ScrollFlight::context_reflect(&clip));
    }

    /// Drives the clip from its current offset to `row`'s top edge along
    /// `progress` — elapsed seconds to eased fraction — for `duration`
    /// seconds, writing the model each display tick. `rectOfRow` is
    /// exact, so the target resolves once; the last tick lands through
    /// `scroll_row_to_top` — landing equals the jump.
    pub fn animate_scroll_row_to_top(
        &self,
        row: usize,
        duration: f64,
        progress: Rc<dyn Fn(f64) -> f64>,
    ) {
        let clip = self.contentView();
        let from: Point = clip.bounds().origin.into();
        let to = self.row_top(row);
        let land = ScrollFlight::landing(self, move |this: &Self| this.scroll_row_to_top(row));
        self.ivars().flight.begin(
            self,
            from,
            FlightPlan {
                to: Rc::new(move || to),
                land,
                duration,
                progress,
                write: self.ivars().flight.clip_write(self),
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

    /// Whether the scroll view is in a window.
    #[must_use]
    pub fn in_window(&self) -> bool {
        self.window().is_some()
    }

    /// Runs `handler` once per row view currently materialized, with the
    /// row's index.
    pub fn enumerate_row_views(&self, handler: impl Fn(usize, &NSTableRowView) + 'static) {
        let block =
            block2::RcBlock::new(move |row_view: NonNull<NSTableRowView>, index: NSInteger| {
                // SAFETY: `AppKit` lends a live row view for the block's
                // duration.
                unsafe { handler(index.cast_unsigned(), row_view.as_ref()) };
            });
        self.table_view()
            .enumerateAvailableRowViewsUsingBlock(&block);
    }
}

/// The per-instance state [`SectionHeader`] stores.
#[derive(Default)]
pub struct SectionHeaderIvars {
    label: RefCell<Option<Retained<NSTextField>>>,
    constraints: RefCell<Vec<Retained<NSLayoutConstraint>>>,
    label_trailing: RefCell<Option<Retained<NSLayoutConstraint>>>,
    disclosure: RefCell<Option<Retained<DisclosureButton>>>,
    disclosure_constraints: RefCell<Vec<Retained<NSLayoutConstraint>>>,
    disclosure_target: RefCell<Option<ActionTarget>>,
    label_click: RefCell<Option<GestureAttachment>>,
    payload: RefCell<Option<Box<dyn Any>>>,
}

impl fmt::Debug for SectionHeaderIvars {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SectionHeaderIvars")
            .field("label", &self.label.borrow().is_some())
            .field("disclosure", &self.disclosure.borrow().is_some())
            .finish_non_exhaustive()
    }
}

/// Which band a [`SectionHeader`] presents: a section's header or its
/// footer — the choice changes the band's vertical margins.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SectionKind {
    /// The band above a section's rows.
    Header,
    /// The band below a section's rows.
    Footer,
}

define_class!(
    // SAFETY: `NSView`'s designated initializer is `initWithFrame:`, which
    // `SectionHeader::new` calls, and the class does not implement `Drop`.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "CocoaUiTableSectionHeader"]
    #[ivars = SectionHeaderIvars]
    /// A section header/footer band: an `NSTextField` label pinned with the
    /// margins a list section takes, styled by the consumer.
    pub struct SectionHeader;
);

impl SectionHeader {
    /// The height of a group row band — the platform list's section
    /// header, text line and padding — up to and including the hairline
    /// under it. A platform metric: the `SwiftUI` `List` over `NSTableView`
    /// on macOS seats its first header in a 28 pt band.
    pub const GROUP_ROW_HEIGHT: f64 = 28.0;

    /// The label's top margin inside a group row band: places the small
    /// bold system font's cap height 10 pt below the band's top, as the
    /// platform list does.
    const GROUP_ROW_LABEL_TOP: f64 = 7.0;

    /// Creates an empty band; `kind` picks the top margin a header (14) or
    /// footer (6) draws.
    #[must_use]
    pub fn new(mtm: MainThreadMarker, kind: SectionKind) -> Retained<Self> {
        let top = match kind {
            SectionKind::Header => 14.0,
            SectionKind::Footer => 6.0,
        };
        Self::with_label_top(mtm, top)
    }

    /// Creates the platform list's group row band: a [`Self::GROUP_ROW_HEIGHT`]
    /// band whose label takes the small bold system font `AppKit` gives a
    /// group row. The gap above a later section is not part of the band:
    /// `AppKit` adds 20 pt above every group row after the first (measured
    /// on the sectioned reminders list, whose band otherwise reports 28).
    #[must_use]
    pub fn group_row(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::with_label_top(mtm, Self::GROUP_ROW_LABEL_TOP);
        this.set_font(&NSFont::boldSystemFontOfSize(NSFont::smallSystemFontSize()));
        this
    }

    fn with_label_top(mtm: MainThreadMarker, top: f64) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(SectionHeaderIvars::default());
        // SAFETY: `initWithFrame:` is `NSView`'s designated initializer.
        let this: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: NSRect::ZERO] };
        this.setWantsLayer(true);
        let label = NSTextField::labelWithString(&NSString::from_str(""), mtm);
        label.setTranslatesAutoresizingMaskIntoConstraints(false);
        this.addSubview(&label);
        let label_trailing = label
            .trailingAnchor()
            .constraintLessThanOrEqualToAnchor_constant(&this.trailingAnchor(), -16.0);
        let constraints = vec![
            label
                .leadingAnchor()
                .constraintEqualToAnchor_constant(&this.leadingAnchor(), 10.0),
            label
                .topAnchor()
                .constraintEqualToAnchor_constant(&this.topAnchor(), top),
            label_trailing.clone(),
            label
                .bottomAnchor()
                .constraintLessThanOrEqualToAnchor_constant(&this.bottomAnchor(), -6.0),
        ];
        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(&constraints));
        this.ivars().constraints.replace(constraints);
        this.ivars().label_trailing.replace(Some(label_trailing));
        this.ivars().label.replace(Some(label));
        this
    }

    /// Sets the band's text.
    pub fn set_text(&self, text: &NSString) {
        if let Some(label) = self.ivars().label.borrow().as_ref() {
            label.setStringValue(text);
        }
        if let Some(disclosure) = self.ivars().disclosure.borrow().as_ref() {
            disclosure.set_accessibility_label(&text.to_string());
        }
    }

    /// Attaches a native `AppKit` disclosure triangle button to this header
    /// band and makes clicking the header toggle it.
    pub fn set_collapsible(
        &self,
        mtm: MainThreadMarker,
        expanded: bool,
        on_toggle: impl Fn(bool) + 'static,
    ) {
        let ivars = self.ivars();
        if let Some(old) = ivars.disclosure.borrow_mut().take() {
            old.removeFromSuperview();
        }
        NSLayoutConstraint::deactivateConstraints(&NSArray::from_retained_slice(
            &ivars.disclosure_constraints.replace(Vec::new()),
        ));
        ivars.disclosure_target.replace(None);
        ivars.label_click.replace(None);

        let Some(label) = ivars.label.borrow().clone() else {
            return;
        };
        if let Some(old_trailing) = ivars.label_trailing.borrow_mut().take() {
            old_trailing.setActive(false);
        }

        let button = DisclosureButton::new(mtm, expanded);
        button.set_accessibility_label(&label.stringValue().to_string());
        button.setTranslatesAutoresizingMaskIntoConstraints(false);
        self.addSubview(&button);

        let new_trailing = label
            .trailingAnchor()
            .constraintLessThanOrEqualToAnchor_constant(&button.leadingAnchor(), -6.0);
        let disclosure_constraints = vec![
            new_trailing.clone(),
            button
                .trailingAnchor()
                .constraintEqualToAnchor_constant(&self.trailingAnchor(), -10.0),
            button
                .centerYAnchor()
                .constraintEqualToAnchor(&label.centerYAnchor()),
        ];
        NSLayoutConstraint::activateConstraints(&NSArray::from_retained_slice(
            &disclosure_constraints,
        ));
        ivars.label_trailing.replace(Some(new_trailing));
        ivars.disclosure_constraints.replace(disclosure_constraints);

        let target = button.on_change({
            let weak = objc2::rc::Weak::from_retained(&button);
            move |_| {
                if let Some(btn) = weak.load() {
                    let expanded = btn.is_expanded();
                    btn.set_expanded(expanded);
                    on_toggle(expanded);
                }
            }
        });
        let label_click = attach_label_click(self, button.clone());
        ivars.disclosure_target.replace(Some(target));
        ivars.label_click.replace(Some(label_click));
        ivars.disclosure.replace(Some(button));
    }

    /// Updates the disclosure button's visual and accessibility expanded state.
    pub fn set_expanded(&self, expanded: bool) {
        if let Some(disclosure) = self.ivars().disclosure.borrow().as_ref() {
            disclosure.set_expanded(expanded);
        }
    }

    /// The disclosure button mounted on a collapsible section header, if any.
    #[must_use]
    pub fn disclosure_button(&self) -> Option<Retained<DisclosureButton>> {
        self.ivars().disclosure.borrow().clone()
    }

    /// Sets the band's text color.
    pub fn set_text_color(&self, color: &NSColor) {
        if let Some(label) = self.ivars().label.borrow().as_ref() {
            label.setTextColor(Some(color));
        }
    }

    /// Sets the band's font.
    pub fn set_font(&self, font: &NSFont) {
        if let Some(label) = self.ivars().label.borrow().as_ref() {
            label.setFont(Some(font));
        }
    }

    /// Stores `value` in the view; the previous payload is dropped, so
    /// watchers the consumer stores here release with the band.
    pub fn set_payload(&self, value: Box<dyn Any>) {
        *self.ivars().payload.borrow_mut() = Some(value);
    }
}
