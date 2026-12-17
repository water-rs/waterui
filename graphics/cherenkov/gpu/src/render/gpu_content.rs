//! Retained GPU producers, shared across surfaces.
//!
//! A producer's output is an [`ExternalFrame`]: a rendered producer draws
//! into a buffer from its renderer-owned frame ring — what the ring is
//! belongs to the surface's compositor contract, one wgpu texture where
//! there are no system planes — and that buffer becomes the producer's
//! current frame, which every binding samples as
//! [`ImageSource::Content`](super::lower::ImageSource::Content). A
//! submitted-frame producer's current frame is whatever its
//! [`FrameSink`](cherenkov::FrameSink) last installed. Allocation and
//! setup happen the first frame a binding is drawn — a producer with no
//! drawn binding renders nothing.

use crate::interop::{
    ExternalFrame, FrameColor, FramePlanes, GpuContentBox, RgbAlpha,
    wgpu::{Context, Frame, SourceRateUpdate},
};
use cherenkov::{CompletionWaker, FrameRate, FrameTime, Instant, ProducerId, RenderError};
use std::sync::atomic::Ordering;
use std::time::Duration;
use waterui_frame_rate::combine;

use super::planes::Compositor;

/// A [`GpuProducer`](cherenkov::GpuProducer)'s renderer state: the frame
/// ring it draws into and its current frame. One producer serves bindings
/// on every surface of its engine; the surfaces that draw a rendered
/// producer each frame are the ones its redraw requests wake.
pub struct Producer {
    /// The rendered producer's content; `None` for a submitted-frame
    /// producer, whose frames come from
    /// [`FrameSink::submit`](cherenkov::FrameSink::submit).
    content: Option<GpuContentBox>,
    /// The rendered producer's frame ring; `None` for a frame producer.
    ring: Option<Ring>,
    /// The ring instance's identity — bumped every time the ring is
    /// recreated, so a buffer identity from one ring can never collide
    /// with the next ring's.
    ring_epoch: u64,
    /// The ring buffers' size — the componentwise largest size the
    /// frame's drawn bindings requested. A change reallocates the ring
    /// without setup.
    size: (u32, u32),
    /// The producer's current frame and its decode slot — the
    /// `ExternalFrame` every binding samples.
    current: Option<super::external::Slot>,
    /// Whether the platform's compositor can show the current frame on a
    /// hardware plane.
    on_plane: bool,
    /// The current frame's hand-off generation, bumped on every install:
    /// a plane showing a binding hands the system a new buffer when it
    /// changes.
    generation: u64,
    /// Which ring buffer `current`'s planes live in — the identity the
    /// ring reports; a rotation to another buffer changes it, so the
    /// slot's views and binds rebuild only when the planes change.
    buffer: u64,
    initialized: bool,
    origin: Option<Instant>,
    last_frame: Option<Instant>,
    last_scale: Option<f32>,
    again_rate: Option<cherenkov::FrameRate>,
    source_rate: Option<cherenkov::FrameRate>,
}

impl Drop for Producer {
    fn drop(&mut self) {
        if let Some(content) = &self.content {
            content.redraw.wakes.clear();
        }
    }
}

/// A layer's binding to a producer, at the pixel size the layer needs.
/// Bindings are installed, replaced and dropped only through the
/// transaction stream — a size change is a new binding.
pub struct Binding {
    /// The producer handle: the binding keeps the producer alive until
    /// it is released, and its [`ProducerId`] names the
    /// [`super::lower::ImageSource::Content`] the binding samples.
    producer: cherenkov::GpuProducer<crate::Gpu>,
    /// The output size this binding requests.
    pub size: (u32, u32),
    /// Whether the bound producer is a rendered `WORKING_FORMAT` ring buffer
    /// whose current frame matches `size` and can be composited directly
    /// without copying through an isolation scratch target.
    pub direct: bool,
}

impl Binding {
    pub const fn new(producer: cherenkov::GpuProducer<crate::Gpu>, size: (u32, u32)) -> Self {
        Self {
            producer,
            size,
            direct: false,
        }
    }

    /// The producer this binding samples.
    pub fn producer(&self) -> ProducerId {
        self.producer.id()
    }
}

impl Producer {
    /// Whether this producer renders into a `WORKING_FORMAT` ring buffer.
    pub const fn is_rendered(&self) -> bool {
        self.content.is_some()
    }

    /// Identity of the ring buffer currently installed on this producer.
    pub const fn buffer_id(&self) -> u64 {
        self.buffer
    }
    /// A rendered producer: draws into its frame ring, one render per
    /// frame at most.
    pub const fn rendered(content: GpuContentBox) -> Self {
        Self {
            content: Some(content),
            ring: None,
            ring_epoch: 0,
            size: (0, 0),
            current: None,
            on_plane: false,
            generation: 0,
            buffer: u64::MAX,
            initialized: false,
            origin: None,
            last_frame: None,
            last_scale: None,
            again_rate: None,
            source_rate: None,
        }
    }

    /// A submitted-frame producer: its frames arrive through
    /// [`submit`](Self::submit), and the render loop wakes the surfaces
    /// each one lands on.
    pub const fn submitted() -> Self {
        Self {
            content: None,
            ring: None,
            ring_epoch: 0,
            size: (0, 0),
            current: None,
            on_plane: false,
            generation: 0,
            buffer: u64::MAX,
            initialized: false,
            origin: None,
            last_frame: None,
            last_scale: None,
            again_rate: None,
            source_rate: None,
        }
    }

    /// The producer's current frame — the one every binding samples —
    /// `None` before a rendered producer draws and before a frame
    /// producer's first submit.
    pub const fn current(&self) -> Option<&super::external::Slot> {
        self.current.as_ref()
    }

    /// The producer's current frame, mutably — the encode path binds it.
    pub const fn current_mut(&mut self) -> Option<&mut super::external::Slot> {
        self.current.as_mut()
    }

    /// GPU bytes the producer holds: its ring plus its current frame's
    /// slot. The ring's buffers count once each, however many bindings
    /// show them.
    pub fn gpu_bytes(&self) -> u64 {
        self.ring.as_ref().map_or(0, Ring::bytes)
            + u64::from(self.current.is_some()) * super::external::Slot::GPU_BYTES
    }

    /// Hands the rendered producer's content to a device replacement:
    /// the next renderer registers it again and its first drawn binding
    /// runs `setup` on the new device. A submitted-frame producer has no
    /// content — its frame dropped with the device and the sink's next
    /// submit supplies one on the new device.
    pub fn into_content(mut self) -> Option<GpuContentBox> {
        let content = self.content.take();
        if let Some(content) = &content {
            content.redraw.wakes.clear();
        }
        content
    }

    /// The surfaces that drew the producer this frame: a rendered
    /// producer's redraw request wakes the host of each — the
    /// frame-membership model `update_filter_activity` applies to filters.
    /// A frame producer's frames wake the surfaces they land on instead.
    pub fn set_wakes(&self, surfaces: &[CompletionWaker]) {
        if let Some(content) = &self.content {
            content.redraw.wakes.set(surfaces, &content.redraw.dirty);
        }
    }

    pub fn wants_redraw(&self) -> bool {
        self.redraw_rate().is_some()
    }

    /// The refresh-rate vote for this producer's next redraw pass, if any.
    pub fn redraw_rate(&self) -> Option<cherenkov::FrameRate> {
        // A rendered producer without a current frame or with a dirty external
        // wake defaults to FAST unless an explicit `again_rate` narrows/widen it.
        let external_dirty = self.content.as_ref().is_some_and(|content| {
            self.current.is_none() || content.redraw.dirty.load(Ordering::Acquire)
        });
        combine(self.again_rate, external_dirty.then_some(FrameRate::FAST))
    }

    /// The producer's latched non-redrawing source cadence vote, if set.
    pub const fn source_rate(&self) -> Option<FrameRate> {
        self.source_rate
    }

    /// Sets or clears the producer's latched non-redrawing source cadence vote.
    pub const fn set_source_rate(&mut self, rate: Option<FrameRate>) {
        self.source_rate = rate;
    }

    /// A submission's frame becomes the producer's current frame — the
    /// submitted planes are new buffers every time, so the slot is
    /// rebuilt. A frame producer has no setup: the frame arrived on the
    /// device that will draw it.
    pub fn submit(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, frame: ExternalFrame) {
        self.generation += 1;
        self.on_plane = super::planes::Platform::shows(&frame);
        self.current = Some(super::external::Slot::new(
            device,
            queue,
            frame,
            self.generation,
            self.on_plane,
        ));
        // The submission's planes are not the ring's: the next rendered
        // or submitted frame rebuilds the slot rather than reusing views.
        self.buffer = u64::MAX;
    }

    /// The drawn ring buffer becomes the producer's current frame: its
    /// planes are the ring's, so when the buffer is the same as last
    /// frame's — one texture where there are no system planes — the
    /// slot keeps its views, params and binds and only the generation
    /// moves.
    fn set_current_frame(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: ExternalFrame,
        buffer: u64,
    ) {
        self.generation += 1;
        self.on_plane = super::planes::Platform::shows(&frame);
        match &mut self.current {
            Some(slot) if buffer == self.buffer => slot.swap_frame(frame, self.generation),
            _ => {
                self.buffer = buffer;
                self.current = Some(super::external::Slot::new(
                    device,
                    queue,
                    frame,
                    self.generation,
                    self.on_plane,
                ));
            }
        }
    }

    /// The frame every binding samples: the ring buffer the producer
    /// drew into, in the working space, decoding as the identity.
    const fn ring_frame(texture: wgpu::Texture) -> ExternalFrame {
        ExternalFrame {
            planes: FramePlanes::Rgb {
                plane: texture,
                alpha: RgbAlpha::Premultiplied,
            },
            color: FrameColor::LINEAR_P3,
            wait: None,
            release: None,
            #[cfg(target_vendor = "apple")]
            attachments: None,
        }
    }

    /// Draws into the next ring buffer for `size` at `scale` — the
    /// largest attachment and scale this frame's drawn bindings asked
    /// across every surface — and makes that buffer the producer's
    /// current frame. Runs setup the first time it draws, reallocates
    /// the ring on a size change without setup, and runs at most once
    /// per frame. When every ring buffer is compositor-held the frame is
    /// skipped with the redraw flag kept: the CPU never blocks.
    ///
    /// A submitted-frame producer draws nothing: its frame landed through
    /// [`submit`](Self::submit).
    #[cfg(not(target_arch = "wasm32"))]
    pub fn render(
        &mut self,
        instance: &wgpu::Instance,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame_time: FrameTime,
        (size, scale): ((u32, u32), f32),
    ) -> Result<(), RenderError> {
        if self.content.is_none() {
            // A submitted-frame producer draws nothing: its frame landed
            // through [`submit`](Self::submit).
            return Ok(());
        }
        let maximum = device.limits().max_texture_dimension_2d;
        if size.0 == 0 || size.1 == 0 || size.0 > maximum || size.1 > maximum {
            return Err(RenderError::Render(format!(
                "GPU producer size {size:?} must be nonzero and at most {maximum}"
            )));
        }
        if self.size != size {
            // A size change reallocates the ring without setup and draws
            // into the new attachment; the current frame stays until the
            // next draw replaces it.
            self.size = size;
            self.ring = None;
            self.ring_epoch += 1;
        } else if !self.wants_redraw() && self.last_scale.map(f32::to_bits) == Some(scale.to_bits())
        {
            return Ok(());
        }
        // Consume before setup/render, so an asynchronous request during either
        // remains pending and schedules another frame.
        self.content
            .as_ref()
            .expect("checked above")
            .redraw
            .dirty
            .store(false, Ordering::Release);
        if !self.initialized {
            let content = self.content.as_mut().expect("checked above");
            let redraw = content.redraw.clone();
            content.content.setup(&Context {
                instance,
                adapter,
                device,
                queue,
                format: super::WORKING_FORMAT,
                redraw,
            });
            self.initialized = true;
        }
        let next = self.ring.get_or_insert_with(Ring::new).next(device, size);
        #[cfg(target_vendor = "apple")]
        let next = next?;
        #[cfg(not(target_vendor = "apple"))]
        let next = Some(next);
        let Some(buffer) = next else {
            // Every ring buffer is held by a compositor: skip to the next
            // frame with the redraw flag kept — the CPU never blocks.
            self.again_rate.get_or_insert(cherenkov::FrameRate::FAST);
            return Ok(());
        };
        let time = frame_time.instant();
        let mut frame = Frame {
            device,
            queue,
            texture: buffer.texture,
            view: buffer.view,
            format: super::WORKING_FORMAT,
            width: self.size.0,
            height: self.size.1,
            scale,
            elapsed: time.saturating_duration_since(*self.origin.get_or_insert(time)),
            delta: self
                .last_frame
                .map_or(Duration::ZERO, |last| time.saturating_duration_since(last)),
            presentation_time: frame_time.presentation_time(),
            redraw_rate: None,
            source_rate_update: SourceRateUpdate::Unchanged,
        };
        self.content
            .as_mut()
            .expect("checked above")
            .content
            .render(&mut frame);
        self.again_rate = frame.redraw_rate;
        match frame.source_rate_update {
            SourceRateUpdate::Unchanged => {}
            SourceRateUpdate::Clear => self.source_rate = None,
            SourceRateUpdate::Set(rate) => self.source_rate = Some(rate),
        }
        self.last_frame = Some(time);
        self.last_scale = Some(scale);
        let texture = buffer.texture.clone();
        let identity = (self.ring_epoch << 32) | buffer.version;
        self.set_current_frame(device, queue, Self::ring_frame(texture), identity);
        Ok(())
    }

    /// [`render`](Self::render), on the browser executor.
    #[cfg(target_arch = "wasm32")]
    #[expect(
        clippy::future_not_send,
        reason = "the browser engine is single-threaded and its futures run on the page's event loop"
    )]
    pub async fn render(
        &mut self,
        instance: &wgpu::Instance,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame_time: FrameTime,
        (size, scale): ((u32, u32), f32),
    ) -> Result<(), RenderError> {
        if self.content.is_none() {
            return Ok(());
        }
        let maximum = device.limits().max_texture_dimension_2d;
        if size.0 == 0 || size.1 == 0 || size.0 > maximum || size.1 > maximum {
            return Err(RenderError::Render(format!(
                "GPU producer size {size:?} must be nonzero and at most {maximum}"
            )));
        }
        if self.size != size {
            self.size = size;
            self.ring = None;
            self.ring_epoch += 1;
        } else if !self.wants_redraw() && self.last_scale.map(f32::to_bits) == Some(scale.to_bits())
        {
            return Ok(());
        }
        self.content
            .as_ref()
            .expect("checked above")
            .redraw
            .dirty
            .store(false, Ordering::Release);
        if !self.initialized {
            let content = self.content.as_mut().expect("checked above");
            let redraw = content.redraw.clone();
            content
                .content
                .setup(&Context {
                    instance,
                    adapter,
                    device,
                    queue,
                    format: super::WORKING_FORMAT,
                    redraw,
                })
                .await;
            self.initialized = true;
        }
        let next = self.ring.get_or_insert_with(Ring::new).next(device, size);
        #[cfg(target_vendor = "apple")]
        let next = next?;
        #[cfg(not(target_vendor = "apple"))]
        let next = Some(next);
        let Some(buffer) = next else {
            self.again_rate.get_or_insert(FrameRate::FAST);
            return Ok(());
        };
        let time = frame_time.instant();
        let mut frame = Frame {
            device,
            queue,
            texture: buffer.texture,
            view: buffer.view,
            format: super::WORKING_FORMAT,
            width: self.size.0,
            height: self.size.1,
            scale,
            elapsed: time.saturating_duration_since(*self.origin.get_or_insert(time)),
            delta: self
                .last_frame
                .map_or(Duration::ZERO, |last| time.saturating_duration_since(last)),
            presentation_time: frame_time.presentation_time(),
            redraw_rate: None,
            source_rate_update: SourceRateUpdate::Unchanged,
        };
        self.content
            .as_mut()
            .expect("checked above")
            .content
            .render(&mut frame);
        self.again_rate = frame.redraw_rate;
        match frame.source_rate_update {
            SourceRateUpdate::Unchanged => {}
            SourceRateUpdate::Clear => self.source_rate = None,
            SourceRateUpdate::Set(rate) => self.source_rate = Some(rate),
        }
        self.last_frame = Some(time);
        self.last_scale = Some(scale);
        let texture = buffer.texture.clone();
        let identity = (self.ring_epoch << 32) | buffer.version;
        self.set_current_frame(device, queue, Self::ring_frame(texture), identity);
        Ok(())
    }
}

/// The ring buffer a render draws into.
pub struct RingBuffer<'a> {
    /// The buffer's texture.
    pub texture: &'a wgpu::Texture,
    /// Its sampled view.
    pub view: &'a wgpu::TextureView,
    /// The buffer's identity within the ring — a rotation or a
    /// reallocation changes it, so the producer's slot rebuilds only
    /// when the planes do.
    pub version: u64,
}

/// A rendered producer's frame ring.
///
/// Where the platform has no system planes the ring is exactly one wgpu
/// texture: queue order serializes the render before every read, so
/// nothing outside the engine ever holds it. On Apple the ring is
/// `IOSurface`-backed, scan-out-capable buffers deep enough for the
/// buffers the system compositor may still hold, each reused only after
/// the compositor released it
/// ([`planes::apple::ring`](super::planes::apple::ring)).
#[cfg(not(target_vendor = "apple"))]
pub struct Ring {
    image: Option<super::GpuImage>,
    /// Bumped on every reallocation so the slot sees the texture change.
    version: u64,
}

#[cfg(target_vendor = "apple")]
pub use super::planes::apple::ring::Ring;

#[cfg(not(target_vendor = "apple"))]
impl Ring {
    /// An empty ring; the first [`next`](Self::next) allocates.
    const fn new() -> Self {
        Self {
            image: None,
            version: 0,
        }
    }

    /// GPU bytes the ring holds.
    fn bytes(&self) -> u64 {
        self.image.as_ref().map_or(0, |image| {
            u64::from(image.width)
                * u64::from(image.height)
                * super::texel_bytes(super::WORKING_FORMAT)
        })
    }

    fn allocate(device: &wgpu::Device, size: (u32, u32)) -> super::GpuImage {
        let (texture, view) = super::create_target(
            device,
            "GPU content frame",
            size,
            super::TARGET_USAGES,
            super::WORKING_FORMAT,
        );
        crate::diag::create(
            device,
            "GPU content frame",
            u64::from(size.0) * u64::from(size.1) * super::texel_bytes(super::WORKING_FORMAT),
        );
        super::GpuImage {
            revision: 0,
            sampling_flags: 0,
            texture,
            view,
            width: size.0,
            height: size.1,
        }
    }

    /// The buffer this render draws into: the one buffer is freed by
    /// queue order alone, so it is never held when `next` is called.
    fn next(&mut self, device: &wgpu::Device, size: (u32, u32)) -> RingBuffer<'_> {
        if self.image.as_ref().map(|i| (i.width, i.height)) != Some(size) {
            self.image = Some(Self::allocate(device, size));
            self.version += 1;
        }
        let image = self.image.as_ref().expect("allocated above");
        RingBuffer {
            texture: &image.texture,
            view: &image.view,
            version: self.version,
        }
    }
}
