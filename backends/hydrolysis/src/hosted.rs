//! Main-thread content installed on a mandatory system-compositor plane.

use std::{cell::RefCell, fmt, rc::Rc};

use waterui_core::{
    Computed, Environment, NativeView,
    layout::{ProposalSize, StretchAxis, ViewDimensions},
};
use waterui_watcher_set::{WatcherGuard, WatcherSet};

#[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
use crate::renderer::HydroProvidedA11yHost;
use crate::renderer::{
    HydroProvidedBehavior, HydroProvidedRenderHost, HydroProvidedSlot, RenderContext,
    graphics_dimensions_from_proposal,
};

/// The engine's platform-selected hosted object: an `NSView` on macOS, a
/// `CALayer` on iOS, a `SurfaceControl` on Android and an `HtmlElement` on
/// wasm32.
pub type HostedObject = <cherenkov_gpu::Gpu as cherenkov::HostedLayers>::Object;

/// Where Hydrolysis paints interactive content above a hosted plane.
///
/// The renderer republishes the rectangles every frame, in window hit-test
/// space (logical points, y down from the window content's top-left). A host
/// that sees every hit refuses one that [`covers`](Self::covers) reports, so
/// the event reaches Hydrolysis's own hit testing instead. A host that never
/// sees the hits — a cross-origin `<iframe>` keeps its input to itself —
/// follows the [`rects`](Self::rects) through [`watch`](Self::watch) and
/// keeps its own hit-taking surfaces over them.
#[derive(Clone, Default)]
pub struct HostedOcclusion {
    rects: Rc<RefCell<Vec<kurbo::Rect>>>,
    watchers: WatcherSet<Vec<kurbo::Rect>>,
}

impl HostedOcclusion {
    /// Whether Hydrolysis content painted above the plane takes a hit at
    /// `point`, in window hit-test space.
    #[must_use]
    pub fn covers(&self, point: kurbo::Point) -> bool {
        self.rects.borrow().iter().any(|rect| rect.contains(point))
    }

    /// The rectangles last published, in window hit-test space.
    #[must_use]
    pub fn rects(&self) -> Vec<kurbo::Rect> {
        self.rects.borrow().clone()
    }

    /// Calls `watcher` with the new rectangles whenever the published set
    /// changes. Dropping the guard stops it.
    pub fn watch(&self, watcher: impl Fn(Vec<kurbo::Rect>) + 'static) -> WatcherGuard {
        self.watchers.insert(watcher)
    }

    /// The renderer's write side, called by the hit-test materialization
    /// every frame; watchers hear only a change.
    pub(crate) fn publish(&self, rects: Vec<kurbo::Rect>) {
        if *self.rects.borrow() == rects {
            return;
        }
        self.rects.replace(rects);
        self.watchers.emit(&self.rects.borrow());
    }
}

impl fmt::Debug for HostedOcclusion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HostedOcclusion")
            .field(&self.rects.borrow())
            .finish()
    }
}

/// The input and lifecycle half of hosted content.
///
/// Geometry belongs exclusively
/// to Cherenkov: the node supplies its local extent and the retained layer tree
/// supplies transforms, clipping, visibility and paint order.
///
/// There are deliberately no `Send`/`Sync` bounds: both DOM and `AppKit` objects live
/// on the UI thread. A content instance can be mounted in only one node.
pub trait HostedContent: 'static {
    /// Mounts this instance and returns its platform object.
    ///
    /// The host refuses every hit `occlusion` covers, converting the hit's
    /// point into window hit-test space through its platform view hierarchy.
    fn mount(&self, occlusion: HostedOcclusion) -> HostedObject;

    /// Detaches the platform object and releases its focus observation. Called
    /// explicitly when the retained node retires, before engine binding cleanup.
    fn unmount(&self);

    /// Whether this object or a descendant currently owns platform focus.
    fn focused(&self) -> Computed<bool>;

    /// Moves platform focus into this content.
    fn request_focus(&self);

    /// The macOS `NSView` whose accessibility subtree this hosted node exposes.
    ///
    /// When `Some(view)` is returned, the AccessKit node for this hosted leaf
    /// delegates its accessibility children, hit-testing, and focus queries to
    /// `view` on macOS.
    #[cfg(target_os = "macos")]
    fn accessibility_element(&self) -> Option<objc2::rc::Retained<objc2_app_kit::NSView>> {
        None
    }

    /// Binds or clears the AccessKit accessibility node acting as the parent of
    /// this hosted content's macOS accessibility subtree, so assistive
    /// technologies walking out of the hosted view return to Hydrolysis's
    /// siblings.
    #[cfg(target_os = "macos")]
    fn set_accessibility_parent(&self, _parent: Option<&objc2::runtime::AnyObject>) {}
}

/// A hosted leaf. Wrap it in `Native::new` to insert it into a `WaterUI` tree.
///
/// It fills its proposal and requires a surface with a system-compositor parent;
/// unsupported transforms/effects fail with Cherenkov's Unplaceable error.
pub struct HostedView {
    pub(crate) content: Rc<dyn HostedContent>,
}

impl HostedView {
    /// Creates a leaf whose content will mount when its retained node is built.
    pub fn new(content: impl HostedContent) -> Self {
        Self {
            content: Rc::new(content),
        }
    }

    /// Attaches Hydrolysis's macOS `AccessKit` subclassing adapter to `view`
    /// for main-thread integration tests and returns a handle that detaches it
    /// on drop.
    #[doc(hidden)]
    #[cfg(all(target_os = "macos", feature = "accessibility", feature = "testing"))]
    #[must_use]
    pub fn attach_macos_test_accessibility_adapter(
        view: &objc2_app_kit::NSView,
        initial_tree: accesskit::TreeUpdate,
    ) -> Box<dyn core::any::Any> {
        struct StaticActivation(Option<accesskit::TreeUpdate>);
        impl accesskit::ActivationHandler for StaticActivation {
            fn request_initial_tree(&mut self) -> Option<accesskit::TreeUpdate> {
                self.0.take()
            }
        }
        struct NoopActions;
        impl accesskit::ActionHandler for NoopActions {
            fn do_action(&mut self, _request: accesskit::ActionRequest) {}
        }
        Box::new(
            crate::renderer::accessibility::MacosSubclassingAdapter::new(
                view,
                StaticActivation(Some(initial_tree)),
                NoopActions,
            ),
        )
    }
}

impl fmt::Debug for HostedView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostedView").finish_non_exhaustive()
    }
}

struct HostedNode {
    runtime: Rc<HostedRuntime>,
    _retained: Option<Box<dyn core::any::Any>>,
}

impl Drop for HostedNode {
    fn drop(&mut self) {
        #[cfg(all(target_os = "macos", feature = "accessibility"))]
        {
            self.runtime.accessibility_registration.borrow_mut().take();
        }
        self.runtime.content.unmount();
    }
}

impl HostedView {
    #[cfg(hydrolysis_system_webview)]
    pub(crate) fn into_behavior_retained(
        self,
        retained: impl core::any::Any,
    ) -> Rc<dyn HydroProvidedBehavior> {
        Rc::new(HostedNode {
            runtime: HostedRuntime::new(self),
            _retained: Some(Box::new(retained)),
        })
    }
}

impl HydroProvidedBehavior for HostedNode {
    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        graphics_dimensions_from_proposal(proposal)
    }

    fn render(
        self: Rc<Self>,
        host: &mut dyn HydroProvidedRenderHost,
        ctx: RenderContext,
        env: &Environment,
    ) {
        host.register_hosted_surface(Rc::clone(&self.runtime), ctx, env);
    }

    #[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
    fn emit_accessibility(self: Rc<Self>, host: &mut dyn HydroProvidedA11yHost, env: &Environment) {
        host.emit_hosted_accessibility(&self.runtime, env);
    }
}

impl NativeView for HostedView {
    fn stretch_axis(&self) -> StretchAxis {
        StretchAxis::Both
    }

    fn realize_provided(
        self,
        context: &mut dyn core::any::Any,
        _env: &Environment,
    ) -> Result<(), Self> {
        if let Some(slot) = context.downcast_mut::<HydroProvidedSlot>() {
            let node = Rc::new(HostedNode {
                runtime: HostedRuntime::new(self),
                _retained: None,
            });
            slot.realized = Some((node, StretchAxis::Both));
            return Ok(());
        }
        Err(self)
    }
}

pub struct HostedRuntime {
    pub content: Rc<dyn HostedContent>,
    #[cfg_attr(hydrolysis_hwui, expect(dead_code))]
    pub hosted: cherenkov::Hosted<cherenkov_gpu::Gpu>,
    pub focused: Computed<bool>,
    pub occlusion: HostedOcclusion,
    pub binding: RefCell<Option<(cherenkov::LayerId, kurbo::Size)>>,
    #[cfg(all(target_os = "macos", feature = "accessibility"))]
    pub(crate) accessibility_registration:
        RefCell<Option<crate::renderer::accessibility::HostedAccessibilityRegistration>>,
}

impl fmt::Debug for HostedRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostedRuntime")
            .field("binding", &self.binding.borrow())
            .finish_non_exhaustive()
    }
}

impl HostedRuntime {
    pub fn new(view: HostedView) -> Rc<Self> {
        let occlusion = HostedOcclusion::default();
        let object = view.content.mount(occlusion.clone());
        #[cfg(all(target_os = "macos", feature = "accessibility"))]
        let accessibility_registration = RefCell::new(Some(
            crate::renderer::accessibility::HostedAccessibilityRegistration::register(
                &view.content,
            ),
        ));
        Rc::new(Self {
            focused: view.content.focused(),
            content: view.content,
            hosted: cherenkov::Hosted::new(object),
            occlusion,
            binding: RefCell::new(None),
            #[cfg(all(target_os = "macos", feature = "accessibility"))]
            accessibility_registration,
        })
    }
}
