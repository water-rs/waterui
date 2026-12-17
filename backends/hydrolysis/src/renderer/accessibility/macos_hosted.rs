//! macOS accessibility delegation between `accesskit_macos` nodes and hosted
//! `NSView` planes (such as `WKWebView`).
//!
//! `accesskit_macos`'s `AccessKitNode` (`NSAccessibilityElement` subclass) only
//! exposes AccessKit-tree children from `accessibilityChildren` /
//! `accessibilityChildrenInNavigationOrder`. A hosted leaf therefore tags its
//! AccessKit node with a private routing token stored in `html_id` (hidden from
//! external `AXDOMIdentifier` queries) and registers its [`HostedContent`] in a
//! main-thread table for the leaf's mounted lifetime.
//!
//! [`MacosSubclassingAdapter`] dynamically subclasses the window's content
//! `NSView` around `accesskit_macos::Adapter`, installs process-wide
//! Objective-C method hooks on `"AccessKitNode"` once `accesskit_macos`
//! registers it, and delegates:
//! - `accessibilityChildren` and `accessibilityChildrenInNavigationOrder` on a
//!   hosted `AccessKitNode` to `[hosted_view]` while binding that `AccessKitNode`
//!   as the hosted view's `accessibilityParent`;
//! - `accessibilityAttributeValue:` on `AccessKitNode` to mask our private
//!   `AXDOMIdentifier` token;
//! - `accessibilityHitTest:` and `accessibilityFocusedUIElement` on the content
//!   view into the hosted `NSView` whenever the hit or focus lands on it.
//!
//! Together with bottom-up parent resolution when an assistive technology
//! enters a focused hosted view before walking top-down, `VoiceOver` walks from
//! Hydrolysis's siblings into the hosted subtree and back out to Hydrolysis's
//! siblings.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::{CString, c_void};
use std::ptr::{NonNull, null_mut};
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use accesskit::{ActionHandler, ActivationHandler, TreeUpdate};
use accesskit_macos::{Adapter, QueuedEvents};
use objc2::ffi::{
    OBJC_ASSOCIATION_RETAIN_NONATOMIC, class_getInstanceMethod, method_setImplementation,
    objc_getAssociatedObject, objc_setAssociatedObject, object_setClass,
};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, ClassBuilder, Imp, NSObject, Sel};
use objc2::{AnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_app_kit::NSView;
use objc2_foundation::{NSArray, NSPoint, NSString, ns_string};

use crate::hosted::HostedContent;

/// Private prefix placed in `accesskit::Node::html_id` to associate an
/// `AccessKitNode` with its registered hosted macOS accessibility delegate.
const HOSTED_TOKEN_PREFIX: &str = "waterui-hosted-a11y:";

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

thread_local! {
    /// Live hosted accessibility delegates on the main thread, keyed by token.
    static REGISTRY: RefCell<HashMap<u64, Weak<dyn HostedContent>>> = RefCell::new(HashMap::new());
    /// Re-entrancy guard while resolving a hosted view's parent `AccessKitNode`
    /// from the window's content view.
    static RESOLVING_PARENT: Cell<bool> = const { Cell::new(false) };
}

type ChildrenImp = unsafe extern "C-unwind" fn(*mut AnyObject, Sel) -> *mut AnyObject;
type AttrValueImp =
    unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut NSString) -> *mut AnyObject;

struct OriginalNodeImps {
    children: ChildrenImp,
    children_in_nav_order: ChildrenImp,
    attr_value: AttrValueImp,
}

static ORIGINAL_NODE_IMPS: OnceLock<OriginalNodeImps> = OnceLock::new();

static SUBCLASSES: Mutex<Vec<(&'static AnyClass, &'static AnyClass)>> = Mutex::new(Vec::new());

static ASSOCIATED_OBJECT_KEY: u8 = 0;

const fn associated_object_key() -> *const c_void {
    (&raw const ASSOCIATED_OBJECT_KEY).cast()
}

struct AssociatedObjectState {
    adapter: Adapter,
    activation_handler: Box<dyn ActivationHandler>,
}

struct AssociatedObjectIvars {
    state: RefCell<AssociatedObjectState>,
    prev_class: &'static AnyClass,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "WaterUIHydrolysisAccessKitAssociatedObject"]
    #[ivars = AssociatedObjectIvars]
    struct AssociatedObject;
);

impl AssociatedObject {
    fn new(
        adapter: Adapter,
        activation_handler: impl 'static + ActivationHandler,
        prev_class: &'static AnyClass,
    ) -> Retained<Self> {
        let this = Self::alloc().set_ivars(AssociatedObjectIvars {
            state: RefCell::new(AssociatedObjectState {
                adapter,
                activation_handler: Box::new(activation_handler),
            }),
            prev_class,
        });
        // SAFETY: `init` is `NSObject`'s designated initializer, sent once to
        // the freshly allocated instance.
        unsafe { msg_send![super(this), init] }
    }
}

fn associated_object(view: &NSView) -> Option<&AssociatedObject> {
    // SAFETY: reads the associated object stored under this module's private
    // static key on `view`; the value is always an `AssociatedObject` retained
    // by `view` while the adapter is alive.
    unsafe {
        objc_getAssociatedObject(std::ptr::from_ref(view).cast(), associated_object_key())
            .cast::<AssociatedObject>()
            .as_ref()
    }
}

fn runtime_class(view: &NSView) -> &'static AnyClass {
    let object: &AnyObject = view;
    object.class()
}

fn installed_subclass(view: &NSView) -> Option<(&'static AnyClass, &'static AnyClass)> {
    let subclasses = SUBCLASSES
        .lock()
        .expect("accessibility subclass cache lock poisoned");
    std::iter::successors(Some(runtime_class(view)), |class| class.superclass()).find_map(
        |current| {
            subclasses
                .iter()
                .find(|entry| std::ptr::eq(entry.1, current))
                .copied()
        },
    )
}

fn prev_class(view: &NSView) -> &'static AnyClass {
    installed_subclass(view)
        .expect("accessibility subclass must be installed on view")
        .0
}

unsafe extern "C-unwind" fn view_superclass(this: &NSView, _cmd: Sel) -> Option<&AnyClass> {
    let prev = associated_object(this).map_or_else(
        || prev_class(this),
        |associated| associated.ivars().prev_class,
    );
    prev.superclass()
}

unsafe extern "C-unwind" fn view_children(this: &NSView, _cmd: Sel) -> *mut AnyObject {
    let Some(associated) = associated_object(this) else {
        // SAFETY: the adapter has been detached; forwards to the view's
        // original class implementation.
        return unsafe { msg_send![super(this, prev_class(this)), accessibilityChildren] };
    };
    let result = {
        let mut state = associated.ivars().state.borrow_mut();
        let state_mut = &mut *state;
        state_mut
            .adapter
            .view_children(&mut *state_mut.activation_handler)
    };
    install_accesskit_node_hooks();
    result.cast()
}

unsafe extern "C-unwind" fn view_focus(this: &NSView, _cmd: Sel) -> *mut AnyObject {
    let Some(associated) = associated_object(this) else {
        // SAFETY: the adapter has been detached; forwards to the view's
        // original class implementation.
        return unsafe { msg_send![super(this, prev_class(this)), accessibilityFocusedUIElement] };
    };
    install_accesskit_node_hooks();
    if let Some(delegated) = delegate_first_responder_focus(this) {
        return delegated;
    }
    let focused = {
        let mut state = associated.ivars().state.borrow_mut();
        let state_mut = &mut *state;
        state_mut.adapter.focus(&mut *state_mut.activation_handler)
    };
    install_accesskit_node_hooks();
    delegate_focus(focused.cast())
}

unsafe extern "C-unwind" fn view_hit_test(
    this: &NSView,
    _cmd: Sel,
    point: NSPoint,
) -> *mut AnyObject {
    let Some(associated) = associated_object(this) else {
        // SAFETY: the adapter has been detached; forwards to the view's
        // original class implementation.
        return unsafe { msg_send![super(this, prev_class(this)), accessibilityHitTest: point] };
    };
    let hit = {
        let mut state = associated.ivars().state.borrow_mut();
        let state_mut = &mut *state;
        state_mut.adapter.hit_test(
            accesskit_macos::NSPoint::new(point.x, point.y),
            &mut *state_mut.activation_handler,
        )
    };
    install_accesskit_node_hooks();
    delegate_hit_test(hit.cast(), point)
}

fn subclass_of(prev: &'static AnyClass) -> &'static AnyClass {
    let mut subclasses = SUBCLASSES
        .lock()
        .expect("accessibility subclass cache lock poisoned");
    if let Some(entry) = subclasses.iter().find(|entry| std::ptr::eq(entry.0, prev)) {
        return entry.1;
    }
    let name = CString::new(format!(
        "WaterUIHydrolysisAccessKitSubclassOf{}",
        prev.name().to_string_lossy()
    ))
    .expect("Objective-C class name contains no interior NUL");
    let mut builder =
        ClassBuilder::new(&name, prev).expect("failed to allocate dynamic accessibility subclass");
    // SAFETY: each method matches AppKit's `NSObject` / `NSAccessibility`
    // selector encoding and runs on the main thread.
    unsafe {
        builder.add_method(
            sel!(superclass),
            view_superclass as unsafe extern "C-unwind" fn(_, _) -> _,
        );
        builder.add_method(
            sel!(accessibilityChildren),
            view_children as unsafe extern "C-unwind" fn(_, _) -> _,
        );
        builder.add_method(
            sel!(accessibilityFocusedUIElement),
            view_focus as unsafe extern "C-unwind" fn(_, _) -> _,
        );
        builder.add_method(
            sel!(accessibilityHitTest:),
            view_hit_test as unsafe extern "C-unwind" fn(_, _, _) -> _,
        );
    }
    let class = builder.register();
    subclasses.push((prev, class));
    class
}

/// Dynamic `NSView` subclassing adapter around `accesskit_macos::Adapter` that
/// bridges hosted macOS views (`WKWebView`, etc.) into the exposed
/// accessibility tree, hit-testing, and focus queries.
pub struct MacosSubclassingAdapter {
    view: Retained<NSView>,
    associated: Retained<AssociatedObject>,
}

impl MacosSubclassingAdapter {
    /// Attaches a hosted-aware AccessKit adapter to `view` by dynamically
    /// subclassing it. Must be called on the main thread before `view` is
    /// observed via KVO or shown.
    pub(crate) fn new(
        view: &NSView,
        activation_handler: impl 'static + ActivationHandler,
        action_handler: impl 'static + ActionHandler,
    ) -> Self {
        assert!(
            associated_object(view).is_none(),
            "accessibility adapter already attached to view {view:p}"
        );
        let installed = installed_subclass(view);
        if installed.is_none() {
            // SAFETY: `[view class]` is standard `NSObject` messaging on the
            // live main-thread view.
            let reported_class: &AnyClass = unsafe { msg_send![view, class] };
            let actual_class = runtime_class(view);
            assert!(
                std::ptr::eq(reported_class, actual_class),
                "view {view:p} is already observed with KVO (runtime class {} reports {}); attach accessibility before KVO observation",
                actual_class.name().to_string_lossy(),
                reported_class.name().to_string_lossy(),
            );
        }
        let view_ptr = std::ptr::from_ref(view).cast_mut().cast::<c_void>();
        // SAFETY: `view_ptr` points to the live main-thread `NSView`, which
        // `Adapter::new` retains weakly and `self.view` retains.
        let adapter = unsafe { Adapter::new(view_ptr, false, action_handler) };
        let (prev, subclass) = installed.unwrap_or_else(|| {
            let prev = runtime_class(view);
            (prev, subclass_of(prev))
        });
        let associated = AssociatedObject::new(adapter, activation_handler, prev);
        // SAFETY: attaches `associated` to `view` under this module's unique
        // static key with retain semantics.
        unsafe {
            objc_setAssociatedObject(
                std::ptr::from_ref(view).cast_mut().cast(),
                associated_object_key(),
                Retained::as_ptr(&associated).cast_mut().cast(),
                OBJC_ASSOCIATION_RETAIN_NONATOMIC,
            );
        }
        if installed.is_none() {
            // SAFETY: `subclass` adds no ivars (state lives in the associated
            // object), so swizzling `view`'s isa pointer to `subclass` is sound.
            unsafe {
                object_setClass(
                    std::ptr::from_ref(view).cast_mut().cast(),
                    std::ptr::from_ref(subclass),
                );
            }
        }
        // SAFETY: `view` is a live `NSView` borrowed on the main thread;
        // retaining keeps it alive until `Drop` detaches the adapter.
        let retained_view = unsafe {
            Retained::retain(std::ptr::from_ref(view).cast_mut())
                .expect("live NSView retain succeeds")
        };
        Self {
            view: retained_view,
            associated,
        }
    }

    pub fn update_if_active(
        &self,
        update_factory: impl FnOnce() -> TreeUpdate,
    ) -> Option<QueuedEvents> {
        let mut state = self.associated.ivars().state.borrow_mut();
        state.adapter.update_if_active(update_factory)
    }

    pub fn update_view_focus_state(&self, is_focused: bool) -> Option<QueuedEvents> {
        let mut state = self.associated.ivars().state.borrow_mut();
        state.adapter.update_view_focus_state(is_focused)
    }
}

impl Drop for MacosSubclassingAdapter {
    fn drop(&mut self) {
        let prev = self.associated.ivars().prev_class;
        let view_ptr = Retained::as_ptr(&self.view).cast_mut();
        // SAFETY: detaches the associated object installed by `Self::new`.
        unsafe {
            objc_setAssociatedObject(
                view_ptr.cast(),
                associated_object_key(),
                null_mut(),
                OBJC_ASSOCIATION_RETAIN_NONATOMIC,
            );
        }
        let is_our_subclass = SUBCLASSES
            .lock()
            .expect("accessibility subclass cache lock poisoned")
            .iter()
            .any(|entry| std::ptr::eq(entry.1, runtime_class(&self.view)));
        if is_our_subclass {
            // SAFETY: no KVO subclass sits above ours, so restoring the view's
            // original class is sound.
            unsafe {
                object_setClass(view_ptr.cast(), std::ptr::from_ref(prev));
            }
        }
    }
}

/// RAII registration connecting a mounted [`HostedContent`] to its macOS
/// accessibility delegation token.
///
/// Dropping the guard removes the token from the registry and clears the
/// hosted content's bound accessibility parent.
pub struct HostedAccessibilityRegistration {
    token: u64,
    content: Weak<dyn HostedContent>,
}

impl core::fmt::Debug for HostedAccessibilityRegistration {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HostedAccessibilityRegistration")
            .field("token", &self.token)
            .finish_non_exhaustive()
    }
}

impl HostedAccessibilityRegistration {
    /// Registers `content` on the main thread and returns a guard that
    /// unregisters it on drop.
    pub(crate) fn register(content: &Rc<dyn HostedContent>) -> Self {
        let token = NEXT_TOKEN.fetch_add(1, Ordering::Relaxed);
        let weak = Rc::downgrade(content);
        REGISTRY.with(|registry| {
            registry.borrow_mut().insert(token, Weak::clone(&weak));
        });
        Self {
            token,
            content: weak,
        }
    }

    /// Returns the internal `html_id` value to attach to the hosted node's
    /// `accesskit::Node`.
    pub(crate) fn html_id(&self) -> String {
        encode_token(self.token)
    }
}

impl Drop for HostedAccessibilityRegistration {
    fn drop(&mut self) {
        REGISTRY.with(|registry| {
            registry.borrow_mut().remove(&self.token);
        });
        if let Some(content) = self.content.upgrade() {
            content.set_accessibility_parent(None);
        }
    }
}

fn encode_token(token: u64) -> String {
    format!("{HOSTED_TOKEN_PREFIX}{token}")
}

fn decode_token(raw: &str) -> Option<u64> {
    raw.strip_prefix(HOSTED_TOKEN_PREFIX)?.parse().ok()
}

fn lookup_content(token: u64) -> Option<Rc<dyn HostedContent>> {
    REGISTRY.with(|registry| registry.borrow().get(&token).and_then(Weak::upgrade))
}

fn registry_is_empty() -> bool {
    REGISTRY.with(|registry| registry.borrow().is_empty())
}

fn is_accesskit_node(object: *mut AnyObject) -> bool {
    let Some(object) = NonNull::new(object) else {
        return false;
    };
    let Some(node_class) = AnyClass::get(c"AccessKitNode") else {
        return false;
    };
    // SAFETY: `object` is a live Objective-C object returned by `accesskit_macos`
    // on the main thread, and `node_class` is the registered `AccessKitNode` class.
    let mut current: Option<&AnyClass> = Some(unsafe { object.as_ref() }.class());
    while let Some(class) = current {
        if std::ptr::eq(class, node_class) {
            return true;
        }
        current = class.superclass();
    }
    false
}

/// Installs the one-time Objective-C method hooks on `accesskit_macos`'s
/// `"AccessKitNode"` class once `accesskit_macos` has registered it.
fn install_accesskit_node_hooks() {
    if ORIGINAL_NODE_IMPS.get().is_some() {
        return;
    }
    let Some(node_class) = AnyClass::get(c"AccessKitNode") else {
        return;
    };
    let _ = ORIGINAL_NODE_IMPS.get_or_init(|| {
        let cls_ptr = std::ptr::from_ref(node_class).cast_mut();
        // SAFETY: `node_class` is the registered `AccessKitNode` class from
        // `accesskit_macos`, which implements `accessibilityChildren`,
        // `accessibilityChildrenInNavigationOrder`, and
        // `accessibilityAttributeValue:` with matching Objective-C signatures.
        // `OnceLock` ensures each method IMP is replaced at most once.
        unsafe {
            let children_method = class_getInstanceMethod(cls_ptr, sel!(accessibilityChildren));
            let nav_children_method =
                class_getInstanceMethod(cls_ptr, sel!(accessibilityChildrenInNavigationOrder));
            let attr_method =
                class_getInstanceMethod(cls_ptr, sel!(accessibilityAttributeValue:));
            assert!(
                !children_method.is_null()
                    && !nav_children_method.is_null()
                    && !attr_method.is_null(),
                "AccessKitNode must implement accessibilityChildren, accessibilityChildrenInNavigationOrder, and accessibilityAttributeValue:"
            );

            let orig_children = method_setImplementation(
                children_method,
                std::mem::transmute::<ChildrenImp, Imp>(hooked_children),
            )
            .expect("AccessKitNode::accessibilityChildren has an implementation");
            let orig_nav_children = method_setImplementation(
                nav_children_method,
                std::mem::transmute::<ChildrenImp, Imp>(hooked_children_in_nav_order),
            )
            .expect("AccessKitNode::accessibilityChildrenInNavigationOrder has an implementation");
            let orig_attr = method_setImplementation(
                attr_method,
                std::mem::transmute::<AttrValueImp, Imp>(hooked_attr_value),
            )
            .expect("AccessKitNode::accessibilityAttributeValue: has an implementation");

            OriginalNodeImps {
                children: std::mem::transmute::<Imp, ChildrenImp>(orig_children),
                children_in_nav_order: std::mem::transmute::<Imp, ChildrenImp>(orig_nav_children),
                attr_value: std::mem::transmute::<Imp, AttrValueImp>(orig_attr),
            }
        }
    });
}

/// Reads our private hosted routing token off an `AccessKitNode` using the
/// original un-hooked `accessibilityAttributeValue:` IMP.
fn read_hosted_token(node: *mut AnyObject) -> Option<u64> {
    if node.is_null() || registry_is_empty() {
        return None;
    }
    let imps = ORIGINAL_NODE_IMPS.get()?;
    let key = ns_string!("AXDOMIdentifier");
    // SAFETY: `node` is a valid `AccessKitNode` on the main thread and
    // `imps.attr_value` is its original `accessibilityAttributeValue:` IMP,
    // returning an autoreleased (+0) `NSString` or null.
    let raw = unsafe {
        (imps.attr_value)(
            node,
            sel!(accessibilityAttributeValue:),
            std::ptr::from_ref(key).cast_mut(),
        )
    };
    let raw = NonNull::new(raw)?;
    // SAFETY: `raw` is a live autoreleased Objective-C object for the duration
    // of this borrow; we do not take ownership.
    let text = unsafe { raw.as_ref() }.downcast_ref::<NSString>()?;
    decode_token(&text.to_string())
}

fn delegated_children(node: *mut AnyObject) -> Option<*mut AnyObject> {
    let token = read_hosted_token(node)?;
    let content = lookup_content(token)?;
    let element = content.accessibility_element()?;
    // SAFETY: `node` is a live `AccessKitNode` on the main thread.
    content.set_accessibility_parent(Some(unsafe { &*node }));
    let array = NSArray::from_retained_slice(&[element]);
    Some(Retained::autorelease_return(array).cast())
}

unsafe extern "C-unwind" fn hooked_children(this: *mut AnyObject, cmd: Sel) -> *mut AnyObject {
    if let Some(children) = delegated_children(this) {
        return children;
    }
    let Some(imps) = ORIGINAL_NODE_IMPS.get() else {
        return null_mut();
    };
    // SAFETY: forwards unmodified to `AccessKitNode`'s original IMP.
    unsafe { (imps.children)(this, cmd) }
}

unsafe extern "C-unwind" fn hooked_children_in_nav_order(
    this: *mut AnyObject,
    cmd: Sel,
) -> *mut AnyObject {
    if let Some(children) = delegated_children(this) {
        return children;
    }
    let Some(imps) = ORIGINAL_NODE_IMPS.get() else {
        return null_mut();
    };
    // SAFETY: forwards unmodified to `AccessKitNode`'s original IMP.
    unsafe { (imps.children_in_nav_order)(this, cmd) }
}

unsafe extern "C-unwind" fn hooked_attr_value(
    this: *mut AnyObject,
    cmd: Sel,
    attr: *mut NSString,
) -> *mut AnyObject {
    let Some(imps) = ORIGINAL_NODE_IMPS.get() else {
        return null_mut();
    };
    // SAFETY: forwards unmodified to `AccessKitNode`'s original IMP.
    let result = unsafe { (imps.attr_value)(this, cmd, attr) };
    let Some(result_ptr) = NonNull::new(result) else {
        return null_mut();
    };
    let Some(attr_ptr) = NonNull::new(attr) else {
        return result;
    };
    // SAFETY: `attr_ptr` is a live Objective-C `NSString` for the duration of
    // this call; we inspect it without taking ownership.
    let attr_ref = unsafe { attr_ptr.as_ref() };
    if attr_ref == ns_string!("AXDOMIdentifier") {
        // SAFETY: `result_ptr` is a live autoreleased Objective-C object for
        // the duration of this call; we inspect it without taking ownership.
        let result_ref = unsafe { result_ptr.as_ref() };
        if let Some(text) = result_ref.downcast_ref::<NSString>()
            && text.to_string().starts_with(HOSTED_TOKEN_PREFIX)
        {
            return null_mut();
        }
    }
    result
}

fn delegate_hit_test(hit: *mut AnyObject, point: NSPoint) -> *mut AnyObject {
    if hit.is_null() || registry_is_empty() || !is_accesskit_node(hit) {
        return hit;
    }
    let Some(token) = read_hosted_token(hit) else {
        return hit;
    };
    let Some(content) = lookup_content(token) else {
        return hit;
    };
    let Some(element) = content.accessibility_element() else {
        return hit;
    };
    // SAFETY: `hit` is a live `AccessKitNode` on the main thread.
    content.set_accessibility_parent(Some(unsafe { &*hit }));
    // SAFETY: `accessibilityHitTest:` accepts screen coordinates on the main
    // thread and returns an autoreleased accessibility element or nil.
    let delegated: Option<Retained<AnyObject>> =
        unsafe { msg_send![&*element, accessibilityHitTest: point] };
    delegated.map_or(hit, Retained::autorelease_return)
}

fn delegate_focus(focused: *mut AnyObject) -> *mut AnyObject {
    if focused.is_null() || registry_is_empty() || !is_accesskit_node(focused) {
        return focused;
    }
    let Some(token) = read_hosted_token(focused) else {
        return focused;
    };
    let Some(content) = lookup_content(token) else {
        return focused;
    };
    let Some(element) = content.accessibility_element() else {
        return focused;
    };
    // SAFETY: `focused` is a live `AccessKitNode` on the main thread.
    content.set_accessibility_parent(Some(unsafe { &*focused }));
    // SAFETY: `accessibilityFocusedUIElement` runs on the main thread and
    // returns an autoreleased accessibility element or nil.
    let delegated: Option<Retained<AnyObject>> =
        unsafe { msg_send![&*element, accessibilityFocusedUIElement] };
    delegated.map_or(focused, Retained::autorelease_return)
}

fn delegate_first_responder_focus(content_view: &NSView) -> Option<*mut AnyObject> {
    if registry_is_empty() {
        return None;
    }
    let responder_view = content_view
        .window()?
        .firstResponder()?
        .downcast::<NSView>()
        .ok()?;
    let matched = REGISTRY.with(|registry| {
        for weak in registry.borrow().values() {
            let Some(content) = weak.upgrade() else {
                continue;
            };
            let Some(element) = content.accessibility_element() else {
                continue;
            };
            if responder_view.isDescendantOf(&element) {
                return Some((content, element));
            }
        }
        None
    })?;
    let (content, element) = matched;
    if let Some(parent) = resolve_hosted_accessibility_parent(content_view, &element) {
        content.set_accessibility_parent(Some(&parent));
    }
    // SAFETY: `accessibilityFocusedUIElement` runs on the main thread and
    // returns an autoreleased accessibility element or nil.
    let delegated: Option<Retained<AnyObject>> =
        unsafe { msg_send![&*element, accessibilityFocusedUIElement] };
    delegated.map(Retained::autorelease_return)
}

struct ResolvingGuard;

impl Drop for ResolvingGuard {
    fn drop(&mut self) {
        RESOLVING_PARENT.with(|flag| flag.set(false));
    }
}

/// Resolves the `AccessKitNode` acting as `element`'s parent by walking only
/// `AccessKitNode`s under `content_view` using the un-hooked children IMP.
///
/// This handles the case where an assistive technology enters a focused hosted
/// view (for example, after a direct click into a `WKWebView`) and walks up
/// via `accessibilityParent` before ever traversing top-down through
/// `AccessKitNode::accessibilityChildren`.
pub fn resolve_hosted_accessibility_parent(
    content_view: &NSView,
    element: &NSView,
) -> Option<Retained<AnyObject>> {
    let already_resolving = RESOLVING_PARENT.with(|flag| flag.replace(true));
    if already_resolving {
        return None;
    }
    let _guard = ResolvingGuard;

    let target_ptr = std::ptr::from_ref(element);
    let target_token = REGISTRY.with(|registry| {
        for (&token, weak) in registry.borrow().iter() {
            let Some(content) = weak.upgrade() else {
                continue;
            };
            let Some(hosted_element) = content.accessibility_element() else {
                continue;
            };
            if Retained::as_ptr(&hosted_element) == target_ptr {
                return Some(token);
            }
        }
        None
    })?;

    // Asking `content_view` for its `accessibilityChildren` ensures the
    // macOS adapter is active and `AccessKitNode` hooks are installed.
    // SAFETY: `accessibilityChildren` runs on the main thread on the live
    // content view and returns an autoreleased `NSArray` or nil.
    let roots: Option<Retained<NSArray<AnyObject>>> =
        unsafe { msg_send![content_view, accessibilityChildren] };
    let roots = roots?;
    install_accesskit_node_hooks();
    let imps = ORIGINAL_NODE_IMPS.get()?;

    let mut stack: Vec<Retained<AnyObject>> = roots.to_vec();
    while let Some(node) = stack.pop() {
        let node_ptr = Retained::as_ptr(&node).cast_mut();
        if !is_accesskit_node(node_ptr) {
            continue;
        }
        if read_hosted_token(node_ptr) == Some(target_token) {
            return Some(node);
        }
        // Walk only AccessKit's own children (bypassing our hosted delegation
        // hook) so this traversal never re-enters any hosted `NSView`.
        // SAFETY: `node_ptr` is a live `AccessKitNode` on the main thread and
        // `imps.children` is its original `accessibilityChildren` IMP returning
        // an autoreleased `NSArray` or nil.
        let raw_children = unsafe { (imps.children)(node_ptr, sel!(accessibilityChildren)) };
        let Some(children_ptr) = NonNull::new(raw_children) else {
            continue;
        };
        // SAFETY: `children_ptr` is a live autoreleased `NSArray` for the
        // duration of this borrow; we only iterate and retain its elements.
        let Some(children) =
            (unsafe { children_ptr.as_ref() }).downcast_ref::<NSArray<AnyObject>>()
        else {
            continue;
        };
        stack.extend(children.to_vec());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{HOSTED_TOKEN_PREFIX, decode_token, encode_token};

    #[test]
    fn hosted_token_round_trips_and_rejects_unrelated_ids() {
        let encoded = encode_token(42);
        assert!(encoded.starts_with(HOSTED_TOKEN_PREFIX));
        assert_eq!(decode_token(&encoded), Some(42));
        assert_eq!(decode_token("user-dom-id"), None);
        assert_eq!(decode_token("waterui-hosted-a11y:not-a-number"), None);
    }
}
