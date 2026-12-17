// glob import of the module vocabulary — the renderer internals are designed to be used wholesale
#[allow(clippy::wildcard_imports)]
use super::*;
use crate::renderer::mount::RetainedScopes;
use crate::renderer::transformed_rect;
use std::borrow::Cow;
use waterui_controls::sheet::SheetContentScope;
use waterui_core::contract_violation;
#[cfg(feature = "accessibility")]
use waterui_core::handler::ReportExtraction as _;

#[cfg(feature = "accessibility")]
#[cfg(feature = "stepper")]
use crate::num_cast::f64_as_i64;
#[cfg(feature = "accessibility")]
use crate::theme::InteractionFocusBinding;
#[cfg(feature = "accessibility")]
use std::collections::BTreeSet;
#[cfg(feature = "accessibility")]
use std::collections::VecDeque;
#[cfg(feature = "accessibility")]
#[cfg(feature = "date-picker")]
use waterui_form::picker::date::{DatePickerType, DateTime};

#[cfg(feature = "accessibility")]
#[derive(Clone)]
pub struct ScopedAccessibilityIdentifier {
    identifier: AccessibilityIdentifier,
    identity: Rc<()>,
}

#[cfg(feature = "accessibility")]
impl MetadataKey for ScopedAccessibilityIdentifier {}

#[cfg(feature = "accessibility")]
impl ScopedAccessibilityIdentifier {
    pub(crate) fn new(identifier: AccessibilityIdentifier) -> Self {
        Self {
            identifier,
            identity: Rc::new(()),
        }
    }

    fn key(&self) -> usize {
        Rc::as_ptr(&self.identity) as usize
    }

    const fn value(&self) -> &AccessibilityIdentifier {
        &self.identifier
    }
}

/// The identity of one `.a11y_label()` / `.a11y_role()` scope.
///
/// Naming metadata is nearest-consumer: whichever node ends up *representing* the
/// wrapped view owns its role and label, and nothing below may say the same thing
/// again. A control registers its own node and so claims the scope; a composed
/// container has no such node and synthesizes one instead (see
/// [`HydrolysisRenderer::begin_accessibility_container`]). The claim is what tells
/// those two apart — both see the identical environment, so the container can only
/// know whether it is the view's representative by asking whether anything above it
/// already was.
#[cfg(feature = "accessibility")]
pub struct ScopedAccessibilitySemantics<E: crate::text::TextEngine> {
    identity: Rc<()>,
    /// The `Activate` a representative silenced by this scope's claim delegates
    /// to the claiming node, with the interaction owner's hit region it was
    /// captured at. Shared across clones — `Environment` clones share
    /// their `Rc` values and [`crate::renderer::restore_a11y_naming_scope`]
    /// clones the scope itself — so a donation always lands in the slot the
    /// claimer drains.
    delegated_activation: Rc<RefCell<Option<DelegatedActivation<E>>>>,
    /// Text a descendant donated to the claim's accessible name (see
    /// [`AccessibilityNameFromContents`]). `Some` once any leaf donated — even
    /// if the joined string is empty — so the claimer can tell "text was
    /// consumed" apart from "there were no text descendants".
    donated_text: Rc<RefCell<Option<String>>>,
}

#[cfg(feature = "accessibility")]
impl<E: crate::text::TextEngine> MetadataKey for ScopedAccessibilitySemantics<E> {}

#[cfg(feature = "accessibility")]
impl<E: crate::text::TextEngine> ScopedAccessibilitySemantics<E> {
    pub(crate) fn new() -> Self {
        Self {
            identity: Rc::new(()),
            delegated_activation: Rc::new(RefCell::new(None)),
            donated_text: Rc::new(RefCell::new(None)),
        }
    }

    fn key(&self) -> usize {
        Rc::as_ptr(&self.identity) as usize
    }

    /// Deposit `activation` for the node claiming this scope — called by a tap
    /// gesture whose own element the claim silences. `interaction` is the
    /// donor's hit region and effective clip in window hit-test space, the
    /// placement [`SemanticCore::accessibility_activation_point`] projects
    /// (water-rs/waterui#1323 §5); `None` on the semantic walk, which has no
    /// geometry to carry. The first donor wins: the claim stands in for the
    /// nearest actionable representative.
    pub(crate) fn delegate_activation(
        &self,
        activation: AccessibilityActivation<E>,
        interaction: Option<NodePlacement>,
    ) {
        let mut slot = self.delegated_activation.borrow_mut();
        if slot.is_none() {
            *slot = Some(DelegatedActivation {
                activation,
                interaction,
            });
        }
    }

    /// Take the activation silenced representatives delegated, if any — the
    /// claiming node drains it after its subtree has been walked.
    pub(crate) fn take_delegated_activation(&self) -> Option<DelegatedActivation<E>> {
        self.delegated_activation.borrow_mut().take()
    }

    /// Deposit text a descendant emitted no node for: the claim computes its
    /// accessible name from these contents (water-rs/hydrolysis#229).
    pub(crate) fn donate_text(&self, text: &str) {
        let mut slot = self.donated_text.borrow_mut();
        match slot.as_mut() {
            Some(name) => {
                if !name.is_empty() {
                    name.push(' ');
                }
                name.push_str(text);
            }
            None => *slot = Some(text.to_owned()),
        }
    }

    /// Take the text descendants donated to this claim's name — `Some` when
    /// any leaf was consumed, even if the joined string is empty.
    pub(crate) fn take_donated_text(&self) -> Option<String> {
        self.donated_text.borrow_mut().take()
    }
}

/// Marks a subtree whose text feeds the enclosing claim's accessible name.
///
/// Installed by [`accessibility_container_child_environment`] when the
/// claiming container's role computes its name from descendant content — the
/// platform names a tab after its text, so a `Label` node repeating those
/// words is read twice (water-rs/hydrolysis#229). A text leaf under the
/// marker donates its string to the claim's [`ScopedAccessibilitySemantics`]
/// instead of registering a node — unless the leaf names itself: its own role
/// or label is a nearer claim and wins. A nested claim boundary re-derives
/// the marker, so consumption always belongs to the nearest claiming element.
#[cfg(feature = "accessibility")]
#[derive(Clone)]
pub struct AccessibilityNameFromContents;

#[cfg(feature = "accessibility")]
impl MetadataKey for AccessibilityNameFromContents {}

/// Whether an element of `role` takes its accessible name from descendant
/// text — the ARIA "name from content" roles. Those containers consume their
/// text descendants; containers whose role names the grouping itself (a tab
/// list, a navigation landmark) leave them emitting `Label` nodes as before.
#[cfg(feature = "accessibility")]
const fn accessibility_role_names_from_contents(role: &AccessibilityRole) -> bool {
    matches!(
        role,
        AccessibilityRole::Button
            | AccessibilityRole::Link
            | AccessibilityRole::Checkbox
            | AccessibilityRole::RadioButton
            | AccessibilityRole::Switch
            | AccessibilityRole::MenuItem
            | AccessibilityRole::MenuItemCheckbox
            | AccessibilityRole::MenuItemRadio
            | AccessibilityRole::Option
            | AccessibilityRole::Tab
            | AccessibilityRole::Header
            | AccessibilityRole::Heading(_)
            | AccessibilityRole::Text
    )
}

/// The `f32`-representable points inside the half-open range `[lo, hi)`, as
/// `(nearest, farthest)`.
///
/// Pointer input is delivered in `f32`, so an activation point survives only
/// if the narrowing keeps it inside the fragment: `hi` yields the largest
/// `f32` strictly below it, `lo` the smallest `f32` at or above it. `None`
/// when no `f32` lands inside — a sliver thinner than one `f32` ulp is as
/// unreachable as an empty fragment (water-rs/hydrolysis#27).
#[cfg(feature = "accessibility")]
fn f32_interior_range(lo: f64, hi: f64) -> Option<(f32, f32)> {
    let lo = match crate::num_cast::f64_as_f32(lo) {
        narrowed if f64::from(narrowed) >= lo => narrowed,
        narrowed => narrowed.next_up(),
    };
    let hi = match crate::num_cast::f64_as_f32(hi) {
        narrowed if f64::from(narrowed) < hi => narrowed,
        narrowed => narrowed.next_down(),
    };
    (lo <= hi).then_some((lo, hi))
}

#[cfg(feature = "accessibility")]
pub const ACCESSIBILITY_ROOT_NODE_ID: AccessibilityNodeId = AccessibilityNodeId(0);
#[cfg(feature = "accessibility")]
pub const ACCESSIBILITY_FIRST_NODE_ID: u64 = 1;
/// Alternating virtual node ids reserved for imperative
/// [`AccessibilityAnnouncer`](waterui_accessibility::AccessibilityAnnouncer)
/// announcements. Both stay strictly below `i32::MAX` so Android's virtual
/// view id contract (`id <= Int.MAX_VALUE`) serves them verbatim, and
/// alternating ids per announcement guarantees assistive technologies speak
/// repeated identical messages.
#[cfg(feature = "accessibility")]
const ACCESSIBILITY_ANNOUNCEMENT_NODE_ID_EVEN: AccessibilityNodeId =
    AccessibilityNodeId((i32::MAX as u64) - 2);
#[cfg(feature = "accessibility")]
const ACCESSIBILITY_ANNOUNCEMENT_NODE_ID_ODD: AccessibilityNodeId =
    AccessibilityNodeId((i32::MAX as u64) - 1);

#[cfg(feature = "accessibility")]
struct AnnouncementChannelState {
    seq: u64,
    latest: Option<waterui_accessibility::AccessibilityAnnouncement>,
    dirty: bool,
    #[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
    history: Option<Vec<waterui_accessibility::AccessibilityAnnouncement>>,
    wakes: Vec<Rc<dyn Fn()>>,
}

/// Shared channel bridging a runner's installed
/// [`AccessibilityAnnouncer`](waterui_accessibility::AccessibilityAnnouncer)
/// with the renderer's AccessKit tree so announcements reach desktop, iOS,
/// Android, web, and headless observers uniformly.
#[cfg(feature = "accessibility")]
#[derive(Clone)]
pub struct AccessibilityAnnouncementChannel {
    inner: Rc<RefCell<AnnouncementChannelState>>,
}

#[cfg(feature = "accessibility")]
impl AccessibilityAnnouncementChannel {
    pub(crate) fn new(record_history: bool, on_announce: Option<Rc<dyn Fn()>>) -> Self {
        #[cfg(not(all(not(target_arch = "wasm32"), hydrolysis_cherenkov)))]
        let _ = record_history;
        let mut wakes = Vec::new();
        if let Some(callback) = on_announce {
            wakes.push(callback);
        }
        Self {
            inner: Rc::new(RefCell::new(AnnouncementChannelState {
                seq: 0,
                latest: None,
                dirty: false,
                #[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
                history: record_history.then(Vec::new),
                wakes,
            })),
        }
    }

    pub(crate) fn attach_wake(&self, wake: Rc<dyn Fn()>) {
        self.inner.borrow_mut().wakes.push(wake);
    }

    pub(crate) fn post(&self, message: &str, priority: LiveRegion) {
        if priority == LiveRegion::Off || message.is_empty() {
            return;
        }
        let wakes = {
            let mut state = self.inner.borrow_mut();
            state.seq = state.seq.wrapping_add(1);
            let entry = waterui_accessibility::AccessibilityAnnouncement {
                message: waterui_core::Str::from(String::from(message)),
                priority,
            };
            #[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
            if let Some(history) = &mut state.history {
                history.push(entry.clone());
            }
            state.latest = Some(entry);
            state.dirty = true;
            state.wakes.clone()
        };
        for wake in wakes {
            wake();
        }
    }

    pub(crate) fn announcer(
        &self,
        is_active: Option<Rc<dyn Fn() -> bool>>,
    ) -> waterui_accessibility::AccessibilityAnnouncer {
        let channel = self.clone();
        match is_active {
            Some(probe) => {
                waterui_accessibility::AccessibilityAnnouncer::with_assistive_technology_probe(
                    move |message, priority| channel.post(message, priority),
                    move || probe(),
                )
            }
            None => waterui_accessibility::AccessibilityAnnouncer::new(move |message, priority| {
                channel.post(message, priority);
            }),
        }
    }

    pub(crate) fn take_dirty(&self) -> bool {
        let mut state = self.inner.borrow_mut();
        let was_dirty = state.dirty;
        state.dirty = false;
        was_dirty
    }

    pub(crate) fn latest(&self) -> Option<(u64, waterui_accessibility::AccessibilityAnnouncement)> {
        let state = self.inner.borrow();
        state
            .latest
            .as_ref()
            .map(|announcement| (state.seq, announcement.clone()))
    }

    #[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
    pub(crate) fn history(&self) -> Vec<waterui_accessibility::AccessibilityAnnouncement> {
        self.inner.borrow().history.clone().unwrap_or_default()
    }

    #[cfg(all(not(target_arch = "wasm32"), hydrolysis_cherenkov))]
    pub(crate) fn take_history(&self) -> Vec<waterui_accessibility::AccessibilityAnnouncement> {
        self.inner
            .borrow_mut()
            .history
            .as_mut()
            .map_or_default(core::mem::take)
    }
}

/// The id range the merged multi-window tree assigns each popup window:
/// popup `i`'s node ids shift up by `(i + 1) * WINDOW_ID_STRIDE`, and the
/// action-dispatch side indexes popups back by `id / WINDOW_ID_STRIDE - 1`.
/// The stride is part of the merged tree's contract — every window's core
/// numbers nodes from the same space.
#[cfg(feature = "accessibility")]
pub const WINDOW_ID_STRIDE: u64 = 1 << 32;

/// The content types a merged accessibility tree's text fields declare,
/// keyed by accesskit `NodeId`.
///
/// `accesskit` has no property for what a text field's content *means*, so
/// the declaration travels beside the tree instead of on the node: every
/// publish carries this map next to the merged `TreeUpdate`, with popup ids
/// offset by `WINDOW_ID_STRIDE` exactly as the tree's are.
#[cfg(feature = "accessibility")]
pub type AccessibilityContentTypes = BTreeMap<AccessibilityNodeId, ContentType>;

/// The accessibility payload one publish carries: the merged `TreeUpdate`
/// plus the content types its text-field nodes declared.
#[cfg(feature = "accessibility")]
#[derive(Debug)]
pub struct MergedAccessibilityUpdate {
    /// The merged `accesskit::TreeUpdate`.
    pub tree_update: AccessibilityTreeUpdate,
    /// The declared content type of each merged node — keyed by the merged
    /// id, so popup entries carry the same offset as the tree's nodes.
    pub content_types: AccessibilityContentTypes,
}

#[cfg(feature = "accessibility")]
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct AccessibilityNodeKey {
    owner: RetainedIdentity,
    local: AccessibilityLocalNodeKey,
}

#[cfg(feature = "accessibility")]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum AccessibilityLocalNodeKey {
    Ordinal(u64),
    Semantic(i64),
}

/// A semantic activation handler: the closure a widget's accessibility node
/// runs for `Click`, independent of geometry or pointer input.
#[cfg(feature = "accessibility")]
pub type AccessibilityActivation<E> =
    Rc<RefCell<dyn FnMut(&mut SemanticCore<E>, &Environment) -> bool>>;

/// Where an emitted accessibility node sits in window hit-test space: its
/// logical bounds — the rectangle the tree reports — and the effective clip
/// in force when it registered.
///
/// The clip stays out of the reported bounds (water-rs/waterui#1323 §4): it
/// is kept beside the node so
/// [`SemanticCore::accessibility_activation_point`] can project the logical
/// rectangle into the fragment a pointer can actually reach.
#[cfg(feature = "accessibility")]
#[derive(Clone, Debug)]
pub struct NodePlacement {
    /// The node's rect in its registering node's local space, through that
    /// node's placement — `finalize_tree_update` resolves it to window
    /// space, so a placement move re-resolves the published bounds without
    /// re-recording (§B.4).
    pub(crate) region: crate::renderer::mount::Region,
}

/// An activation a silenced interaction owner donated to a claiming node,
/// with the hit region the donation was captured at.
///
/// Pointer hit-testing belongs to the interaction owner — its explicit hit
/// region, transform and clips — not to the node that ends up answering for
/// it (water-rs/waterui#1323 §5). [`SemanticCore::accessibility_activation_point`]
/// therefore projects a delegated node's point through `interaction` rather
/// than the node's logical rectangle: a `List` row straddling a clip can
/// leave a visible sliver where its silenced `on_tap` strip is already fully
/// clipped, and only the region projection tells those apart
/// (water-rs/hydrolysis#27).
#[cfg(feature = "accessibility")]
pub struct DelegatedActivation<E: crate::text::TextEngine> {
    pub(crate) activation: AccessibilityActivation<E>,
    /// The donating gesture's hit region and effective clip, in window
    /// hit-test space. `None` on the semantic walk — it carries no geometry,
    /// so its nodes carry no point at all.
    pub(crate) interaction: Option<NodePlacement>,
}

#[cfg(feature = "accessibility")]
pub enum AccessibilityActionTarget<E: crate::text::TextEngine> {
    /// Direct semantic activation: `Click` invokes the widget's own activation
    /// handler, no pointer and no coordinates.
    Activate { action: AccessibilityActivation<E> },
    Toggle {
        binding: nami::Binding<bool>,
        mixed: Option<nami::Computed<bool>>,
    },
    #[cfg(feature = "slider")]
    Slider {
        value: nami::Binding<f64>,
        range: RangeInclusive<f64>,
        step: f64,
    },
    #[cfg(feature = "stepper")]
    Stepper {
        value: nami::Binding<i64>,
        step: nami::Computed<i64>,
        range: RangeInclusive<i64>,
    },
    #[cfg(feature = "date-picker")]
    DatePicker {
        value: nami::Binding<DateTime>,
        range: nami::Computed<RangeInclusive<DateTime>>,
        ty: DatePickerType,
        /// Widget-registered popup opener invoked on `Click`, so
        /// `date_picker_window_base` (`Calendar`/`Stepper`) is only reachable
        /// when a `DatePicker` is constructed.
        open_popup: AccessibilityActivation<E>,
    },
    #[cfg(feature = "text-field")]
    TextField {
        value: nami::Binding<StyledStr>,
        line_limit: Option<usize>,
    },
    #[cfg(feature = "secure-field")]
    SecureField { value: nami::Binding<FormSecure> },
    /// Read-only selectable static text: supports focus and selection updates
    /// without allowing mutation.
    SelectableText {
        text: Str,
        selection: Rc<RefCell<crate::renderer::TextSelectionSlot>>,
    },
    #[cfg(any(feature = "picker", feature = "navigation"))]
    PickerSelect {
        selection: nami::Binding<waterui_core::id::Id>,
        target: waterui_core::id::Id,
    },
    #[cfg(feature = "picker")]
    PickerWheel {
        selection: nami::Binding<waterui_core::id::Id>,
        tags: Vec<waterui_core::id::Id>,
    },
    PagerIndicator {
        selection: nami::Binding<waterui_core::id::Id>,
        pages: Vec<waterui_core::id::Id>,
    },
    Scroll {
        handle: ScrollHandle,
        axis: ScrollAxis,
    },
    SplitDivider {
        dividers: nami::Binding<Vec<f32>>,
        min_sizes: Vec<f32>,
        divider_index: usize,
        available_extent: f32,
    },
    /// A `List` row. `ScrollIntoView` reveals the row's measured span through
    /// the list's scroll handle; `Click` resolves the activation a pointer
    /// click on the row's centre would run — the topmost gesture recognizer
    /// or pointer target there, or, where the frame emits no pointer
    /// machinery, the innermost `Click`-advertising node inside the row;
    /// `Focus` lands on the row like on every focusable node. Arrow-key
    /// navigation between rows is built on these actions
    /// (water-rs/waterui#1223).
    #[cfg(feature = "list")]
    ListRow {
        /// The row's index in the list's row set.
        index: usize,
        /// The row's position in the list's extent index: removal ghosts
        /// still holding their slots (layout-spec.md §4.5) shift it past
        /// `index`.
        position: usize,
        handle: ScrollHandle,
        extents: Rc<RefCell<crate::renderer::lazy::VirtualExtentIndex>>,
        /// §7.1's touched-edge extension the list's handle was rebound with:
        /// the metrics' viewport covers it, and a row is "in view" only
        /// inside the laid-out frame — a reveal must not land a row under
        /// an avoided band.
        extension: crate::renderer::EdgeOffsets,
        /// The row's erased collection id — the value the list's selection
        /// binding is keyed by.
        id: crate::widgets::layout::list::ListItemId,
        /// The list's row-selection state when the list is selectable: `Click`
        /// then writes the binding like a pointer click on the row, and
        /// arrow-key navigation moves the selection along with the focus
        /// (water-rs/waterui#1226).
        selection: Option<Rc<crate::widgets::layout::list::ListRowSelection<E>>>,
    },
}

#[cfg(feature = "accessibility")]
struct CombinedDescendantAction<E: crate::text::TextEngine> {
    label: Option<String>,
    supported: Vec<AccessibilityAction>,
    target: AccessibilityActionTarget<E>,
    toggled: Option<AccessibilityToggled>,
}

#[cfg(feature = "accessibility")]
struct CombinedDescendantSemantics<E: crate::text::TextEngine> {
    labels: Vec<String>,
    actionable: Vec<CombinedDescendantAction<E>>,
    inherited_custom: Vec<(String, AccessibilityActionTarget<E>)>,
}

#[cfg(feature = "accessibility")]
pub struct AccessibilityBuilder<E: crate::text::TextEngine> {
    pub nodes: Vec<(AccessibilityNodeId, AccessibilityNode)>,
    /// `id -> position in nodes`: lookups are index hits, never list
    /// scans. Maintained on push and rebuilt by `retire_nodes`.
    node_index: std::collections::BTreeMap<AccessibilityNodeId, usize>,
    pub(crate) root_children: Vec<AccessibilityNodeId>,
    pub(crate) actions: BTreeMap<AccessibilityNodeId, AccessibilityActionTarget<E>>,
    /// Named custom-action dispatch targets exposed on a node (both scoped
    /// `.a11y_action(...)` handlers and descendant controls folded into an
    /// `AccessibilityChildren::Combine` element), keyed by node id and
    /// `(CustomAction::id, target)`.
    pub(crate) custom_actions:
        BTreeMap<AccessibilityNodeId, Vec<(i32, AccessibilityActionTarget<E>)>>,
    /// Scoped `.a11y_adjustable(...)` increment/decrement handlers attached to
    /// each node.
    pub(crate) adjustable_actions:
        BTreeMap<AccessibilityNodeId, (Environment, AccessibilityAdjustable)>,
    /// The [`InteractionFocusBinding`] a node was emitted under, keyed by node
    /// — the same modifier state the pointer path reads for press slots, so a
    /// keyboard-focused node writes its author binding regardless of whether a
    /// pointer target exists.
    pub(crate) focus_bindings: BTreeMap<AccessibilityNodeId, InteractionFocusBinding>,
    /// The accessibility node each interaction identity emitted this frame —
    /// the pointer machinery's anchor into the semantic tree: a press resolves
    /// the node keyboard focus lands on, and a widget's focus-ring state reads
    /// the focused node back through its interaction key. Cleared at
    /// `reset_scene` so mid-flush reads only ever see this flush's links: a
    /// key whose widget emitted no node must not resolve to the id a previous
    /// flush registered — `render_list_parts` puts the result on the parent
    /// stack, where an unregistered id panics the first child attach.
    /// `finalize_tree_update` prunes links stamped for suppressed nodes.
    pub(crate) interaction_nodes: BTreeMap<InteractionKey, AccessibilityNodeId>,
    /// Activations a silenced interaction owner delegated into a node, each
    /// with the hit region it was captured at — a `List` row's `Click`
    /// dispatches the tap gesture its content silenced into the row's naming
    /// scope (water-rs/hydrolysis#27), and
    /// [`SemanticCore::accessibility_activation_point`] projects the node's
    /// point through that interaction owner's region, not the node's logical
    /// rectangle (water-rs/waterui#1323 §5). A donation never replaces the
    /// node's own action target: it rides alongside for the targets that
    /// dispatch retained actions directly.
    pub(crate) delegated_activations: BTreeMap<AccessibilityNodeId, DelegatedActivation<E>>,
    /// The effective clip — the top of the hit clip stack — in effect when
    /// each bounded node registered, in window hit-test space. Reported node
    /// bounds stay the logical rectangle; this is how
    /// [`SemanticCore::accessibility_activation_point`] projects them onto the
    /// fragment a pointer can actually reach (water-rs/hydrolysis#27,
    /// water-rs/waterui#1323 §4).
    pub(crate) node_clips: BTreeMap<AccessibilityNodeId, kurbo::Rect>,
    /// The `OnKeyPress` scope chain each focusable interaction identity was
    /// registered under — how a bubble resolves the handlers of a focused
    /// node whose registration emitted no live target this frame (the
    /// semantic walk registers none).
    pub(crate) focus_key_handlers:
        BTreeMap<InteractionKey, Option<Rc<crate::renderer::KeyHandlerNode>>>,
    pub(crate) next_node_id: u64,
    node_ids: BTreeMap<AccessibilityNodeKey, AccessibilityNodeId>,
    active_node_keys: BTreeSet<AccessibilityNodeKey>,
    owner_ordinals: BTreeMap<RetainedIdentity, u64>,
    owner_stack: Vec<RetainedIdentity>,
    fallback_owner: Rc<()>,
    pub(crate) root_bounds: kurbo::Rect,
    pub(crate) root_label: String,
    pub(crate) focus: AccessibilityNodeId,
    pub(crate) pending_text_input_nodes: VecDeque<AccessibilityNodeId>,
    pub(crate) parent_stack: Vec<AccessibilityNodeId>,
    /// The registering cell of each emitted node — the owner the unit rule
    /// diffs emissions by (§B.3 "owner-tagged"). Cleared at `reset_scene`
    /// like `interaction_nodes`.
    pub(crate) node_owners: std::collections::BTreeMap<
        AccessibilityNodeId,
        std::rc::Weak<crate::renderer::NodeCell<E>>,
    >,
    /// Each emitted node's `Region`, resolved to window space at
    /// `finalize_tree_update` so a placement move re-publishes bounds
    /// without a re-record.
    pub(crate) node_regions:
        std::collections::BTreeMap<AccessibilityNodeId, crate::renderer::mount::Region>,
    /// The cell emissions attribute to — the innermost record's cell; the
    /// semantic walk leaves it dead. Each pushed node id also lands in the
    /// owner's `a11y_emitted`, the set §B.4 diffs at record end — stored on
    /// the cell so it dies with the node, never keyed by a reusable address.
    pub(crate) emit_owner: std::rc::Weak<crate::renderer::NodeCell<E>>,
    pub(crate) suppression_depth: usize,
    pub(crate) consumed_identifier_scopes: BTreeSet<usize>,
    /// Naming scopes ([`ScopedAccessibilitySemantics`]) already claimed by a node
    /// this flush, keyed by scope identity.
    consumed_semantics_scopes: BTreeSet<usize>,
    /// The innermost container nodes a suppressed decorative graphics leaf sat
    /// under. A naming container whose children all turned out decorative is
    /// itself the picture, so it lends its role to `Image`.
    suppressed_leaf_parents: BTreeSet<AccessibilityNodeId>,
    /// The content type each text-field node declared this frame, keyed by
    /// the node id it registered under — the side-band that carries the
    /// declaration to platforms whose tree has no property for it
    /// (water-rs/waterui#1874). Cleared and republished with the tree.
    pub(crate) content_types: AccessibilityContentTypes,
    pub(crate) pending_tree_update: Option<AccessibilityTreeUpdate>,
    /// The placement clock's epoch the published bounds were resolved at.
    /// A transform wrapper's motion moves its placement without re-recording,
    /// so a later epoch means published bounds may be stale.
    resolved_epoch: u64,
    /// Whether this core has produced at least one accessibility tree update,
    /// distinguishing an all-hidden empty window from an unemitted window.
    has_emitted: bool,
    /// The numeric values that follow their binding in the published tree
    /// without their widget re-rendering, by the widget's interaction
    /// identity. Kept across flushes.
    live_numeric: BTreeMap<InteractionKey, LiveNumeric>,
    /// The option selections that follow their binding in the published
    /// tree without their widget re-rendering, by the widget's interaction
    /// identity. Kept across flushes.
    live_selection: BTreeMap<InteractionKey, LiveSelection>,
    /// Optional runner-installed channel carrying imperative announcements.
    announcement_channel: Option<AccessibilityAnnouncementChannel>,
}

/// Formats a live numeric value into the accessibility node's spoken value text.
#[cfg(feature = "accessibility")]
type LiveNumericFormatter = Rc<dyn Fn(f64) -> Option<String>>;

/// A widget's numeric accessibility value that follows its binding between
/// renders: the widget's watcher raises `changed`, and the next publish
/// writes the binding's value into the node it emitted.
#[cfg(feature = "accessibility")]
struct LiveNumeric {
    changed: Rc<core::cell::Cell<bool>>,
    value: nami::Binding<f64>,
    range: core::ops::RangeInclusive<f64>,
    value_formatter: Option<LiveNumericFormatter>,
}

/// A widget's option nodes whose selected state follows its selection
/// binding between renders: the widget's watcher raises `changed`, and the
/// next publish marks the option the binding names selected and every other
/// one not, in the nodes the options emitted.
#[cfg(feature = "accessibility")]
struct LiveSelection {
    changed: Rc<core::cell::Cell<bool>>,
    selection: nami::Binding<waterui_core::id::Id>,
    /// Each option's interaction identity, which links to the node it
    /// emitted, and the tag it selects.
    options: Vec<(InteractionKey, waterui_core::id::Id)>,
}

#[cfg(feature = "accessibility")]
impl<E: crate::text::TextEngine> Default for AccessibilityBuilder<E> {
    fn default() -> Self {
        Self {
            nodes: Vec::new(),
            node_index: std::collections::BTreeMap::new(),
            root_children: Vec::new(),
            actions: BTreeMap::new(),
            custom_actions: BTreeMap::new(),
            adjustable_actions: BTreeMap::new(),
            focus_bindings: BTreeMap::new(),
            interaction_nodes: BTreeMap::new(),
            delegated_activations: BTreeMap::new(),
            node_clips: BTreeMap::new(),
            focus_key_handlers: BTreeMap::new(),
            next_node_id: ACCESSIBILITY_FIRST_NODE_ID,
            node_ids: BTreeMap::new(),
            active_node_keys: BTreeSet::new(),
            owner_ordinals: BTreeMap::new(),
            owner_stack: Vec::new(),
            fallback_owner: Rc::new(()),
            root_bounds: kurbo::Rect::ZERO,
            root_label: String::from("WaterUI Window"),
            focus: ACCESSIBILITY_ROOT_NODE_ID,
            pending_text_input_nodes: VecDeque::new(),
            parent_stack: Vec::new(),
            node_owners: std::collections::BTreeMap::new(),
            node_regions: std::collections::BTreeMap::new(),
            emit_owner: std::rc::Weak::new(),
            suppression_depth: 0,
            consumed_identifier_scopes: BTreeSet::new(),
            consumed_semantics_scopes: BTreeSet::new(),
            suppressed_leaf_parents: BTreeSet::new(),
            content_types: BTreeMap::new(),
            pending_tree_update: None,
            resolved_epoch: 0,
            has_emitted: false,
            live_numeric: BTreeMap::new(),
            live_selection: BTreeMap::new(),
            announcement_channel: None,
        }
    }
}

#[cfg(feature = "accessibility")]
impl<E: crate::text::TextEngine> AccessibilityBuilder<E> {
    /// Reset the per-flush accessibility emission state. Called before EVERY flush
    /// (rebuild and refresh both go through `HydrolysisRenderer::reset_scene`), so
    /// the full a11y tree it re-emits starts clean — crucially resetting
    /// `next_node_id` so a node keeps a stable id across frames (a `Cell`-stable id
    /// is what `ui_focus`/`tree.focus()` compare against). Previously this only
    /// cleared the pending update, so on a geometry-static refresh flush the node
    /// list accumulated and ids drifted, desyncing UI focus.
    ///
    /// The focus-link maps clear here as well: every emission path resets
    /// first, so a link a subtree did not re-stamp this flush belongs to a
    /// node that is gone — keeping it would let a mid-flush lookup resolve a
    /// key to an unregistered id (the `.visible(false)` `List` row panic).
    /// Between flushes the maps hold exactly the last flush's links, which is
    /// what the event-time readers (`set_keyboard_focus`, the key-bubble
    /// handler lookup) need.
    pub(crate) fn reset_scene(&mut self) {
        self.pending_tree_update = None;
        // `a11y_retired` is NOT rebuilt here: it stores each owner
        // cell's a11y set as its record left it (before bounds and claimed
        // labels resolve at publish), so it is written at record end in
        // `check_a11y_unit_diff`, not swept out of the published nodes.
        self.nodes.clear();
        self.node_index.clear();
        self.node_owners.clear();
        self.node_regions.clear();
        self.root_children.clear();
        self.actions.clear();
        self.custom_actions.clear();
        self.adjustable_actions.clear();
        self.focus_bindings.clear();
        self.interaction_nodes.clear();
        self.delegated_activations.clear();
        self.node_clips.clear();
        self.focus_key_handlers.clear();
        self.active_node_keys.clear();
        self.owner_ordinals.clear();
        self.owner_stack.clear();
        self.pending_text_input_nodes.clear();
        self.parent_stack.clear();
        self.suppression_depth = 0;
        self.consumed_identifier_scopes.clear();
        self.consumed_semantics_scopes.clear();
        self.suppressed_leaf_parents.clear();
        self.content_types.clear();
    }

    pub(crate) fn begin_rebuild_frame(&mut self) {
        self.reset_scene();
    }

    /// The node emitted under `id` — an index hit, never a list scan.
    /// §B.4's unit rule looks emitted nodes up by id at every record end.
    pub(crate) fn node(&self, id: AccessibilityNodeId) -> Option<&AccessibilityNode> {
        self.node_index
            .get(&id)
            .and_then(|index| self.nodes.get(*index))
            .and_then(|(nid, node)| (*nid == id).then_some(node))
    }

    /// Rebuilds `node_index` after an in-place edit that shifted positions
    /// (`Vec::remove`, a bulk retire). One pass, called only on those paths.
    fn rebuild_node_index(&mut self) {
        self.node_index.clear();
        for (index, (id, _)) in self.nodes.iter().enumerate() {
            self.node_index.insert(*id, index);
        }
    }

    /// Retires the emitted nodes `ids`: the record that owned them is gone
    /// (an unplaced subtree, §D), so they leave the published tree and
    /// every per-id side table. O(nodes) — the index rebuilds once.
    pub(crate) fn retire_nodes(&mut self, ids: &[AccessibilityNodeId]) {
        if ids.is_empty() {
            return;
        }
        let dead: std::collections::BTreeSet<AccessibilityNodeId> = ids.iter().copied().collect();
        self.nodes.retain(|(id, _)| !dead.contains(id));
        self.root_children.retain(|id| !dead.contains(id));
        for id in &dead {
            self.actions.remove(id);
            self.custom_actions.remove(id);
            self.adjustable_actions.remove(id);
            self.node_owners.remove(id);
            self.node_regions.remove(id);
            self.node_clips.remove(id);
            self.focus_bindings.remove(id);
            self.delegated_activations.remove(id);
        }
        if dead.contains(&self.focus) {
            self.focus = ACCESSIBILITY_ROOT_NODE_ID;
        }
        self.rebuild_node_index();
    }

    /// The most specific node covering `point` that `include` admits, in
    /// window coordinates.
    ///
    /// Nodes are registered as the tree is walked, so a child is always pushed
    /// after the parent that contains it and the last match is the innermost
    /// one — the element a user pointing at that spot means.
    pub(crate) fn node_at_point_where(
        &self,
        point: kurbo::Point,
        include: impl Fn(&AccessibilityNode) -> bool,
    ) -> Option<AccessibilityNodeId> {
        self.nodes
            .iter()
            .rev()
            .find(|(_, node)| {
                node.bounds().is_some_and(|bounds| {
                    point.x >= bounds.x0
                        && point.x < bounds.x1
                        && point.y >= bounds.y0
                        && point.y < bounds.y1
                }) && include(node)
            })
            .map(|(id, _)| *id)
    }

    /// The most specific node covering `point`, in window coordinates.
    ///
    /// Only "inspect this element" asks, which compiles only when the
    /// inspector endpoint is enabled (or in tests). The press path's focus
    /// lookup goes through `node_at_point_where` instead, which compiles
    /// everywhere the accessibility feature does.
    #[cfg(any(hydrolysis_inspector, test))]
    #[cfg(feature = "menu")]
    pub(crate) fn node_at_point(&self, point: kurbo::Point) -> Option<AccessibilityNodeId> {
        self.node_at_point_where(point, |_| true)
    }

    pub(crate) const fn next_node_id(&mut self) -> AccessibilityNodeId {
        let node_id = AccessibilityNodeId(self.next_node_id);
        self.next_node_id = self
            .next_node_id
            .checked_add(1)
            .expect("hydrolysis accessibility node ID overflow");
        node_id
    }

    pub(crate) fn push_owner(&mut self, owner: &Rc<()>) {
        self.owner_stack.push(RetainedIdentity::for_rc(owner));
    }

    pub(crate) fn pop_owner(&mut self) {
        self.owner_stack
            .pop()
            .expect("hydrolysis accessibility owner stack underflow");
    }

    fn stable_node_id(&mut self, semantic_key: Option<i64>) -> AccessibilityNodeId {
        let owner = self
            .owner_stack
            .last()
            .cloned()
            .unwrap_or_else(|| RetainedIdentity::for_rc(&self.fallback_owner));
        let local = semantic_key.map_or_else(
            || {
                let ordinal = self.owner_ordinals.entry(owner.clone()).or_default();
                let current = *ordinal;
                *ordinal = ordinal
                    .checked_add(1)
                    .expect("hydrolysis accessibility owner-local node index overflow");
                AccessibilityLocalNodeKey::Ordinal(current)
            },
            AccessibilityLocalNodeKey::Semantic,
        );
        let key = AccessibilityNodeKey { owner, local };
        self.active_node_keys.insert(key.clone());
        if let Some(node_id) = self.node_ids.get(&key) {
            *node_id
        } else {
            let node_id = self.next_node_id();
            self.node_ids.insert(key, node_id);
            node_id
        }
    }

    pub(crate) fn push_pending_text_input_node(&mut self, node_id: AccessibilityNodeId) {
        self.pending_text_input_nodes.push_back(node_id);
    }

    pub(crate) fn take_pending_text_input_node(&mut self) -> Option<AccessibilityNodeId> {
        self.pending_text_input_nodes.pop_front()
    }

    pub(crate) fn set_node_text_selection(
        &mut self,
        node_id: AccessibilityNodeId,
        selection: accesskit::TextSelection,
    ) {
        if let Some(&index) = self.node_index.get(&node_id)
            && let Some((nid, node)) = self.nodes.get_mut(index)
            && *nid == node_id
        {
            node.set_text_selection(selection);
        }
    }

    pub(crate) const fn push_suppression(&mut self) {
        self.suppression_depth = self
            .suppression_depth
            .checked_add(1)
            .expect("hydrolysis accessibility suppression depth overflow");
    }

    pub(crate) const fn pop_suppression(&mut self) {
        self.suppression_depth = self
            .suppression_depth
            .checked_sub(1)
            .expect("hydrolysis accessibility suppression underflow");
    }

    pub(crate) fn apply_state(env: &Environment, node: &mut AccessibilityNode) -> Option<String> {
        // The tree build stores accessibility state as a live signal (a static
        // state is a constant signal), so a reactive state — e.g. a filter chip's
        // selected binding — is resolved fresh on every emission.
        let state = env
            .get::<AccessibilityStateSignal>()
            .map(|signal| signal.state().snapshot())?;
        if state.is_disabled() {
            node.set_disabled();
        }
        if state.is_selected() {
            node.set_selected(true);
        }
        if let Some(checked) = state.checked_state() {
            node.set_toggled(match checked {
                waterui_accessibility::AccessibilityChecked::False => AccessibilityToggled::False,
                waterui_accessibility::AccessibilityChecked::True => AccessibilityToggled::True,
                waterui_accessibility::AccessibilityChecked::Mixed => AccessibilityToggled::Mixed,
            });
        }
        if let Some(expanded) = state.expanded_state() {
            node.set_expanded(expanded);
        }
        if state.is_busy() {
            node.set_busy();
        }
        if state.is_hidden() {
            node.set_hidden();
        }
        if state.is_invalid() {
            node.set_invalid(accesskit::Invalid::True);
            return state
                .error_message()
                .filter(|msg| !msg.is_empty())
                .map(|msg| msg.as_str().to_owned());
        }
        None
    }

    /// Registers `node` and returns its stable id.
    ///
    /// `placement` is the flushed hit rect and the effective clip — `Some`
    /// for the rendered runtime, `None` for the semantic runtime, whose nodes
    /// carry no geometry at all. A `Some` rect with non-positive extent is not
    /// an element and registers nothing, matching the layout-driven emission's
    /// contract.
    pub(crate) fn register_node_internal(
        &mut self,
        mut node: AccessibilityNode,
        placement: Option<NodePlacement>,
        env: &Environment,
        action_target: Option<AccessibilityActionTarget<E>>,
        attach_to_root: bool,
        semantic_key: Option<i64>,
    ) -> Option<AccessibilityNodeId> {
        if self.suppression_depth > 0 {
            return None;
        }
        if placement.as_ref().is_some_and(|placement| {
            placement.region.local.width() <= 0.0 || placement.region.local.height() <= 0.0
        }) {
            return None;
        }
        // This node represents the view the enclosing naming scope wraps, so it
        // owns that role and label; a container below must not emit a second node
        // repeating them.
        if let Some(scope) = env.get::<ScopedAccessibilitySemantics<E>>() {
            self.consumed_semantics_scopes.insert(scope.key());
        }
        let error_message = Self::apply_state(env, &mut node);
        if node.role() == AccessibilityNodeRole::Heading
            && node.level().is_none()
            && let Some(AccessibilityRole::Heading(level)) = env.get::<AccessibilityRole>()
            && *level > 0
        {
            node.set_level(usize::from(*level));
        }
        node.set_text_direction(
            if waterui_layout::layout_direction(env)
                .snapshot()
                .is_right_to_left()
            {
                AccessibilityTextDirection::RightToLeft
            } else {
                AccessibilityTextDirection::LeftToRight
            },
        );
        // Nearest-consumer automation identifier: a leaf that already carries
        // an author id (an explicit backend decision) keeps it.
        if node.author_id().is_none()
            && let Some(scope) = env.get::<ScopedAccessibilityIdentifier>()
            && self.consumed_identifier_scopes.insert(scope.key())
        {
            node.set_author_id(scope.value().as_str().to_string());
        }
        let node_id = self.stable_node_id(semantic_key);
        let error_node = error_message.map(|message| {
            let error_id = self.stable_node_id(None);
            let mut error_node = AccessibilityNode::new(AccessibilityNodeRole::Label);
            error_node.set_label(message);
            node.set_error_message(error_id);
            node.push_child(error_id);
            (error_id, error_node)
        });
        if let Some(placement) = placement {
            self.node_regions.insert(node_id, placement.region);
        }
        self.node_owners.insert(node_id, self.emit_owner.clone());
        if let Some(owner) = self.emit_owner.upgrade() {
            owner.a11y_emitted.borrow_mut().push(node_id);
        }
        self.node_index.insert(node_id, self.nodes.len());
        self.nodes.push((node_id, node));
        if let Some((error_id, error_node)) = error_node {
            self.node_owners.insert(error_id, self.emit_owner.clone());
            if let Some(owner) = self.emit_owner.upgrade() {
                owner.a11y_emitted.borrow_mut().push(error_id);
            }
            self.node_index.insert(error_id, self.nodes.len());
            self.nodes.push((error_id, error_node));
        }
        if attach_to_root {
            if let Some(parent_id) = self.parent_stack.last().copied() {
                let parent = self
                    .nodes
                    .iter_mut()
                    .find_map(|(id, node)| (*id == parent_id).then_some(node))
                    .expect("hydrolysis accessibility parent stack contains an unknown node");
                parent.push_child(node_id);
            } else {
                self.root_children.push(node_id);
            }
        }
        if let Some(target) = action_target {
            self.actions.insert(node_id, target);
        }
        if let Some(binding) = env.get::<InteractionFocusBinding>() {
            self.focus_bindings.insert(node_id, binding.clone());
        }
        Some(node_id)
    }

    /// Whether the naming scope `env` sits in was already claimed this flush by a
    /// node representing the wrapped view.
    fn semantics_scope_is_claimed(&self, env: &Environment) -> bool {
        env.get::<ScopedAccessibilitySemantics<E>>()
            .is_some_and(|scope| self.consumed_semantics_scopes.contains(&scope.key()))
    }

    /// Bind `node_id`'s `Click` to the donated `activation`, advertising the
    /// `Focus` and `Click` actions a tap gesture's own node would have
    /// carried.
    ///
    /// Called with the activation a silenced tap delegated to this node's
    /// naming scope — the node stands in for that gesture, so it must be no
    /// less activatable than the view it represents. A node that already has
    /// an action target keeps it — a donation never overrides a real action —
    /// but a target that dispatches retained activations (a `List` row's
    /// `Click`) still resolves the donation, so it is retained on the side.
    /// The donor's hit region is kept either way: it is the interaction
    /// owner's geometry the activation-point query projects through
    /// (water-rs/waterui#1323 §5). A disabled node advertises no actions and
    /// takes neither.
    fn attach_delegated_activation(
        &mut self,
        node_id: AccessibilityNodeId,
        donation: DelegatedActivation<E>,
    ) {
        if self.actions.contains_key(&node_id) {
            self.delegated_activations
                .entry(node_id)
                .and_modify(|stored| {
                    // The semantic walk's donation carries no geometry and
                    // lands first; the rendered walk's carries the
                    // interaction owner's real placement. Geometry upgrades,
                    // never downgrades — the first donor's placement stands.
                    if stored.interaction.is_none() {
                        stored.interaction.clone_from(&donation.interaction);
                    }
                })
                .or_insert(donation);
            return;
        }
        let Some(node) = self
            .nodes
            .iter_mut()
            .find_map(|(id, node)| (*id == node_id).then_some(node))
        else {
            return;
        };
        if node.is_disabled() {
            return;
        }
        node.add_action(AccessibilityAction::Focus);
        node.add_action(AccessibilityAction::Click);
        self.actions.insert(
            node_id,
            AccessibilityActionTarget::Activate {
                action: Rc::clone(&donation.activation),
            },
        );
        self.delegated_activations.insert(node_id, donation);
    }

    /// Name `node_id` from the descendant text its claim consumed (see
    /// [`SemanticCore::consume_accessibility_descendant_text`]), when the
    /// claim carries no explicit label. An empty donation names nothing.
    fn name_claim_from_contents(&mut self, node_id: AccessibilityNodeId, name: String) {
        if name.is_empty() {
            return;
        }
        if let Some((_, node)) = self.nodes.iter_mut().find(|(id, _)| *id == node_id)
            && node.label().is_none()
        {
            node.set_label(name);
        }
    }

    /// Walks `initial_children` in pre-order, returning every descendant id to
    /// retire alongside the non-hidden descendants in reading order.
    fn collect_descendants_preorder(
        &self,
        initial_children: Vec<AccessibilityNodeId>,
    ) -> (Vec<AccessibilityNodeId>, Vec<AccessibilityNodeId>) {
        let mut all_descendants = Vec::new();
        let mut visible_descendants = Vec::new();
        let mut stack: Vec<(AccessibilityNodeId, bool)> = initial_children
            .into_iter()
            .rev()
            .map(|id| (id, false))
            .collect();
        while let Some((id, parent_hidden)) = stack.pop() {
            all_descendants.push(id);
            let Some(node) = self.node(id) else {
                continue;
            };
            let hidden = parent_hidden || node.is_hidden();
            if !hidden {
                visible_descendants.push(id);
            }
            for &child in node.children().iter().rev() {
                stack.push((child, hidden));
            }
        }
        (all_descendants, visible_descendants)
    }

    /// Drains existing custom actions from `node_id` as `(description, target)`
    /// pairs in declaration order.
    fn take_custom_action_entries(
        &mut self,
        node_id: AccessibilityNodeId,
    ) -> Vec<(String, AccessibilityActionTarget<E>)> {
        let Some(targets) = self.custom_actions.remove(&node_id) else {
            return Vec::new();
        };
        let descriptors: Vec<(i32, String)> = self.node(node_id).map_or_default(|node| {
            node.custom_actions()
                .iter()
                .map(|action| (action.id, action.description.clone()))
                .collect()
        });
        descriptors
            .into_iter()
            .filter_map(|(action_id, description)| {
                targets
                    .iter()
                    .find(|(tid, _)| *tid == action_id)
                    .map(|(_, target)| (description, target.clone()))
            })
            .collect()
    }

    fn collect_combined_descendant_semantics(
        &mut self,
        visible_descendants: &[AccessibilityNodeId],
    ) -> CombinedDescendantSemantics<E> {
        const FORWARDED_ACTIONS: &[AccessibilityAction] = &[
            AccessibilityAction::Click,
            AccessibilityAction::Focus,
            AccessibilityAction::Blur,
            AccessibilityAction::Expand,
            AccessibilityAction::Collapse,
            AccessibilityAction::Increment,
            AccessibilityAction::Decrement,
            AccessibilityAction::SetValue,
            AccessibilityAction::ReplaceSelectedText,
            AccessibilityAction::ScrollUp,
            AccessibilityAction::ScrollDown,
            AccessibilityAction::ScrollLeft,
            AccessibilityAction::ScrollRight,
            AccessibilityAction::ScrollIntoView,
            AccessibilityAction::ShowContextMenu,
        ];

        let mut labels = Vec::new();
        let mut actionable = Vec::new();
        let mut inherited_custom = Vec::new();

        for &id in visible_descendants {
            let Some(node) = self.node(id) else {
                continue;
            };
            let label = node
                .label()
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            if let Some(label) = &label {
                labels.push(label.clone());
            }
            if node.is_disabled() {
                continue;
            }
            let supported = FORWARDED_ACTIONS
                .iter()
                .copied()
                .filter(|action| node.supports_action(*action))
                .collect();
            let toggled = node.toggled();
            if let Some(target) = self.actions.remove(&id) {
                actionable.push(CombinedDescendantAction {
                    label,
                    supported,
                    target,
                    toggled,
                });
            }
            inherited_custom.extend(self.take_custom_action_entries(id));
        }
        CombinedDescendantSemantics {
            labels,
            actionable,
            inherited_custom,
        }
    }

    /// Merges every descendant registered under `container_id` into
    /// `container_id` itself (`AccessibilityChildren::Combine`,
    /// water-rs/waterui#4385):
    ///
    /// - Non-hidden descendants' labels join in pre-order (reading order) with
    ///   `", "` whenever `container_id` carries no explicit label of its own.
    /// - Enabled actionable descendants keep their actions on `container_id`:
    ///   when `container_id` has no primary action target of its own and
    ///   exactly one actionable descendant (with no inherited custom actions),
    ///   that descendant's target is promoted as `container_id`'s primary
    ///   action; every named activatable descendant (plus any inherited custom
    ///   actions from nested `Combine` descendants) is also exposed through
    ///   `CustomAction` entries in reading order.
    /// - Every merged descendant is detached and retired so it never surfaces
    ///   as a duplicate standalone sibling or child.
    fn combine_descendants(&mut self, container_id: AccessibilityNodeId) {
        let Some(&container_index) = self.node_index.get(&container_id) else {
            return;
        };
        let initial_children = self.nodes[container_index].1.children().to_vec();
        if initial_children.is_empty() {
            return;
        }

        let (all_descendants, visible_descendants) =
            self.collect_descendants_preorder(initial_children);
        let CombinedDescendantSemantics {
            labels,
            actionable,
            inherited_custom,
        } = self.collect_combined_descendant_semantics(&visible_descendants);

        let container_has_own_action = self.actions.contains_key(&container_id);
        let container_disabled = self.nodes[container_index].1.is_disabled();

        let mut custom_entries = self.take_custom_action_entries(container_id);
        let mut promoted = None;
        if !container_disabled {
            if !container_has_own_action && actionable.len() == 1 && inherited_custom.is_empty() {
                let single = &actionable[0];
                promoted = Some((
                    single.supported.clone(),
                    single.target.clone(),
                    single.toggled,
                ));
            }
            for item in actionable {
                if item.supported.contains(&AccessibilityAction::Click)
                    && let Some(name) = item.label
                {
                    custom_entries.push((name, item.target));
                }
            }
            custom_entries.extend(inherited_custom);
        }

        let mut custom_descriptors = Vec::with_capacity(custom_entries.len());
        let mut custom_targets = Vec::with_capacity(custom_entries.len());
        for (description, target) in custom_entries {
            if let Ok(next_id) = i32::try_from(custom_descriptors.len()) {
                custom_descriptors.push(accesskit::CustomAction {
                    id: next_id,
                    description,
                });
                custom_targets.push((next_id, target));
            }
        }

        {
            let container = &mut self.nodes[container_index].1;
            container.clear_children();
            if container.label().is_none_or(str::is_empty) && !labels.is_empty() {
                container.set_label(labels.join(", "));
            }
            if let Some((supported, target, toggled)) = promoted {
                for action in supported {
                    container.add_action(action);
                }
                if container.toggled().is_none()
                    && let Some(toggled) = toggled
                {
                    container.set_toggled(toggled);
                }
                self.actions.insert(container_id, target);
            }
            if !custom_descriptors.is_empty() {
                container.set_custom_actions(custom_descriptors);
                container.add_action(AccessibilityAction::CustomAction);
                container.add_action(AccessibilityAction::Focus);
                self.custom_actions.insert(container_id, custom_targets);
            }
        }

        self.retire_nodes(&all_descendants);
    }

    /// Installs `(description, target)` custom actions on `node_id`, re-indexing
    /// AccessKit custom-action ids sequentially from `0`.
    fn set_custom_action_entries(
        &mut self,
        node_id: AccessibilityNodeId,
        entries: Vec<(String, AccessibilityActionTarget<E>)>,
    ) {
        if entries.is_empty() {
            return;
        }
        let mut descriptors = Vec::with_capacity(entries.len());
        let mut targets = Vec::with_capacity(entries.len());
        for (index, (description, target)) in entries.into_iter().enumerate() {
            let Ok(id) = i32::try_from(index) else {
                break;
            };
            descriptors.push(AccessibilityCustomAction { id, description });
            targets.push((id, target));
        }
        if let Some(index) = self.node_index.get(&node_id).copied() {
            let node = &mut self.nodes[index].1;
            node.set_custom_actions(descriptors);
            node.add_action(AccessibilityAction::CustomAction);
        }
        self.custom_actions.insert(node_id, targets);
    }

    /// Whether `container` is a pure naming wrapper that can dissolve into
    /// `child_id`. A container carrying semantic state of its own is a distinct
    /// element, and a visible container must never dissolve into a hidden child
    /// (which would inherit `hidden` and hide the container itself).
    fn can_collapse_container_into_child(
        &self,
        container: &AccessibilityNode,
        child_id: AccessibilityNodeId,
    ) -> bool {
        let stateful = container.is_expanded().is_some()
            || container.is_selected().is_some()
            || container.toggled().is_some()
            || container.is_disabled()
            || container.is_busy()
            || container.invalid().is_some()
            || container.is_modal();
        let child_hides_visible_container = !container.is_hidden()
            && self
                .node(child_id)
                .is_some_and(AccessibilityNode::is_hidden);
        !stateful && !child_hides_visible_container
    }

    /// Collapses a synthesized naming container around exactly one semantic
    /// node into that node.
    ///
    /// `.a11y_label(..)` on a view with a single accessibility element means
    /// "this is that element's name" on every platform — `SwiftUI`'s
    /// `accessibilityLabel` overrides the element rather than wrapping it — so
    /// a padding or frame between the metadata and a lone text must not turn
    /// the override into a `Group("name")` around a `Label(content)`. The child
    /// keeps its identity and its actions, and takes the scope's label, the
    /// scope's automation id, and the scope's explicit role. With zero or
    /// several children the container stands: it is then the only node that
    /// can say the parts belong together.
    ///
    /// Returns the surviving child, or `None` when the container stands. The
    /// geometry stays the geometry owner's: a caller that collapses a naming
    /// scope hands the container's region to the child (§7.2).
    fn collapse_single_child_container(
        &mut self,
        container_id: AccessibilityNodeId,
    ) -> Option<AccessibilityNodeId> {
        let container_index = self
            .node_index
            .get(&container_id)
            .copied()
            .filter(|index| {
                self.nodes
                    .get(*index)
                    .is_some_and(|(id, _)| *id == container_id)
            })
            .expect("hydrolysis accessibility container to collapse is not registered");
        let container = &self.nodes[container_index].1;
        let [child_id] = *container.children() else {
            return None;
        };
        if !self.can_collapse_container_into_child(container, child_id) {
            return None;
        }
        let label = container.label().map(str::to_owned);
        let value = container.value().map(str::to_owned);
        let description = container.description().map(str::to_owned);
        let live = container.live();
        let author_id = container.author_id().map(str::to_owned);
        let role = container.role();
        let actions: [AccessibilityAction; 4] = [
            AccessibilityAction::Click,
            AccessibilityAction::Focus,
            AccessibilityAction::Increment,
            AccessibilityAction::Decrement,
        ];
        let supported: [bool; 4] = actions.map(|action| container.supports_action(action));
        let container_custom = self.take_custom_action_entries(container_id);
        let child_custom = self.take_custom_action_entries(child_id);
        let container_adjustable = self.adjustable_actions.remove(&container_id);
        let child = self
            .nodes
            .iter_mut()
            .find_map(|(id, node)| (*id == child_id).then_some(node))
            .expect("hydrolysis accessibility container child is not registered");
        if let Some(label) = label {
            child.set_label(label);
        }
        if let Some(value) = value {
            child.set_value(value);
        }
        if let Some(description) = description {
            child.set_description(description);
        }
        if let Some(live) = live {
            child.set_live(live);
        }
        for (action, is_supported) in actions.into_iter().zip(supported) {
            if is_supported {
                child.add_action(action);
            }
        }
        // The scope's automation id was claimed by the container, so it would
        // vanish with it. A child that carries its own id keeps it, matching
        // the nearest-consumer rule that let it claim one in the first place.
        if let Some(author_id) = author_id
            && child.author_id().is_none()
        {
            child.set_author_id(author_id);
        }
        if role != AccessibilityNodeRole::Group {
            child.set_role(role);
        }
        if !child_custom.is_empty() || !container_custom.is_empty() {
            let mut merged = child_custom;
            merged.extend(container_custom);
            self.set_custom_action_entries(child_id, merged);
        }
        if let Some(adjustable) = container_adjustable {
            self.adjustable_actions
                .entry(child_id)
                .or_insert(adjustable);
        }
        if let Some(target) = self.actions.remove(&container_id) {
            self.actions.entry(child_id).or_insert(target);
        }
        // A delegated activation rides with its target: the surviving child
        // dispatches it and projects its point through the donor's region.
        if let Some(donation) = self.delegated_activations.remove(&container_id) {
            self.delegated_activations
                .entry(child_id)
                .or_insert(donation);
        }
        // The child takes the container's place under its parent.
        self.replace_child_in_parent(container_id, child_id);
        // `remove` shifts every later node down a slot — rebuild the
        // id-index so the bounds pass at finalize still lands on them.
        self.nodes.remove(container_index);
        self.rebuild_node_index();
        if self.focus == container_id {
            self.focus = child_id;
        }
        Some(child_id)
    }

    /// Replaces `container_id` with `child_id` in whichever parent list
    /// (`root_children` or an enclosing node's children) owns it.
    fn replace_child_in_parent(
        &mut self,
        container_id: AccessibilityNodeId,
        child_id: AccessibilityNodeId,
    ) {
        if let Some(slot) = self
            .root_children
            .iter_mut()
            .find(|slot| **slot == container_id)
        {
            *slot = child_id;
            return;
        }
        let slot = self
            .nodes
            .iter_mut()
            .filter(|(id, _)| *id != container_id)
            .find_map(|(_, node)| {
                node.children()
                    .iter()
                    .position(|child| *child == container_id)
                    .map(|position| (node, position))
            });
        let (parent, position) =
            slot.expect("hydrolysis accessibility container to collapse has no parent");
        let mut children = parent.children().to_vec();
        children[position] = child_id;
        parent.set_children(children);
    }

    /// The update `finalize_tree_update` publishes: the synthesized window
    /// root over the registered nodes, with the current focus. Factored so
    /// the merged multi-window path can re-emit a quiet window's last state
    /// from the live registry instead of cloning a stored update.
    ///
    /// A modal node — a presented dialog's alert — makes the rest of the
    /// window inert: the root holds that node alone, and only its subtree is
    /// published, with focus kept inside it.
    fn announcement_node(&self) -> Option<(AccessibilityNodeId, AccessibilityNode)> {
        let (seq, announcement) = self.announcement_channel.as_ref()?.latest()?;
        let id = if seq.is_multiple_of(2) {
            ACCESSIBILITY_ANNOUNCEMENT_NODE_ID_EVEN
        } else {
            ACCESSIBILITY_ANNOUNCEMENT_NODE_ID_ODD
        };
        let role = match announcement.priority {
            LiveRegion::Assertive => AccessibilityNodeRole::Alert,
            LiveRegion::Polite | LiveRegion::Off => AccessibilityNodeRole::Status,
        };
        let mut node = AccessibilityNode::new(role);
        node.set_live(live_region_to_accesskit_live(announcement.priority));
        node.set_label(announcement.message.as_str().to_owned());
        node.set_bounds(AccessibilityRect::new(0.0, 0.0, 0.0, 0.0));
        Some((id, node))
    }

    fn assembled_tree_update(&self) -> AccessibilityTreeUpdate {
        let mut root = AccessibilityNode::new(AccessibilityNodeRole::Window);
        root.set_label(self.root_label.clone());
        if self.root_bounds.width() > 0.0 && self.root_bounds.height() > 0.0 {
            root.set_bounds(kurbo_rect_to_accesskit_rect(self.root_bounds));
        }
        let announcement = self.announcement_node();
        let modal = self
            .nodes
            .iter()
            .rev()
            .find_map(|(id, node)| node.is_modal().then_some(*id));
        let Some(modal) = modal else {
            let mut root_children = self.root_children.clone();
            if let Some((ann_id, _)) = &announcement {
                root_children.push(*ann_id);
            }
            root.set_children(root_children);
            let mut nodes =
                Vec::with_capacity(self.nodes.len() + 1 + usize::from(announcement.is_some()));
            nodes.push((ACCESSIBILITY_ROOT_NODE_ID, root));
            nodes.extend(self.nodes.iter().cloned());
            if let Some(ann) = announcement {
                nodes.push(ann);
            }
            return AccessibilityTreeUpdate {
                nodes,
                tree: Some(AccessibilityTree::new(ACCESSIBILITY_ROOT_NODE_ID)),
                tree_id: AccessibilityTreeId::ROOT,
                focus: self.focus,
            };
        };
        let mut root_children = vec![modal];
        if let Some((ann_id, _)) = &announcement {
            root_children.push(*ann_id);
        }
        root.set_children(root_children);
        let mut reachable = BTreeSet::new();
        let mut pending = vec![modal];
        while let Some(id) = pending.pop() {
            if reachable.insert(id)
                && let Some(node) = self.node(id)
            {
                pending.extend_from_slice(node.children());
            }
        }
        let mut nodes =
            Vec::with_capacity(reachable.len() + 1 + usize::from(announcement.is_some()));
        nodes.push((ACCESSIBILITY_ROOT_NODE_ID, root));
        nodes.extend(
            self.nodes
                .iter()
                .filter(|(id, _)| reachable.contains(id))
                .cloned(),
        );
        if let Some(ann) = announcement {
            nodes.push(ann);
        }
        let focus = if reachable.contains(&self.focus) {
            self.focus
        } else {
            modal
        };
        AccessibilityTreeUpdate {
            nodes,
            tree: Some(AccessibilityTree::new(ACCESSIBILITY_ROOT_NODE_ID)),
            tree_id: AccessibilityTreeId::ROOT,
            focus,
        }
    }

    /// Writes the current value of every live numeric and live selection
    /// whose binding changed since it was last described into the nodes the
    /// widget emitted, and queues those nodes as an incremental tree
    /// update: no widget re-renders for it.
    pub(crate) fn apply_live_values(&mut self) {
        // A widget that left the tree dropped its watcher, which held the
        // other reference to `changed`.
        self.live_numeric
            .retain(|_, live| Rc::strong_count(&live.changed) > 1);
        self.live_selection
            .retain(|_, live| Rc::strong_count(&live.changed) > 1);
        let mut changed = Vec::new();
        for live in self.live_selection.values() {
            if !live.changed.replace(false) {
                continue;
            }
            let selected = nami::Signal::snapshot(&live.selection);
            for (key, tag) in &live.options {
                let Some(id) = self.interaction_nodes.get(key).copied() else {
                    continue;
                };
                let Some(index) = self.node_index.get(&id).copied() else {
                    continue;
                };
                let node = &mut self.nodes[index].1;
                let is_selected = *tag == selected;
                node.set_selected(is_selected);
                node.set_toggled(accesskit::Toggled::from(is_selected));
                changed.push((id, node.clone()));
            }
        }
        for (key, live) in &self.live_numeric {
            if !live.changed.replace(false) {
                continue;
            }
            let Some(id) = self.interaction_nodes.get(key).copied() else {
                continue;
            };
            let Some(index) = self.node_index.get(&id).copied() else {
                continue;
            };
            let node = &mut self.nodes[index].1;
            let clamped =
                nami::Signal::snapshot(&live.value).clamp(*live.range.start(), *live.range.end());
            node.set_numeric_value(clamped);
            if let Some(formatter) = &live.value_formatter {
                match formatter(clamped) {
                    Some(text) => node.set_value(text),
                    None => node.clear_value(),
                }
            }
            changed.push((id, node.clone()));
        }
        self.queue_changed_nodes(changed);
    }

    /// Re-resolves every emitted node's bounds when a placement moved since
    /// they were last resolved — a transform wrapper's motion moves its
    /// placement as a live operand, with no re-record — and queues the
    /// nodes whose bounds changed as an incremental tree update.
    pub(crate) fn apply_live_placements(&mut self, epoch: u64) {
        if self.resolved_epoch == epoch {
            return;
        }
        let mut changed = Vec::new();
        self.resolve_regions(epoch, |id, node| changed.push((id, node.clone())));
        self.queue_changed_nodes(changed);
    }

    /// Resolves each emitted node's region to window space through its
    /// placement at `epoch`, calling `moved` for each node whose bounds
    /// changed. Bounds are the paint-chain transform of the node's local
    /// rect with no clip fold and no hit gate: `hittable = false` and
    /// zero-alpha scopes still publish their logical rectangle, and the clip
    /// stays out of the reported bounds (water-rs/waterui#1323 §4).
    fn resolve_regions(
        &mut self,
        epoch: u64,
        mut moved: impl FnMut(AccessibilityNodeId, &AccessibilityNode),
    ) {
        self.resolved_epoch = epoch;
        for (id, region) in &self.node_regions {
            let (transform, clip, _) = region.placement.resolved_chain(false);
            let bounds = kurbo_rect_to_accesskit_rect(transformed_rect(transform, region.local));
            if let Some(index) = self.node_index.get(id).copied()
                && let Some((_, node)) = self.nodes.get_mut(index)
                && node.bounds() != Some(bounds)
            {
                node.set_bounds(bounds);
                moved(*id, node);
            }
            // The clip is the raw chain clip, not folded into `rect`: the
            // activation-point query projects the logical rect through it.
            match clip {
                Some(clip) => {
                    self.node_clips.insert(*id, clip);
                }
                None => {
                    self.node_clips.remove(id);
                }
            }
        }
    }

    /// Queues `changed` nodes as an incremental tree update, merged into
    /// the pending update when one is held.
    fn queue_changed_nodes(&mut self, changed: Vec<(AccessibilityNodeId, AccessibilityNode)>) {
        if changed.is_empty() {
            return;
        }
        match &mut self.pending_tree_update {
            Some(update) => {
                for (id, node) in changed {
                    match update.nodes.iter_mut().find(|(known, _)| *known == id) {
                        Some(entry) => entry.1 = node,
                        None => update.nodes.push((id, node)),
                    }
                }
            }
            None => {
                self.pending_tree_update = Some(AccessibilityTreeUpdate {
                    nodes: changed,
                    tree: None,
                    tree_id: AccessibilityTreeId::ROOT,
                    focus: self.focus,
                });
            }
        }
    }

    /// Publishes the emitted tree, its bounds resolved at the placement
    /// clock's `epoch`.
    pub(crate) fn finalize_tree_update(&mut self, epoch: u64) {
        // §B.4: regions resolve now — a placement moved since the record
        // re-publishes bounds through the same chain the registrations use.
        self.resolve_regions(epoch, |_, _| {});
        self.node_ids
            .retain(|key, _| self.active_node_keys.contains(key));
        if !self.nodes.iter().any(|(id, _)| *id == self.focus) {
            self.focus = ACCESSIBILITY_ROOT_NODE_ID;
        }
        let live = self
            .nodes
            .iter()
            .map(|(id, _)| *id)
            .collect::<BTreeSet<_>>();
        self.interaction_nodes.retain(|_, node| live.contains(node));
        let interaction_nodes = &self.interaction_nodes;
        self.focus_key_handlers
            .retain(|key, _| interaction_nodes.contains_key(key));
        self.has_emitted = true;
        self.pending_tree_update = Some(self.assembled_tree_update());
    }
}

#[cfg(feature = "accessibility")]
pub struct AccessibilityContainerScope<E: crate::text::TextEngine> {
    parent_pushed: bool,
    suppression_pushed: bool,
    combines_descendants: bool,
    /// The node this scope synthesized for the container, when it did.
    container_node: Option<AccessibilityNodeId>,
    /// The naming scope that node's registration claimed — the channel
    /// silenced representatives (a tap gesture whose own node was suppressed)
    /// delegate their activation through, drained when the scope ends.
    naming_scope: Option<ScopedAccessibilitySemantics<E>>,
}

#[cfg(feature = "accessibility")]
impl<E: crate::text::TextEngine> AccessibilityContainerScope<E> {
    /// A scope that emitted no node and suppressed nothing: the container is not
    /// this view's representative, so it only shields its children.
    const INERT: Self = Self {
        parent_pushed: false,
        suppression_pushed: false,
        combines_descendants: false,
        container_node: None,
        naming_scope: None,
    };
}

/// Strips control-scoped accessibility metadata from `env` so a control or
/// claiming container's own modifiers never leak onto its internal label or
/// sub-views.
#[cfg(feature = "accessibility")]
#[must_use]
pub fn strip_control_accessibility_env(env: &Environment) -> Environment {
    let mut child_env = env.clone();
    child_env.remove::<ScopedAccessibilityIdentifier>();
    child_env.remove::<AccessibilityLabel>();
    child_env.remove::<AccessibilityValue>();
    child_env.remove::<AccessibilityHint>();
    child_env.remove::<AccessibilityCustomActions>();
    child_env.remove::<AccessibilityAdjustable>();
    child_env.remove::<AccessibilityLiveRegion>();
    child_env.remove::<AccessibilityRole>();
    child_env.remove::<AccessibilityHidden>();
    child_env.remove::<AccessibilityChildren>();
    child_env.remove::<AccessibilityGeometry>();
    child_env.remove::<AccessibilityState>();
    child_env.remove::<AccessibilityStateSignal>();
    child_env
}

/// The environment a container hands its children when the container itself
/// carries accessibility naming metadata.
///
/// `Some` means the container is a candidate for its own node: the semantics name
/// the container, not each leaf inside it, so they are stripped from the child
/// environment. Without that strip a `.a11y_label("Navigation")` on a bar reached
/// every tab under it and the tree announced "Navigation" once per tab instead of
/// once for the bar.
#[cfg(feature = "accessibility")]
pub fn accessibility_container_child_environment(env: &Environment) -> Option<Environment> {
    // A role, label, value, hint, custom actions, adjustable actions, or
    // `AccessibilityChildren::Combine` names or arms the container.
    // Identifier/hidden/state metadata are subtree-scoped and name nothing on
    // their own, so they never make a bare container into a semantic node.
    let combines = env
        .get::<AccessibilityChildren>()
        .is_some_and(AccessibilityChildren::combines_descendants);
    if !combines
        && env.get::<AccessibilityRole>().is_none()
        && env.get::<AccessibilityLabel>().is_none()
        && env.get::<AccessibilityValue>().is_none()
        && env.get::<AccessibilityHint>().is_none()
        && env.get::<AccessibilityCustomActions>().is_none()
        && env.get::<AccessibilityAdjustable>().is_none()
        && env.get::<AccessibilityLiveRegion>().is_none()
    {
        return None;
    }

    let mut child_env = strip_control_accessibility_env(env);
    // Every claim boundary re-derives text consumption: an enclosing
    // consuming claim's marker is dropped here so a nested claim decides for
    // its own subtree — the nearer claim owns the text. `Combine` merges all
    // emitted descendants in reading order after the subtree walk instead of
    // consuming text leaves out-of-band.
    child_env.remove::<AccessibilityNameFromContents>();
    if !combines
        && env
            .get::<AccessibilityRole>()
            .is_some_and(accessibility_role_names_from_contents)
    {
        child_env.insert(AccessibilityNameFromContents);
    }
    // `ScopedAccessibilitySemantics` deliberately stays: it no longer names
    // anything — the claim consumed it — but it is still the claim's identity,
    // which is how a silenced representative inside (a tap gesture) sees the
    // scope is spoken for and delegates its activation to the claiming node.
    Some(child_env)
}

impl<E: crate::text::TextEngine> SemanticCore<E> {
    /// Whether `env` currently hides accessibility output for this view.
    ///
    /// Subscribes the active evaluation to the signal so flipping
    /// `a11y_hidden` back to `false` schedules an accessibility update even
    /// when the subtree started suppressed.
    #[cfg(feature = "accessibility")]
    pub(crate) fn is_accessibility_hidden(&mut self, env: &Environment) -> bool {
        env.get::<AccessibilityHidden>()
            .is_some_and(|hidden| self.read_signal(hidden.signal()))
    }

    #[cfg(feature = "accessibility")]
    pub fn set_accessibility_root_label(&mut self, label: &str) {
        self.accessibility.root_label.clear();
        self.accessibility.root_label.push_str(label);
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn set_accessibility_announcement_channel(
        &mut self,
        channel: AccessibilityAnnouncementChannel,
    ) {
        self.accessibility.announcement_channel = Some(channel);
    }

    #[cfg(feature = "accessibility")]
    #[must_use]
    pub fn take_accessibility_tree_update(&mut self) -> Option<AccessibilityTreeUpdate> {
        let dirty = self
            .accessibility
            .announcement_channel
            .as_ref()
            .is_some_and(AccessibilityAnnouncementChannel::take_dirty);
        if let Some(update) = self.accessibility.pending_tree_update.take() {
            return Some(update);
        }
        if dirty && self.accessibility.has_emitted {
            return Some(self.accessibility.assembled_tree_update());
        }
        None
    }

    /// Publishes an accessibility focus move as a focus-only tree update:
    /// only the focus field changed, so the update carries no nodes and no
    /// tree structure — the host applies it incrementally. A full update
    /// still pending is corrected in place instead. Returns `false` when a
    /// quiet publish cannot describe the move and the caller must arm the
    /// normal flush: focus landing on a node the last emit never produced
    /// (`accessibility.focus` still updated — the next emit carries it), or
    /// an open modal scope, whose reachable-subtree focus clamp only
    /// `assembled_tree_update` resolves (water-rs/waterui#2940).
    #[cfg(feature = "accessibility")]
    pub(crate) fn publish_accessibility_focus(&mut self, focus: AccessibilityNodeId) -> bool {
        if let Some(update) = self.accessibility.pending_tree_update.as_mut() {
            update.focus = focus;
            return true;
        }
        let emitted = &self.accessibility.nodes;
        let focus_is_emitted =
            focus == ACCESSIBILITY_ROOT_NODE_ID || emitted.iter().any(|(id, _)| *id == focus);
        let modal_open = emitted.iter().any(|(_, node)| node.is_modal());
        if emitted.is_empty() || !focus_is_emitted || modal_open {
            return false;
        }
        self.accessibility.pending_tree_update = Some(AccessibilityTreeUpdate {
            nodes: Vec::new(),
            tree: None,
            tree_id: AccessibilityTreeId::ROOT,
            focus,
        });
        true
    }

    /// The tree this window would publish if it emitted now: the last
    /// emitted node set with the current focus, rebuilt from the live
    /// registry. A clean frame has nothing new to say, but the merged
    /// multi-window update must still describe the window — a sibling popup
    /// emitting alone would otherwise drop it from the host's tree (the main
    /// root's children list is republished whole each merge).
    #[cfg(feature = "accessibility")]
    fn current_accessibility_tree_update(&self) -> Option<AccessibilityTreeUpdate> {
        self.accessibility
            .has_emitted
            .then(|| self.accessibility.assembled_tree_update())
    }

    /// The accessibility tree of every open window, merged into one update —
    /// or `None` when no window emitted this frame.
    ///
    /// Publishing is driven by pending updates: the merged update exists
    /// exactly when at least one core — the main window or any popup — has
    /// one. A core that emitted contributes its pending update; a clean core
    /// re-emits its live registry so the merged tree still describes it — a
    /// popup publishing alone would otherwise drop the main window from the
    /// host's tree (the main root's children list is republished whole each
    /// merge). Each popup's ids shift into a per-window range (node ids are
    /// unique per core), and each popup root attaches to the main root's
    /// children so the merged tree stays one tree. Actions addressed at a
    /// shifted id demultiplex back to the owning window's core by the same
    /// stride — see the runtime's `perform_accessibility_action`.
    ///
    /// A window contributes nothing only when it has never emitted: there is
    /// no published tree to describe.
    #[cfg(feature = "accessibility")]
    #[must_use]
    pub fn take_merged_accessibility_tree_update<'a>(
        &mut self,
        popups: impl IntoIterator<Item = &'a mut Self>,
    ) -> Option<MergedAccessibilityUpdate> {
        self.merged_accessibility_tree_update(popups, false, |core| {
            core.take_accessibility_tree_update()
        })
    }

    /// The merged tree as of now — a read-only query: it consumes and clears
    /// nothing, so pending per-window updates stay pending for the next pump
    /// to publish. Each window contributes its pending update when one is
    /// held, else the live registry a publish would describe; popups get the
    /// same id stride the published merge assigns. `None` when the main
    /// window has never produced a tree — popups merge into it, so without
    /// it there is nothing to return.
    #[cfg(feature = "accessibility")]
    #[must_use]
    pub fn accessibility_tree<'a>(
        &mut self,
        popups: impl IntoIterator<Item = &'a mut Self>,
    ) -> Option<MergedAccessibilityUpdate> {
        self.merged_accessibility_tree_update(popups, true, |core| {
            core.peek_accessibility_tree_update().cloned()
        })
    }

    /// One merge behind the publish and read paths. `pending` yields a
    /// window's pending update (taken when publishing, peeked when reading).
    /// Publishing emits only when some window had one; `when_quiet` makes the
    /// read path describe the tree regardless. A window without a pending
    /// update contributes its live registry, rebuilt only once the merge is
    /// known to emit, so a quiet publish costs no tree construction.
    ///
    /// The content types ride the same merge: each window's builder map is
    /// keyed by that core's node ids, so a popup's entries shift by the same
    /// `WINDOW_ID_STRIDE` its tree nodes do.
    #[cfg(feature = "accessibility")]
    fn merged_accessibility_tree_update<'a>(
        &mut self,
        popups: impl IntoIterator<Item = &'a mut Self>,
        when_quiet: bool,
        mut pending: impl FnMut(&mut Self) -> Option<AccessibilityTreeUpdate>,
    ) -> Option<MergedAccessibilityUpdate> {
        use accesskit::NodeId as AccessibilityNodeId;

        const ROOT: AccessibilityNodeId = AccessibilityNodeId(0);

        self.apply_live_accessibility();
        let main_pending = pending(self);
        let popups: Vec<(&mut Self, Option<AccessibilityTreeUpdate>)> = popups
            .into_iter()
            .map(|popup| {
                popup.apply_live_accessibility();
                let update = pending(popup);
                (popup, update)
            })
            .collect();
        if !when_quiet
            && main_pending.is_none()
            && popups.iter().all(|(_, pending)| pending.is_none())
        {
            return None;
        }

        let mut merged = main_pending.or_else(|| self.current_accessibility_tree_update())?;
        let mut content_types = self.accessibility.content_types.clone();
        if popups.is_empty() {
            return Some(MergedAccessibilityUpdate {
                tree_update: merged,
                content_types,
            });
        }
        // An incremental main update (a focus move, a changed value) carries
        // no root for the popup graft — rebuild the main window's full
        // emission and keep the moved focus.
        if merged.tree.is_none()
            && let Some(mut full) = self.current_accessibility_tree_update()
        {
            full.focus = merged.focus;
            merged = full;
        }

        let mut root_children = merged
            .nodes
            .iter()
            .find(|(id, _)| *id == ROOT)
            .map_or_else(Vec::new, |(_, node)| node.children().to_vec());

        // The deepest popup holding real (non-root) focus owns the merged
        // tree's focus — iterating in z-order, the last such popup wins.
        // Every other case leaves the merged focus on the main tree.
        let mut focused_popup = None;
        for (index, (popup, pending)) in popups.into_iter().enumerate() {
            let Some(update) = pending.or_else(|| popup.current_accessibility_tree_update()) else {
                continue;
            };
            let offset = (index as u64 + 1) * WINDOW_ID_STRIDE;
            if update.focus != ROOT {
                focused_popup = Some(AccessibilityNodeId(update.focus.0 + offset));
            }
            for (id, content_type) in &popup.accessibility.content_types {
                content_types.insert(AccessibilityNodeId(id.0 + offset), *content_type);
            }
            for (id, mut node) in update.nodes {
                let children: Vec<_> = node
                    .children()
                    .iter()
                    .map(|child| AccessibilityNodeId(child.0 + offset))
                    .collect();
                node.set_children(children);
                let shifted = AccessibilityNodeId(id.0 + offset);
                if id == ROOT {
                    root_children.push(shifted);
                }
                merged.nodes.push((shifted, node));
            }
        }

        if let Some((_, root)) = merged.nodes.iter_mut().find(|(id, _)| *id == ROOT) {
            root.set_children(root_children);
        }
        if let Some(focus) = focused_popup {
            merged.focus = focus;
        }
        Some(MergedAccessibilityUpdate {
            tree_update: merged,
            content_types,
        })
    }

    /// Borrows the pending tree update without consuming it.
    ///
    /// The platform accessibility bridge is the update's real consumer; an
    /// observer such as the inspector must not take it out from under them.
    #[cfg(feature = "accessibility")]
    #[must_use]
    pub const fn peek_accessibility_tree_update(&self) -> Option<&AccessibilityTreeUpdate> {
        self.accessibility.pending_tree_update.as_ref()
    }

    #[cfg(feature = "accessibility")]
    pub fn handle_accessibility_action(
        &mut self,
        request: AccessibilityActionRequest,
        env: &Environment,
    ) -> bool {
        let action = request.action;
        let action_data = request.data;
        let target_node = request.target_node;
        let focus_action = matches!(
            action,
            AccessibilityAction::Focus | AccessibilityAction::Click
        );
        if target_node == ACCESSIBILITY_ROOT_NODE_ID {
            return match action {
                AccessibilityAction::Focus => self.set_keyboard_focus_node(None, false),
                AccessibilityAction::Click => false,
                _ => declined_action("root", action),
            };
        }
        if action == AccessibilityAction::CustomAction {
            let Some(AccessibilityActionData::CustomAction(action_id)) = action_data else {
                return declined_action_data("custom action", action, "CustomAction");
            };
            let Some(target) = self
                .accessibility
                .custom_actions
                .get(&target_node)
                .and_then(|entries| {
                    entries
                        .iter()
                        .find_map(|(id, target)| (*id == action_id).then(|| target.clone()))
                })
            else {
                return declined_action("custom action", action);
            };
            let changed = self.dispatch_accessibility_action_target(
                target_node,
                target,
                AccessibilityAction::Click,
                None,
                env,
            );
            if changed {
                self.set_keyboard_focus_node(Some(target_node), false);
            }
            return changed;
        }
        if matches!(
            action,
            AccessibilityAction::Increment | AccessibilityAction::Decrement
        ) && let Some((captured_env, adjustable)) = self
            .accessibility
            .adjustable_actions
            .get(&target_node)
            .cloned()
        {
            let action_env = captured_env.layered_on(env);
            let result = match action {
                AccessibilityAction::Increment => adjustable.increment(&action_env),
                AccessibilityAction::Decrement => adjustable.decrement(&action_env),
                _ => unreachable!(),
            };
            result.report_extraction();
            return true;
        }
        let Some(target) = self.accessibility.actions.get(&target_node).cloned() else {
            // A node may legitimately register no action target: a disabled
            // control stays in the tree (focusable, announced as disabled)
            // but exposes no activate/value actions, and static content never
            // had any. Focus still lands when advertised; any action the node
            // does not advertise is rejected as unhandled. An *advertised*
            // action without a registered target is a widget bug.
            let Some(node) = self
                .accessibility
                .nodes
                .iter()
                .find_map(|(id, node)| (*id == target_node).then_some(node))
            else {
                contract_violation!(
                    "hydrolysis accessibility action {action:?} targets unknown node {target_node:?}; the action is declined"
                );
                return false;
            };
            if action == AccessibilityAction::Focus
                && node.supports_action(AccessibilityAction::Focus)
            {
                return self.set_keyboard_focus_node(Some(target_node), false);
            }
            assert!(
                !node.supports_action(action),
                "hydrolysis accessibility node {target_node:?} advertises action {action:?} but registered no action target"
            );
            return false;
        };
        let changed = self.dispatch_accessibility_action_target(
            target_node,
            target,
            action,
            action_data,
            env,
        );
        if changed && focus_action {
            self.set_keyboard_focus_node(Some(target_node), false);
        }
        changed
    }

    #[cfg(feature = "accessibility")]
    #[expect(
        clippy::too_many_lines,
        reason = "one exhaustive match over every accessibility action target"
    )]
    #[cfg_attr(
        not(any(
            feature = "slider",
            feature = "stepper",
            feature = "date-picker",
            feature = "text-field",
            feature = "secure-field"
        )),
        expect(
            clippy::needless_pass_by_value,
            reason = "value-editing capabilities consume request data through the same action interface"
        )
    )]
    fn dispatch_accessibility_action_target(
        &mut self,
        target_node: AccessibilityNodeId,
        target: AccessibilityActionTarget<E>,
        action: AccessibilityAction,
        action_data: Option<AccessibilityActionData>,
        env: &Environment,
    ) -> bool {
        #[cfg(not(any(
            feature = "slider",
            feature = "stepper",
            feature = "date-picker",
            feature = "text-field",
            feature = "secure-field"
        )))]
        let _ = action_data;
        match target {
            AccessibilityActionTarget::Activate { action: activation } => match action {
                AccessibilityAction::Click => (activation.borrow_mut())(self, env),
                AccessibilityAction::Focus => true,
                _ => declined_action("activation", action),
            },
            AccessibilityActionTarget::Toggle { binding, mixed } => match action {
                AccessibilityAction::Click => {
                    let next = if mixed.as_ref().is_some_and(nami::Signal::snapshot) {
                        true
                    } else {
                        !binding.snapshot()
                    };
                    binding.set(next);
                    true
                }
                AccessibilityAction::Expand => {
                    binding.set(true);
                    true
                }
                AccessibilityAction::Collapse => {
                    binding.set(false);
                    true
                }
                AccessibilityAction::Focus => true,
                _ => declined_action("toggle", action),
            },
            #[cfg(feature = "slider")]
            AccessibilityActionTarget::Slider { value, range, step } => {
                handle_accessibility_slider_action(
                    &value,
                    *range.start(),
                    *range.end(),
                    step,
                    action,
                    action_data,
                )
            }
            #[cfg(feature = "stepper")]
            AccessibilityActionTarget::Stepper { value, step, range } => {
                handle_accessibility_stepper_action(
                    &value,
                    &step,
                    *range.start(),
                    *range.end(),
                    action,
                    action_data,
                )
            }
            #[cfg(feature = "date-picker")]
            AccessibilityActionTarget::DatePicker {
                value,
                range,
                ty,
                open_popup,
            } => handle_accessibility_date_picker_action(
                self,
                &value,
                &range,
                ty,
                &open_popup,
                action,
                action_data,
                env,
            ),
            #[cfg(feature = "text-field")]
            AccessibilityActionTarget::TextField { value, line_limit } => {
                handle_accessibility_text_field_action(
                    self,
                    target_node,
                    &value,
                    line_limit,
                    action,
                    action_data,
                )
            }
            #[cfg(feature = "secure-field")]
            AccessibilityActionTarget::SecureField { value } => {
                handle_accessibility_secure_field_action(
                    self,
                    target_node,
                    &value,
                    action,
                    action_data,
                )
            }
            AccessibilityActionTarget::SelectableText { text, selection } => {
                handle_accessibility_selectable_text_action(
                    self,
                    target_node,
                    &text,
                    &selection,
                    action,
                    action_data.as_ref(),
                )
            }
            #[cfg(any(feature = "picker", feature = "navigation"))]
            AccessibilityActionTarget::PickerSelect { selection, target } => {
                handle_accessibility_picker_select_action(&selection, target, action)
            }
            #[cfg(feature = "picker")]
            AccessibilityActionTarget::PickerWheel { selection, tags } => match action {
                AccessibilityAction::Increment => {
                    if tags.is_empty() {
                        false
                    } else {
                        let current = tags
                            .iter()
                            .position(|tag| *tag == selection.snapshot())
                            .unwrap_or(0);
                        let next = (current + 1).min(tags.len() - 1);
                        if tags[next] == selection.snapshot() {
                            false
                        } else {
                            selection.set(tags[next]);
                            true
                        }
                    }
                }
                AccessibilityAction::Decrement => {
                    if tags.is_empty() {
                        false
                    } else {
                        let current = tags
                            .iter()
                            .position(|tag| *tag == selection.snapshot())
                            .unwrap_or(0);
                        let prev = current.saturating_sub(1);
                        if tags[prev] == selection.snapshot() {
                            false
                        } else {
                            selection.set(tags[prev]);
                            true
                        }
                    }
                }
                AccessibilityAction::Focus => true,
                _ => declined_action("wheel picker", action),
            },
            AccessibilityActionTarget::PagerIndicator { selection, pages } => match action {
                AccessibilityAction::Increment => {
                    if pages.is_empty() {
                        false
                    } else {
                        let current = pages
                            .iter()
                            .position(|id| *id == selection.snapshot())
                            .unwrap_or(0);
                        let next = (current + 1).min(pages.len() - 1);
                        if pages[next] == selection.snapshot() {
                            false
                        } else {
                            selection.set(pages[next]);
                            true
                        }
                    }
                }
                AccessibilityAction::Decrement => {
                    if pages.is_empty() {
                        false
                    } else {
                        let current = pages
                            .iter()
                            .position(|id| *id == selection.snapshot())
                            .unwrap_or(0);
                        let prev = current.saturating_sub(1);
                        if pages[prev] == selection.snapshot() {
                            false
                        } else {
                            selection.set(pages[prev]);
                            true
                        }
                    }
                }
                AccessibilityAction::SetValue => match action_data {
                    Some(AccessibilityActionData::NumericValue(target)) if !pages.is_empty() => {
                        #[expect(
                            clippy::cast_possible_truncation,
                            clippy::cast_sign_loss,
                            reason = "target is clamped into 1..=pages.len() before converting to index"
                        )]
                        let index = (target.round() as i64)
                            .clamp(1, i64::try_from(pages.len()).unwrap_or(i64::MAX))
                            as usize
                            - 1;
                        if pages[index] == selection.snapshot() {
                            false
                        } else {
                            selection.set(pages[index]);
                            true
                        }
                    }
                    _ => declined_action_data("pager indicator", action, "NumericValue"),
                },
                AccessibilityAction::Focus => true,
                _ => declined_action("pager indicator", action),
            },
            AccessibilityActionTarget::Scroll { handle, axis } => {
                handle_accessibility_scroll_action(self, &handle, axis, action, target_node)
            }
            AccessibilityActionTarget::SplitDivider {
                dividers,
                min_sizes,
                divider_index,
                available_extent,
            } => {
                const STEP: f32 = 0.05;
                let current = dividers.snapshot();
                let resolved = waterui_layout::resizable_split::resolve_split_fractions(
                    &current,
                    &min_sizes,
                    available_extent,
                );
                let Some(&cur_fraction) = resolved.get(divider_index) else {
                    return false;
                };
                match action {
                    AccessibilityAction::Increment => {
                        let next = waterui_layout::resizable_split::drag_split_divider(
                            &resolved,
                            &min_sizes,
                            divider_index,
                            cur_fraction + STEP,
                            available_extent,
                        );
                        if next == current {
                            false
                        } else {
                            dividers.set(next);
                            true
                        }
                    }
                    AccessibilityAction::Decrement => {
                        let next = waterui_layout::resizable_split::drag_split_divider(
                            &resolved,
                            &min_sizes,
                            divider_index,
                            cur_fraction - STEP,
                            available_extent,
                        );
                        if next == current {
                            false
                        } else {
                            dividers.set(next);
                            true
                        }
                    }
                    AccessibilityAction::SetValue => {
                        let parsed = match action_data {
                            Some(accesskit::ActionData::NumericValue(value)) =>
                            {
                                #[allow(clippy::cast_possible_truncation)]
                                Some(value as f32)
                            }
                            Some(accesskit::ActionData::Value(raw)) => {
                                let trimmed = raw.trim();
                                trimmed.strip_suffix('%').map_or_else(
                                    || trimmed.parse::<f32>().ok(),
                                    |percent| percent.trim().parse::<f32>().ok().map(|p| p / 100.0),
                                )
                            }
                            _ => None,
                        };
                        let Some(target) = parsed else {
                            return false;
                        };
                        let next = waterui_layout::resizable_split::drag_split_divider(
                            &resolved,
                            &min_sizes,
                            divider_index,
                            target,
                            available_extent,
                        );
                        if next == current {
                            false
                        } else {
                            dividers.set(next);
                            true
                        }
                    }
                    AccessibilityAction::Focus => true,
                    _ => declined_action("split divider", action),
                }
            }
            #[cfg(feature = "list")]
            AccessibilityActionTarget::ListRow {
                index,
                position,
                handle,
                extents,
                extension,
                id,
                selection,
            } => match action {
                AccessibilityAction::Focus => {
                    self.scroll_list_row_into_view(
                        position,
                        &handle,
                        &extents,
                        extension,
                        target_node,
                    );
                    true
                }
                AccessibilityAction::Click => {
                    // The row's activation resolves exactly as a click on its
                    // centre would, then the Select action writes the binding
                    // like the row's own press slot — plain, toggle and range
                    // semantics ride the held modifiers.
                    let clicked = self.click_list_row(target_node, env);

                    if let Some(selection) = selection {
                        selection.write(index, id, self.hit_test.modifiers);
                        true
                    } else {
                        clicked
                    }
                }
                AccessibilityAction::ScrollIntoView => self.scroll_list_row_into_view(
                    position,
                    &handle,
                    &extents,
                    extension,
                    target_node,
                ),
                _ => declined_action("list row", action),
            },
        }
    }

    /// Links the widget's interaction identity to the accessibility node it
    /// just emitted. Pointer paths hold interaction keys, not node ids — this
    /// map is how a pointer press resolves the node keyboard focus lands on,
    /// and how a bound widget reads the focused node back through its own key.
    /// The map exists only where the semantic tree does — under the
    /// accessibility feature.
    #[cfg(feature = "accessibility")]
    /// Has the published tree follow `value` between `key`'s renders: when
    /// `changed` is raised, the node `key` emitted takes the binding's
    /// current value, clamped to `range`, in an incremental update.
    #[cfg(feature = "slider")]
    pub(crate) fn register_live_numeric(
        &mut self,
        key: crate::renderer::InteractionKey,
        changed: Rc<core::cell::Cell<bool>>,
        value: nami::Binding<f64>,
        range: core::ops::RangeInclusive<f64>,
        value_formatter: Option<LiveNumericFormatter>,
    ) {
        self.accessibility.live_numeric.insert(
            key,
            LiveNumeric {
                changed,
                value,
                range,
                value_formatter,
            },
        );
    }

    /// Has the published tree follow `selection` between `key`'s renders:
    /// when `changed` is raised, each of `options` — an option's
    /// interaction identity and the tag it selects — is marked selected in
    /// the node it emitted exactly when the binding names its tag, in an
    /// incremental update.
    #[cfg(feature = "picker")]
    pub(crate) fn register_live_selection(
        &mut self,
        key: crate::renderer::InteractionKey,
        changed: Rc<core::cell::Cell<bool>>,
        selection: nami::Binding<waterui_core::id::Id>,
        options: Vec<(crate::renderer::InteractionKey, waterui_core::id::Id)>,
    ) {
        self.accessibility.live_selection.insert(
            key,
            LiveSelection {
                changed,
                selection,
                options,
            },
        );
    }

    pub(crate) fn register_accessibility_focus_link(
        &mut self,
        key: &crate::renderer::InteractionKey,
        node_id: AccessibilityNodeId,
    ) {
        let chain = self.snapshot_key_handlers();
        self.accessibility
            .focus_key_handlers
            .insert(key.clone(), chain);
        self.accessibility
            .interaction_nodes
            .insert(key.clone(), node_id);
    }

    /// `Click` on a `List` row dispatches the activation the row's content
    /// retained for it — Enter/Space on a focused row lands here, so a tap
    /// target, an inner button, or nothing at all behave exactly as they do
    /// under the pointer (water-rs/waterui#1223).
    ///
    /// No pointer press is synthesized at the bounds' centre: a row
    /// straddling a clip has its centre where no pointer can hit, and the
    /// synthesized press dead-clicked on just such a row
    /// (water-rs/hydrolysis#27, water-rs/waterui#1323 §5). The row's silenced
    /// tap gesture delegates its activation into the row's naming scope at
    /// flush, which the row drains here. A row with no retained tap resolves
    /// the node a pointer at its centre would hit in the accessibility
    /// tree's own terms — the innermost descendant advertising `Click`.
    #[cfg(feature = "accessibility")]
    #[cfg(feature = "list")]
    pub(crate) fn click_list_row(
        &mut self,
        row_node: AccessibilityNodeId,
        env: &Environment,
    ) -> bool {
        if let Some(activation) = self
            .accessibility
            .delegated_activations
            .get(&row_node)
            .map(|donation| Rc::clone(&donation.activation))
        {
            return (activation.borrow_mut())(self, env);
        }
        if let Some(dest) = self.clickable_descendant(row_node) {
            return self.handle_accessibility_action(
                AccessibilityActionRequest {
                    action: AccessibilityAction::Click,
                    target_node: dest,
                    target_tree: AccessibilityTreeId::ROOT,
                    data: None,
                },
                env,
            );
        }
        false
    }

    /// The node a pointer at the `List` row's centre would hit, in the
    /// accessibility tree's own terms: the innermost descendant of
    /// `row_node` advertising `Click` — nodes emit parent-first, so the
    /// last matching node emitted is the innermost. `None` on a row with
    /// nothing clickable inside.
    #[cfg(feature = "accessibility")]
    #[cfg(feature = "list")]
    fn clickable_descendant(&self, row_node: AccessibilityNodeId) -> Option<AccessibilityNodeId> {
        let mut inside: std::collections::BTreeSet<AccessibilityNodeId> =
            std::collections::BTreeSet::new();
        let mut stack: Vec<AccessibilityNodeId> = self
            .accessibility
            .nodes
            .iter()
            .find_map(|(id, node)| (*id == row_node).then(|| node.children().to_vec()))
            .unwrap_or_default();
        while let Some(id) = stack.pop() {
            if inside.insert(id)
                && let Some((_, node)) = self
                    .accessibility
                    .nodes
                    .iter()
                    .find(|(other, _)| *other == id)
            {
                stack.extend_from_slice(node.children());
            }
        }
        self.accessibility
            .nodes
            .iter()
            .rev()
            .find(|(id, node)| {
                inside.contains(id) && node.supports_action(AccessibilityAction::Click)
            })
            .map(|(id, _)| *id)
    }

    /// Returns the window-space layout bounds of `node_id` from the last
    /// accessibility emission, when the node is present and laid out.
    #[cfg(all(hydrolysis_inspector, feature = "accessibility"))]
    pub(crate) fn accessibility_node_bounds(
        &self,
        node_id: AccessibilityNodeId,
    ) -> Option<kurbo::Rect> {
        let (_, node) = self
            .accessibility
            .nodes
            .iter()
            .find(|(id, _)| *id == node_id)?;
        node.bounds()
            .map(|rect| kurbo::Rect::new(rect.x0, rect.y0, rect.x1, rect.y1))
    }

    /// Resolves the point a pointer could actually reach inside `node_id`'s
    /// accessibility bounds.
    ///
    /// A node's reported bounds are its logical rectangle — visibility is a
    /// projection concern resolved here, at the point of use
    /// (water-rs/waterui#1323 §4). What projects is the region a pointer can
    /// activate: for a node whose `Click` was delegated by a silenced
    /// interaction owner (a `List` row standing in for its `on_tap` strip),
    /// that owner's own hit region and clip; otherwise the node's logical
    /// rectangle intersected with the clip chain in effect when it
    /// registered (the same placement clip-chain data the pointer
    /// path clips hit regions with, water-rs/hydrolysis#252) — either way,
    /// intersected with the window bounds (water-rs/waterui#1323 §5). The
    /// callers that must produce a real point — a testing `tap_at`, an
    /// automation `pointer tap` — resolve through this query instead of the
    /// bounds' centre, which may sit inside a clipped region where nothing
    /// can be hit (water-rs/hydrolysis#27).
    ///
    /// `(x_fraction, y_fraction)` pick a spot inside the projected region —
    /// `0.5, 0.5` is its centre; the result is clamped into the visible
    /// fragment, so a spot clipped away lands on the nearest point a pointer
    /// can reach. An element with no visible fragment fails loudly with
    /// [`AccessibilityActivationPointError::EmptyFragment`] — an off-screen
    /// point is never returned.
    #[cfg(feature = "accessibility")]
    pub fn accessibility_activation_point(
        &self,
        node_id: AccessibilityNodeId,
        x_fraction: f64,
        y_fraction: f64,
    ) -> Result<kurbo::Point, AccessibilityActivationPointError> {
        let Some((_, node)) = self
            .accessibility
            .nodes
            .iter()
            .find(|(id, _)| *id == node_id)
        else {
            return Err(AccessibilityActivationPointError::NoNode);
        };
        // A node whose activation was delegated resolves against the
        // interaction owner's hit region — the gesture's own bounds and
        // effective clip — not the node's logical rectangle: a `List` row's
        // sliver can outlive the silenced `on_tap` strip that answers for it
        // (water-rs/waterui#1323 §5). Otherwise the node's own placement
        // stands in: the tree it registered is what a pointer sees.
        let (bounds, clip) = if let Some(placement) = self
            .accessibility
            .delegated_activations
            .get(&node_id)
            .and_then(|donation| donation.interaction.clone())
        {
            let Some(resolved) = placement
                .region
                .placement
                .resolve_hit(placement.region.local)
            else {
                return Err(AccessibilityActivationPointError::NoBounds);
            };
            (
                resolved.rect,
                placement.region.placement.resolved_chain(true).1,
            )
        } else {
            let Some(bounds) = node.bounds() else {
                // The semantic walk emits nodes with no geometry at all —
                // there is no rectangle to project.
                return Err(AccessibilityActivationPointError::NoBounds);
            };
            (
                kurbo::Rect::new(bounds.x0, bounds.y0, bounds.x1, bounds.y1),
                self.accessibility.node_clips.get(&node_id).copied(),
            )
        };
        let mut fragment = bounds;
        if let Some(clip) = clip {
            fragment = fragment.intersect(clip);
        }
        fragment = fragment.intersect(self.hit_test.window_bounds);
        if fragment.width() <= 0.0 || fragment.height() <= 0.0 {
            return Err(AccessibilityActivationPointError::EmptyFragment);
        }
        // Hit-test space is half-open and pointer input arrives in `f32`, so
        // the point must come from the range an `f32` event can still land
        // inside: clamping to `x1 - ε` in `f64` narrows back onto the excluded
        // edge whenever ε is below the `f32` ulp at that magnitude.
        let Some((x0, x1)) = f32_interior_range(fragment.x0, fragment.x1) else {
            return Err(AccessibilityActivationPointError::EmptyFragment);
        };
        let Some((y0, y1)) = f32_interior_range(fragment.y0, fragment.y1) else {
            return Err(AccessibilityActivationPointError::EmptyFragment);
        };
        let requested = kurbo::Point::new(
            f64::mul_add(bounds.width(), x_fraction, bounds.x0),
            f64::mul_add(bounds.height(), y_fraction, bounds.y0),
        );
        Ok(kurbo::Point::new(
            f64::from((crate::num_cast::f64_as_f32(requested.x)).clamp(x0, x1)),
            f64::from((crate::num_cast::f64_as_f32(requested.y)).clamp(y0, y1)),
        ))
    }

    /// Reveal row `index` of the list `handle` scrolls: the minimum scroll
    /// that puts the row's measured span inside the viewport, the same
    /// reveal `ScrollIntoView` performs on any scrollable container. The row
    /// shares the list's extent index, so semantic lists reveal in row
    /// units and rendered lists in pixels. Reports the action handled.
    /// A scroll the handle accepts marks the `ScrollTarget`'s owner,
    /// looked up through the registry — never the root — or, with no
    /// target registered (the semantic runtime), the row node's owner.
    #[cfg(feature = "accessibility")]
    #[cfg(feature = "list")]
    pub(crate) fn scroll_list_row_into_view(
        &self,
        position: usize,
        handle: &ScrollHandle,
        extents: &Rc<RefCell<crate::renderer::lazy::VirtualExtentIndex>>,
        extension: crate::renderer::EdgeOffsets,
        node: AccessibilityNodeId,
    ) -> bool {
        let metrics = handle.metrics();
        let extents = extents.borrow();
        let row_start = extents.offset_of(position);
        let row_end = extents.offset_of(position + 1);
        // The rebound viewport covers the §7.1 extension into the avoided
        // bands; the reveal resolves against the laid-out frame's window —
        // a screen-reader focus move must not land a row under the band.
        let visible_height = (metrics.viewport_height - extension.vertical()).max(0.0);
        let visible_end = metrics.offset_y + visible_height;
        let target = if row_start < metrics.offset_y {
            row_start
        } else if row_end > visible_end {
            (row_end - visible_height).min(row_start)
        } else {
            return true;
        };
        if handle.user_scroll_to(metrics.offset_x, target) {
            self.mark_scroll_owner_of_node(handle, node, Dirty::PAINT);
        }
        true
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn push_pending_text_input_accessibility_node(
        &mut self,
        node_id: AccessibilityNodeId,
    ) {
        self.accessibility.push_pending_text_input_node(node_id);
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn take_pending_text_input_accessibility_node(
        &mut self,
    ) -> Option<AccessibilityNodeId> {
        self.accessibility.take_pending_text_input_node()
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn set_accessibility_node_text_selection(
        &mut self,
        node_id: AccessibilityNodeId,
        selection: accesskit::TextSelection,
    ) {
        self.accessibility
            .set_node_text_selection(node_id, selection);
    }

    #[cfg(feature = "accessibility")]
    pub(crate) const fn push_accessibility_suppression(&mut self) {
        self.accessibility.push_suppression();
    }

    /// Parents the nodes registered until the matching pop to `node_id`.
    ///
    /// A scroll region's content are its descendants on every platform, so a
    /// widget that already registered its own node uses this to gather what it
    /// contains, rather than letting that content land beside it.
    #[cfg(feature = "accessibility")]
    pub(crate) fn push_accessibility_parent(&mut self, node_id: AccessibilityNodeId) {
        self.accessibility.parent_stack.push(node_id);
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn pop_accessibility_parent(&mut self) {
        self.accessibility
            .parent_stack
            .pop()
            .expect("hydrolysis accessibility parent stack underflow");
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn push_accessibility_owner(&mut self, owner: &Rc<()>) {
        self.accessibility.push_owner(owner);
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn pop_accessibility_owner(&mut self) {
        self.accessibility.pop_owner();
    }

    #[cfg(feature = "accessibility")]
    pub(crate) const fn pop_accessibility_suppression(&mut self) {
        self.accessibility.pop_suppression();
    }

    /// Open the accessibility scope of a container view that carries naming
    /// metadata, emitting the node that represents the container itself.
    ///
    /// A composed container — a navigation bar's stack, a card, a toolbar — has no
    /// leaf standing for the whole, so `.a11y_role(TabList)` / `.a11y_label(..)` on
    /// it would otherwise reach only the leaves inside and the container would
    /// announce nothing. Assistive technology then cannot tell that the tabs belong
    /// together, which is exactly what a tab list exists to say.
    ///
    /// The caller must have determined the container carries those semantics
    /// ([`accessibility_container_child_environment`] returned `Some`), and must
    /// flush its children under that returned environment. `bounds` is the
    /// rectangle the element reports in the container's local space — the
    /// geometry owner's response, or the source a naming modifier chose
    /// (water-rs/hydrolysis#51, `docs/layout-spec.md` §7.2) — and it stays the
    /// element's bounds when the scope collapses onto its single semantic
    /// child.
    #[cfg(feature = "accessibility")]
    pub(crate) fn begin_accessibility_container(
        &mut self,
        bounds: kurbo::Rect,
        env: &Environment,
    ) -> AccessibilityContainerScope<E> {
        self.begin_accessibility_container_inner(Some(bounds), env)
    }

    /// The semantic counterpart of [`Self::begin_accessibility_container`]:
    /// the same scope logic with no rect — a semantic container has no
    /// zero-extent case to suppress, and its node carries no bounds.
    #[cfg(feature = "accessibility")]
    #[cfg(hydrolysis_cherenkov)]
    pub(crate) fn begin_accessibility_container_semantic(
        &mut self,
        env: &Environment,
    ) -> AccessibilityContainerScope<E> {
        self.begin_accessibility_container_inner(None, env)
    }

    #[cfg(feature = "accessibility")]
    fn begin_accessibility_container_inner(
        &mut self,
        bounds: Option<kurbo::Rect>,
        env: &Environment,
    ) -> AccessibilityContainerScope<E> {
        let scope = self.begin_accessibility_container_impl(bounds, env);
        // §B.3/§B.4: the container's parent/suppression pushes go into the
        // recording node's RetainedScopes for a partial descent to replay,
        // and the record marks this cell an accessibility unit.
        self.mark_a11y_unit();
        if scope.parent_pushed
            && let Some(id) = scope.container_node
        {
            self.record_scope(|scopes| scopes.push_a11y_parent(id));
        }
        if scope.suppression_pushed {
            self.record_scope(RetainedScopes::push_a11y_suppression);
        }
        scope
    }

    fn begin_accessibility_container_impl(
        &mut self,
        bounds: Option<kurbo::Rect>,
        env: &Environment,
    ) -> AccessibilityContainerScope<E> {
        debug_assert!(
            accessibility_container_child_environment(env).is_some(),
            "hydrolysis accessibility container scope requires a role, a label, a value, or Combine children"
        );

        if self.is_accessibility_hidden(env) {
            self.push_accessibility_suppression();
            return AccessibilityContainerScope {
                parent_pushed: false,
                suppression_pushed: true,
                combines_descendants: false,
                container_node: None,
                naming_scope: None,
            };
        }

        // A control that already registered its own node under this scope is the
        // view's representative and owns the role and label. The containers
        // composing its chrome sit below and must stay silent, or every button
        // would answer to its own name twice.
        if self.accessibility.semantics_scope_is_claimed(env) {
            return AccessibilityContainerScope::INERT;
        }

        let mut node = AccessibilityNode::new(Self::resolve_accessibility_role(
            env,
            AccessibilityNodeRole::Group,
        ));
        // A presented dialog's card or modal sheet's surface: the window's
        // modal root. Publication keeps the topmost modal node alone under the
        // window, so content beneath is inert for assistive technology.
        #[cfg(waterui_feature = "dialog")]
        let is_dialog_layer = env.get::<DialogLayerScope>().is_some();
        #[cfg(not(waterui_feature = "dialog"))]
        let is_dialog_layer = false;
        if node.role() == AccessibilityNodeRole::Dialog {
            if is_dialog_layer {
                node.set_role(AccessibilityNodeRole::AlertDialog);
                node.set_modal();
            } else if env.get::<SheetLayerScope>().is_some()
                && env.get::<SheetContentScope>().is_none()
            {
                node.set_modal();
            }
        }
        if let Some(label) = self.resolve_accessibility_label(env, None) {
            node.set_label(label);
        }
        if let Some(value) = self.resolve_accessibility_value(env, None) {
            node.set_value(value);
        }
        let state_hidden = env
            .get::<AccessibilityStateSignal>()
            .is_some_and(|signal| self.read_signal(signal.state()).is_hidden());
        let excludes_descendants = env
            .get::<AccessibilityChildren>()
            .is_some_and(AccessibilityChildren::excludes_descendants);
        let combines_descendants = env
            .get::<AccessibilityChildren>()
            .is_some_and(AccessibilityChildren::combines_descendants);
        if bounds.is_some_and(|bounds| bounds.width() <= 0.0 || bounds.height() <= 0.0) {
            self.push_accessibility_suppression();
            return AccessibilityContainerScope {
                parent_pushed: false,
                suppression_pushed: true,
                combines_descendants: false,
                container_node: None,
                naming_scope: None,
            };
        }
        self.watch_accessibility_state(env);
        let placement = bounds.map(|bounds| NodePlacement {
            region: crate::renderer::mount::Region {
                local: bounds,
                placement: self.current_placement(),
            },
        });
        let Some(node_id) =
            self.register_accessibility_node_inner(node, placement, env, None, true, None)
        else {
            // Bounds are positive (or semantic `None`) and the scope is unclaimed,
            // so registration can only have declined because the whole subtree is
            // suppressed — where the children emit nothing either, leaving no
            // node to parent them to.
            assert!(
                self.accessibility.suppression_depth > 0,
                "hydrolysis accessibility container at positive bounds must register a node"
            );
            return AccessibilityContainerScope::INERT;
        };
        self.accessibility.parent_stack.push(node_id);
        let suppression_pushed = state_hidden || excludes_descendants;
        if suppression_pushed {
            self.push_accessibility_suppression();
        }
        AccessibilityContainerScope {
            parent_pushed: true,
            suppression_pushed,
            combines_descendants,
            container_node: Some(node_id),
            naming_scope: env.get::<ScopedAccessibilitySemantics<E>>().cloned(),
        }
    }

    /// Whether the naming scope `env` sits in was already claimed this flush —
    /// for gesture observers, which delegate their activation to the claimer
    /// instead of registering a silenced second element.
    #[cfg(feature = "accessibility")]
    pub(crate) fn accessibility_scope_is_claimed(&self, env: &Environment) -> bool {
        self.accessibility.semantics_scope_is_claimed(env)
    }

    /// The environment an `Env` node's subtree walks in. A scope an ancestor
    /// already claimed this flush has spoken its naming, so the subtree walks
    /// under the child environment the claim boundary hands its children,
    /// as below a naming container: a leaf cannot repeat the claim's role
    /// and label as a second node.
    pub(crate) fn accessibility_scope_walk_env<'env>(
        &self,
        env: &'env Environment,
    ) -> Cow<'env, Environment> {
        if self.accessibility.semantics_scope_is_claimed(env)
            && let Some(child_env) = accessibility_container_child_environment(env)
        {
            return Cow::Owned(child_env);
        }
        Cow::Borrowed(env)
    }

    /// Consume `text` into the enclosing name-from-contents claim, if `env`
    /// sits under one this leaf doesn't name itself. Returns true when the
    /// leaf must emit no node of its own — its string is already part of the
    /// claiming element's name, so a `Label` node for it is read twice
    /// (water-rs/hydrolysis#229).
    ///
    /// A leaf carrying its own role, label, or value is a nearer claim and
    /// keeps its node; a suppressed subtree (hidden, `ExcludeDescendants`, or
    /// a widget's own merged label) names nothing and donates nothing.
    #[cfg(feature = "accessibility")]
    pub(crate) fn consume_accessibility_descendant_text(
        &self,
        env: &Environment,
        text: &str,
    ) -> bool {
        if env.get::<AccessibilityNameFromContents>().is_none()
            || env.get::<AccessibilityRole>().is_some()
            || env.get::<AccessibilityLabel>().is_some()
            || env.get::<AccessibilityValue>().is_some()
            || self.accessibility.suppression_depth > 0
        {
            return false;
        }
        let Some(scope) = env.get::<ScopedAccessibilitySemantics<E>>() else {
            return false;
        };
        scope.donate_text(text);
        true
    }

    /// Drain every channel `scope` collected from the subtree that produced it
    /// — the activation a silenced representative delegated (see
    /// [`ScopedAccessibilitySemantics::delegate_activation`]) and the text
    /// name-from-contents descendants donated (see
    /// [`SemanticCore::consume_accessibility_descendant_text`]) — onto
    /// `node_id`, the node that claimed the scope. Called once the claimer's
    /// subtree has been walked, when every donation has already landed.
    ///
    /// Returns whether descendant text was consumed (`Some` was donated — even
    /// an empty join means the claim held silenced text descendants), so the
    /// caller can tell a composite apart from a wrapper around a single child.
    #[cfg(feature = "accessibility")]
    fn drain_scope_donations(
        &mut self,
        scope: &ScopedAccessibilitySemantics<E>,
        node_id: AccessibilityNodeId,
    ) -> bool {
        if let Some(activation) = scope.take_delegated_activation() {
            self.accessibility
                .attach_delegated_activation(node_id, activation);
        }
        match scope.take_donated_text() {
            Some(name) => {
                self.accessibility.name_claim_from_contents(node_id, name);
                true
            }
            None => false,
        }
    }

    /// [`SemanticCore::drain_scope_donations`] for a claim reached through
    /// `env` rather than a container's stored naming scope — a tap gesture's
    /// own node drains once its content has been rendered.
    #[cfg(feature = "accessibility")]
    pub(crate) fn drain_claim_scope(
        &mut self,
        node_id: AccessibilityNodeId,
        env: &Environment,
    ) -> bool {
        // The unit claim lands only when a claim actually finds a scope —
        // marking before the lookup would flag a cell that claimed nothing.
        let Some(scope) = env.get::<ScopedAccessibilitySemantics<E>>() else {
            return false;
        };
        self.mark_a11y_unit();
        self.drain_scope_donations(scope, node_id)
    }

    /// Collapse a tap gesture's synthesized claim around exactly one wrapped
    /// node into that node — the wrapped element keeps its own identity and
    /// any real action it registered, and takes the claim's `Click`, `Focus`
    /// and activation (water-rs/waterui#1070). No bounds travel with it: a
    /// claim the gesture synthesized carries the frame it was assigned, and
    /// the wrapped node's own bounds are already the honest answer.
    ///
    /// A no-op unless the claim has exactly one semantic child — zero or
    /// several leave the claim's node standing as the composite's
    /// representative.
    #[cfg(feature = "accessibility")]
    pub(crate) fn collapse_synthesized_claim(&mut self, node_id: AccessibilityNodeId) {
        self.accessibility.collapse_single_child_container(node_id);
    }

    /// Merges the descendants registered under `node_id` into `node_id`
    /// (`AccessibilityChildren::Combine`).
    #[cfg(feature = "accessibility")]
    pub(crate) fn combine_accessibility_descendants(&mut self, node_id: AccessibilityNodeId) {
        self.accessibility.combine_descendants(node_id);
    }

    #[cfg(feature = "accessibility")]
    #[expect(
        clippy::option_if_let_else,
        reason = "the if-let/else mirrors the control flow more clearly than the combinator chain here"
    )]
    pub(crate) fn end_accessibility_container(&mut self, scope: AccessibilityContainerScope<E>) {
        if scope.suppression_pushed {
            self.record_scope(RetainedScopes::pop_a11y_suppression);
            self.pop_accessibility_suppression();
        }
        if scope.parent_pushed {
            self.record_scope(RetainedScopes::pop_a11y_parent);
            self.accessibility
                .parent_stack
                .pop()
                .expect("hydrolysis accessibility container parent stack underflow");
        }
        if let Some(container_id) = scope.container_node {
            // Donations land in the claim's scope during the subtree walk and
            // are drained once it ends: a tap gesture the claim silenced
            // delegates its activation through the scope (the container node
            // stands in for it, so it must stay activatable), and a
            // name-from-contents role collects the text of the leaves it
            // silenced as the container's own name.
            let consumed_text = if let Some(naming_scope) = scope.naming_scope {
                self.drain_scope_donations(&naming_scope, container_id)
            } else {
                false
            };
            if scope.combines_descendants {
                self.combine_accessibility_descendants(container_id);
            }
            let has_suppressed_leaf = self
                .accessibility
                .suppressed_leaf_parents
                .remove(&container_id);
            let claims_suppressed_image = has_suppressed_leaf
                && self
                    .accessibility
                    .node(container_id)
                    .is_some_and(|node| node.role() == AccessibilityNodeRole::Image);
            // A container that consumed descendant text, combined its
            // descendants, or claimed `Image` over a suppressed graphics leaf
            // is a composite — it holds its own identity — so it must not
            // dissolve into a surviving child (overwriting a close button,
            // overlay badge, or background label).
            if !consumed_text
                && !scope.combines_descendants
                && !claims_suppressed_image
                && let Some(child_id) = self
                    .accessibility
                    .collapse_single_child_container(container_id)
            {
                // The collapse keeps the child's identity, actions and role,
                // never the geometry owner: the element reports the
                // container's region (§7.2). A semantic walk registers none.
                if let Some(region) = self.accessibility.node_regions.remove(&container_id) {
                    self.accessibility.node_regions.insert(child_id, region);
                }
            }
            // No real child ever registered under the container, but suppressed
            // decorative leaves beneath it did: as
            // `collapse_single_child_container` keeps the child's role when the
            // container names nothing but `Group`, a suppressed graphics leaf
            // (always `Image`-roled) lends its role too.
            if has_suppressed_leaf
                && self
                    .accessibility
                    .nodes
                    .iter()
                    .find(|(id, _)| *id == container_id)
                    .is_some_and(|(_, node)| node.children().is_empty())
                && let Some((_, node)) = self
                    .accessibility
                    .nodes
                    .iter_mut()
                    .find(|(id, _)| *id == container_id)
                && node.role() == AccessibilityNodeRole::Group
            {
                node.set_role(AccessibilityNodeRole::Image);
            }
        }
    }

    #[cfg(feature = "accessibility")]
    fn register_accessibility_node_inner(
        &mut self,
        mut node: AccessibilityNode,
        placement: Option<NodePlacement>,
        env: &Environment,
        action_target: Option<AccessibilityActionTarget<E>>,
        attach_to_root: bool,
        semantic_key: Option<i64>,
    ) -> Option<AccessibilityNodeId> {
        self.watch_accessibility_state(env);
        if let Some(live_region) = env.get::<AccessibilityLiveRegion>() {
            let live = self.read_signal(live_region.region());
            if live != LiveRegion::Off {
                node.set_live(live_region_to_accesskit_live(live));
            }
        }
        if let Some(hint) = env.get::<AccessibilityHint>() {
            let signal = hint.resolve(env);
            let text = self.read_signal(&signal);
            if !text.is_empty() {
                node.set_description(text.as_str().to_owned());
            }
        }
        let resolved_custom: Option<Vec<(String, AccessibilityActionTarget<E>)>> = env
            .get::<AccessibilityCustomActions>()
            .filter(|actions| !actions.is_empty())
            .map(|actions| {
                actions
                    .actions()
                    .iter()
                    .map(|action| {
                        let signal = action.resolve_name(env);
                        let name = self.read_signal(&signal);
                        let custom_action = action.clone();
                        let captured_env = env.clone();
                        let target = AccessibilityActionTarget::Activate {
                            action: Rc::new(RefCell::new(
                                move |_core: &mut Self, dispatch_env: &Environment| {
                                    let action_env = captured_env.layered_on(dispatch_env);
                                    custom_action.invoke(&action_env).report_extraction();
                                    true
                                },
                            )),
                        };
                        (name.as_str().to_owned(), target)
                    })
                    .collect()
            });
        let adjustable = env.get::<AccessibilityAdjustable>().cloned();

        let node_id = self.accessibility.register_node_internal(
            node,
            placement,
            env,
            action_target,
            attach_to_root,
            semantic_key,
        )?;

        let disabled = self
            .accessibility
            .node(node_id)
            .is_some_and(AccessibilityNode::is_disabled);
        if !disabled {
            if let Some(entries) = resolved_custom
                && !entries.is_empty()
            {
                let mut existing = self.accessibility.take_custom_action_entries(node_id);
                existing.extend(entries);
                self.accessibility
                    .set_custom_action_entries(node_id, existing);
            }
            if let Some(adjustable) = adjustable {
                if let Some(index) = self.accessibility.node_index.get(&node_id).copied() {
                    let registered = &mut self.accessibility.nodes[index].1;
                    registered.add_action(AccessibilityAction::Focus);
                    registered.add_action(AccessibilityAction::Increment);
                    registered.add_action(AccessibilityAction::Decrement);
                }
                self.accessibility
                    .adjustable_actions
                    .insert(node_id, (env.clone(), adjustable));
            }
        }
        Some(node_id)
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn register_accessibility_node(
        &mut self,
        node: AccessibilityNode,
        bounds: kurbo::Rect,
        env: &Environment,
        action_target: Option<AccessibilityActionTarget<E>>,
    ) -> Option<AccessibilityNodeId> {
        let placement = NodePlacement {
            region: crate::renderer::mount::Region {
                local: bounds,
                placement: self.current_placement(),
            },
        };
        self.register_accessibility_node_inner(
            node,
            Some(placement),
            env,
            action_target,
            true,
            None,
        )
    }

    /// Registers an accessibility node keyed by `semantic_key` under the
    /// active owner, carrying `bounds` on the rendered walk or `None` on the
    /// semantic walk.
    #[cfg(all(feature = "accessibility", waterui_feature = "canvas"))]
    pub(crate) fn register_accessibility_node_keyed(
        &mut self,
        node: AccessibilityNode,
        bounds: Option<kurbo::Rect>,
        env: &Environment,
        action_target: Option<AccessibilityActionTarget<E>>,
        semantic_key: i64,
    ) -> Option<AccessibilityNodeId> {
        let placement = bounds.map(|local| NodePlacement {
            region: crate::renderer::mount::Region {
                local,
                placement: self.current_placement(),
            },
        });
        self.register_accessibility_node_inner(
            node,
            placement,
            env,
            action_target,
            true,
            Some(semantic_key),
        )
    }

    /// Registers a leaf accessibility node in either runtime: bounds from
    /// `ctx` when a rendered frame supplies one, or none when the semantic
    /// walk emits the same node without layout.
    #[cfg(feature = "accessibility")]
    pub(crate) fn register_accessibility_leaf(
        &mut self,
        ctx: Option<crate::renderer::RenderContext>,
        node: AccessibilityNode,
        env: &Environment,
        action_target: Option<AccessibilityActionTarget<E>>,
    ) -> Option<AccessibilityNodeId> {
        match ctx {
            Some(ctx) => self.register_accessibility_node(node, ctx.bounds(), env, action_target),
            None => self.register_accessibility_node_semantic(node, env, action_target),
        }
    }

    /// Notes that a decorative graphics leaf sat under the innermost container
    /// node. When every child under a naming container is decorative, the
    /// container's synthesized node is itself the picture and lends its role;
    /// when an `Image`-roled container also holds a semantic child, the leaf
    /// keeps the container from collapsing into that child.
    ///
    /// A no-op inside a suppressed subtree, for zero-extent rendered bounds,
    /// and above every container node — a leaf outside all of them has nothing
    /// to lend a role to.
    #[cfg(feature = "accessibility")]
    pub(crate) fn note_suppressed_graphics_leaf(
        &mut self,
        ctx: Option<crate::renderer::RenderContext>,
    ) {
        if self.accessibility.suppression_depth > 0 {
            return;
        }
        let Some(&parent) = self.accessibility.parent_stack.last() else {
            return;
        };
        if let Some(ctx) = ctx {
            let bounds = ctx.bounds();
            if bounds.width() <= 0.0 || bounds.height() <= 0.0 {
                return;
            }
        }
        self.accessibility.suppressed_leaf_parents.insert(parent);
    }

    /// Records that `node_id` — just registered — is a text field declaring
    /// `content_type` for autofill. The entry rides the merged publish as
    /// [`AccessibilityContentTypes`], the channel for a declaration the
    /// accesskit node has no property for (water-rs/waterui#1874).
    #[cfg(feature = "accessibility")]
    #[cfg(any(feature = "text-field", feature = "secure-field"))]
    pub(crate) fn register_accessibility_content_type(
        &mut self,
        node_id: AccessibilityNodeId,
        content_type: ContentType,
    ) {
        self.accessibility
            .content_types
            .insert(node_id, content_type);
    }

    /// The semantic counterpart of [`Self::register_accessibility_node`]: the
    /// same node and action target, with no bounds — the semantic runtime has
    /// no layout to take a rect from.
    #[cfg(feature = "accessibility")]
    pub(crate) fn register_accessibility_node_semantic(
        &mut self,
        node: AccessibilityNode,
        env: &Environment,
        action_target: Option<AccessibilityActionTarget<E>>,
    ) -> Option<AccessibilityNodeId> {
        self.register_accessibility_node_inner(node, None, env, action_target, true, None)
    }

    #[cfg(feature = "accessibility")]
    #[cfg(feature = "navigation")]
    pub(crate) fn register_accessibility_child_node(
        &mut self,
        node: AccessibilityNode,
        bounds: kurbo::Rect,
        env: &Environment,
        action_target: Option<AccessibilityActionTarget<E>>,
    ) -> Option<AccessibilityNodeId> {
        let placement = NodePlacement {
            region: crate::renderer::mount::Region {
                local: bounds,
                placement: self.current_placement(),
            },
        };
        self.register_accessibility_node_inner(
            node,
            Some(placement),
            env,
            action_target,
            false,
            None,
        )
    }

    #[cfg(feature = "accessibility")]
    #[cfg(feature = "navigation")]
    pub(crate) fn register_accessibility_child_node_semantic(
        &mut self,
        node: AccessibilityNode,
        env: &Environment,
        action_target: Option<AccessibilityActionTarget<E>>,
    ) -> Option<AccessibilityNodeId> {
        self.register_accessibility_node_inner(node, None, env, action_target, false, None)
    }

    #[cfg(feature = "accessibility")]
    #[cfg(any(feature = "list", feature = "picker", feature = "navigation"))]
    pub(crate) fn register_accessibility_child_node_with_key(
        &mut self,
        semantic_key: i64,
        node: AccessibilityNode,
        bounds: kurbo::Rect,
        env: &Environment,
        action_target: Option<AccessibilityActionTarget<E>>,
    ) -> Option<AccessibilityNodeId> {
        let placement = NodePlacement {
            region: crate::renderer::mount::Region {
                local: bounds,
                placement: self.current_placement(),
            },
        };
        self.register_accessibility_node_inner(
            node,
            Some(placement),
            env,
            action_target,
            false,
            Some(semantic_key),
        )
    }

    #[cfg(feature = "accessibility")]
    #[cfg(any(feature = "list", feature = "picker", feature = "navigation"))]
    pub(crate) fn register_accessibility_child_node_with_key_semantic(
        &mut self,
        semantic_key: i64,
        node: AccessibilityNode,
        env: &Environment,
        action_target: Option<AccessibilityActionTarget<E>>,
    ) -> Option<AccessibilityNodeId> {
        self.register_accessibility_node_inner(
            node,
            None,
            env,
            action_target,
            false,
            Some(semantic_key),
        )
    }

    /// Subscribes the scoped accessibility-state signal (if any) to the refresh
    /// pump, so a state change — a chip toggling selected, a row expanding —
    /// re-flushes the tree and re-emits the node with the current state.
    #[cfg(feature = "accessibility")]
    fn watch_accessibility_state(&mut self, env: &Environment) {
        if let Some(signal) = env.get::<AccessibilityStateSignal>() {
            self.watch_signal(signal.state());
        }
    }

    /// Resolves the spoken accessibility text directly from a typed
    /// [`ControlLabel`](waterui_controls::label::ControlLabel) without any view-tree
    /// traversal. Backends should prefer this over `accessibility_label_from_view`
    /// when the source is already a known label, so that `LabelDisplayMode::Hidden`
    /// labels still surface their semantic text in the accessibility tree.
    #[cfg(feature = "accessibility")]
    pub(crate) fn accessibility_label_from_label<S>(
        &mut self,
        label: &waterui_controls::label::ControlLabel<S>,
        _env: &Environment,
    ) -> Option<String> {
        let plain = self.read_signal(&label.accessibility_label()).to_semantic();
        let trimmed = plain.as_str().trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(String::from(trimmed))
        }
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn resolve_accessibility_label(
        &mut self,
        env: &Environment,
        default_label: Option<String>,
    ) -> Option<String> {
        // Reading the label through `read_signal` subscribes it, so a reactive
        // label ("3 unread messages") republishes without a subtree rebuild.
        let signal = env
            .get::<AccessibilityLabel>()
            .map(|label| label.resolve(env));
        signal
            .map(|signal| self.read_signal(&signal).as_str().to_owned())
            .or(default_label)
    }

    /// Resolves the accessibility value `env` scopes onto the emitting node,
    /// falling back to `default_value` — what the node's own content says —
    /// when the application published none.
    ///
    /// Same contract as [`Self::resolve_accessibility_label`]: reading the
    /// value through `read_signal` subscribes it, so a reactive value
    /// republishes without a subtree rebuild.
    #[cfg(feature = "accessibility")]
    pub(crate) fn resolve_accessibility_value(
        &mut self,
        env: &Environment,
        default_value: Option<String>,
    ) -> Option<String> {
        let signal = env
            .get::<AccessibilityValue>()
            .map(|value| value.resolve(env));
        signal
            .map(|signal| self.read_signal(&signal).as_str().to_owned())
            .or(default_value)
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn resolve_accessibility_role(
        env: &Environment,
        default_role: AccessibilityNodeRole,
    ) -> AccessibilityNodeRole {
        env.get::<AccessibilityRole>().map_or(default_role, |role| {
            accessibility_role_to_accesskit_role(role.clone())
        })
    }

    #[cfg(feature = "accessibility")]
    pub(crate) fn finalize_accessibility_tree_update(&mut self) {
        self.accessibility
            .finalize_tree_update(self.placement_clock.epoch());
    }

    /// Queues what changed in the published tree without a re-record: live
    /// numeric and selection values, and the bounds of nodes whose
    /// placement a transform motion moved.
    #[cfg(feature = "accessibility")]
    fn apply_live_accessibility(&mut self) {
        self.accessibility.apply_live_values();
        self.accessibility
            .apply_live_placements(self.placement_clock.epoch());
    }
}

#[cfg(feature = "accessibility")]
pub fn accessibility_role_to_accesskit_role(role: AccessibilityRole) -> AccessibilityNodeRole {
    match role {
        AccessibilityRole::Button => AccessibilityNodeRole::Button,
        AccessibilityRole::Link => AccessibilityNodeRole::Link,
        AccessibilityRole::Image => AccessibilityNodeRole::Image,
        AccessibilityRole::Text => AccessibilityNodeRole::Label,
        AccessibilityRole::Header | AccessibilityRole::Heading(_) => AccessibilityNodeRole::Heading,
        AccessibilityRole::Footer => AccessibilityNodeRole::Footer,
        AccessibilityRole::Navigation => AccessibilityNodeRole::Navigation,
        AccessibilityRole::Main => AccessibilityNodeRole::Main,
        AccessibilityRole::Search => AccessibilityNodeRole::Search,
        AccessibilityRole::Article => AccessibilityNodeRole::Article,
        AccessibilityRole::Section => AccessibilityNodeRole::Section,
        AccessibilityRole::List => AccessibilityNodeRole::List,
        AccessibilityRole::ListItem => AccessibilityNodeRole::ListItem,
        AccessibilityRole::Checkbox => AccessibilityNodeRole::CheckBox,
        AccessibilityRole::RadioButton => AccessibilityNodeRole::RadioButton,
        AccessibilityRole::Switch => AccessibilityNodeRole::Switch,
        AccessibilityRole::Slider => AccessibilityNodeRole::Slider,
        AccessibilityRole::ProgressBar => AccessibilityNodeRole::ProgressIndicator,
        AccessibilityRole::Tab => AccessibilityNodeRole::Tab,
        AccessibilityRole::TabList => AccessibilityNodeRole::TabList,
        AccessibilityRole::TabPanel => AccessibilityNodeRole::TabPanel,
        AccessibilityRole::Menu => AccessibilityNodeRole::Menu,
        AccessibilityRole::MenuItem => AccessibilityNodeRole::MenuItem,
        AccessibilityRole::MenuBar => AccessibilityNodeRole::MenuBar,
        AccessibilityRole::MenuItemCheckbox => AccessibilityNodeRole::MenuItemCheckBox,
        AccessibilityRole::MenuItemRadio => AccessibilityNodeRole::MenuItemRadio,
        AccessibilityRole::Combobox => AccessibilityNodeRole::ComboBox,
        AccessibilityRole::Option => AccessibilityNodeRole::ListBoxOption,
        AccessibilityRole::Group => AccessibilityNodeRole::Group,
        AccessibilityRole::Dialog => AccessibilityNodeRole::Dialog,
        AccessibilityRole::Status => AccessibilityNodeRole::Status,
        AccessibilityRole::Alert => AccessibilityNodeRole::Alert,
        other => {
            contract_violation!(
                "hydrolysis accessibility role variant {other:?} is not implemented; the node reports an unknown role"
            );
            AccessibilityNodeRole::Unknown
        }
    }
}

#[cfg(feature = "accessibility")]
pub const fn live_region_to_accesskit_live(region: LiveRegion) -> AccessibilityLive {
    match region {
        LiveRegion::Off => AccessibilityLive::Off,
        LiveRegion::Polite => AccessibilityLive::Polite,
        LiveRegion::Assertive => AccessibilityLive::Assertive,
    }
}

/// Declines an accessibility action the `target` does not support.
#[cfg(feature = "accessibility")]
fn declined_action(target: &str, action: AccessibilityAction) -> bool {
    contract_violation!(
        "hydrolysis accessibility {target} does not support action {action:?}; the action is declined"
    );
    false
}

/// Declines an accessibility action whose payload is not the `expected` data.
#[cfg(feature = "accessibility")]
fn declined_action_data(target: &str, action: AccessibilityAction, expected: &str) -> bool {
    contract_violation!(
        "hydrolysis accessibility {target} {action:?} requires {expected} data; the action is declined"
    );
    false
}

/// One accessibility scroll step in logical pixels. Assistive-tech scroll
/// actions are programmatic: they move the offset immediately (the pixel
/// path) instead of gliding through the smoothed-wheel animation, so the
/// result is deterministic for the caller.
#[cfg(feature = "accessibility")]
const ACCESSIBILITY_SCROLL_STEP: f32 = crate::num_cast::f64_as_f32(crate::scroll::SCROLL_LINE_STEP);

#[cfg(feature = "accessibility")]
fn handle_accessibility_scroll_action<E: crate::text::TextEngine>(
    renderer: &SemanticCore<E>,
    handle: &ScrollHandle,
    axis: ScrollAxis,
    action: AccessibilityAction,
    node: AccessibilityNodeId,
) -> bool {
    if matches!(action, AccessibilityAction::Focus) {
        return true;
    }
    let step = ACCESSIBILITY_SCROLL_STEP;
    // `Axis` is `#[non_exhaustive]`: a variant hydrolysis does not know is a
    // contract violation and declines the action; a direction a known axis
    // does not serve is likewise declined and reports `false`. A supported
    // direction is handled whether or not the scroll could still move.
    let delta = match axis {
        ScrollAxis::Horizontal => match action {
            AccessibilityAction::ScrollLeft => Some((step, 0.0)),
            AccessibilityAction::ScrollRight => Some((-step, 0.0)),
            _ => None,
        },
        ScrollAxis::Vertical => match action {
            AccessibilityAction::ScrollUp => Some((0.0, step)),
            AccessibilityAction::ScrollDown => Some((0.0, -step)),
            _ => None,
        },
        ScrollAxis::All => match action {
            AccessibilityAction::ScrollLeft => Some((step, 0.0)),
            AccessibilityAction::ScrollRight => Some((-step, 0.0)),
            AccessibilityAction::ScrollUp => Some((0.0, step)),
            AccessibilityAction::ScrollDown => Some((0.0, -step)),
            _ => None,
        },
        other => {
            contract_violation!(
                "scroll axis variant {other:?} is not supported by hydrolysis; the action is declined"
            );
            None
        }
    };
    match delta {
        Some((dx, dy)) => {
            if handle.apply_scroll_delta(dx, dy, false) {
                renderer.mark_scroll_owner_of_node(handle, node, Dirty::PAINT);
            }
            true
        }
        None => false,
    }
}

#[cfg(feature = "accessibility")]
#[cfg(feature = "slider")]
pub fn slider_step_for_range(range: RangeInclusive<f64>) -> f64 {
    let start = *range.start();
    let end = *range.end();
    let span = end - start;
    if span.is_nan() || span <= 0.0 {
        contract_violation!(
            "hydrolysis accessibility slider requires range start < end; the slider has no accessibility step"
        );
        return 0.0;
    }
    span / 100.0
}

#[cfg(feature = "accessibility")]
#[expect(
    clippy::needless_pass_by_value,
    reason = "the parameter is a small Copy value taken by value for a uniform call-site signature"
)]
#[cfg(feature = "slider")]
fn handle_accessibility_slider_action(
    value: &nami::Binding<f64>,
    start: f64,
    end: f64,
    step: f64,
    action: AccessibilityAction,
    data: Option<AccessibilityActionData>,
) -> bool {
    if matches!(action, AccessibilityAction::Focus) {
        return true;
    }
    if step.is_nan() || step <= 0.0 {
        contract_violation!(
            "hydrolysis accessibility slider requires positive step; the action is declined"
        );
        return false;
    }
    let previous = value.snapshot().clamp(start, end);
    let next = match action {
        AccessibilityAction::Increment => (previous + step).min(end),
        AccessibilityAction::Decrement => (previous - step).max(start),
        AccessibilityAction::SetValue => match data {
            Some(AccessibilityActionData::NumericValue(target)) => target.clamp(start, end),
            _ => return declined_action_data("slider", action, "NumericValue"),
        },
        _ => return declined_action("slider", action),
    };
    if (next - previous).abs() > f64::EPSILON {
        value.set(next);
    }
    true
}

#[cfg(feature = "accessibility")]
#[expect(
    clippy::needless_pass_by_value,
    reason = "the parameter is a small Copy value taken by value for a uniform call-site signature"
)]
#[cfg(feature = "stepper")]
fn handle_accessibility_stepper_action(
    value: &nami::Binding<i64>,
    step: &nami::Computed<i64>,
    start: i64,
    end: i64,
    action: AccessibilityAction,
    data: Option<AccessibilityActionData>,
) -> bool {
    if matches!(action, AccessibilityAction::Focus) {
        return true;
    }
    let step_value = step.snapshot();
    if step_value <= 0 {
        contract_violation!(
            "hydrolysis accessibility stepper requires positive step; the action is declined"
        );
        return false;
    }
    let previous = value.snapshot().clamp(start, end);
    let next = match action {
        AccessibilityAction::Increment => previous.saturating_add(step_value).min(end),
        AccessibilityAction::Decrement => previous.saturating_sub(step_value).max(start),
        AccessibilityAction::SetValue => match data {
            Some(AccessibilityActionData::NumericValue(target)) => {
                let rounded = f64_as_i64(target.round());
                rounded.clamp(start, end)
            }
            Some(AccessibilityActionData::Value(ref text)) => {
                let Ok(parsed) = text.parse::<i64>() else {
                    contract_violation!(
                        "hydrolysis accessibility stepper SetValue text {text:?} must parse as i64; the action is declined"
                    );
                    return false;
                };
                parsed.clamp(start, end)
            }
            _ => return declined_action_data("stepper", action, "numeric"),
        },
        _ => return declined_action("stepper", action),
    };
    if next != previous {
        value.set(next);
    }
    true
}

#[cfg(feature = "accessibility")]
#[allow(
    clippy::too_many_arguments,
    reason = "threads the full accessibility-action context; grouping into a struct would not improve clarity"
)]
#[cfg(feature = "date-picker")]
fn handle_accessibility_date_picker_action<E: crate::text::TextEngine>(
    renderer: &mut SemanticCore<E>,
    value: &nami::Binding<DateTime>,
    range: &nami::Computed<RangeInclusive<DateTime>>,
    ty: DatePickerType,
    open_popup: &AccessibilityActivation<E>,
    action: AccessibilityAction,
    data: Option<AccessibilityActionData>,
    env: &Environment,
) -> bool {
    match action {
        AccessibilityAction::Click => (open_popup.borrow_mut())(renderer, env),
        AccessibilityAction::Focus => true,
        AccessibilityAction::SetValue => {
            let Some(AccessibilityActionData::Value(text)) = data else {
                return declined_action_data("date picker", action, "Value");
            };
            let parsed = match ty.parse_value(text.as_ref()) {
                Ok(parsed) => parsed,
                Err(error) => {
                    contract_violation!(
                        "hydrolysis accessibility date picker could not parse value {:?} with format {}: {error}; the action is declined",
                        text,
                        ty.format_string(),
                    );
                    return false;
                }
            };
            let range = range.snapshot();
            let previous = value.snapshot().clamp(*range.start(), *range.end());
            let next = parsed.clamp(*range.start(), *range.end());
            if next != previous {
                value.set(next);
            }
            true
        }
        _ => declined_action("date picker", action),
    }
}

#[cfg(feature = "accessibility")]
#[cfg(feature = "text-field")]
fn handle_accessibility_text_field_action<E: crate::text::TextEngine>(
    renderer: &mut SemanticCore<E>,
    node_id: AccessibilityNodeId,
    value: &nami::Binding<StyledStr>,
    line_limit: Option<usize>,
    action: AccessibilityAction,
    data: Option<AccessibilityActionData>,
) -> bool {
    match action {
        AccessibilityAction::Click | AccessibilityAction::Focus => {
            renderer.focus_text_input_for_accessibility_node(node_id);
            true
        }
        AccessibilityAction::SetValue => {
            let Some(AccessibilityActionData::Value(text)) = data else {
                return declined_action_data("text field", action, "Value");
            };
            let normalized = normalized_insert_text(text.as_ref(), line_limit);
            if exceeds_line_limit(normalized.as_str(), line_limit) {
                contract_violation!(
                    "hydrolysis accessibility text field SetValue exceeds line_limit {line_limit:?}; the action is declined"
                );
                return false;
            }
            value.set(StyledStr::plain(normalized));
            true
        }
        AccessibilityAction::ReplaceSelectedText => {
            let Some(AccessibilityActionData::Value(text)) = data else {
                return declined_action_data("text field", action, "Value");
            };
            let normalized = normalized_insert_text(text.as_ref(), line_limit);
            let mut plain = value.snapshot().to_plain().to_string();
            if !apply_text_insert(&mut plain, normalized.as_str(), line_limit) {
                contract_violation!(
                    "hydrolysis accessibility text field ReplaceSelectedText exceeds line_limit {line_limit:?}; the action is declined"
                );
                return false;
            }
            value.set(StyledStr::plain(plain));
            true
        }
        _ => declined_action("text field", action),
    }
}

#[cfg(feature = "accessibility")]
#[cfg(feature = "secure-field")]
fn handle_accessibility_secure_field_action<E: crate::text::TextEngine>(
    renderer: &mut SemanticCore<E>,
    node_id: AccessibilityNodeId,
    value: &nami::Binding<FormSecure>,
    action: AccessibilityAction,
    data: Option<AccessibilityActionData>,
) -> bool {
    match action {
        AccessibilityAction::Click | AccessibilityAction::Focus => {
            renderer.focus_text_input_for_accessibility_node(node_id);
            true
        }
        AccessibilityAction::SetValue => {
            let Some(AccessibilityActionData::Value(text)) = data else {
                return declined_action_data("secure field", action, "Value");
            };
            let normalized = normalized_insert_text(text.as_ref(), Some(1));
            let mut next = FormSecure::default();
            next.set(normalized);
            value.set(next);
            true
        }
        AccessibilityAction::ReplaceSelectedText => {
            let Some(AccessibilityActionData::Value(text)) = data else {
                return declined_action_data("secure field", action, "Value");
            };
            let mut plain = value.snapshot().expose().to_owned();
            if !apply_text_insert(&mut plain, text.as_ref(), Some(1)) {
                contract_violation!(
                    "hydrolysis accessibility secure field ReplaceSelectedText exceeds line_limit 1; the action is declined"
                );
                return false;
            }
            let mut next = FormSecure::default();
            next.set(plain);
            value.set(next);
            true
        }
        _ => declined_action("secure field", action),
    }
}

#[cfg(feature = "accessibility")]
fn handle_accessibility_selectable_text_action<E: crate::text::TextEngine>(
    renderer: &mut SemanticCore<E>,
    node_id: AccessibilityNodeId,
    text: &Str,
    selection: &Rc<RefCell<crate::renderer::TextSelectionSlot>>,
    action: AccessibilityAction,
    data: Option<&AccessibilityActionData>,
) -> bool {
    match action {
        AccessibilityAction::Click | AccessibilityAction::Focus => {
            renderer.focus_text_input_for_accessibility_node(node_id);
            true
        }
        AccessibilityAction::SetTextSelection => {
            let Some(AccessibilityActionData::SetTextSelection(range)) = data else {
                return declined_action_data("selectable text", action, "SetTextSelection");
            };
            let plain = text.as_str();
            let char_to_byte = |char_idx: usize| -> usize {
                plain
                    .char_indices()
                    .nth(char_idx)
                    .map_or(plain.len(), |(byte_idx, _)| byte_idx)
            };
            let anchor = char_to_byte(range.anchor.character_index);
            let focus = char_to_byte(range.focus.character_index);
            let mut slot = selection.borrow_mut();
            slot.anchor = anchor;
            slot.focus = focus;
            slot.initialized = true;
            drop(slot);
            let _ = renderer.focus_text_input_for_accessibility_node(node_id);
            true
        }
        _ => declined_action("selectable text", action),
    }
}

#[cfg(feature = "accessibility")]
#[cfg(any(feature = "picker", feature = "navigation"))]
fn handle_accessibility_picker_select_action(
    selection: &nami::Binding<waterui_core::id::Id>,
    target: waterui_core::id::Id,
    action: AccessibilityAction,
) -> bool {
    match action {
        AccessibilityAction::Click | AccessibilityAction::Focus => {
            if selection.snapshot() != target {
                selection.set(target);
            }
            true
        }
        _ => declined_action("picker select", action),
    }
}

#[cfg(all(test, feature = "accessibility"))]
mod inspect_tests {
    // glob import of the module vocabulary — the renderer internals are designed to be used wholesale
    #[allow(clippy::wildcard_imports)]
    use super::*;
    use kurbo::{Point, Rect};

    /// Registers a node covering `bounds` and returns its id.
    fn push(
        builder: &mut AccessibilityBuilder<crate::text::ParleyEngine>,
        bounds: Rect,
    ) -> AccessibilityNodeId {
        let id = builder.next_node_id();
        let mut node = AccessibilityNode::new(accesskit::Role::Label);
        node.set_bounds(kurbo_rect_to_accesskit_rect(bounds));
        builder.nodes.push((id, node));
        id
    }

    /// "Inspect element" has to mean the element under the pointer, which is the
    /// innermost one, not the container that happens to contain it.
    #[test]
    fn the_innermost_node_covering_a_point_wins() {
        let mut builder = AccessibilityBuilder::default();
        // A container, then a child inside it: registration order is tree order.
        let container = push(&mut builder, Rect::new(0.0, 0.0, 100.0, 100.0));
        let child = push(&mut builder, Rect::new(10.0, 10.0, 40.0, 40.0));

        assert_eq!(builder.node_at_point(Point::new(20.0, 20.0)), Some(child));
        assert_eq!(
            builder.node_at_point(Point::new(80.0, 80.0)),
            Some(container),
            "a point outside the child still belongs to the container"
        );
    }

    /// A point on nothing names nothing, so no menu entry is offered there.
    #[test]
    fn a_point_outside_every_node_names_none() {
        let mut builder = AccessibilityBuilder::default();
        push(&mut builder, Rect::new(0.0, 0.0, 10.0, 10.0));

        assert_eq!(builder.node_at_point(Point::new(50.0, 50.0)), None);
    }

    /// Bounds are half-open, so two nodes sharing an edge do not both claim it.
    #[test]
    fn an_edge_belongs_to_exactly_one_node() {
        let mut builder = AccessibilityBuilder::default();
        let left = push(&mut builder, Rect::new(0.0, 0.0, 50.0, 50.0));
        let right = push(&mut builder, Rect::new(50.0, 0.0, 100.0, 50.0));

        assert_eq!(builder.node_at_point(Point::new(49.9, 10.0)), Some(left));
        assert_eq!(
            builder.node_at_point(Point::new(50.0, 10.0)),
            Some(right),
            "the shared edge belongs to the node that starts there"
        );
    }
}

impl<E: crate::text::TextEngine> Clone for AccessibilityActionTarget<E> {
    fn clone(&self) -> Self {
        match self {
            Self::Activate { action } => Self::Activate {
                action: action.clone(),
            },
            Self::Toggle { binding, mixed } => Self::Toggle {
                binding: binding.clone(),
                mixed: mixed.clone(),
            },
            #[cfg(feature = "slider")]
            Self::Slider { value, range, step } => Self::Slider {
                value: value.clone(),
                range: range.clone(),
                step: *step,
            },
            #[cfg(feature = "stepper")]
            Self::Stepper { value, step, range } => Self::Stepper {
                value: value.clone(),
                step: step.clone(),
                range: range.clone(),
            },
            #[cfg(feature = "date-picker")]
            Self::DatePicker {
                value,
                range,
                ty,
                open_popup,
            } => Self::DatePicker {
                value: value.clone(),
                range: range.clone(),
                ty: *ty,
                open_popup: Rc::clone(open_popup),
            },
            #[cfg(feature = "text-field")]
            Self::TextField { value, line_limit } => Self::TextField {
                value: value.clone(),
                line_limit: *line_limit,
            },
            #[cfg(feature = "secure-field")]
            Self::SecureField { value } => Self::SecureField {
                value: value.clone(),
            },
            Self::SelectableText { text, selection } => Self::SelectableText {
                text: text.clone(),
                selection: Rc::clone(selection),
            },
            #[cfg(any(feature = "picker", feature = "navigation"))]
            Self::PickerSelect { selection, target } => Self::PickerSelect {
                selection: selection.clone(),
                target: *target,
            },
            #[cfg(feature = "picker")]
            Self::PickerWheel { selection, tags } => Self::PickerWheel {
                selection: selection.clone(),
                tags: tags.clone(),
            },
            Self::PagerIndicator { selection, pages } => Self::PagerIndicator {
                selection: selection.clone(),
                pages: pages.clone(),
            },
            Self::Scroll { handle, axis } => Self::Scroll {
                handle: handle.clone(),
                axis: *axis,
            },
            Self::SplitDivider {
                dividers,
                min_sizes,
                divider_index,
                available_extent,
            } => Self::SplitDivider {
                dividers: dividers.clone(),
                min_sizes: min_sizes.clone(),
                divider_index: *divider_index,
                available_extent: *available_extent,
            },
            #[cfg(feature = "list")]
            Self::ListRow {
                index,
                position,
                handle,
                extents,
                extension,
                id,
                selection,
            } => Self::ListRow {
                index: *index,
                position: *position,
                handle: handle.clone(),
                extents: extents.clone(),
                extension: *extension,
                id: *id,
                selection: selection.clone(),
            },
        }
    }
}

impl<E: crate::text::TextEngine> Clone for ScopedAccessibilitySemantics<E> {
    fn clone(&self) -> Self {
        Self {
            identity: self.identity.clone(),
            delegated_activation: self.delegated_activation.clone(),
            donated_text: self.donated_text.clone(),
        }
    }
}

#[cfg(all(
    feature = "accessibility",
    any(feature = "slider", feature = "stepper", feature = "date-picker")
))]
use std::ops::RangeInclusive;
