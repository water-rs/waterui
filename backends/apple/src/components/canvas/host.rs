//! The leaf that hosts a canvas: a platform view whose layer holds the
//! lowered layer tree, and the frame loop that keeps the tree in step with
//! the canvas.
//!
//! One pass, [`Host::frame`], follows the box and the clock, lets the
//! content bring its installed recording up to date in place (or records it
//! when it has none), samples running animations, and applies the one
//! change the recording then reports to the tree. A change that needs no
//! animation runs one pass on the main queue; a running animation holds a
//! display-link clock until the canvas stops asking for frames.

use core::cell::{Cell, OnceCell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::Duration;

use cocoa_ui::core_animation::without_animation;
use cocoa_ui::display_link::FrameClock;
use cocoa_ui::main_queue::{enqueue, enqueue_after_local, enqueue_local};
use cocoa_ui::mesh::MeshPass;
use cocoa_ui::objc2::rc::Retained;
use cocoa_ui::{MainThreadMarker, PlatformView};
use kurbo::Size as KurboSize;
use nami::Signal;
use waterui_core::layout::{
    LayoutError, ProposalSize, Rect, ResolvedExtent, StretchAxis, SubView, ViewDimensions,
};
use waterui_graphics::backend::draw::{
    Content, ContentChange, Instant, LayoutSize, LiveOwner, SampleFlag,
};
use waterui_graphics::backend::{
    CanvasSession, CanvasView, NextFrame, RedrawHandle, SceneFrame, SceneResources, SceneUpdate,
    canvas_stretch_axis, resolve_canvas_proposal,
};
use waterui_graphics::input::SurfaceInputEvent;

use super::layers::{Ctx, Wake};
use super::resources::{Backend, Registry};
use super::text::CoreText;
use super::tree::Tree;
use crate::contract::NativeLeaf;
use crate::main_queue_owned::shared;

#[cfg(target_os = "macos")]
use cocoa_ui::appkit::HostView;
#[cfg(target_os = "ios")]
use cocoa_ui::uikit::HostView;

/// The bytes of image data a canvas may keep registered: what a layer
/// compositor holds on the GPU beside the app's own.
const IMAGE_BUDGET_BYTES: u64 = 256 * 1024 * 1024;

/// The `Resize` an input-receiving canvas was last told of, so one is
/// delivered per change of logical size or scale and never per frame.
#[derive(Debug, Default)]
struct DeliveredResize(Cell<Option<(KurboSize, f32)>>);

impl DeliveredResize {
    fn record(&self, size: KurboSize, scale: f32) -> bool {
        let next = Some((size, scale));
        if self.0.get() == next {
            return false;
        }
        self.0.set(next);
        true
    }
}

/// What a canvas keeps while mounted.
pub struct Host {
    mtm: MainThreadMarker,
    view: Retained<HostView>,
    scene: Rc<RefCell<CanvasView>>,
    session: RefCell<CanvasSession>,
    wants_input_events: bool,
    delivered_resize: DeliveredResize,
    registry: Rc<Registry>,
    resources: SceneResources,
    layout: LayoutSize,
    content: RefCell<Option<Content>>,
    tree: RefCell<Option<Tree>>,
    /// The device scale the tree was built for.
    scale: Cell<f64>,
    /// Set by animated operands: a frame must sample.
    sample: SampleFlag,
    /// A pass is queued on the main queue.
    queued: Cell<bool>,
    /// True while [`Self::frame`] is running, suppressing synchronous
    /// self-requeueing when advancing frame state triggers live watchers.
    in_frame: Cell<bool>,
    /// The mesh gradient pass, opened by the first mesh — `None` when the
    /// device refused it, so the canvas draws no mesh.
    mesh: OnceCell<Option<Rc<MeshPass>>>,
    /// Shows finished mesh paints, from the GPU's completion thread.
    wake: Wake,
    clock: FrameClock,
    /// Generation counter for the one pending deadline wake, incremented to
    /// cancel earlier timers whenever a deadline changes, a continuous frame
    /// takes over, or the host unmounts.
    deadline_generation: Cell<u64>,
    /// The deadline currently armed on the main queue, if any, so unrelated
    /// repaints do not enqueue redundant timers for the same instant.
    scheduled_deadline: Cell<Option<Instant>>,
    /// One `(CACurrentMediaTime, Instant)` correspondence, sampled back to
    /// back when the host was built: the axis a virtual timeline's media
    /// time maps onto.
    anchor: (f64, Instant),
    /// The intrinsic size layout was last told about.
    published: Cell<Option<waterui_core::layout::Size>>,
    /// Deferred child accessibility sync requested while `scene` was borrowed
    /// inside [`Self::frame`].
    a11y_dirty: Cell<bool>,
    /// This host, for the callbacks it hands out.
    me: Weak<Self>,
}

impl core::fmt::Debug for Host {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Host")
            .field("tree", &self.tree.borrow())
            .finish_non_exhaustive()
    }
}

impl LiveOwner for Host {
    fn changed(&self) {
        self.request();
    }
}

struct FrameGuard<'a>(&'a Cell<bool>, bool);

impl<'a> FrameGuard<'a> {
    const fn enter(flag: &'a Cell<bool>) -> Self {
        let prev = flag.replace(true);
        Self(flag, prev)
    }
}

impl Drop for FrameGuard<'_> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

impl Host {
    /// Queues one pass for the end of this turn of the main loop.
    fn request(&self) {
        if self.in_frame.get() || self.queued.replace(true) {
            return;
        }
        let weak = self.me.clone();
        enqueue_local(self.mtm, move |_| {
            if let Some(host) = weak.upgrade() {
                host.queued.set(false);
                host.frame();
            }
        });
    }

    const fn ctx(&self) -> Ctx<'_> {
        Ctx {
            registry: &self.registry,
            scale: self.scale.get(),
            mesh: &self.mesh,
            wake: &self.wake,
        }
    }

    /// Shows the mesh paints the GPU has finished.
    fn show_meshes(&self) {
        if let Some(tree) = self.tree.borrow().as_ref() {
            without_animation(|| tree.show_completed());
        }
    }

    /// Projects the canvas's current label, value, and child accessibility
    /// elements onto the platform host view.
    ///
    /// If `scene` is currently mutably borrowed (for example when `frame()`
    /// updates `Cx::size()` and triggers a child's bounds signal synchronously),
    /// records `a11y_dirty` so `frame()` runs the sync immediately after
    /// releasing its borrow.
    fn sync_accessibility(&self) {
        let Ok(scene) = self.scene.try_borrow() else {
            self.a11y_dirty.set(true);
            return;
        };
        self.a11y_dirty.set(false);
        let label = scene.label().snapshot();
        let value = scene.value().snapshot();
        let children = scene.accessibility_children();
        drop(scene);

        cocoa_ui::view::set_accessibility_content(&self.view, label.as_deref(), value.as_deref());
        let mapped: Vec<cocoa_ui::accessibility::ChildElement> = children
            .into_iter()
            .map(|child| {
                let rect = child.bounds();
                let state = child.state();
                cocoa_ui::accessibility::ChildElement {
                    id: child.id(),
                    frame: cocoa_ui::Rect::new(
                        f64::from(rect.x()),
                        f64::from(rect.y()),
                        f64::from(rect.width()),
                        f64::from(rect.height()),
                    ),
                    role: crate::components::accessibility_metadata::role(child.role()),
                    label: child.label().map(|s| s.as_str().to_owned()),
                    value: child.value().map(|s| s.as_str().to_owned()),
                    disabled: state.is_disabled(),
                    selected: state.is_selected(),
                    checked: state
                        .checked_state()
                        .map(crate::components::accessibility_metadata::checked),
                    expanded: state.expanded_state(),
                    busy: state.is_busy(),
                    hidden: state.is_hidden(),
                    invalid: state.is_invalid().then(|| {
                        state
                            .error_message()
                            .map_or_default(|s| s.as_str().to_owned())
                    }),
                    activate: child.action().cloned(),
                }
            })
            .collect();
        self.view.set_custom_accessibility_children(&mapped);
    }

    /// One pass.
    fn frame(&self) {
        let _guard = FrameGuard::enter(&self.in_frame);
        let bounds = cocoa_ui::view::bounds(&self.view);
        if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
            // The layout pass that gives the view a box runs this again.
            return;
        }
        let scale = cocoa_ui::view::backing_scale_factor(&self.view);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "view boxes are logical points and display scales are small factors well inside f32"
        )]
        let (width, height, scale_f32) = (
            bounds.size.width as f32,
            bounds.size.height as f32,
            scale as f32,
        );
        let logical = KurboSize::new(f64::from(width), f64::from(height));
        if self.wants_input_events && self.delivered_resize.record(logical, scale_f32) {
            let _ = self.scene.borrow().input(&SurfaceInputEvent::Resize {
                size: logical,
                scale: scale_f32,
            });
        }
        self.layout.set(&LayoutSize::change(logical, None));
        let now = self.frame_instant();
        let scene_frame = SceneFrame::new(width, height, scale_f32, now);
        let installed = self.content.borrow().is_some();
        let update = if installed {
            self.scene.borrow_mut().prepare(
                &mut self.session.borrow_mut(),
                &self.resources,
                scene_frame,
            )
        } else {
            SceneUpdate::Record
        };
        let next = match update {
            SceneUpdate::Retained { next } => next,
            SceneUpdate::Record => self.record(scene_frame),
        };
        if self.a11y_dirty.get() {
            self.sync_accessibility();
        }
        if scale.to_bits() != self.scale.get().to_bits() {
            self.scale.set(scale);
            // Taken in its own statement: the `RefMut` must be gone before
            // `install` borrows the slot again.
            let previous = self.tree.borrow_mut().take();
            if let Some(tree) = previous {
                without_animation(|| {
                    let rebuilt = Tree::new(tree.list(), self.ctx());
                    tree.root().removeFromSuperlayer();
                    self.install(rebuilt);
                });
            }
        }
        let animating = {
            let mut content = self.content.borrow_mut();
            let content = content
                .as_mut()
                .expect("a pass has recorded or kept its content");
            let animating = content.sample(now).is_animating();
            if let Some(change) = content.take_change() {
                self.apply(change);
            }
            animating
        };
        let continuous = next.wants_frame() || animating || self.sample.get();
        if continuous {
            self.cancel_deadline();
            self.drive(true);
        } else if let Some(deadline) = next.deadline() {
            if cocoa_ui::display_link::timeline_media_time(&self.view).is_some() {
                // Under a `VirtualTimeline`, frames advance only when the
                // timeline ticks; keep the clock subscribed without arming a
                // wall-clock timer that would drift from virtual time.
                self.cancel_deadline();
                self.drive(true);
            } else {
                self.drive(false);
                self.schedule_deadline(deadline, now);
            }
        } else {
            self.cancel_deadline();
            self.drive(false);
        }
    }

    /// The instant this frame represents: the virtual timeline's current
    /// instant when one drives the window, so a pass between two ticks
    /// samples the last tick's instant again and settles; the wall clock's
    /// otherwise.
    fn frame_instant(&self) -> Instant {
        let Some(media_time) = cocoa_ui::display_link::timeline_media_time(&self.view) else {
            return Instant::now();
        };
        let (anchor_media, anchor_instant) = self.anchor;
        let delta = media_time - anchor_media;
        let offset = Duration::from_secs_f64(delta.abs());
        if delta >= 0.0 {
            anchor_instant + offset
        } else {
            anchor_instant
                .checked_sub(offset)
                .expect("a timeline instant follows the process start")
        }
    }

    /// Records the content afresh; the frames it asks for next.
    fn record(&self, frame: SceneFrame) -> NextFrame {
        let mut next = NextFrame::Idle;
        let mut content = Content::record(&self.layout, |recorder| {
            next = self.scene.borrow_mut().record(
                &mut self.session.borrow_mut(),
                recorder,
                &self.resources,
                frame,
            );
        });
        let owner: Weak<dyn LiveOwner> = self.me.clone();
        content.attach(owner, &self.sample);
        *self.content.borrow_mut() = Some(content);
        // The first change of a fresh content carries the whole list.
        if let Some(old) = self.tree.borrow_mut().take() {
            without_animation(|| old.root().removeFromSuperlayer());
        }
        next
    }

    fn install(&self, tree: Tree) {
        let layer =
            cocoa_ui::layer::layer_of(&self.view).expect("a canvas host view is layer backed");
        layer.addSublayer(tree.root());
        *self.tree.borrow_mut() = Some(tree);
    }

    fn apply(&self, change: ContentChange) {
        let ctx = self.ctx();
        without_animation(|| match change {
            ContentChange::Replace(picture) => {
                let tree = Tree::new(picture.display_list(), ctx);
                if let Some(old) = self.tree.borrow_mut().take() {
                    old.root().removeFromSuperlayer();
                }
                self.install(tree);
            }
            ContentChange::Update(updates) => {
                self.tree
                    .borrow_mut()
                    .as_mut()
                    .expect("an update follows the whole list")
                    .update(&updates, ctx);
            }
            ContentChange::Edit(edit) => {
                self.tree
                    .borrow_mut()
                    .as_mut()
                    .expect("an edit follows the whole list")
                    .edit(&edit, ctx);
            }
        });
    }

    /// Holds the display-link clock while frames are wanted.
    fn drive(&self, wanted: bool) {
        if wanted {
            if !self.clock.is_running() {
                self.clock.start(&self.view);
            }
        } else if self.clock.is_running() {
            self.clock.stop();
        }
    }

    /// Invalidates any pending one-shot deadline wake on the main queue.
    fn cancel_deadline(&self) {
        if self.scheduled_deadline.replace(None).is_some() {
            self.deadline_generation
                .set(self.deadline_generation.get().wrapping_add(1));
        }
    }

    /// Arms a single generation-checked wake on the main queue at `deadline`,
    /// replacing any earlier armed deadline.
    fn schedule_deadline(&self, deadline: Instant, now: Instant) {
        if self.scheduled_deadline.get() == Some(deadline) {
            return;
        }
        let generation = self.deadline_generation.get().wrapping_add(1);
        self.deadline_generation.set(generation);
        self.scheduled_deadline.set(Some(deadline));
        let delay = deadline.saturating_duration_since(now);
        let weak = self.me.clone();
        enqueue_after_local(self.mtm, delay, move |_| {
            if let Some(host) = weak.upgrade()
                && host.deadline_generation.get() == generation
            {
                host.scheduled_deadline.set(None);
                host.request();
            }
        });
    }
}

/// The layout face: a canvas takes its intrinsic size, else what it is
/// given.
struct CanvasSubView {
    host: Rc<Host>,
}

impl core::fmt::Debug for CanvasSubView {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CanvasSubView").finish_non_exhaustive()
    }
}

impl SubView for CanvasSubView {
    fn resolve_extent(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
    ) -> Result<ResolvedExtent, LayoutError> {
        ResolvedExtent::centred(bounds, self.measure(proposal).size)
    }

    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        let resolved = resolve_canvas_proposal(
            self.host.scene.borrow().intrinsic_size().snapshot(),
            proposal,
        );
        ViewDimensions::new(waterui_core::layout::Size::new(
            resolved.width.unwrap_or(0.0),
            resolved.height.unwrap_or(0.0),
        ))
    }

    fn stretch_axis(&self) -> StretchAxis {
        canvas_stretch_axis(self.host.scene.borrow().intrinsic_size().snapshot())
    }

    fn priority(&self) -> i32 {
        0
    }
}

/// Mounts `view`, a canvas, as a layer tree.
pub fn mount(view: CanvasView, ctx: &crate::contract::RenderContext<'_>) -> NativeLeaf {
    let mtm = ctx.mtm();
    let host_view = HostView::new(mtm, cocoa_ui::Rect::ZERO);
    let platform: &PlatformView = &host_view;
    cocoa_ui::layer::ensure_layer(platform);
    let registry = Rc::new(Registry::default());
    let backend = Rc::new(Backend::new(Rc::clone(&registry), IMAGE_BUDGET_BYTES));
    let wants_input_events = view.wants_input_events();
    let intrinsic_signal = view.intrinsic_size().clone();
    let label_signal = view.label().clone();
    let value_signal = view.value().clone();
    let a11y_revision = view.accessibility_revision();
    let scene = Rc::new(RefCell::new(view));
    let host = Rc::new_cyclic(|weak: &Weak<Host>| {
        let tick = weak.clone();
        Host {
            mtm,
            me: weak.clone(),
            view: host_view.clone(),
            published: Cell::new(intrinsic_signal.snapshot()),
            a11y_dirty: Cell::new(false),
            scene: Rc::clone(&scene),
            session: RefCell::new(CanvasSession::new()),
            wants_input_events,
            delivered_resize: DeliveredResize::default(),
            registry: Rc::clone(&registry),
            resources: {
                let resources = SceneResources::new(backend);
                resources.set_text(Rc::new(CoreText::new(mtm, Rc::clone(&registry))));
                resources
            },
            layout: LayoutSize::new(),
            content: RefCell::new(None),
            tree: RefCell::new(None),
            scale: Cell::new(1.0),
            sample: SampleFlag::new(),
            queued: Cell::new(false),
            in_frame: Cell::new(false),
            mesh: OnceCell::new(),
            wake: {
                let owned = shared(weak.clone(), mtm);
                Arc::new(move || {
                    let owned = Arc::clone(&owned);
                    enqueue(move |mtm| {
                        if let Some(host) = owned.get(mtm).upgrade() {
                            host.show_meshes();
                        }
                    });
                })
            },
            anchor: (objc2_quartz_core::CACurrentMediaTime(), Instant::now()),
            clock: FrameClock::new(mtm, move || {
                if let Some(host) = tick.upgrade() {
                    host.frame();
                }
            }),
            deadline_generation: Cell::new(0),
            scheduled_deadline: Cell::new(None),
        }
    });
    scene
        .borrow()
        .set_invalidator(Some(build_invalidator(&host, mtm)));

    let input = install_input(&host_view, &host, mtm);
    let input_platform = input
        .as_ref()
        .map(|view| Retained::into_super(Retained::clone(view)));
    install_host_handlers(&host_view, &host, input_platform.as_deref());

    let mut leaf = NativeLeaf::new(
        platform,
        CanvasSubView {
            host: Rc::clone(&host),
        },
    );
    bind_canvas_signals(
        &mut leaf,
        &host,
        &intrinsic_signal,
        &label_signal,
        &value_signal,
        &a11y_revision,
    );
    leaf.keep(host_view);
    leaf.keep(Unmount {
        host,
        input: input_platform,
    });
    if let Some(input) = input {
        leaf.keep(cocoa_ui::HandlerTeardown::new(input));
    }
    leaf
}

fn build_invalidator(host: &Rc<Host>, mtm: MainThreadMarker) -> RedrawHandle {
    let owned = shared(Rc::downgrade(host), mtm);
    RedrawHandle::new(move || {
        if let Some(mtm) = MainThreadMarker::new() {
            if let Some(host) = owned.get(mtm).upgrade() {
                host.request();
            }
            return;
        }
        let owned = Arc::clone(&owned);
        enqueue(move |mtm| {
            if let Some(host) = owned.get(mtm).upgrade() {
                host.request();
            }
        });
    })
}

fn bind_canvas_signals(
    leaf: &mut NativeLeaf,
    host: &Rc<Host>,
    intrinsic_signal: &nami::Computed<Option<waterui_core::layout::Size>>,
    label_signal: &nami::Computed<Option<waterui_core::Str>>,
    value_signal: &nami::Computed<Option<waterui_core::Str>>,
    a11y_revision: &nami::Computed<u64>,
) {
    {
        let weak = Rc::downgrade(host);
        leaf.watch(intrinsic_signal, move |ctx| {
            let next = ctx.into_value();
            if let Some(host) = weak.upgrade()
                && next != host.published.replace(next)
            {
                crate::invalidation::invalidate_layout_hierarchy(&host.view);
            }
        });
    }
    let sync_a11y = {
        let weak = Rc::downgrade(host);
        Rc::new(move || {
            if let Some(host) = weak.upgrade() {
                host.sync_accessibility();
            }
        })
    };
    {
        let sync = Rc::clone(&sync_a11y);
        leaf.bind(label_signal, move |_| sync());
    }
    {
        let sync = Rc::clone(&sync_a11y);
        leaf.watch(value_signal, move |_| sync());
    }
    leaf.watch(a11y_revision, move |_| sync_a11y());
}

fn install_host_handlers(view: &HostView, host: &Rc<Host>, input: Option<&PlatformView>) {
    // A pass runs whenever the view's box, window or scale may have moved.
    view.set_layout_handler({
        let weak = Rc::downgrade(host);
        let input_weak = input.map(cocoa_ui::objc2::rc::Weak::new);
        move |_| {
            if let Some(host) = weak.upgrade() {
                if let Some(input) = input_weak
                    .as_ref()
                    .and_then(cocoa_ui::objc2::rc::Weak::load)
                {
                    let bounds = cocoa_ui::view::bounds(&host.view);
                    cocoa_ui::view::set_frame(
                        &input,
                        cocoa_ui::Rect::new(0.0, 0.0, bounds.size.width, bounds.size.height),
                    );
                }
                host.frame();
            }
        }
    });
    view.set_window_handler({
        let weak = Rc::downgrade(host);
        move |_| {
            if let Some(host) = weak.upgrade() {
                host.frame();
            }
        }
    });
    view.set_backing_changed_handler({
        let weak = Rc::downgrade(host);
        move |_| {
            if let Some(host) = weak.upgrade() {
                host.frame();
            }
        }
    });
}

#[cfg(target_os = "macos")]
type PlatformInputView = cocoa_ui::appkit::input_view::InputView;

#[cfg(target_os = "ios")]
type PlatformInputView = cocoa_ui::uikit::input_view::InputView;

#[cfg(target_os = "macos")]
fn platform_input_view(mtm: MainThreadMarker) -> Retained<PlatformInputView> {
    cocoa_ui::appkit::input_view::InputView::new(mtm)
}

#[cfg(target_os = "ios")]
fn platform_input_view(mtm: MainThreadMarker) -> Retained<PlatformInputView> {
    cocoa_ui::uikit::input_view::InputView::new(mtm)
}

/// Installs the input responder overlay when the canvas registered an input
/// handler, forwarding translated [`SurfaceInputEvent`]s and IME caret bounds.
fn install_input(
    view: &Retained<HostView>,
    host: &Rc<Host>,
    mtm: MainThreadMarker,
) -> Option<Retained<PlatformInputView>> {
    if !host.wants_input_events {
        return None;
    }
    let input = platform_input_view(mtm);
    let translator = crate::gpu_input::Translator::default();
    #[cfg(target_os = "macos")]
    let had_surface_cursor = core::cell::Cell::new(false);
    let deliver: Rc<dyn Fn(cocoa_ui::input::SurfaceEvent) -> bool> = {
        let host = Rc::clone(host);
        Rc::new(move |event| {
            let mut handled = false;
            for event in translator.translate(&event) {
                handled |= host.scene.borrow().input(&event).is_handled();
            }
            #[cfg(target_os = "macos")]
            crate::components::cursor::apply_surface_cursor(
                &had_surface_cursor,
                host.scene.borrow().cursor_style(),
            );
            handled
        })
    };
    let deliver_void: Rc<dyn Fn(cocoa_ui::input::SurfaceEvent)> = {
        let deliver = Rc::clone(&deliver);
        Rc::new(move |event| {
            let _ = deliver(event);
        })
    };
    input.set_event_handler({
        let deliver = Rc::clone(&deliver_void);
        move |event| deliver(event)
    });
    #[cfg(target_os = "macos")]
    input.set_key_equivalent_handler({
        let deliver = Rc::clone(&deliver);
        move |event| deliver(event)
    });
    let caret = {
        let host = Rc::clone(host);
        move || {
            host.scene.borrow().ime_caret().map(|rect| {
                cocoa_ui::Rect::new(
                    rect.origin().x,
                    rect.origin().y,
                    rect.size().width,
                    rect.size().height,
                )
            })
        }
    };
    input.set_text_input_client(Rc::new(cocoa_ui::text_input::StreamTextInputClient::new(
        deliver_void,
        caret,
        &input,
    )));
    let platform: &PlatformView = view;
    cocoa_ui::view::add_subview(platform, input.as_ref());
    Some(input)
}

/// Clears the content's invalidator and stops the clock when the leaf goes.
struct Unmount {
    host: Rc<Host>,
    input: Option<Retained<PlatformView>>,
}

impl Drop for Unmount {
    fn drop(&mut self) {
        self.host.cancel_deadline();
        self.host.clock.stop();
        self.host.scene.borrow().set_invalidator(None);
        if let Some(input) = &self.input {
            cocoa_ui::view::remove_from_superview(input);
        }
        self.host.view.clear_handlers();
    }
}
