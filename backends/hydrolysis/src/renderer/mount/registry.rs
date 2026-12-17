//! The retained registries: every registration belongs to the node that
//! recorded it.
//!
//! The node's cell holds an [`OwnerRegistrations`] — one bucket per
//! registration kind — filled while it records and replaced wholesale on
//! re-record, so a node retires exactly its own entries in O(its count)
//! with no registry sweep. The window's [`RetainedRegistry`] keeps only
//! the enumeration of owners that have ever registered and a staleness
//! flag; materialization merges the live owners' buckets into the flat,
//! paint-ordered lists the consumers read.
//!
//! Ordering is the [`PaintOrder`] key: the anchor's index path — the
//! placements walked up to the window root — plus the position among the
//! anchor's items the entry emitted at, so a registration emitted before,
//! between or after the record's children ranks exactly as its emission
//! does. Entries that share the position (two registrations with no child
//! link between them) tie-break on a global registration sequence — no
//! two entries compare equal.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};

use super::cell::NodeCell;
use super::placement::Placement;

/// A hit region registered while a node recorded: the rect in the
/// recording node's own space and the placement it resolves through.
///
/// The placement is `Rc`-retained: a registration keeps its resolve
/// chain alive even after its owner node is gone, so a frame racing a
/// node drop resolves to the last seen position rather than panicking —
/// the owner `Weak` is what drops the entry.
#[derive(Clone)]
pub struct Region {
    /// The rect in the registering node's local space.
    pub local: kurbo::Rect,
    /// The placement chain the rect resolves through.
    pub placement: Rc<Placement>,
}

impl std::fmt::Debug for Region {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Region")
            .field("local", &self.local)
            .finish_non_exhaustive()
    }
}

/// Where a retained entry sits in paint order: the placement index path
/// from the window root to the entry's anchor, then the anchor's item
/// position the entry emitted at, then a global sequence.
///
/// Children link as items of their parent's placement, drawing their
/// `index` from the same cursor an entry ranks at — so an entry emitted
/// before a child ranks below that child's whole subtree, and one emitted
/// after it ranks above, exactly the order the flat lists assign. `reg`
/// is a per-window monotonic that makes every ordering total: no two
/// entries tie.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct PaintOrder {
    /// The index path from the window root to the anchor placement,
    /// outermost first, with the anchor's item position appended.
    path: Vec<u32>,
    /// The global registration sequence — the tie-break among entries at
    /// the same item position.
    reg: u64,
}

impl PaintOrder {
    /// Composes the paint-order key for an entry pushed while `placement`
    /// is the deepest placement of its owner's record.
    pub fn new(placement: &Rc<Placement>, reg: u64) -> Self {
        let mut path = Vec::new();
        let mut node = Some(Rc::clone(placement));
        while let Some(placement) = node {
            path.push(placement.index());
            node = placement.parent();
        }
        path.reverse();
        path.push(placement.item_cursor());
        Self { path, reg }
    }
}

/// One retained registration: today's flat payload plus the fields the
/// per-node model needs — the node-local [`Region`], the owning cell and
/// the paint-order key.
pub struct RetainedEntry<T, E: crate::text::TextEngine> {
    /// The registration's data, unchanged from the flat-list type; the
    /// fields holding a resolved window rect are rewritten at
    /// materialization.
    pub payload: T,
    /// The region it resolves through.
    pub region: Region,
    /// The node that emitted it; a dead owner drops the entry at the
    /// next materialization.
    pub owner: Weak<NodeCell<E>>,
    /// Its paint-order key — materialization sorts by it.
    pub order: PaintOrder,
}

/// The per-owner buckets: one `Vec` per registration kind, appended in
/// emission order during the owner's record. Owned by the cell, taken as
/// a unit on re-record or retire.
pub struct OwnerRegistrations<E: crate::text::TextEngine> {
    /// Pointer targets, in emission order.
    pub pointer_targets: Vec<RetainedEntry<crate::renderer::PointerTarget<E>, E>>,
    /// System-back targets, frontmost last after materialization.
    #[cfg(feature = "navigation")]
    pub back_targets: Vec<RetainedEntry<crate::renderer::NavigationBackTarget<E>, E>>,
    /// Gesture-recognizer regions, parallel to `pointer_targets`.
    pub gesture_regions: Vec<RetainedEntry<RegisteredGesture<E>, E>>,
    /// Overlay occluders: `(bounds, order)` in the flat list — the
    /// retained form needs no payload beyond the region.
    pub gesture_occluders: Vec<RetainedEntry<(), E>>,
    /// Cursor-style targets.
    pub cursor_targets: Vec<RetainedEntry<crate::renderer::CursorTarget<E>, E>>,
    /// Window-drag region targets (`.window_drag_region()`).
    pub window_drag_regions: Vec<RetainedEntry<crate::renderer::input::WindowDragRegionTarget, E>>,
    /// Hover targets.
    pub hover_targets: Vec<RetainedEntry<crate::renderer::HoverTarget<E>, E>>,
    /// Press observers.
    pub pointer_observers: Vec<RetainedEntry<crate::renderer::PointerObserver<E>, E>>,
    /// Drop destinations.
    pub drop_targets: Vec<RetainedEntry<crate::renderer::DropTarget<E>, E>>,
    /// Context-menu targets.
    #[cfg(feature = "menu")]
    pub context_menu_targets: Vec<RetainedEntry<crate::renderer::ContextMenuTarget<E>, E>>,
    /// Scroll targets.
    pub scroll_targets: Vec<RetainedEntry<crate::renderer::ScrollTarget<E>, E>>,
    /// Text-input targets: the payload keeps its rects in the node's
    /// local space; materialization resolves them through the region.
    pub text_input_targets: Vec<RetainedEntry<crate::renderer::TextInputTarget<E>, E>>,
    /// Embedded-surface input targets.
    pub embedded_input_targets: Vec<RetainedEntry<crate::renderer::EmbeddedInputTarget<E>, E>>,
    /// Native-subview occlusions.
    pub native_view_occlusions: Vec<RetainedEntry<crate::renderer::NativeViewOcclusion, E>>,
    /// Embedded platform-view placements.
    pub platform_view_placements: Vec<RetainedEntry<PlatformViewRegistration, E>>,
    /// Modal scopes — the single flat `modal_interaction` slot keeps
    /// only the frontmost live registration.
    pub modal_scope: Vec<RetainedEntry<crate::theme::ModalInteraction, E>>,
}

/// The window-side half of the retained model: which cells have ever
/// registered (the materialization walks them), whether anything changed
/// since the last materialization, and the registration sequence that
/// gives every entry a distinct paint-order tail.
pub struct RetainedRegistry<E: crate::text::TextEngine> {
    /// Cells that hold registrations, in first-registration order.
    /// Dead cells are pruned where the enumeration is walked.
    owners: Vec<Weak<NodeCell<E>>>,
    /// Set whenever any bucket mutates; the next materialization rebuilds
    /// the flat lists.
    pub stale: Cell<bool>,
    /// The `reg` tail of each [`PaintOrder`]: bumped once per
    /// registration, so no two entries ever tie.
    reg_seq: Cell<u64>,
    /// The owner of the `ScrollTarget` holding each scroll handle, keyed
    /// by the handle's cache key — handle-driven scrolls mark it without
    /// walking every owner's bucket.
    scroll_owners: RefCell<HashMap<usize, Weak<NodeCell<E>>>>,
}

impl<E: crate::text::TextEngine> RetainedRegistry<E> {
    /// An empty registry.
    pub fn new() -> Self {
        Self {
            owners: Vec::new(),
            stale: Cell::new(true),
            reg_seq: Cell::new(0),
            scroll_owners: RefCell::new(HashMap::new()),
        }
    }

    /// The next registration sequence — assigned at registration, never
    /// reused.
    pub(crate) fn next_seq(&self) -> u64 {
        let seq = self.reg_seq.get();
        self.reg_seq.set(
            seq.checked_add(1)
                .expect("hydrolysis retained registry: sequence overflow"),
        );
        seq
    }

    /// Records `cell` as the owner of the scroll target holding the handle
    /// keyed `key`.
    pub(crate) fn bind_scroll_owner(&self, key: usize, cell: &Rc<NodeCell<E>>) {
        self.scroll_owners
            .borrow_mut()
            .insert(key, Rc::downgrade(cell));
    }

    /// Forgets `cell` as the owner of the handle keyed `key` — run when
    /// its bucket is purged. A handle another owner has since claimed
    /// keeps that owner.
    pub(crate) fn release_scroll_owner(&self, key: usize, cell: &Rc<NodeCell<E>>) {
        let mut owners = self.scroll_owners.borrow_mut();
        if owners
            .get(&key)
            .is_some_and(|owner| core::ptr::eq(owner.as_ptr(), Rc::as_ptr(cell)))
        {
            owners.remove(&key);
        }
    }

    /// The live owner of the scroll target holding the handle keyed `key`.
    pub(crate) fn scroll_owner(&self, key: usize) -> Option<Weak<NodeCell<E>>> {
        self.scroll_owners
            .borrow()
            .get(&key)
            .filter(|owner| owner.strong_count() > 0)
            .cloned()
    }

    /// Lists `cell` among the registering owners; no-op once listed.
    pub(crate) fn enlist(&mut self, cell: &Rc<NodeCell<E>>) {
        if cell.registered.replace(true) {
            return;
        }
        self.owners.push(Rc::downgrade(cell));
    }

    /// The live owners without pruning — the lookup paths that run with
    /// the registry shared (`&self`) walk it through here.
    pub(crate) fn live_owners(&self) -> impl Iterator<Item = Rc<NodeCell<E>>> + '_ {
        self.owners.iter().filter_map(Weak::upgrade)
    }

    /// The live registering owners — dead cells are pruned from the list
    /// as it is handed out.
    pub(crate) fn owners(&mut self) -> Vec<Rc<NodeCell<E>>> {
        let mut live = Vec::with_capacity(self.owners.len());
        self.owners.retain(|weak| {
            weak.upgrade().is_some_and(|cell| {
                live.push(cell);
                true
            })
        });
        live
    }
}

impl<T, E: crate::text::TextEngine> RetainedEntry<T, E> {
    /// A registration anchored at `placement`, recorded by `owner` at
    /// registration sequence `reg`. `local` is in the anchor's own space.
    pub fn at(
        mut payload: T,
        local: kurbo::Rect,
        placement: &Rc<Placement>,
        owner: &Rc<NodeCell<E>>,
        reg: u64,
    ) -> Self
    where
        T: SetRegistrationOwner<E>,
    {
        payload.set_registration_owner(&Rc::downgrade(owner));
        Self {
            payload,
            region: Region {
                local,
                placement: Rc::clone(placement),
            },
            owner: Rc::downgrade(owner),
            order: PaintOrder::new(placement, reg),
        }
    }
}

/// A gesture registration's retained payload: the engine-side target
/// (sharing the recognizer created at registration) plus the owner chain
/// the press path's ancestry check reads.
pub struct RegisteredGesture<E: crate::text::TextEngine> {
    /// The node cell that registered the gesture.
    pub owner: Weak<NodeCell<E>>,
    /// The engine-side target; bounds and order are rewritten at
    /// materialization.
    pub target: crate::gesture::GestureTarget,
    /// The owner chain the registration ran under, innermost last.
    pub owners: Vec<crate::renderer::RetainedIdentity>,
}

/// An embedded platform-view leaf's retained payload: the placement record
/// with its geometry in node-local coordinates. Materialization resolves
/// the window-space rect, clip and paint rank; the frame-end step then
/// writes it into `table` once.
pub struct PlatformViewRegistration {
    /// The sink table the record publishes into.
    pub table: Rc<RefCell<crate::platform_view::PlatformViewTable>>,
    /// The leaf's placement, `x`/`y`/`width`/`height`/`clip`/`order`/
    /// `visible` rewritten at materialization.
    pub placement: crate::platform_view::PlatformViewPlacement,
}

/// Tags a retained payload with its registering node so dispatch can mark
/// exactly the cell whose record emitted it. Payloads no dispatch path
/// marks (occlusions, placements, the modal scope) get the no-op impl.
pub trait SetRegistrationOwner<E: crate::text::TextEngine> {
    /// Stores `owner` on the payload; the no-op impl is for payloads no
    /// dispatch path marks.
    fn set_registration_owner(&mut self, owner: &Weak<NodeCell<E>>) {
        let _ = owner;
    }
}

macro_rules! owner_tagged {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl<E: crate::text::TextEngine> SetRegistrationOwner<E> for $ty {
                fn set_registration_owner(&mut self, owner: &Weak<NodeCell<E>>) {
                    self.owner = owner.clone();
                }
            }
        )+
    };
}

owner_tagged!(
    crate::renderer::input::PointerTarget<E>,
    crate::renderer::input::CursorTarget<E>,
    crate::renderer::input::HoverTarget<E>,
    crate::renderer::input::PointerObserver<E>,
    crate::renderer::input::DropTarget<E>,
    crate::renderer::input::ScrollTarget<E>,
    crate::renderer::input::EmbeddedInputTarget<E>,
    RegisteredGesture<E>,
);

#[cfg(feature = "navigation")]
owner_tagged!(crate::renderer::NavigationBackTarget<E>);

owner_tagged!(crate::renderer::input::TextInputTarget<E>);

impl<E: crate::text::TextEngine> SetRegistrationOwner<E> for () {}
impl<E: crate::text::TextEngine> SetRegistrationOwner<E>
    for crate::renderer::input::NativeViewOcclusion
{
}
impl<E: crate::text::TextEngine> SetRegistrationOwner<E>
    for crate::renderer::input::WindowDragRegionTarget
{
}
impl<E: crate::text::TextEngine> SetRegistrationOwner<E> for crate::theme::ModalInteraction {}
impl<E: crate::text::TextEngine> SetRegistrationOwner<E> for PlatformViewRegistration {}

impl<E: crate::text::TextEngine> Default for OwnerRegistrations<E> {
    fn default() -> Self {
        Self {
            pointer_targets: Vec::default(),
            #[cfg(feature = "navigation")]
            back_targets: Vec::default(),
            gesture_regions: Vec::default(),
            gesture_occluders: Vec::default(),
            cursor_targets: Vec::default(),
            window_drag_regions: Vec::default(),
            hover_targets: Vec::default(),
            pointer_observers: Vec::default(),
            drop_targets: Vec::default(),
            #[cfg(feature = "menu")]
            context_menu_targets: Vec::default(),
            scroll_targets: Vec::default(),
            text_input_targets: Vec::default(),
            embedded_input_targets: Vec::default(),
            native_view_occlusions: Vec::default(),
            platform_view_placements: Vec::default(),
            modal_scope: Vec::default(),
        }
    }
}

#[cfg(feature = "menu")]
owner_tagged!(crate::renderer::input::ContextMenuTarget<E>);
