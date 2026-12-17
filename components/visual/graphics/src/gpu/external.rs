//! Externally produced frames as the content of a view's own engine layer.
//!
//! A video decoder, a camera or a compositor-backed web view already holds
//! its pixels in GPU memory — a `CVPixelBuffer`'s `IOSurface`, an
//! `AHardwareBuffer`, a dmabuf. [`ExternalFrameView`] presents those frames
//! without copying them: the producer imports each plane onto the host's
//! device and hands the engine a [`cherenkov_gpu::interop::ExternalFrame`],
//! which becomes the content of the view's layer. The engine samples the
//! planes where they are, converts `Y'CbCr` to its working space from the
//! frame's [`FrameColor`](cherenkov_gpu::interop::FrameColor), and orders
//! its reads behind the frame's [`FrameSync`](cherenkov_gpu::interop::FrameSync).
//! The layer is an ordinary layer — default blend, no backdrop — so an
//! engine that can promote it to a system-compositor plane may do so.
//!
//! Frames flow through a single-slot mailbox. The producer publishes from
//! any thread with [`FrameOutput::present`]; the newest frame replaces an
//! older one that was never shown, which releases the older planes back to
//! the producer's pool. The host drains the mailbox once per engine pass,
//! so a frame never rebuilds the view.
//!
//! An interactive source — a web view — takes input, answers a caret and
//! pumps its UI-thread work through the same hooks a
//! [`GpuView`](super::GpuView) carries, and keeps its own
//! viewport at the layer's [`PresentedSize`].

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use core::cell::RefCell;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

use cherenkov_gpu::interop::{ExternalFrame, SharedDevice};
use nami::{Computed, Signal};
use waterui_core::layout::{ProposalSize, Size, StretchAxis, ViewDimensions};
use waterui_core::reactive::signal::IntoSignal;
use waterui_frame_rate::FrameRate;

use super::SourceRateUpdate;
use waterui_core::{Environment, Native, NativeView, Str, View};
use wgpu::{Device, Queue};

use super::{RedrawHandle, Shared, SurfaceHooks, measure_by_intrinsic_size};
use crate::draw::kurbo;
use crate::input::{SurfaceInputEvent, SurfaceInputHandling};
use crate::offscreen::OffscreenSize;

/// A producer of [`ExternalFrame`]s: a video decoder, a camera, a web view.
///
/// The source lives on the UI thread with its view; the work that produces
/// frames usually does not. [`start`](Self::start) hands the source a
/// [`FrameOutput`] — cloneable and, on native targets, `Send` — that the
/// producing thread keeps and publishes through.
pub trait ExternalFrameSource: 'static {
    /// Starts producing frames onto `output`'s device.
    ///
    /// The host calls this on the UI thread once it has built the layer the
    /// frames compose into: when the view is first presented, and again on
    /// the replacement device after a device loss. Planes must be imported on
    /// [`FrameOutput::device`]; an output whose host is gone refuses frames
    /// with [`RetiredOutput`], which is the signal to stop producing for it.
    /// A source that reuses its planes learns when the host is done with a
    /// frame through `ExternalFrame::on_release`, and one without a natural
    /// size renders at [`FrameOutput::presented_size`].
    fn start(&mut self, output: FrameOutput);

    /// Whether every pixel of every frame is opaque.
    fn is_opaque(&self) -> bool {
        false
    }

    /// The size the frames are shown at, in logical points; `None` takes
    /// whatever the layout gives.
    ///
    /// A stream whose size is only known once it starts decoding leaves this
    /// `None` and answers [`measure`](Self::measure) instead.
    fn intrinsic_size(&self) -> Option<Size> {
        None
    }

    /// Measures the view against a layout proposal.
    ///
    /// The default answers [`intrinsic_size`](Self::intrinsic_size) when it
    /// knows one and fills the proposal otherwise. The frames are stretched
    /// to the measured bounds, so a source that must keep its aspect ratio
    /// answers a size with that ratio. This is layout-only and must not touch
    /// GPU state.
    fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        measure_by_intrinsic_size(self.intrinsic_size(), proposal)
    }

    /// Which dynamic range the source prefers its presentation target to
    /// carry: `Some(true)` for HDR, `Some(false)` for SDR, `None` to follow
    /// the host's policy. The view's own
    /// [`prefer_hdr_surface`](ExternalFrameView::prefer_hdr_surface) wins.
    fn preferred_surface_hdr(&self) -> Option<bool> {
        None
    }
}

/// Why [`FrameOutput::present`] refused a frame.
///
/// The host that owned this output is gone: its layer was torn down, or
/// rebuilt on a new device and given a new output through
/// [`ExternalFrameSource::start`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the external-frame output was retired by its host")]
pub struct RetiredOutput;

/// The size a host layer presents its frames at: the physical pixel extent
/// the layer covers on screen and the display scale, in pixels per logical
/// point.
///
/// A source whose frames have no natural size — a web view — renders at
/// exactly this extent so the engine never resamples its pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PresentedSize {
    /// The layer's extent in physical pixels.
    pub pixels: OffscreenSize,
    /// Physical pixels per logical point on the display the layer shows on.
    pub scale: f64,
}

/// Where an [`ExternalFrameSource`] publishes frames for one host layer.
///
/// Clone it into the producing thread. Every clone publishes into the same
/// single-slot mailbox.
#[derive(Clone)]
pub struct FrameOutput {
    device: SharedDevice,
    mailbox: Shared<Mailbox>,
}

impl fmt::Debug for FrameOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameOutput")
            .field("retired", &self.is_retired())
            .finish_non_exhaustive()
    }
}

impl FrameOutput {
    /// The device the host's engine renders with; frame planes must be
    /// imported onto it.
    #[must_use]
    pub const fn device(&self) -> &Device {
        &self.device.device
    }

    /// The device's queue.
    #[must_use]
    pub const fn queue(&self) -> &Queue {
        &self.device.queue
    }

    /// The host engine's whole device-creation chain — instance, adapter,
    /// device and queue — for importers that open their own view of the
    /// device, such as `cherenkov_gpu::interop::vulkan::Device::new`.
    #[must_use]
    pub const fn shared_device(&self) -> &SharedDevice {
        &self.device
    }

    /// Wakes the host for another pass without publishing a frame.
    ///
    /// A source whose producer must be ticked from the UI thread — a
    /// browser engine driven by external begin frames — requests the next
    /// pass here so its [`ExternalFrameView::on_frame`] hook keeps running.
    pub fn request_redraw(&self) {
        self.mailbox.redraw.request_redraw();
    }

    /// Declares or clears this source's natural cadence (e.g. a video stream's
    /// frame rate via `Some(FrameRate::fixed(24.0))`, or `None` when paused).
    /// Unlike [`Self::request_redraw`] and [`Self::present`], this does not
    /// continuously schedule frame passes on its own; when the rate changes, it
    /// wakes the host once so the new vote reaches the window's scheduler.
    pub fn set_source_rate(&self, rate: Option<waterui_frame_rate::FrameRate>) {
        if self.is_retired() {
            return;
        }
        let changed = {
            let mut slot = self.mailbox.source_rate();
            if *slot == rate {
                false
            } else {
                *slot = rate;
                true
            }
        };
        if changed {
            self.mailbox.rate_dirty.store(true, Ordering::Release);
            self.mailbox.redraw.request_redraw();
        }
    }

    /// The size the host layer presents frames at, as of its latest pass;
    /// `None` until the host has run its first pass.
    #[must_use]
    pub fn presented_size(&self) -> Option<PresentedSize> {
        *self.mailbox.presented()
    }

    /// Publishes `frame` as the layer's next content and wakes the host.
    ///
    /// A frame the host has not drained yet is replaced, and dropping it
    /// releases its planes. The frame carries its own colour description
    /// and GPU-side sync; the engine reads the planes in place.
    ///
    /// # Errors
    /// [`RetiredOutput`] when the host that owned this output is gone; the
    /// frame is dropped.
    pub fn present(&self, frame: ExternalFrame) -> Result<(), RetiredOutput> {
        if self.is_retired() {
            return Err(RetiredOutput);
        }
        let superseded = self.mailbox.slot().replace(frame);
        // The superseded planes are released here, outside the lock.
        drop(superseded);
        self.mailbox.redraw.request_redraw();
        Ok(())
    }

    /// Whether the host that owned this output is gone.
    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.mailbox.retired.load(Ordering::Acquire)
    }
}

/// The single-slot handoff between a producer and its host.
///
/// The slot is a mutex because a newer frame must displace an undrained one
/// — a bounded channel would keep the oldest — and the lock guards only the
/// swap of one `Option`.
struct Mailbox {
    frame: Mutex<Option<ExternalFrame>>,
    /// The host's latest presented size, written every pass.
    presented: Mutex<Option<PresentedSize>>,
    /// Latched source cadence vote and whether the receiver needs to observe
    /// the latest change.
    source_rate: Mutex<Option<waterui_frame_rate::FrameRate>>,
    rate_dirty: AtomicBool,
    retired: AtomicBool,
    redraw: RedrawHandle,
}

impl Mailbox {
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<ExternalFrame>> {
        self.frame
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn presented(&self) -> std::sync::MutexGuard<'_, Option<PresentedSize>> {
        self.presented
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn source_rate(&self) -> MutexGuard<'_, Option<FrameRate>> {
        self.source_rate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// The host's end of one [`FrameOutput`]: drains the frames its producer
/// publishes.
///
/// Dropping the receiver retires the output, so a producer publishing into
/// a torn-down or rebuilt layer learns it from [`RetiredOutput`].
pub struct FrameReceiver {
    mailbox: Shared<Mailbox>,
}

impl fmt::Debug for FrameReceiver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FrameReceiver").finish_non_exhaustive()
    }
}

impl FrameReceiver {
    /// The newest frame published since the last call, if any.
    #[must_use]
    pub fn take(&self) -> Option<ExternalFrame> {
        self.mailbox.slot().take()
    }

    /// The source's current non-redrawing cadence vote, if set.
    #[must_use]
    pub fn source_rate(&self) -> Option<FrameRate> {
        *self.mailbox.source_rate()
    }

    /// Consumes a pending source-rate change published by
    /// [`FrameOutput::set_source_rate`], returning `Some(new_rate)` only when
    /// it changed since the previous call.
    #[must_use]
    pub fn take_source_rate(&self) -> Option<SourceRateUpdate> {
        self.mailbox
            .rate_dirty
            .swap(false, Ordering::AcqRel)
            .then(|| {
                let value = *self.mailbox.source_rate();
                value.map_or(SourceRateUpdate::Clear, SourceRateUpdate::Set)
            })
    }

    /// Records the size the host layer presents frames at this pass, which
    /// the source reads back through [`FrameOutput::presented_size`]. The
    /// host reports it on every pass, from wherever it sizes the layer.
    pub fn report_presented(&self, size: PresentedSize) {
        *self.mailbox.presented() = Some(size);
    }
}

impl Drop for FrameReceiver {
    fn drop(&mut self) {
        self.mailbox.retired.store(true, Ordering::Release);
        let pending = self.mailbox.slot().take();
        drop(pending);
    }
}

/// A host's handle to an [`ExternalFrameView`]'s source.
///
/// The view keeps a clone, so layout measurement reaches the live source,
/// and a host that rebuilds its layer after device loss starts the same
/// source again on the new device.
#[derive(Clone)]
pub struct ExternalFrameStream(Rc<RefCell<Box<dyn ExternalFrameSource>>>);

impl fmt::Debug for ExternalFrameStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalFrameStream")
            .finish_non_exhaustive()
    }
}

impl ExternalFrameStream {
    /// Starts the source producing onto `device` — the host engine's
    /// device-creation chain — for a host layer.
    ///
    /// `redraw` wakes the host when a frame is published or the source asks
    /// for a pass; the host drains the returned receiver on its next engine
    /// pass and reports its presented size there. The previous receiver, if
    /// the host still holds one, keeps its own output until it is dropped.
    #[must_use]
    pub fn start(&self, device: &SharedDevice, redraw: RedrawHandle) -> FrameReceiver {
        let mailbox = Shared::new(Mailbox {
            frame: Mutex::new(None),
            presented: Mutex::new(None),
            source_rate: Mutex::new(None),
            rate_dirty: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            redraw,
        });
        self.0.borrow_mut().start(FrameOutput {
            device: device.clone(),
            mailbox: Shared::clone(&mailbox),
        });
        FrameReceiver { mailbox }
    }

    /// Measures the source against a layout proposal.
    #[must_use]
    pub fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        self.0.borrow().measure(proposal)
    }

    /// The source's HDR preference for its presentation target.
    #[must_use]
    pub fn preferred_surface_hdr(&self) -> Option<bool> {
        self.0.borrow().preferred_surface_hdr()
    }
}

/// A view whose pixels are the frames an [`ExternalFrameSource`] publishes,
/// composed as the content of the view's own engine layer.
///
/// Each frame is stretched to the view's bounds.
///
/// # Layout Behavior
///
/// Stretches on both axes unless the source reports an intrinsic size, in
/// which case it is that size and does not stretch.
pub struct ExternalFrameView {
    stream: ExternalFrameStream,
    intrinsic_size: Option<Size>,
    opaque: bool,
    surface_prefers_hdr: Option<bool>,
    hooks: SurfaceHooks,
    label: Computed<Option<Str>>,
    value: Computed<Option<Str>>,
}

impl fmt::Debug for ExternalFrameView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExternalFrameView")
            .field("intrinsic_size", &self.intrinsic_size)
            .field("opaque", &self.opaque)
            .finish_non_exhaustive()
    }
}

impl ExternalFrameView {
    /// A view presenting the frames `source` publishes.
    #[must_use]
    pub fn new(source: impl ExternalFrameSource) -> Self {
        Self {
            intrinsic_size: source.intrinsic_size(),
            opaque: source.is_opaque(),
            stream: ExternalFrameStream(Rc::new(RefCell::new(Box::new(source)))),
            surface_prefers_hdr: None,
            hooks: SurfaceHooks::default(),
            label: Computed::constant(None),
            value: Computed::constant(None),
        }
    }

    /// Receives pointer, keyboard and gesture events the backend routes to
    /// this view.
    ///
    /// Return [`SurfaceInputHandling::Handled`] to consume platform menu
    /// shortcuts (such as `Cmd+W` on macOS) instead of letting the host menu
    /// handle them, or `()` / [`SurfaceInputHandling::Ignored`] to keep
    /// default platform dispatch.
    #[must_use]
    pub fn on_input<R: Into<SurfaceInputHandling>>(
        mut self,
        handler: impl Fn(&SurfaceInputEvent) -> R + 'static,
    ) -> Self {
        self.hooks.input = Some(Rc::new(move |event| handler(event).into()));
        self
    }

    /// Runs `hook` on the UI thread once per host pass, before the host
    /// drains the newest published frame.
    #[must_use]
    pub fn on_frame(mut self, hook: impl Fn() + 'static) -> Self {
        self.hooks.frame = Some(Rc::new(hook));
        self
    }

    /// Answers where the source's text caret is, for input-method panels.
    #[must_use]
    pub fn on_ime_caret(mut self, query: impl Fn() -> Option<kurbo::Rect> + 'static) -> Self {
        self.hooks.caret = Some(Rc::new(query));
        self
    }

    /// Answers which pointer cursor style the source wants while hovered.
    #[must_use]
    pub fn on_cursor_style(
        mut self,
        query: impl Fn() -> Option<waterui_interaction::cursor::CursorStyle> + 'static,
    ) -> Self {
        self.hooks.cursor = Some(Rc::new(query));
        self
    }

    /// Whether this view takes input events.
    #[must_use]
    pub const fn wants_input_events(&self) -> bool {
        self.hooks.wants_input_events()
    }

    /// Routes an input event to the view's handler.
    pub fn input(&self, event: &SurfaceInputEvent) -> SurfaceInputHandling {
        self.hooks.input(event)
    }

    /// The source's text caret, if it has one right now.
    #[must_use]
    pub fn ime_caret(&self) -> Option<kurbo::Rect> {
        self.hooks.ime_caret()
    }

    /// The pointer cursor style the source currently requests, if any.
    #[must_use]
    pub fn cursor_style(&self) -> Option<waterui_interaction::cursor::CursorStyle> {
        self.hooks.cursor_style()
    }

    /// Reports whether the host can currently present this view.
    ///
    /// While hidden, [`frame`](Self::frame) does not invoke the view's
    /// `on_frame` hook.
    pub fn set_visible(&self, visible: bool) {
        self.hooks.set_visible(visible);
    }

    /// Whether the host last reported this view visible.
    #[must_use]
    pub const fn is_visible(&self) -> bool {
        self.hooks.is_visible()
    }

    /// Runs the per-frame UI hook, if any, while the view is visible.
    pub fn frame(&self) {
        self.hooks.frame();
    }

    /// The accessible name the frames offer. An app's own `.a11y_label(…)`
    /// overrides it.
    #[must_use]
    pub fn offered_label(mut self, label: impl IntoSignal<Option<Str>>) -> Self {
        self.label = label.into_computed();
        self
    }

    /// The accessible value the frames offer. An app's own `.a11y_value(…)`
    /// overrides it.
    #[must_use]
    pub fn offered_value(mut self, value: impl IntoSignal<Option<Str>>) -> Self {
        self.value = value.into_computed();
        self
    }

    /// The reactive accessibility label signal.
    #[must_use]
    pub const fn label(&self) -> &Computed<Option<Str>> {
        &self.label
    }

    /// The reactive accessibility value signal.
    #[must_use]
    pub const fn value(&self) -> &Computed<Option<Str>> {
        &self.value
    }

    /// Prefer an HDR presentation target for this view even when the
    /// surrounding platform style is SDR.
    #[must_use]
    pub const fn prefer_hdr_surface(mut self) -> Self {
        self.surface_prefers_hdr = Some(true);
        self
    }

    /// Prefer an SDR presentation target for this view even when HDR is
    /// available.
    #[must_use]
    pub const fn prefer_sdr_surface(mut self) -> Self {
        self.surface_prefers_hdr = Some(false);
        self
    }

    /// The natural size of the frames, if the source reported one.
    #[must_use]
    pub const fn intrinsic_size(&self) -> Option<Size> {
        self.intrinsic_size
    }

    /// Whether the frames are opaque.
    #[must_use]
    pub const fn is_opaque(&self) -> bool {
        self.opaque
    }

    /// Measures the view against a layout proposal, asking the live source.
    #[must_use]
    pub fn measure(&self, proposal: ProposalSize) -> ViewDimensions {
        self.stream.measure(proposal)
    }

    /// Resolves this view's explicit or source-provided HDR preference.
    ///
    /// `None` means follow the surrounding platform style.
    #[must_use]
    pub fn resolved_hdr_preference(&self) -> Option<bool> {
        self.surface_prefers_hdr
            .or_else(|| self.stream.preferred_surface_hdr())
    }

    /// The accessibility name.
    #[must_use]
    pub fn accessibility_label(&self) -> Option<String> {
        self.label.snapshot().map(|label| label.as_str().to_owned())
    }

    /// The accessibility value.
    #[must_use]
    pub fn accessibility_value(&self) -> Option<String> {
        self.value.snapshot().map(|value| value.as_str().to_owned())
    }

    /// The host's handle to the source.
    #[must_use]
    pub fn stream(&self) -> ExternalFrameStream {
        self.stream.clone()
    }
}

impl NativeView for ExternalFrameView {
    fn stretch_axis(&self) -> StretchAxis {
        if self.intrinsic_size.is_some() {
            StretchAxis::None
        } else {
            StretchAxis::Both
        }
    }
}

impl View for ExternalFrameView {
    fn body(self, _env: &Environment) -> impl View {
        Native::new(self)
    }
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;
    use core::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::gpu::SourceRateUpdate;

    #[test]
    fn mailbox_source_rate_latches_clears_and_wakes_only_on_change() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let redraw = RedrawHandle::new({
            let wakes = Arc::clone(&wakes);
            move || {
                wakes.fetch_add(1, Ordering::Relaxed);
            }
        });
        let mailbox = Shared::new(Mailbox {
            frame: Mutex::new(None),
            presented: Mutex::new(None),
            source_rate: Mutex::new(None),
            rate_dirty: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            redraw,
        });
        let receiver = FrameReceiver {
            mailbox: Shared::clone(&mailbox),
        };
        assert_eq!(receiver.source_rate(), None);
        assert_eq!(receiver.take_source_rate(), None);

        let update = |rate| {
            let mut slot = mailbox.source_rate();
            if *slot != rate {
                *slot = rate;
                drop(slot);
                mailbox.rate_dirty.store(true, Ordering::Release);
                mailbox.redraw.request_redraw();
            }
        };

        let cinema = FrameRate::fixed(24.0);
        update(Some(cinema));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert_eq!(receiver.source_rate(), Some(cinema));
        assert_eq!(
            receiver.take_source_rate(),
            Some(SourceRateUpdate::Set(cinema))
        );
        assert_eq!(receiver.take_source_rate(), None);

        // Re-reporting the same cadence wakes nothing.
        update(Some(cinema));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert_eq!(receiver.take_source_rate(), None);

        // Clearing (e.g. pause) wakes once and yields `Clear`.
        update(None);
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        assert_eq!(receiver.source_rate(), None);
        assert_eq!(receiver.take_source_rate(), Some(SourceRateUpdate::Clear));
    }

    #[test]
    fn on_input_defaults_unit_return_to_ignored_and_propagates_handled() {
        use crate::input::{Code, Key, Modifiers};

        struct DummySource;
        impl ExternalFrameSource for DummySource {
            fn start(&mut self, _output: FrameOutput) {}
        }

        let cmd_w = SurfaceInputEvent::Key {
            pressed: true,
            key: Key::Character("w".into()),
            code: Code::KeyW,
            modifiers: Modifiers::META,
            repeat: false,
        };

        let unit_view = ExternalFrameView::new(DummySource).on_input(|_| {});
        assert_eq!(unit_view.input(&cmd_w), SurfaceInputHandling::Ignored);

        let handled_view = ExternalFrameView::new(DummySource).on_input(|event| match event {
            SurfaceInputEvent::Key {
                code: Code::KeyW,
                modifiers,
                ..
            } if modifiers.contains(Modifiers::META) => SurfaceInputHandling::Handled,
            _ => SurfaceInputHandling::Ignored,
        });
        assert_eq!(handled_view.input(&cmd_w), SurfaceInputHandling::Handled);
    }
}
