//! Hydrolysis's [`NativeBackend`]: each payload's retained node, built by
//! the method `View::dispatch` reaches.

use core::marker::PhantomData;

use waterui_animation::animation::FrameRateVote;
use waterui_controls::sheet::Sheet;

#[cfg(waterui_feature = "dialog")]
use crate::theme::DialogLook;
use crate::theme::SheetLook;

#[cfg(waterui_feature = "navigation")]
use waterui_backend_core::navigation::ResolvedNavigationView;
use waterui_backend_core::{
    ChildView, NativeBackend, NativeBackendFamily, Realize, mark_reached, report_unprovided,
};
#[cfg(any(
    waterui_feature = "calendar",
    waterui_feature = "multi-date-picker",
    feature = "menu",
    hydrolysis_video_plane
))]
use waterui_core::backend::ChildSlot;
use waterui_core::backend::ErasedPayload;
#[cfg(waterui_feature = "navigation")]
use waterui_core::backend::MapSlots;
#[cfg(any(
    feature = "menu",
    hydrolysis_video_plane,
    all(target_vendor = "apple", hydrolysis_cherenkov)
))]
use waterui_core::backend::cast;
use waterui_core::metadata::MetadataKey;
use waterui_core::{NativeView, View};
#[cfg(waterui_feature = "gpu")]
use waterui_graphics::backend::GpuContentLeaf;

#[allow(clippy::wildcard_imports)]
use super::*;

/// Why a GPU leaf is not drawn in a build without the GPU painter.
#[cfg(all(waterui_feature = "gpu", not(hydrolysis_gpu)))]
const NO_GPU_PAINTER: &str =
    "this Hydrolysis build has no GPU painter: it was built without the `gpu` feature";

/// Builds retained nodes into one renderer.
pub struct HydroBackend<'r, E: crate::text::TextEngine> {
    renderer: &'r mut SemanticCore<E>,
}

impl<'r, E: crate::text::TextEngine> HydroBackend<'r, E> {
    pub(in crate::renderer::tree) const fn new(renderer: &'r mut SemanticCore<E>) -> Self {
        Self { renderer }
    }

    /// Builds `view` into a node.
    pub(in crate::renderer::tree) fn build(
        &mut self,
        view: impl View,
        env: &Environment,
    ) -> RenderNode<E> {
        self.renderer.state.counters.semantic_builds += 1;
        Realize::child(self, view, env, ())
    }

    /// Builds a payload's child view into a node, counted like [`build`](Self::build).
    pub(in crate::renderer::tree) fn build_child<C: ChildView<Self>>(
        &mut self,
        child: C,
        env: &Environment,
    ) -> RenderNode<E> {
        self.renderer.state.counters.semantic_builds += 1;
        child.realize(self, env, ())
    }

    /// An accessibility wrapper: its content builds under `scoped`, the
    /// environment the wrapper's value installs, held by an `Env` node so
    /// emission reads it every flush and the content stays live.
    fn accessibility_scope(&mut self, content: HeldChild<E>, scoped: Environment) -> RenderNode<E> {
        self.env_scope(content, scoped)
    }

    pub(in crate::renderer::tree) fn env_scope(
        &mut self,
        content: HeldChild<E>,
        scoped: Environment,
    ) -> RenderNode<E> {
        let child = RenderNode::build_slot(content, &scoped, self.renderer);
        RenderNode::Env(Box::new(EnvNode {
            core: self.renderer.new_core(),
            env: scoped,
            child,
        }))
    }

    #[cfg(any(waterui_feature = "calendar", waterui_feature = "multi-date-picker"))]
    fn build_vertical_pair<C: ChildView<Self>>(
        &mut self,
        label: &waterui_controls::label::ControlLabel<C>,
        body: impl View,
        env: &Environment,
    ) -> RenderNode<E> {
        let mut child_env = env.clone();
        child_env.insert(waterui_layout::stack::Axis::Vertical);
        let container = waterui_layout::container::FixedContainer::new(
            waterui_layout::stack::VStackLayout::default(),
            vec![label.build().into_child(), HeldChild::from_view(body)],
        );
        let node = self.fixed_container(container, &child_env, ());
        RenderNode::Env(Box::new(EnvNode {
            core: self.renderer.new_core(),
            env: child_env,
            child: node,
        }))
    }

    /// A payload this build cannot realize: reported, then an empty node.
    fn unrealized(&self, payload: &str, env: &Environment) -> RenderNode<E> {
        report_unprovided("Hydrolysis", payload);
        RenderNode::build_empty(self.renderer, env)
    }
}

// Accessibility metadata are environment-scoping wrappers, so the tree
// models them as an `Env` node carrying the extended environment — the Text
// node and a11y emission read these from env every flush, and the wrapped
// (possibly reactive) content stays live instead of freezing in `Captured`.
// The *naming* wrappers additionally carry a scope identity, so a container
// that no control spoke for can emit the node naming itself. Accessibility
// state is stored as a *live* `AccessibilityStateSignal` (a static state
// becomes a constant signal), resolved at flush time; only the static state
// bakes a subtree-suppressing `AccessibilityHidden`.
macro_rules! accessibility_scopes {
    ($( $method:ident: $ty:ty => $install:expr; )+) => {
        $(
            fn $method<C: ChildView<Self>>(&mut self, metadata: Metadata<$ty, C>, env: &Environment, (): ()) -> RenderNode<E> {
                mark_reached!(stringify!($method));
                let install: fn(&Environment, &$ty) -> Environment = $install;
                let scoped = install(env, &metadata.value);
                self.accessibility_scope(metadata.content.into_child(), scoped)
            }
        )+
    };
}

/// Wraps a held child view in an environment scope overriding `Foreground` to `color`.
pub fn held_with_foreground<E: crate::text::TextEngine>(
    content: HeldChild<E>,
    color: waterui_graphics::Color,
) -> HeldChild<E> {
    HeldChild::from_fn(move |backend, env, ()| {
        let mut scoped = env.clone();
        waterui_core::plugin::Plugin::install(
            waterui_controls::theme::ForegroundOverride::new(color),
            &mut scoped,
        );
        backend.env_scope(content, scoped)
    })
}

/// [`HydroBackend`] with its renderer borrow left open.
pub struct HydroFamily<E>(PhantomData<E>);

impl<E: crate::text::TextEngine> NativeBackendFamily for HydroFamily<E> {
    type Output = RenderNode<E>;
    type Ctx = ();
    type Backend<'a> = HydroBackend<'a, E>;

    fn reborrow<'r>(backend: &'r mut HydroBackend<'_, E>) -> HydroBackend<'r, E> {
        HydroBackend::new(backend.renderer)
    }
}

impl<E: crate::text::TextEngine> NativeBackend for HydroBackend<'_, E> {
    type Output = RenderNode<E>;
    type Ctx = ();
    type Family = HydroFamily<E>;
    #[cfg(waterui_feature = "webview")]
    type WebViewController = crate::widgets::platform::webview::SelectedWebViewController;
    #[cfg(waterui_feature = "capture")]
    type Offscreen = crate::view_renderer::HydrolysisOffscreenRenderer;

    fn with_family<R>(&mut self, f: impl for<'a> FnOnce(&mut HydroBackend<'a, E>) -> R) -> R {
        f(self)
    }

    #[cfg(waterui_feature = "webview")]
    fn web_view_controller(&self) -> Self::WebViewController {
        #[cfg(hydrolysis_macos_system_webview)]
        {
            crate::widgets::platform::webview::MacSystemWebViewController
        }
        #[cfg(hydrolysis_android_system_webview)]
        {
            self.renderer.android_webview_controller()
        }
        #[cfg(hydrolysis_web_system_webview)]
        {
            crate::widgets::platform::webview::WebSystemWebViewController
        }
        #[cfg(hydrolysis_cef_webview)]
        {
            waterui_browser_cef::webview_controller()
        }
        #[cfg(hydrolysis_wpe_webview)]
        {
            waterui_browser_wpe::webview_controller()
        }
        #[cfg(not(any(
            hydrolysis_macos_system_webview,
            hydrolysis_android_system_webview,
            hydrolysis_web_system_webview,
            hydrolysis_cef_webview,
            hydrolysis_wpe_webview,
        )))]
        {
            waterui_backend_core::webview::UnavailableWebViewController
        }
    }

    #[cfg(waterui_feature = "capture")]
    fn offscreen(&self, _env: &Environment) -> Self::Offscreen {
        self.renderer.offscreen_renderer()
    }

    accessibility_scope_table!(accessibility_scopes);

    // `Native<()>` carries no data.
    fn empty(&mut self, (): (), env: &Environment, (): ()) -> RenderNode<E> {
        mark_reached!("empty");
        RenderNode::build_empty(self.renderer, env)
    }

    /// Builds the [`RenderNode::Container`] for a fixed container. A
    /// `BackgroundLayout` container's slot 0 is the background the §7.1 fill
    /// rule extends: its fill is wrapped in [`RenderNode::Fill`], the type
    /// §7.1's paint extension records on. The identification happens here,
    /// while the layout type is still concrete; a declaration wrapping the
    /// fill (`.ignore_safe_area` on the fill itself) stops the predicate, so
    /// it replaces the default rather than stacking with it.
    fn fixed_container<C: ChildView<Self>>(
        &mut self,
        native: waterui_layout::container::FixedContainer<Vec<C>>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("fixed_container");
        let background_slot = native.background_slot();
        let (layout, children) = native.into_inner();
        let core = self.renderer.new_core();
        let (layout_dirty, invalidate) = layout_invalidation(&core.cell);
        let guards = layout.watch_invalidation(invalidate);
        #[cfg(feature = "accessibility")]
        let accessibility_child_env = accessibility_container_child_environment(env);
        #[cfg(feature = "accessibility")]
        let child_env = accessibility_child_env.as_ref().unwrap_or(env);
        #[cfg(not(feature = "accessibility"))]
        let child_env = env;
        let children: Vec<RenderNode<E>> = children
            .into_iter()
            .enumerate()
            .map(|(index, child)| {
                let node = self.build_child(child, child_env);
                if Some(index) == background_slot && is_background_fill_leaf(&node) {
                    RenderNode::Fill(Box::new(FillNode::new(node, self.renderer.new_core())))
                } else {
                    node
                }
            })
            .collect();
        RenderNode::Container(Box::new(ContainerNode {
            memo_slots: RefCell::default(),
            accessibility_identity: Rc::new(()),
            core,
            layout,
            children,
            #[cfg(feature = "accessibility")]
            accessibility_child_env,
            placed: Vec::new(),
            geometry: None,
            layout_dirty,
            _guards: guards,
        }))
    }

    // GPU/effect leaves each own their effect runtime directly (textures,
    // setup state, redraw handle), so a reactive swap renders the new content
    // and a per-frame re-flush re-binds the *same* runtime.
    #[cfg(waterui_feature = "gpu")]
    fn gpu(&mut self, native: GpuContentLeaf, env: &Environment, (): ()) -> RenderNode<E> {
        mark_reached!("gpu");
        #[cfg(hydrolysis_gpu)]
        return RenderNode::build_gpu_content(native, self.renderer, env);
        #[cfg(not(hydrolysis_gpu))]
        {
            drop(native);
            unsupported_gpu_device_view("GpuView", NO_GPU_PAINTER);
            RenderNode::build_empty(self.renderer, env)
        }
    }

    #[cfg(waterui_feature = "gpu")]
    fn external_frame(
        &mut self,
        native: waterui_graphics::gpu::external::ExternalFrameView,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("external_frame");
        #[cfg(hydrolysis_gpu)]
        return RenderNode::build_external_frame(native, self.renderer, env);
        #[cfg(not(hydrolysis_gpu))]
        {
            drop(native);
            unsupported_gpu_device_view("ExternalFrameView", NO_GPU_PAINTER);
            RenderNode::build_empty(self.renderer, env)
        }
    }

    #[cfg(waterui_feature = "camera")]
    fn camera_preview(
        &mut self,
        native: waterui_backend_core::media::camera::CameraPreviewConfig,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("camera_preview");
        let renderer = &mut *self.renderer;
        RenderNode::build_camera_preview(native, env, renderer)
    }

    // Video is the page's `<video>` element on the web and the GPU player
    // (`video-gpu`) elsewhere; a build with neither draws no video.
    #[cfg(waterui_feature = "video")]
    fn video(
        &mut self,
        native: waterui_backend_core::video::video::NativeVideoConfig,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("video");
        #[cfg(hydrolysis_web_video)]
        {
            self.build(crate::widgets::platform::video::video(native, env), env)
        }
        #[cfg(hydrolysis_gpu_video)]
        {
            self.build(waterui_video_gpu::video(env, native), env)
        }
        #[cfg(not(any(hydrolysis_web_video, hydrolysis_gpu_video)))]
        {
            let _ = native;
            self.unrealized("a `Video` in a build with no video realization", env)
        }
    }

    #[cfg(waterui_feature = "video")]
    fn video_player(
        &mut self,
        native: waterui_backend_core::video::video::NativeVideoPlayerConfig,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("video_player");
        #[cfg(hydrolysis_web_video)]
        {
            self.build(
                crate::widgets::platform::video::video_player(native, env),
                env,
            )
        }
        #[cfg(hydrolysis_gpu_video)]
        {
            self.build(waterui_video_gpu::video_player(env, native), env)
        }
        #[cfg(not(any(hydrolysis_web_video, hydrolysis_gpu_video)))]
        {
            let _ = native;
            self.unrealized("a `VideoPlayer` in a build with no video realization", env)
        }
    }

    // This backend bridges no platform map: the GPU map (`map-gpu`) draws
    // it, and a build without one draws no map.
    #[cfg(waterui_feature = "map")]
    fn map(
        &mut self,
        native: waterui_backend_core::map::MapConfig,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("map");
        #[cfg(feature = "map-gpu")]
        {
            self.build(waterui_map_gpu::map(env, native), env)
        }
        #[cfg(not(feature = "map-gpu"))]
        {
            let _ = native;
            unsupported_map();
            RenderNode::build_empty(self.renderer, env)
        }
    }

    #[cfg(waterui_feature = "webview")]
    fn web_view(
        &mut self,
        native: waterui_backend_core::webview::WebViewOpen,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("web_view");
        let controller = self.web_view_controller();
        #[cfg(hydrolysis_cef_webview)]
        {
            let Some((opened, guard)) = crate::widgets::platform::webview::open_webview_with_ledger(
                native,
                &controller,
                env,
            ) else {
                return RenderNode::build_empty(self.renderer, env);
            };
            self.build(
                waterui_core::Metadata::new(
                    waterui_browser_cef::webview(opened, env),
                    waterui_core::Retain::new(guard),
                ),
                env,
            )
        }
        #[cfg(hydrolysis_wpe_webview)]
        {
            let Some((opened, guard)) = crate::widgets::platform::webview::open_webview_with_ledger(
                native,
                &controller,
                env,
            ) else {
                return RenderNode::build_empty(self.renderer, env);
            };
            self.build(
                waterui_core::Metadata::new(
                    waterui_browser_wpe::webview(opened, env),
                    waterui_core::Retain::new(guard),
                ),
                env,
            )
        }
        #[cfg(not(any(hydrolysis_cef_webview, hydrolysis_wpe_webview)))]
        {
            let _ = controller;
            RenderNode::build_webview(native, env, self.renderer)
        }
    }

    fn color(
        &mut self,
        native: waterui_graphics::Color,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("color");
        let renderer = &mut *self.renderer;
        RenderNode::Color(ColorNode {
            bounds: nami::Binding::container(kurbo::Rect::ZERO),
            core: renderer.new_core(),
            color: native.resolve(env),
        })
    }

    #[cfg(waterui_feature = "highlight")]
    fn code(
        &mut self,
        native: waterui_text::code::CodeConfig,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("code");
        RenderNode::build_code(native, env, self.renderer)
    }

    fn text(
        &mut self,
        native: waterui_text::TextConfig,
        _env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("text");
        let renderer = &mut *self.renderer;
        let (content, alignment, line_limit, selectable) = native.into_parts();
        let core = renderer.new_core();
        let (layout_dirty, invalidate) = layout_invalidation(&core.cell);
        let guards = [
            content.watch({
                let invalidate = Rc::clone(&invalidate);
                move |_| invalidate()
            }),
            alignment.watch({
                let invalidate = Rc::clone(&invalidate);
                move |_| invalidate()
            }),
            line_limit.watch(move |_| invalidate()),
        ];
        RenderNode::Text(Box::new(TextNode {
            memo_gate: Cell::default(),
            memo_slots: RefCell::default(),
            accessibility_identity: Rc::new(()),
            core,
            content,
            alignment,
            line_limit,
            selectable,
            selection_slot: Rc::new(RefCell::new(crate::renderer::TextSelectionSlot::default())),
            layout_dirty,
            geometry: None,
            _guards: guards,
            tap_span_targets: RefCell::new(Vec::new()),
        }))
    }

    fn lazy_container<C: ChildView<Self>>(
        &mut self,
        native: waterui_layout::container::LazyContainer<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("lazy_container");
        let renderer = &mut *self.renderer;
        let direction = native.direction();
        let virtualize_axes = native.virtualize_axes();
        let scroll_collection = native.scroll_collection();
        let (layout, children) = native.into_inner();
        // A function pointer, so the mapped collection does not borrow
        // this backend.
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        let children = children.map_views(into_child);
        // The collection's own layout inputs (stack spacing, absolute
        // pins, …) are signals too: subscribe them through
        // `watch_invalidation` like a FixedContainer's, so a change
        // marks the owning node layout-dirty. Which node that is —
        // collection or lazy stack — is decided after the watch
        // installs, so the guard marks through a shared target the
        // built node fills in.
        let layout_mark = Rc::new(RefCell::new(Weak::<NodeCell<E>>::new()));
        let layout_guards = {
            let layout_mark = Rc::clone(&layout_mark);
            layout.watch_invalidation(Rc::new(move || {
                if let Some(cell) = layout_mark.borrow().upgrade() {
                    cell.mark_layout();
                }
            }))
        };
        // A viewport-virtualizable stack or grid layout becomes a virtualized
        // LazyStack/LazyGrid node only when virtualization is enabled along its
        // axis; otherwise it becomes an eager retained CollectionNode.
        if let Some(config) = lazy_container_config(layout.as_ref(), virtualize_axes, direction) {
            return RenderNode::build_lazy_stack(
                config,
                &children,
                scroll_collection,
                env,
                renderer,
                layout_guards,
                &layout_mark,
            );
        }
        // A non-virtualizable layout (AbsoluteLayout/ZStack overlay): a
        // retained reactive collection that reconciles membership by id
        // (recursing into each item, so inner CanvasView/Dynamic reach
        // their dedicated nodes).
        RenderNode::build_collection(
            layout,
            &children,
            scroll_collection,
            env,
            renderer,
            layout_guards,
            &layout_mark,
        )
    }

    fn opacity<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::filter::Opacity, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("opacity");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::Opacity(Box::new(OpacityNode::new(&value, renderer, |renderer| {
            RenderNode::build_slot(content, env, renderer)
        })))
    }

    fn scale<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::style::Scale, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("scale");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::Scale(Box::new(ScaleNode::new(&value, renderer, |renderer| {
            RenderNode::build_slot(content, env, renderer)
        })))
    }

    fn rotation<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::style::Rotation, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("rotation");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::Rotation(Box::new(RotationNode::new(&value, renderer, |renderer| {
            RenderNode::build_slot(content, env, renderer)
        })))
    }

    fn offset<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::style::Offset, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("offset");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::Offset(Box::new(OffsetNode::new(&value, renderer, |renderer| {
            RenderNode::build_slot(content, env, renderer)
        })))
    }

    fn environment<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<Environment, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("environment");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        // The snapshot replaces the environment wholesale, so the
        // accessibility naming scope this build installed above it has
        // to be carried across or the name is lost — see
        // `restore_a11y_naming_scope` — and so do the defaults an enclosing
        // scope gives its whole subtree.
        let scoped_env = apply_snapshot_defaults(env, restore_a11y_naming_scope::<E>(env, value));
        // Carry the scoped environment in the node (not flattened away), so
        // it is also the env used at flush/measure/layout — text shaping and
        // a11y read env every frame.
        let child = RenderNode::build_slot(content, &scoped_env, renderer);
        RenderNode::Env(Box::new(EnvNode {
            core: renderer.new_core(),
            env: scoped_env,
            child,
        }))
    }

    fn retain<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_core::metadata::Retain, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("retain");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, mut value } = metadata;
        let child = RenderNode::build_slot(content, env, renderer);
        // A `Retain::resolved` value is built from the environment
        // its content's modifier chain resolves in, as a handler's is.
        value.resolve(RenderNode::resolved_handler_env(&child, env));
        RenderNode::Retain(Box::new(RetainNode {
            core: renderer.new_core(),
            _retain: value,
            child,
            #[cfg(hydrolysis_video_plane)]
            plane: None,
        }))
    }

    // A `.transition(...)` declaration: a transparent node the structural
    // site that swaps this content claims from the built instance. One
    // placed directly over a conditional is that `Dynamic` host's own.
    fn transition<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_structural_transition::TransitionSpec, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("transition");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        let node = RenderNode::build_wrapper(
            WrapperEffect::Transition(super::transition::TransitionDeclaration::new(value)),
            content,
            env,
            renderer,
        );
        if let RenderNode::Wrapper(wrapper) = &node
            && let WrapperEffect::Transition(declaration) = &wrapper.effect
        {
            super::transition::adopt_by_dynamic(&wrapper.child, declaration);
        }
        node
    }

    // `.selected(...)` is strict `Metadata<Selected>` — it scopes into the
    // environment like the a11y metadata above: the outermost interactive
    // control binding under it claims it (`claim_selected`), and the
    // control's `SELECTED` flag and a11y selected state read it.
    fn selected<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::interaction::Selected, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("selected");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        let scoped = a11y_scoped_env(env, &value);
        let child = RenderNode::build_slot(content, &scoped, renderer);
        RenderNode::Env(Box::new(EnvNode {
            core: renderer.new_core(),
            env: scoped,
            child,
        }))
    }

    // Passthrough metadata: the dispatch handlers discard the value and just
    // render the content (no-ops in Hydrolysis), so the tree unwraps them to
    // the content directly — fully transparent, keeping reactive descendants live.
    fn secure<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_controls::secure::Secure, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("secure");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        RenderNode::build_slot(metadata.content, env, renderer)
    }

    // Dynamic-range metadata used to scope a preference read by the retired
    // GPU-surface path; Cherenkov's engine owns headroom per surface, so
    // it passes through to the content like `Secure` above.
    fn dynamic_range<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_controls::secure::DynamicRangeMetadata, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("dynamic_range");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        RenderNode::build_slot(metadata.content, env, renderer)
    }

    fn ignore_safe_area<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_layout::safe_area::IgnoreSafeArea, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("ignore_safe_area");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(WrapperEffect::IgnoreSafeArea(value), content, env, renderer)
    }

    // The link hint tells a native list to draw its destination-following
    // affordance. Hydrolysis's list rows draw none, so the hint has
    // nothing to drive here.
    #[cfg(waterui_feature = "navigation")]
    fn navigation_link_hint<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_backend_core::navigation::NavigationLinkHint, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("navigation_link_hint");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        RenderNode::build_slot(metadata.content, env, renderer)
    }

    #[cfg(waterui_feature = "navigation")]
    fn navigation_transition_source<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_backend_core::navigation::NavigationTransitionSource, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("navigation_transition_source");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(
            WrapperEffect::NavigationTransitionSource(value.id()),
            content,
            env,
            renderer,
        )
    }

    #[cfg(waterui_feature = "navigation")]
    fn navigation_transition_destination<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_backend_core::navigation::NavigationTransitionDestination, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("navigation_transition_destination");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(
            WrapperEffect::NavigationTransitionDestination(value.id()),
            content,
            env,
            renderer,
        )
    }

    fn material_background<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::background::MaterialBackground, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("material_background");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata {
            content,
            value: MaterialBackground(material),
        } = metadata;
        let Some(level) = crate::renderer::material::WithinWindowLevel::of(material) else {
            return RenderNode::build_slot(content, env, renderer);
        };
        RenderNode::build_wrapper(WrapperEffect::Material(level), content, env, renderer)
    }

    fn glass_background<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::background::GlassBackground, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("glass_background");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata {
            content,
            value: GlassBackground(glass),
        } = metadata;
        RenderNode::build_wrapper(
            WrapperEffect::Glass(crate::renderer::glass::GlassEffect::new(glass)),
            content,
            env,
            renderer,
        )
    }

    fn material_group<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::background::MaterialGroup, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("material_group");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        RenderNode::build_wrapper(
            WrapperEffect::MaterialGroup,
            metadata.content,
            env,
            renderer,
        )
    }

    fn floating<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::floating::Floating, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use crate::renderer::floating::FloatingEffect;
        use crate::theme::{FloatingOverride, FloatingScope};
        use nami::binding;
        use waterui_interaction::interaction::{InteractionReport, InteractionState};

        mark_reached!("floating");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let override_surface = env.get::<FloatingOverride>().cloned();
        let reported_state = binding(InteractionState::empty());
        let mut child_env = env.clone();
        child_env.remove::<FloatingOverride>();
        let child_env = child_env
            .extending(FloatingScope::new(override_surface.clone()))
            .extending(InteractionReport(reported_state.clone()));
        RenderNode::build_wrapper(
            WrapperEffect::Floating(FloatingEffect::new(override_surface, reported_state)),
            metadata.content,
            &child_env,
            renderer,
        )
    }

    // Transparent metadata wrappers: each applies its visual/interaction
    // effect every flush and recurses into the child node, so reactive
    // descendants reach their dedicated nodes (instead of freezing inside a
    // one-shot `Captured`). The effect is shared with the dispatch path via
    // the `apply_*` helpers in `metadata.rs`.
    fn clip_shape<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::ClipShape, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("clip_shape");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(WrapperEffect::Clip(value), content, env, renderer)
    }

    fn mask<S: ChildView<Self>, C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::Mask<S>, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("mask");
        let Metadata { content, value } = metadata;
        let content = C::into_child(content);
        let mask_child = S::into_child(value.into_mask());
        let renderer = &mut *self.renderer;
        let mask_node = RenderNode::build_held(mask_child, env, renderer);
        RenderNode::build_wrapper(
            WrapperEffect::Mask(Box::new(MaskEffect {
                mask: mask_node,
                mask_frame: Cell::new(kurbo::Rect::ZERO),
            })),
            content,
            env,
            renderer,
        )
    }

    fn border<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::border::Border, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("border");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(WrapperEffect::Border(value), content, env, renderer)
    }

    fn shadow<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_shape::style::Shadow, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("shadow");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(WrapperEffect::Shadow(value), content, env, renderer)
    }

    fn anchored_overlay<S: ChildView<Self>, C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<AnchoredOverlay<S>, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("anchored_overlay");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        let dismiss = value.dismiss_handle();
        let AnchoredOverlay {
            content: overlay_builder,
            is_presented,
            placed_edge,
            placement,
            dismissal,
        } = value;
        RenderNode::build_wrapper(
            WrapperEffect::AnchoredOverlay(AnchoredOverlayEffect {
                builder: Rc::new(move || S::into_child(overlay_builder.build())),
                presentations: Rc::default(),
                is_presented,
                placed_edge,
                placement,
                dismissal,
                dismiss,
                cached_env: RefCell::new(None),
                marker: Rc::new(()),
            }),
            content,
            env,
            renderer,
        )
    }

    fn sheet<S: ChildView<Self>, C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<Sheet<S>, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("sheet");
        let Metadata { content, value } = metadata;
        let content = content.into_child();
        let value = value.map_slots(S::into_child);
        let renderer = &mut *self.renderer;
        let sheet_for_builder = value.clone();
        let build_layer: Rc<dyn Fn(SheetLook) -> RetainedSubview<E>> =
            Rc::new(move |look| RetainedSubview::new(sheet_modal_layer(&sheet_for_builder, look)));
        RenderNode::build_wrapper(
            WrapperEffect::Sheet(SheetEffect {
                content: Rc::new(RefCell::new(None)),
                build_layer,
                sheet: value,
                marker: Rc::new(()),
            }),
            content,
            env,
            renderer,
        )
    }

    #[cfg(waterui_feature = "dialog")]
    fn dialog<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_controls::dialog::Dialog, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("dialog");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        let dialog_for_builder = value.clone();
        let build_layer: Rc<dyn Fn(DialogLook) -> RetainedSubview<E>> = Rc::new(move |look| {
            RetainedSubview::new(dialog_modal_layer(&dialog_for_builder, look))
        });
        RenderNode::build_wrapper(
            WrapperEffect::Dialog(DialogEffect {
                content: Rc::new(RefCell::new(None)),
                build_layer,
                dialog: value,
                marker: Rc::new(()),
            }),
            content,
            env,
            renderer,
        )
    }

    #[cfg(waterui_feature = "snackbar")]
    fn snackbar_host<S: ChildView<Self>, C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_controls::snackbar::SnackbarHostConfig<S>, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("snackbar_host");
        let Metadata { content, value } = metadata;
        let content = content.into_child();
        let value = value.map_slots(S::into_child);
        let effect = crate::widgets::layout::snackbar::SnackbarHostEffect::new(value);
        RenderNode::build_wrapper(
            WrapperEffect::SnackbarHost(effect),
            content,
            env,
            self.renderer,
        )
    }

    fn layout_priority<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_core::layout::LayoutPriority, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("layout_priority");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(WrapperEffect::LayoutPriority(value), content, env, renderer)
    }

    fn report_size<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_layout::report_size::ReportSize, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("report_size");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(WrapperEffect::ReportSize(value), content, env, renderer)
    }

    fn cursor<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::cursor::Cursor, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("cursor");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(WrapperEffect::Cursor(value), content, env, renderer)
    }

    fn tooltip<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_controls::tooltip::Tooltip, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("tooltip");
        let Metadata { content, value } = metadata.map_content(C::into_child);
        crate::widgets::layout::tooltip::build_tooltip_node(value, content, env, self.renderer)
    }

    fn draggable<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::drag_drop::Draggable, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("draggable");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(
            WrapperEffect::Draggable(Rc::new(value)),
            content,
            env,
            renderer,
        )
    }

    fn drop_destination<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::drag_drop::DropDestination, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("drop_destination");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(
            WrapperEffect::DropDestination(DropDestinationHandles::from_destination(value)),
            content,
            env,
            renderer,
        )
    }

    #[cfg(waterui_feature = "menu")]
    fn resolved_context_menu<S: ChildView<Self>, C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_controls::context_menu::ResolvedContextMenu<S>, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("resolved_context_menu");
        let content = metadata.content.into_child();
        let renderer = &mut *self.renderer;
        let ResolvedContextMenu {
            items,
            preview,
            accessory,
            dismiss_requests,
        } = metadata.value.map_slots(S::into_child);
        RenderNode::build_wrapper(
            WrapperEffect::ContextMenu(ContextMenuEffect {
                items,
                dismiss_requests,
                preview: Rc::new(RefCell::new(preview.map(RetainedSubview::held))),
                accessory: Rc::new(RefCell::new(accessory.map(RetainedSubview::held))),
                present: HydrolysisRenderer::<E>::show_context_menu,
            }),
            content,
            env,
            renderer,
        )
    }

    fn hittable<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::interaction::Hittable, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("hittable");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(WrapperEffect::Hittable(value), content, env, renderer)
    }

    fn window_drag_region<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::interaction::WindowDragRegion, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("window_drag_region");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        RenderNode::build_wrapper(
            WrapperEffect::WindowDragRegion,
            metadata.content,
            env,
            renderer,
        )
    }

    fn on_event<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::event::OnEvent, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("on_event");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(
            WrapperEffect::OnEvent(Rc::new(RefCell::new(value))),
            content,
            env,
            renderer,
        )
    }

    fn on_key_press<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::key::OnKeyPress, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("on_key_press");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(
            WrapperEffect::OnKeyPress(Rc::new(RefCell::new(value))),
            content,
            env,
            renderer,
        )
    }

    fn gesture_observer<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::gesture::GestureObserver, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("gesture_observer");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        let (gesture, action) = value.into_parts();
        let child = RenderNode::build_slot(content, env, renderer);
        let effect = GestureObserverEffect {
            gesture,
            action: Rc::new(RefCell::new(action)),
            gesture_group_identity: child.gesture_group_identity(),
            gesture_target: Cell::new(None),
            chrome: RefCell::new(None),
            chrome_state: nami::Binding::container(
                waterui_interaction::interaction::InteractionState::empty(),
            ),
        };
        RenderNode::wrap(WrapperEffect::GestureObserver(effect), child, env, renderer)
    }

    fn focused<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::focus::Focused, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("focused");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(WrapperEffect::Focused(value), content, env, renderer)
    }

    fn on_animation_frame<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_backend_core::animation_frame::OnAnimationFrame, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("on_animation_frame");
        let Metadata { content, value } = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let observer = renderer.mount_animation_observer(value);
        RenderNode::build_wrapper(
            WrapperEffect::AnimationFrame(observer),
            content,
            env,
            renderer,
        )
    }

    fn frame_rate<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<FrameRateVote, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("frame_rate");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_wrapper(WrapperEffect::FrameRate(value), content, env, renderer)
    }

    fn lifecycle_hook<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::event::LifeCycleHook, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("lifecycle_hook");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_lifecycle(value, content, env, renderer)
    }

    fn task_hook<C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<waterui_interaction::event::TaskHook, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("task_hook");
        let metadata = metadata.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        let Metadata { content, value } = metadata;
        RenderNode::build_task(value, content, env, renderer)
    }

    fn scroll<C: ChildView<Self>>(
        &mut self,
        native: waterui_layout::scroll::ScrollView<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("scroll");
        let (axis, content, controller, offset) = native.into_inner().into_parts();
        let core = self.renderer.new_core();
        let child = self.build_child(content, env);
        // A scroll surface owns §7.1 for its subtree: the layout
        // pass hands the surface its facts and the child lays out
        // with no safe-area context — the surface insets and
        // scrolls its own content instead.
        RenderNode::Scroll(Box::new(ScrollNode {
            memo_slots: RefCell::default(),
            accessibility_identity: Rc::new(()),
            core,
            axis,
            child,
            controller,
            pending_scroll: RefCell::new(None),
            offset,
            applied_scroll_generation: Cell::new(0),
            handle: RefCell::new(None),
            content_size: Size::zero(),
            viewport: Size::zero(),
            non_scrolling_minimum: Cell::new(None),
            env: env.clone(),
            surface: std::rc::Rc::default(),
        }))
    }

    fn pager<C: ChildView<Self>>(
        &mut self,
        native: waterui_layout::pager::PagerConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("pager");
        let renderer = &mut *self.renderer;
        RenderNode::build_pager(native.map_slots(C::into_child), env, renderer)
    }

    fn resizable_split<C: ChildView<Self>>(
        &mut self,
        native: waterui_layout::resizable_split::ResizableSplitConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("resizable_split");
        let renderer = &mut *self.renderer;
        RenderNode::build_resizable_split(native.map_slots(C::into_child), env, renderer)
    }

    #[cfg(waterui_feature = "canvas")]
    fn canvas(
        &mut self,
        native: waterui_graphics::backend::CanvasView,
        _env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("canvas");
        RenderNode::build_canvas_node(native, self.renderer)
    }

    #[cfg(any(waterui_feature = "gpu", waterui_feature = "cpu"))]
    fn shader_paint(
        &mut self,
        native: waterui_graphics::ShaderPaintView,
        _env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("shader_paint");
        RenderNode::build_shader_paint_node(
            waterui_graphics::backend::ShaderPaintScene::new(native),
            self.renderer,
        )
    }

    #[cfg(waterui_feature = "effects")]
    fn filtered<C: ChildView<Self>>(
        &mut self,
        native: waterui_graphics::backend::FilteredView<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("filtered");
        let filtered = native.map_content(C::into_child);
        let renderer = &mut *self.renderer;
        RenderNode::build_filtered(filtered, env, renderer)
    }

    fn dynamic<C: ChildView<Self>>(
        &mut self,
        native: waterui_core::Dynamic<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("dynamic");
        let renderer = &mut *self.renderer;
        RenderNode::build_dynamic_host(native, C::into_child, env, renderer)
    }

    // A native widget leaf: build a `Widget` node that re-renders it every flush
    // from a retained, signal-holding config (action retained behind `Rc`), so
    // its handler re-reads live signals — reactive labels/values stay live
    // instead of freezing in a one-shot `Captured` bake.
    fn button<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::button::ButtonConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("button");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_button(renderer, native.map_slots(into_child), env)
    }

    #[cfg(waterui_feature = "link")]
    fn link<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::link::LinkConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("link");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_link(renderer, native.map_slots(into_child), env)
    }

    #[cfg(waterui_feature = "menu")]
    fn menu<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::menu::ResolvedMenu<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("menu");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_menu(renderer, native.map_slots(into_child), env)
    }

    #[cfg(waterui_feature = "toggle")]
    fn toggle<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::toggle::ToggleConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("toggle");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_toggle(native.map_slots(into_child), env, renderer)
    }

    #[cfg(waterui_feature = "slider")]
    fn slider<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::slider::SliderConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("slider");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_slider(native.map_slots(into_child), env, renderer)
    }

    #[cfg(waterui_feature = "stepper")]
    fn stepper<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::stepper::StepperConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("stepper");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_stepper(native.map_slots(into_child), env, renderer)
    }

    fn progress<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::progress::ProgressConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("progress");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_progress(native.map_slots(into_child), env, renderer)
    }

    // Hydrolysis realizes the calendar and the multi-date picker with
    // their grids composed from `WaterUI` views.
    #[cfg(waterui_feature = "calendar")]
    fn calendar<C: ChildView<Self>>(
        &mut self,
        native: waterui_backend_core::form::calendar::CalendarConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("calendar");
        let (label, calendar) = CalendarGrid::new(native).into_parts(env);
        self.build_vertical_pair(&label, calendar, env)
    }

    #[cfg(waterui_feature = "multi-date-picker")]
    fn multi_date_picker<C: ChildView<Self>>(
        &mut self,
        native: waterui_backend_core::form::picker::multi_date::MultiDatePickerConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("multi_date_picker");
        let (label, calendar) = MultiDatePickerGrid::new(native).into_parts(env);
        self.build_vertical_pair(&label, calendar, env)
    }

    #[cfg(waterui_feature = "date-picker")]
    fn date_picker<C: ChildView<Self>>(
        &mut self,
        native: waterui_backend_core::form::picker::date::DatePickerConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("date_picker");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_date_picker(native.map_slots(into_child), env, renderer)
    }

    #[cfg(waterui_feature = "color-picker")]
    fn color_picker<C: ChildView<Self>>(
        &mut self,
        native: waterui_backend_core::form::picker::color::ColorPickerConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("color_picker");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_color_picker(native.map_slots(into_child), env, renderer)
    }

    #[cfg(waterui_feature = "picker")]
    fn picker<C: ChildView<Self>>(
        &mut self,
        native: waterui_backend_core::form::picker::PickerConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("picker");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_picker(native.map_slots(into_child), env, renderer)
    }

    #[cfg(waterui_feature = "text-field")]
    fn text_field<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::text_field::TextFieldConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("text_field");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_text_field(native.map_slots(into_child), env, renderer)
    }

    #[cfg(waterui_feature = "secure-field")]
    fn secure_field<C: ChildView<Self>>(
        &mut self,
        native: waterui_backend_core::form::secure::SecureFieldConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("secure_field");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_secure_field(native.map_slots(into_child), env, renderer)
    }

    #[cfg(waterui_feature = "avatar")]
    fn avatar<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::avatar::AvatarConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("avatar");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_avatar(native.map_slots(into_child), env, renderer)
    }

    fn badge<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::badge::BadgeConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("badge");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_badge(native.map_slots(into_child), env, renderer)
    }

    fn card<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::card::CardConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("card");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_card(native.map_slots(into_child), env, renderer)
    }

    fn disclosure<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::disclosure::DisclosureConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("disclosure");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_disclosure(native.map_slots(into_child), env, renderer)
    }

    #[cfg(waterui_feature = "list")]
    fn list<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::list::ListConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("list");
        let renderer = &mut *self.renderer;
        // A function pointer, so the mapped rows do not borrow this backend.
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_list(native.map_slots(into_child), env, renderer)
    }

    #[cfg(waterui_feature = "list")]
    fn list_row<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::list::ListRowConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("list_row");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_list_row(native.map_slots(into_child), env, renderer)
    }

    #[cfg(waterui_feature = "table")]
    fn table<C: ChildView<Self>>(
        &mut self,
        native: waterui_controls::table::TableConfig<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        use waterui_core::backend::MapSlots as _;
        mark_reached!("table");
        let renderer = &mut *self.renderer;
        let into_child: fn(C) -> HeldChild<E> = C::into_child;
        RenderNode::build_table(renderer, native.map_slots(into_child), env)
    }

    fn gradient(
        &mut self,
        native: waterui_graphics::Gradient,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("gradient");
        let renderer = &mut *self.renderer;
        RenderNode::build_gradient(renderer, &native, env)
    }

    fn shape(
        &mut self,
        native: waterui_shape::ResolvedShape,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("shape");
        let renderer = &mut *self.renderer;
        RenderNode::build_shape(renderer, native, env)
    }

    fn stroked_shape(
        &mut self,
        native: waterui_shape::ResolvedStrokedShape,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("stroked_shape");
        let renderer = &mut *self.renderer;
        RenderNode::build_stroked_shape(renderer, native, env)
    }

    // Navigation containers (navigation view / split / stack / tabs): each is a
    // persistent `Widget` node re-rendered every flush from a retained config —
    // the navigation controller, transition slot, and tab-bar state stay live
    // and reactive route/tab selection keeps driving updates, instead of
    // freezing in a one-shot `Captured` bake.
    #[cfg(waterui_feature = "navigation")]
    fn navigation_view<C: ChildView<Self>>(
        &mut self,
        native: ResolvedNavigationView<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("navigation_view");
        let mut native = MapSlots::map_slots(native, C::into_child);
        native.resolve_native_fields(env);
        let renderer = &mut *self.renderer;
        RenderNode::build_navigation_view(native, env, renderer)
    }

    #[cfg(waterui_feature = "navigation")]
    fn navigation_split<C: ChildView<Self>>(
        &mut self,
        native: waterui_backend_core::navigation::split::NavigationSplitLayout<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("navigation_split");
        let renderer = &mut *self.renderer;
        RenderNode::build_navigation_split(native.map_slots(C::into_child), env, renderer)
    }

    #[cfg(waterui_feature = "navigation")]
    fn navigation_stack<C: ChildView<Self>>(
        &mut self,
        native: waterui_backend_core::navigation::NavigationStackLayout<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("navigation_stack");
        let renderer = &mut *self.renderer;
        RenderNode::build_navigation_stack(renderer, native.map_slot(C::into_child), env)
    }

    #[cfg(waterui_feature = "navigation")]
    fn tabs<C: ChildView<Self>>(
        &mut self,
        native: waterui_backend_core::navigation::tab::TabsLayout<C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("tabs");
        let renderer = &mut *self.renderer;
        RenderNode::build_tabs(native.map_slots(C::into_child), env, renderer)
    }

    fn spacer(
        &mut self,
        native: waterui_layout::Spacer,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("spacer");
        let renderer = &mut *self.renderer;
        RenderNode::build_spacer(renderer, native, env)
    }

    // `Divider` and `Str` are `NativeView` leaves routed directly to
    // `NativeBackend::divider` and `NativeBackend::label`, and built into
    // persistent `Widget` nodes that re-render from a retained cell each flush.
    fn divider(
        &mut self,
        native: waterui_controls::Divider,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        mark_reached!("divider");
        let renderer = &mut *self.renderer;
        RenderNode::build_divider(renderer, native, env)
    }

    fn label(&mut self, native: waterui_core::Str, env: &Environment, (): ()) -> RenderNode<E> {
        mark_reached!("label");
        if env.get::<waterui_text::TextSelectable>().is_some() {
            let config = waterui_text::Text::new(native).resolve(env);
            return self.text(config, env, ());
        }
        let renderer = &mut *self.renderer;
        RenderNode::build_str(renderer, native, env)
    }

    // Hydrolysis's own components: a platform-view embedding leaf, the hosted
    // native view, and the Android GPU video player's surface host.
    fn provided<T: NativeView + 'static>(
        &mut self,
        native: T,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        // Backend-owned leaves (`PlatformView`, `HostedView`) claim
        // `HydroProvidedSlot` inside `NativeView::realize_provided`, so only
        // constructed leaves stay reachable and `provided` / `provided_dyn`
        // carry no hardcoded downcasts for them.
        let mut slot = provided::HydroProvidedSlot::default();
        let native = match native.realize_provided(&mut slot, env) {
            Ok(()) => return provided::realize_hydro_provided_slot(self.renderer, slot, env),
            Err(native) => native,
        };
        #[cfg(all(target_vendor = "apple", hydrolysis_cherenkov))]
        let native = match cast::<T, waterui_backend_core::SfSymbol>(native) {
            Ok(symbol) => {
                mark_reached!("sf_symbol");
                return RenderNode::build_sf_symbol(symbol, env, self.renderer);
            }
            Err(native) => native,
        };
        // The GPU video player's host (owned by external `waterui-video-gpu`).
        #[cfg(hydrolysis_video_plane)]
        let native = match cast::<T, waterui_video_gpu::AndroidVideoSurfaceHost>(native) {
            Ok(host) => {
                mark_reached!("android_video_surface_host");
                let picture = crate::runner::android::video_plane::unwrap_host(host);
                return self.video_plane_host(picture.map_content(HeldChild::from_view), env);
            }
            Err(native) => native,
        };
        #[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
        if self.renderer.semantic_walk {
            let stretch = waterui_core::NativeView::stretch_axis(&native);
            let mut semantics = waterui_backend_core::ProvidedSemantics::default();
            let native = match native.realize_provided(&mut semantics, env) {
                Ok(()) => {
                    return RenderNode::build_provided_semantics(
                        self.renderer,
                        semantics,
                        stretch,
                        env,
                    );
                }
                Err(native) => native,
            };
            drop(native);
            return self.unrealized(core::any::type_name::<T>(), env);
        }
        #[cfg(hydrolysis_android_painter)]
        let native = {
            #[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
            let semantic_walk = self.renderer.semantic_walk;
            #[cfg(not(all(feature = "accessibility", hydrolysis_cherenkov)))]
            let semantic_walk = false;
            if !semantic_walk
                && let Some(bridge) = env
                    .get::<crate::runner::android::host::AndroidHostBridge>()
                    .cloned()
            {
                let core = self.renderer.new_core();
                let mut slot = android_provided_slot(&core, bridge);
                match native.realize_provided(&mut slot, env) {
                    Ok(()) => {
                        return realize_android_provided_slot(self.renderer, slot, core, env);
                    }
                    Err(native) => native,
                }
            } else {
                native
            }
        };
        drop(native);
        self.unrealized(core::any::type_name::<T>(), env)
    }

    fn provided_dyn(
        &mut self,
        mut native: ErasedPayload<'_>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        let mut slot = provided::HydroProvidedSlot::default();
        if native.realize_provided(&mut slot, env) {
            return provided::realize_hydro_provided_slot(self.renderer, slot, env);
        }
        #[cfg(all(target_vendor = "apple", hydrolysis_cherenkov))]
        if let Some(symbol) = native.take::<waterui_backend_core::SfSymbol>() {
            mark_reached!("sf_symbol");
            return RenderNode::build_sf_symbol(symbol, env, self.renderer);
        }
        #[cfg(hydrolysis_video_plane)]
        if let Some(host) = native.take::<waterui_video_gpu::AndroidVideoSurfaceHost>() {
            mark_reached!("android_video_surface_host");
            let picture = crate::runner::android::video_plane::unwrap_host(host);
            return self.video_plane_host(picture.map_content(HeldChild::from_view), env);
        }
        #[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
        if self.renderer.semantic_walk {
            let mut semantics = waterui_backend_core::ProvidedSemantics::default();
            if native.realize_provided(&mut semantics, env) {
                return RenderNode::build_provided_semantics(
                    self.renderer,
                    semantics,
                    StretchAxis::None,
                    env,
                );
            }
        }
        #[cfg(hydrolysis_android_painter)]
        {
            #[cfg(all(feature = "accessibility", hydrolysis_cherenkov))]
            let semantic_walk = self.renderer.semantic_walk;
            #[cfg(not(all(feature = "accessibility", hydrolysis_cherenkov)))]
            let semantic_walk = false;
            if !semantic_walk
                && let Some(bridge) = env
                    .get::<crate::runner::android::host::AndroidHostBridge>()
                    .cloned()
            {
                let core = self.renderer.new_core();
                let mut slot = android_provided_slot(&core, bridge);
                if native.realize_provided(&mut slot, env) {
                    return realize_android_provided_slot(self.renderer, slot, core, env);
                }
            }
        }
        self.unrealized(native.type_name(), env)
    }

    fn provided_metadata<K: MetadataKey, C: ChildView<Self>>(
        &mut self,
        metadata: Metadata<K, C>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        #[cfg(any(feature = "menu", hydrolysis_video_plane))]
        let metadata = metadata.map_content(C::into_child);
        #[cfg(feature = "menu")]
        let metadata =
            match cast::<Metadata<K, HeldChild<E>>, Metadata<PopupMenuSurface, HeldChild<E>>>(
                metadata,
            ) {
                Ok(metadata) => return self.popup_menu_surface(metadata, env),
                Err(metadata) => metadata,
            };
        // The picture of the GPU video player with the decoder plane the
        // Android backend places below it.
        #[cfg(hydrolysis_video_plane)]
        let metadata = match cast::<
            Metadata<K, HeldChild<E>>,
            Metadata<crate::runner::android::video_plane::VideoPlaneHost, HeldChild<E>>,
        >(metadata)
        {
            Ok(metadata) => return self.video_plane_host(metadata, env),
            Err(metadata) => metadata,
        };
        drop(metadata);
        self.unrealized(core::any::type_name::<K>(), env)
    }

    fn provided_metadata_dyn(
        &mut self,
        metadata: ErasedPayload<'_>,
        env: &Environment,
        (): (),
    ) -> RenderNode<E> {
        #[cfg(any(feature = "menu", hydrolysis_video_plane))]
        let mut metadata = metadata;
        #[cfg(feature = "menu")]
        if let Some(metadata) = metadata.take::<Metadata<PopupMenuSurface, AnyView>>() {
            return self.popup_menu_surface(metadata.map_content(HeldChild::from_view), env);
        }
        #[cfg(hydrolysis_video_plane)]
        if let Some(metadata) = metadata
            .take::<Metadata<crate::runner::android::video_plane::VideoPlaneHost, AnyView>>()
        {
            return self.video_plane_host(metadata.map_content(HeldChild::from_view), env);
        }
        self.unrealized(metadata.type_name(), env)
    }
}

impl<E: crate::text::TextEngine> HydroBackend<'_, E> {
    #[cfg(feature = "menu")]
    fn popup_menu_surface(
        &mut self,
        metadata: Metadata<PopupMenuSurface, HeldChild<E>>,
        env: &Environment,
    ) -> RenderNode<E> {
        mark_reached!("popup_menu_surface");
        RenderNode::build_wrapper(
            WrapperEffect::PopupMenuSurface(metadata.value.selected_row),
            metadata.content,
            env,
            self.renderer,
        )
    }

    #[cfg(hydrolysis_video_plane)]
    fn video_plane_host(
        &mut self,
        metadata: Metadata<crate::runner::android::video_plane::VideoPlaneHost, HeldChild<E>>,
        env: &Environment,
    ) -> RenderNode<E> {
        mark_reached!("video_plane_host");
        let Metadata { content, value } = metadata;
        let planes = crate::runner::android::video_plane::VideoPlanes::in_environment(env);
        RenderNode::Retain(Box::new(RetainNode {
            core: self.renderer.new_core(),
            _retain: Retain::new(()),
            child: RenderNode::build_slot(content, env, self.renderer),
            plane: Some(crate::runner::android::video_plane::VideoPlane::new(
                &planes,
                value.into_bridge(),
            )),
        }))
    }
}

#[cfg(hydrolysis_android_painter)]
fn android_provided_slot<E: crate::text::TextEngine>(
    core: &NodeCore<E>,
    bridge: crate::runner::android::host::AndroidHostBridge,
) -> crate::android_content::AndroidProvidedSlot {
    let weak_layout = Rc::downgrade(&core.cell);
    let weak_paint = Rc::downgrade(&core.cell);
    crate::android_content::AndroidProvidedSlot {
        bridge,
        mark_layout: Rc::new(move || {
            if let Some(cell) = weak_layout.upgrade() {
                cell.mark_layout();
            }
        }),
        mark_paint: Rc::new(move || {
            if let Some(cell) = weak_paint.upgrade() {
                cell.mark(crate::renderer::mount::Dirty::PAINT);
            }
        }),
        realized: None,
    }
}

#[cfg(hydrolysis_android_painter)]
fn realize_android_provided_slot<E: crate::text::TextEngine>(
    renderer: &SemanticCore<E>,
    slot: crate::android_content::AndroidProvidedSlot,
    core: NodeCore<E>,
    env: &Environment,
) -> RenderNode<E> {
    let Some((leaf, stretch)) = slot.realized else {
        return RenderNode::build_empty(renderer, env);
    };
    let Some(leaf) = leaf else {
        return RenderNode::build_empty(renderer, env);
    };
    RenderNode::build_widget_with_core(
        Rc::new(crate::android_content::AndroidWidgetAdapter(leaf)),
        stretch,
        env,
        core,
    )
}
