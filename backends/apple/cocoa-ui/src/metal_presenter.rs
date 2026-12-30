//! Demand-driven Metal presentation. On macOS a window display link
//! schedules at most one off-main drawable acquisition. On iOS the
//! Metal display link supplies its drawable with the update.
//!
//! Acquisition and rendering share one lease. Resize, device changes and
//! detach invalidate old work. A paused surface schedules no acquisitions.
//! All presenter state and callbacks stay on the main thread.

use std::cell::Cell;
use std::fmt;
use std::marker::PhantomData;
use std::rc::{Rc, Weak};

#[cfg(target_os = "macos")]
use crate::display_link::FrameClock;
#[cfg(target_os = "macos")]
use dispatch2::{DispatchQoS, DispatchQueue, GlobalQueueIdentifier, MainThreadBound};
#[cfg(target_os = "ios")]
use objc2::AnyThread;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2::rc::autoreleasepool;
use objc2::runtime::ProtocolObject;
#[cfg(target_os = "ios")]
use objc2::runtime::{NSObject, NSObjectProtocol};
#[cfg(target_os = "ios")]
use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send};
use objc2_core_foundation::{CGFloat, CGSize};
#[cfg(target_os = "ios")]
use objc2_foundation::{NSRunLoop, NSRunLoopCommonModes};
use objc2_metal::{MTLDevice, MTLDrawable, MTLTexture};
#[cfg(target_os = "ios")]
use objc2_quartz_core::{
    CAFrameRateRange, CAMetalDisplayLink, CAMetalDisplayLinkDelegate, CAMetalDisplayLinkUpdate,
};
use objc2_quartz_core::{CAMetalDrawable, CAMetalLayer};
use waterui_frame_rate::FrameRate;

#[cfg(target_os = "ios")]
use crate::callback::guarded;

#[cfg(target_os = "ios")]
/// The link's delegate; holds the presenter state weakly so an update
/// landing after the owner dropped the presenter fires nothing.
struct LinkDelegateIvars {
    inner: Weak<PresenterInner>,
}

#[cfg(target_os = "ios")]
define_class!(
    // SAFETY: `NSObject` has no subclassing requirements; the ivar is a weak
    // presenter and the class implements no `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "CocoaUiMetalLinkDelegate"]
    #[thread_kind = MainThreadOnly]
    #[ivars = LinkDelegateIvars]
    /// The `CAMetalDisplayLinkDelegate` of a [`MetalPresenter`]'s link.
    struct LinkDelegate;

    // SAFETY: `NSObjectProtocol` asks nothing of an `NSObject` subclass.
    unsafe impl NSObjectProtocol for LinkDelegate {}

    // SAFETY: the delegate method fires on the run loop the link was added
    // to — the main run loop — and only reads main-thread ivars.
    unsafe impl CAMetalDisplayLinkDelegate for LinkDelegate {
        #[unsafe(method(metalDisplayLink:needsUpdate:))]
        fn metal_display_link_needs_update(
            &self,
            _link: &CAMetalDisplayLink,
            update: &CAMetalDisplayLinkUpdate,
        ) {
            let Some(inner) = self.ivars().inner.upgrade() else {
                return;
            };
            guarded("metal display link update", move || {
                inner.deliver_update(update);
            });
        }
    }
);

#[cfg(target_os = "ios")]
impl LinkDelegate {
    /// A delegate targeting `inner`, upgraded per update.
    fn new(mtm: MainThreadMarker, inner: &Rc<PresenterInner>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(LinkDelegateIvars {
            inner: Rc::downgrade(inner),
        });
        // SAFETY: `init` is `NSObject`'s designated initializer.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this
    }
}

/// One frame lease on the presenter's drawable pool, issued by a link update.
///
/// Dropping it releases the lease without presenting — a stale or
/// superseded frame never reaches the screen and never blocks the next one.
/// Only [`DrawableFrame::present`] turns a frame into a
/// [`PresentedFrame`].
pub struct DrawableFrame {
    /// The drawable this frame renders into.
    drawable: Retained<ProtocolObject<dyn CAMetalDrawable>>,
    /// The update's target presentation timestamp, in `CACurrentMediaTime`
    /// seconds — handed to the renderer so animations time to display.
    target_time: f64,
    /// The pixel size the delivered drawable's texture reports — the
    /// contract the completion's size check compares against the layer's
    /// `drawableSize`, not a copy of the configured size.
    drawable_size: CGSize,
    /// The presenter generation that issued this frame.
    generation: u64,
    /// The issuing presenter — the lease release drops through it.
    owner: Weak<PresenterInner>,
}

impl DrawableFrame {
    /// The `MTLTexture` the frame renders into — drawable textures are
    /// render targets only (`framebufferOnly`).
    #[must_use]
    pub fn texture(&self) -> Retained<ProtocolObject<dyn MTLTexture>> {
        self.drawable.texture()
    }

    /// The `CAMetalDrawable` this frame presents — callers that commit
    /// their own command buffers use it for `presentDrawable:` so the
    /// frame's presentation rides the same submission as its render work.
    /// Gate the gate: presenting through the raw drawable bypasses
    /// [`Self::present`]'s generation and size checks, so the surface is
    /// exposed only to the native test harness.
    #[cfg(feature = "native-test")]
    #[must_use]
    pub fn drawable(&self) -> Retained<ProtocolObject<dyn CAMetalDrawable>> {
        self.drawable.clone()
    }

    /// The update's target presentation timestamp, `CACurrentMediaTime`
    /// seconds.
    #[must_use]
    pub const fn target_time(&self) -> f64 {
        self.target_time
    }

    /// The recorded drawable size, in pixels.
    #[must_use]
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a drawable texture fits in u32 and cannot be negative"
    )]
    pub const fn drawable_size(&self) -> (u32, u32) {
        (
            self.drawable_size.width as u32,
            self.drawable_size.height as u32,
        )
    }

    /// Test seam: a frame around a drawable the caller checked out from
    /// its own layer — `owner` is empty, so `present` can never mint a
    /// receipt and `Drop` settles no lease on any presenter. Exists only
    /// under `native-test`; production code cannot mint an ownerless
    /// frame.
    #[cfg(feature = "native-test")]
    #[doc(hidden)]
    #[must_use]
    pub fn unowned_for_test(
        drawable: Retained<ProtocolObject<dyn CAMetalDrawable>>,
        target_time: f64,
    ) -> Self {
        let texture = drawable.texture();
        Self {
            drawable,
            target_time,
            #[expect(
                clippy::cast_precision_loss,
                reason = "a drawable texture fits well inside f64's mantissa"
            )]
            drawable_size: CGSize::new(texture.width() as f64, texture.height() as f64),
            generation: u64::MAX,
            owner: Weak::new(),
        }
    }

    /// Presents the frame through its issuing presenter — only while the
    /// frame's generation is still current and its recorded drawable size
    /// still matches the layer's. Returns the [`PresentedFrame`] receipt;
    /// any other frame is dropped, which settles its lease without
    /// presenting.
    #[must_use]
    pub fn present(self) -> Option<PresentedFrame> {
        let inner = self.owner.upgrade()?;
        if self.generation != inner.generation.get()
            || self.drawable_size != inner.drawable_size.get()
        {
            return None;
        }
        self.drawable.present();
        Some(PresentedFrame {
            target_time: self.target_time,
            generation: self.generation,
            main_thread: PhantomData,
        })
    }
}

impl fmt::Debug for DrawableFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DrawableFrame")
            .field("target_time", &self.target_time)
            .field("drawable_size", &self.drawable_size)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl Drop for DrawableFrame {
    /// Dropping releases the lease unpresented: the next link update may
    /// issue a fresh frame, and nothing stale ever shows.
    fn drop(&mut self) {
        if let Some(inner) = self.owner.upgrade() {
            inner.lease.set(false);
        }
    }
}

/// The receipt [`DrawableFrame::present`] returns.
///
/// Only ever minted by an actual `[CAMetalDrawable present]`. Readiness
/// waiters and the runtime's productive-generation accounting consume this
/// and nothing else. Main-thread only like its siblings — the `Rc` marker
/// keeps it
/// `!Send`/`!Sync`, and it is not `Clone`.
pub struct PresentedFrame {
    /// The presented frame's target presentation timestamp.
    target_time: f64,
    /// The generation the frame was issued under.
    generation: u64,
    /// The main-thread witness — the receipt never leaves the thread that
    /// minted it.
    main_thread: PhantomData<Rc<()>>,
}

impl fmt::Debug for PresentedFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PresentedFrame")
            .field("target_time", &self.target_time)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl PresentedFrame {
    /// The presented frame's target presentation timestamp.
    #[must_use]
    pub const fn target_time(&self) -> f64 {
        self.target_time
    }

    /// The generation the presented frame was issued under.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

/// What the presenter hands to one link update — the owned state the
/// delegate reaches weakly.
struct PresenterInner {
    #[cfg(target_os = "macos")]
    clock: FrameClock,
    #[cfg(target_os = "macos")]
    demand_epoch: Cell<u64>,
    /// The presentation layer the link is bound to.
    layer: Retained<CAMetalLayer>,
    /// The issuing generation — advanced on drawable-size/format/colour
    /// changes, context replacement, detach and drop. A frame issued by an
    /// older generation can never present.
    generation: Cell<u64>,
    /// Whether a [`DrawableFrame`] lease is outstanding.
    lease: Cell<bool>,
    /// The drawable size `configure` last established.
    drawable_size: Cell<CGSize>,
    /// The frame sink — the surface's render body, invoked per issued frame.
    on_frame: Rc<dyn Fn(DrawableFrame)>,
    /// Self-reference for lease ownership.
    this: Weak<Self>,
}

impl PresenterInner {
    #[cfg(target_os = "ios")]
    fn deliver_update(&self, update: &CAMetalDisplayLinkUpdate) {
        if !self.lease.replace(true) {
            self.deliver(update.drawable(), update.targetPresentationTimestamp());
        }
    }

    #[cfg(target_os = "macos")]
    fn acquire(&self, mtm: MainThreadMarker) {
        if self.clock.is_paused() || self.lease.replace(true) {
            return;
        }
        let generation = self.generation.get();
        let epoch = self.demand_epoch.get();
        let target = self
            .clock
            .current_target_timestamp()
            .expect("inside the frame clock callback");
        let owner = MainThreadBound::new(self.this.clone(), mtm);
        let request = Acquisition(self.layer.clone());
        DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(
            DispatchQoS::UserInteractive,
        ))
        .exec_async(move || {
            let reply = autoreleasepool(|_| request.run());
            crate::main_queue::enqueue(move |mtm| {
                let Some(inner) = owner.into_inner(mtm).upgrade() else {
                    return;
                };
                if let Some(drawable) = reply.take()
                    && generation == inner.generation.get()
                    && epoch == inner.demand_epoch.get()
                    && !inner.clock.is_paused()
                {
                    inner.deliver(drawable, target);
                } else {
                    inner.lease.set(false);
                }
            });
        });
    }

    fn deliver(&self, drawable: Retained<ProtocolObject<dyn CAMetalDrawable>>, target_time: f64) {
        let texture = drawable.texture();
        let frame = DrawableFrame {
            #[expect(
                clippy::cast_precision_loss,
                reason = "a drawable texture fits well inside f64's mantissa"
            )]
            drawable_size: CGSize::new(texture.width() as f64, texture.height() as f64),
            drawable,
            target_time,
            generation: self.generation.get(),
            owner: self.this.clone(),
        };
        (self.on_frame)(frame);
    }
}

#[cfg(target_os = "macos")]
struct Acquisition(Retained<CAMetalLayer>);

#[cfg(target_os = "macos")]
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "only nextDrawable runs on the rendering thread, never arbitrary CALayer access"
)]
// SAFETY: Metal supports nextDrawable on a rendering thread. This
// single-use handle only retains the layer and calls that method. Layer
// configuration and every interaction with the view stay on the main thread.
unsafe impl Send for Acquisition {}

#[cfg(target_os = "macos")]
impl Acquisition {
    fn run(self) -> Acquired {
        Acquired(self.0.nextDrawable())
    }
}

#[cfg(target_os = "macos")]
struct Acquired(Option<Retained<ProtocolObject<dyn CAMetalDrawable>>>);

#[cfg(target_os = "macos")]
#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "exclusive transfer of the retained Metal drawable to the main queue"
)]
// SAFETY: Metal drawables can cross rendering threads. The worker moves
// its only retained result to the main queue and never uses it again.
unsafe impl Send for Acquired {}

#[cfg(target_os = "macos")]
impl Acquired {
    fn take(self) -> Option<Retained<ProtocolObject<dyn CAMetalDrawable>>> {
        self.0
    }
}

/// A main-thread presenter with at most one outstanding drawable lease.
pub struct MetalPresenter {
    /// The owned state the delegate reaches weakly — `layer`, the
    /// issuing generation, the lease and the frame sink.
    inner: Rc<PresenterInner>,
    /// The display link scheduled on the main run loop — never absent:
    /// `Drop` invalidates it, and nothing else may run it down earlier.
    #[cfg(target_os = "ios")]
    link: Retained<CAMetalDisplayLink>,
    /// The link's delegate — `CAMetalDisplayLink` keeps it weak, so the
    /// presenter retains it for the link's lifetime.
    #[expect(
        dead_code,
        reason = "the delegate is kept for the link's lifetime, never read"
    )]
    #[cfg(target_os = "ios")]
    delegate: Retained<LinkDelegate>,
}

impl fmt::Debug for MetalPresenter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MetalPresenter")
            .field("generation", &self.inner.generation.get())
            .field("lease", &self.inner.lease.get())
            .field("paused", &self.is_paused())
            .finish_non_exhaustive()
    }
}

impl MetalPresenter {
    /// Creates a paused presenter for the attached view.
    ///
    /// `layer` is retained by the presenter; the caller adds it to the view
    /// hierarchy and owns its frame/hidden/contents-gravity bookkeeping.
    ///
    /// `readable` keeps the layer's drawable textures readable for
    /// GPU→GPU copies (`framebufferOnly(false)`) — surfaces armed for a
    /// transition's frozen-frame hand-off pass `true`; everything else
    /// keeps render-target-only drawables.
    ///
    #[must_use]
    pub fn new(
        view: &crate::PlatformView,
        layer: Retained<CAMetalLayer>,
        on_frame: Rc<dyn Fn(DrawableFrame)>,
        readable: bool,
    ) -> Self {
        let mtm = objc2::MainThreadOnly::mtm(view);
        let inner = Rc::new_cyclic(|this: &Weak<PresenterInner>| PresenterInner {
            #[cfg(target_os = "macos")]
            clock: FrameClock::new(mtm, {
                let weak = this.clone();
                move || {
                    if let Some(inner) = weak.upgrade() {
                        inner.acquire(mtm);
                    }
                }
            }),
            #[cfg(target_os = "macos")]
            demand_epoch: Cell::new(0),
            layer,
            generation: Cell::new(0),
            lease: Cell::new(false),
            drawable_size: Cell::new(CGSize::ZERO),
            on_frame,
            this: this.clone(),
        });
        // The presenter owns the layer's static contract: drawables are
        // render-targets only unless the caller armed the surface for
        // frozen-frame copies, the pool is bounded at two, presenting never
        // blocks on the transaction, and until a new-size frame lands the
        // last frame scales. These setters must run BEFORE the link exists:
        // once a `CAMetalDisplayLink` is bound to the layer, mutating
        // `maximumDrawableCount` raises `CAMetalLayerInvalidOperation`
        // ("should not be called when using CAMetalDisplayLink").
        inner.layer.setFramebufferOnly(!readable);
        inner.layer.setMaximumDrawableCount(2);
        inner.layer.setPresentsWithTransaction(false);
        // SAFETY: `kCAGravityResize` is a system constant static.
        inner
            .layer
            .setContentsGravity(unsafe { objc2_quartz_core::kCAGravityResize });
        #[cfg(target_os = "macos")]
        {
            inner.clock.set_paused(true);
            inner.clock.start(view);
            Self { inner }
        }
        #[cfg(target_os = "ios")]
        {
            // SAFETY: `initWithMetalLayer:` is `CAMetalDisplayLink`'s designated
            // initializer, binding the link to `inner`'s layer.
            let link =
                CAMetalDisplayLink::initWithMetalLayer(CAMetalDisplayLink::alloc(), &inner.layer);
            let delegate = LinkDelegate::new(mtm, &inner);
            // The delegate is a plain `NSObject` protocol adoption;
            // `CAMetalDisplayLink` keeps it weak, the presenter retains it.
            link.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            link.setPaused(true);
            // SAFETY: the link is scheduled on the main run loop in common
            // modes; `NSRunLoopCommonModes` is a system constant.
            unsafe {
                link.addToRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes);
            }
            Self {
                inner,
                link,
                delegate,
            }
        }
    }

    /// The presentation layer — frame, hidden state and colours are applied
    /// to it by the owner.
    #[must_use]
    pub fn layer(&self) -> Retained<CAMetalLayer> {
        self.inner.layer.clone()
    }

    /// The presenter's generation — a [`DrawableFrame`] presents only while
    /// the generation that issued it is still current.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.inner.generation.get()
    }

    /// Advances the generation: every outstanding frame becomes
    /// unpresentable, and its completion settles its lease without
    /// presenting. Called on any `drawableSize`, pixel format or colour-space
    /// change, on context replacement, on detach and on drop.
    pub fn advance_generation(&self) {
        self.inner
            .generation
            .set(self.inner.generation.get().wrapping_add(1));
    }

    /// Whether the link is paused — a paused link delivers no updates.
    #[must_use]
    pub fn is_paused(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.clock.is_paused()
        }
        #[cfg(target_os = "ios")]
        self.link.isPaused()
    }

    /// Unpauses or pauses the link. The owner unpauses only while the view
    /// is attached, effectively visible, in an active scene and has demand;
    /// everything else pauses.
    pub fn set_paused(&self, paused: bool) {
        #[cfg(target_os = "macos")]
        {
            if paused && !self.inner.clock.is_paused() {
                self.inner
                    .demand_epoch
                    .set(self.inner.demand_epoch.get().wrapping_add(1));
            }
            self.inner.clock.set_paused(paused);
        }
        #[cfg(target_os = "ios")]
        self.link.setPaused(paused);
    }

    /// Arms the link for the display's cadence using `vote` clamped against
    /// `display_peak_fps`.
    pub fn set_frame_rate(&self, vote: FrameRate, display_peak_fps: f32) {
        let clamped = vote.clamped(display_peak_fps);
        #[cfg(target_os = "macos")]
        self.inner.clock.set_frame_rate(clamped);
        #[cfg(target_os = "ios")]
        self.link.setPreferredFrameRateRange(CAFrameRateRange::new(
            clamped.minimum(),
            clamped.maximum(),
            clamped.preferred(),
        ));
    }

    /// Returns the link's currently configured `(minimum, maximum, preferred)`
    /// preferred frame-rate range, or None without an armed display link.
    #[must_use]
    pub fn preferred_frame_rate_range(&self) -> Option<(f32, f32, f32)> {
        #[cfg(target_os = "macos")]
        {
            self.inner.clock.preferred_frame_rate_range()
        }
        #[cfg(target_os = "ios")]
        {
            let range = self.link.preferredFrameRateRange();
            Some((range.minimum, range.maximum, range.preferred))
        }
    }

    /// Swaps the device the drawable pool renders for — context
    /// replacement keeps the layer and link. Advances the generation.
    pub fn set_device(&self, device: &ProtocolObject<dyn MTLDevice>) {
        self.inner.layer.setDevice(Some(device));
        self.advance_generation();
    }

    /// Sets `drawableSize` from the physical size, in the same layout pass
    /// that changes it; a size change advances the generation so a frame
    /// rendered for the previous size can never present at the new one.
    pub fn set_drawable_size(&self, size: CGSize) {
        if self.inner.drawable_size.get() != size {
            self.inner.drawable_size.set(size);
            self.inner.layer.setDrawableSize(size);
            self.advance_generation();
        }
    }

    /// Retires the link and advances the generation: no further updates
    /// arrive, every outstanding frame becomes unpresentable, and the
    /// delegate's weak target makes a queued update after teardown inert.
    /// `Drop` runs this; nothing else may — teardown has one owner.
    fn invalidate(&self) {
        #[cfg(target_os = "macos")]
        self.inner.clock.stop();
        #[cfg(target_os = "ios")]
        {
            // SAFETY: the link was added to the main run loop; removing it
            // and invalidating is main-thread work by contract.
            unsafe {
                self.link
                    .removeFromRunLoop_forMode(&NSRunLoop::mainRunLoop(), NSRunLoopCommonModes);
            }
            self.link.invalidate();
        }
        self.advance_generation();
    }
}

impl Drop for MetalPresenter {
    /// Detach and drop advance the generation and retire the link — a late
    /// completion settles its lease and presents nothing.
    fn drop(&mut self) {
        self.invalidate();
    }
}

/// One drawable pixel size as a `CGSize` — `drawableSize` is float-valued.
#[must_use]
pub const fn drawable_size(width: u32, height: u32) -> CGSize {
    CGSize::new(width as CGFloat, height as CGFloat)
}
