//! Linux window presentation surfaces shared by the Wayland and X11 hosts.

use std::num::NonZeroU32;
use std::rc::Rc;

use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle, WindowHandle, XcbDisplayHandle,
    XcbWindowHandle,
};

#[cfg(hydrolysis_gpu_painter)]
use super::{
    DeviceLostError, GpuGeneration, GpuUnavailable, PresentationSurface, SurfaceError,
    SurfaceFrame, SurfaceProvider, acquire_surface_texture, negotiate_host_output, reclaim_device,
    request_instance_surface_adapter,
};
use super::{PainterUnavailable, WindowPresentation};
#[cfg(hydrolysis_cpu_painter)]
use super::{PresentMode, WindowColorRange, WindowColorSpace};
#[cfg(hydrolysis_gpu_painter)]
use crate::platform::EngineGpuContext;

/// Raw display/window pair of one Linux host window.
///
/// The object is a plain copyable owner of the raw ids; the protocol object
/// inside the owning host window outlives every surface created from it.
#[derive(Debug, Clone)]
pub struct LinuxSurfaceHandle {
    display: RawDisplayHandle,
    window: RawWindowHandle,
}

impl LinuxSurfaceHandle {
    /// The XCB handle pair for `connection` and `window`.
    #[must_use]
    pub fn xcb_connection(connection: *mut core::ffi::c_void, screen: i32, window: u32) -> Self {
        let connection = std::ptr::NonNull::new(connection).expect("XCB connection is non-null");
        let window = NonZeroU32::new(window).expect("X11 window ids are non-zero");
        Self {
            display: RawDisplayHandle::Xcb(XcbDisplayHandle::new(Some(connection), screen)),
            window: RawWindowHandle::Xcb(XcbWindowHandle::new(window)),
        }
    }

    /// The Wayland handle pair for `display` and `surface`.
    #[must_use]
    pub fn wayland(display: *mut core::ffi::c_void, surface: *mut core::ffi::c_void) -> Self {
        let display = std::ptr::NonNull::new(display).expect("Wayland display is non-null");
        let surface = std::ptr::NonNull::new(surface).expect("Wayland surface is non-null");
        Self {
            display: RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display)),
            window: RawWindowHandle::Wayland(WaylandWindowHandle::new(surface)),
        }
    }
}

// SAFETY: the raw protocol objects are owned by the main-thread host window
// and outlive the surface; wgpu requires thread-safe handles although the
// surface itself is only driven on that thread.
unsafe impl Send for LinuxSurfaceHandle {}
// SAFETY: see the `Send` implementation; shared reads copy immutable raw ids.
unsafe impl Sync for LinuxSurfaceHandle {}

impl HasWindowHandle for LinuxSurfaceHandle {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        // SAFETY: the host keeps the protocol window object alive for the
        // lifetime of every surface using this borrowed handle.
        Ok(unsafe { WindowHandle::borrow_raw(self.window) })
    }
}

impl HasDisplayHandle for LinuxSurfaceHandle {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        // SAFETY: the host keeps the protocol display connection alive for
        // the lifetime of every surface using this borrowed handle.
        Ok(unsafe { DisplayHandle::borrow_raw(self.display) })
    }
}

/// The host-acquired Vulkan swapchain of one Linux window.
#[cfg(hydrolysis_gpu_painter)]
pub struct LinuxSurface {
    surface: wgpu::Surface<'static>,
    gpu: EngineGpuContext,
    handles: GpuGeneration,
    transparent: bool,
    presentation: WindowPresentation,
    config: wgpu::SurfaceConfiguration,
    selection: cherenkov_gpu::interop::OutputSelection,
    content_range: cherenkov_gpu::interop::ColorRange,
    before_present: Rc<dyn Fn()>,
}

#[cfg(hydrolysis_gpu_painter)]
impl core::fmt::Debug for LinuxSurface {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LinuxSurface")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl LinuxSurface {
    fn negotiate_output(
        surface: &wgpu::Surface<'static>,
        adapter: &wgpu::Adapter,
        transparent: bool,
        presentation: WindowPresentation,
        content_range: cherenkov_gpu::interop::ColorRange,
    ) -> Result<cherenkov_gpu::interop::OutputSelection, GpuUnavailable> {
        negotiate_host_output(surface, adapter, transparent, presentation, content_range).map_err(
            |error| {
                let info = adapter.get_info();
                GpuUnavailable::Output {
                    context: "hydrolysis linux surface",
                    adapter: info.name,
                    reason: format!("{error} ({:?})", info.backend),
                }
            },
        )
    }

    fn from_surface(
        surface: wgpu::Surface<'static>,
        gpu: EngineGpuContext,
        width: u32,
        height: u32,
        transparent: bool,
        presentation: WindowPresentation,
        before_present: Rc<dyn Fn()>,
    ) -> Result<Self, GpuUnavailable> {
        let handles = gpu.gpu.generation();
        let adapter = &handles.gpu_context().shared_device.adapter;
        let selection = Self::negotiate_output(
            &surface,
            adapter,
            transparent,
            presentation,
            cherenkov_gpu::interop::ColorRange::WideGamut,
        )?;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: selection.format,
            color_space: selection.color_space,
            width: width.max(1),
            height: height.max(1),
            present_mode: selection.present_mode,
            alpha_mode: selection.alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 2,
        };
        surface.configure(&handles.gpu_context().shared_device.device, &config);
        Ok(Self {
            surface,
            gpu,
            handles,
            transparent,
            presentation,
            config,
            selection,
            content_range: cherenkov_gpu::interop::ColorRange::WideGamut,
            before_present,
        })
    }

    /// Creates a swapchain for `handle`, sharing `shared_gpu` when supplied.
    ///
    /// # Errors
    /// [`GpuUnavailable`] when no Vulkan adapter can present the window or the
    /// device or swapchain cannot be created.
    #[expect(
        clippy::future_not_send,
        reason = "the GPU context's engine is main-thread Rc state; the Linux host drives this future on the main thread"
    )]
    pub async fn new(
        handle: LinuxSurfaceHandle,
        shared_gpu: Option<&EngineGpuContext>,
        width: u32,
        height: u32,
        transparent: bool,
        presentation: WindowPresentation,
        before_present: Rc<dyn Fn()>,
    ) -> Result<(Self, EngineGpuContext), GpuUnavailable> {
        let (gpu, surface) = if let Some(gpu) = shared_gpu {
            let surface = gpu
                .gpu
                .generation()
                .gpu_context()
                .shared_device
                .instance
                .create_surface(handle)
                .map_err(|source| GpuUnavailable::Surface {
                    context: "hydrolysis linux surface",
                    source,
                })?;
            (gpu.clone(), surface)
        } else {
            let (instance, surface, adapter, backends) =
                request_instance_surface_adapter("hydrolysis linux surface", |instance| {
                    instance.create_surface(handle.clone())
                })
                .await?;
            (
                EngineGpuContext::open(instance, adapter, backends, "hydrolysis linux surface")
                    .await?,
                surface,
            )
        };
        Ok((
            Self::from_surface(
                surface,
                gpu.clone(),
                width,
                height,
                transparent,
                presentation,
                before_present,
            )?,
            gpu,
        ))
    }

    fn ensure_live_generation(&mut self) -> Result<(), DeviceLostError> {
        let gpu = self.gpu.clone();
        let generation = gpu.gpu.ensure_live(|instance| {
            pollster::block_on(gpu.recreate(instance, Some(&self.surface)))
        })?;
        if generation.gpu_context().context_id == self.handles.gpu_context().context_id {
            return Ok(());
        }
        self.handles = generation;
        let shared = &self.handles.gpu_context().shared_device;
        match Self::negotiate_output(
            &self.surface,
            &shared.adapter,
            self.transparent,
            self.presentation,
            self.content_range,
        ) {
            Ok(selection) => {
                self.config.alpha_mode = selection.alpha_mode;
                self.config.format = selection.format;
                self.config.color_space = selection.color_space;
                self.config.present_mode = selection.present_mode;
                self.selection = selection;
            }
            Err(error) => tracing::error!(
                "{error}; the rebuilt device keeps the previous output configuration"
            ),
        }
        self.surface.configure(&shared.device, &self.config);
        Ok(())
    }

    /// Re-negotiates alpha/output for a transparency change.
    pub fn set_transparent(&mut self, transparent: bool) {
        let selection = match Self::negotiate_output(
            &self.surface,
            &self.handles.gpu_context().shared_device.adapter,
            transparent,
            self.presentation,
            self.content_range,
        ) {
            Ok(selection) => selection,
            Err(error) => {
                tracing::error!("{error}; the window keeps its current transparency");
                return;
            }
        };
        if selection.alpha_mode != self.selection.alpha_mode
            || selection.format != self.selection.format
            || selection.color_space != self.selection.color_space
            || selection.present_mode != self.selection.present_mode
        {
            self.config.alpha_mode = selection.alpha_mode;
            self.config.format = selection.format;
            self.config.color_space = selection.color_space;
            self.config.present_mode = selection.present_mode;
            self.surface.configure(
                &self.handles.gpu_context().shared_device.device,
                &self.config,
            );
        }
        self.selection = selection;
        self.transparent = transparent;
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl PresentationSurface for LinuxSurface {
    fn device(&self) -> &wgpu::Device {
        &self.handles.gpu_context().shared_device.device
    }

    fn queue(&self) -> &wgpu::Queue {
        &self.handles.gpu_context().shared_device.queue
    }

    fn generation(&self) -> &GpuGeneration {
        &self.handles
    }

    fn size(&self) -> (u32, u32) {
        (self.config.width, self.config.height)
    }

    fn resize(&mut self, width: u32, height: u32) {
        if let Err(error) = self.ensure_live_generation() {
            tracing::debug!(%error, "hydrolysis linux surface resized on an unrecoverable device");
        }
        self.config.width = width.max(1);
        self.config.height = height.max(1);
        self.surface.configure(
            &self.handles.gpu_context().shared_device.device,
            &self.config,
        );
    }

    fn ensure_live(&mut self) -> Result<(), DeviceLostError> {
        self.ensure_live_generation()
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl SurfaceProvider for LinuxSurface {
    fn acquire(&mut self) -> Result<SurfaceFrame, SurfaceError> {
        if self.handles.loss().is_lost() {
            return Err(SurfaceError::Lost);
        }
        let output = acquire_surface_texture(&self.surface)?;
        let view = output
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        Ok(SurfaceFrame::Window { output, view })
    }

    fn present(&mut self, frame: SurfaceFrame) {
        match frame {
            SurfaceFrame::Window { output, .. } => {
                (self.before_present)();
                let shared = &self.handles.gpu_context().shared_device;
                shared.queue.present(output);
                reclaim_device(&shared.device);
            }
            SurfaceFrame::Offscreen { .. } => {
                waterui_core::contract_violation!(
                    "hydrolysis linux surface received an offscreen frame; the frame is dropped"
                );
            }
        }
    }

    fn format(&self) -> wgpu::TextureFormat {
        self.config.format
    }

    fn set_content_range(&mut self, range: cherenkov_gpu::interop::ColorRange) {
        if range > self.content_range {
            self.content_range = range;
            self.set_transparent(self.transparent);
        }
    }

    fn output_alpha(&self) -> cherenkov_gpu::interop::OutputAlpha {
        cherenkov_gpu::interop::surface_output_alpha(self.selection.alpha_mode)
    }

    fn display_headroom(&self) -> f32 {
        self.selection.reported_headroom.unwrap_or(1.0)
    }

    fn output_color(&self) -> cherenkov_gpu::interop::OutputColor {
        self.selection.output_color()
    }
}

/// Software presentation for a Linux host window.
#[cfg(hydrolysis_cpu_painter)]
pub struct LinuxRasterSurface {
    inner: super::SoftwareWindowSurface<LinuxSurfaceHandle, LinuxSurfaceHandle>,
    before_present: Rc<dyn Fn()>,
}

#[cfg(hydrolysis_cpu_painter)]
impl core::fmt::Debug for LinuxRasterSurface {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("LinuxRasterSurface").finish_non_exhaustive()
    }
}

#[cfg(hydrolysis_cpu_painter)]
impl LinuxRasterSurface {
    /// Opens the software presentation surface.
    ///
    /// # Errors
    /// [`PainterUnavailable`] when softbuffer cannot open the display/window or
    /// the requested presentation is impossible for CPU presentation.
    pub fn new(
        handle: LinuxSurfaceHandle,
        state: Rc<crate::engine::RasterEngineState>,
        presentation: WindowPresentation,
        initial_size: (u32, u32),
        before_present: Rc<dyn Fn()>,
    ) -> Result<Self, PainterUnavailable> {
        assert_eq!(
            presentation.present_mode,
            PresentMode::DisplaySynchronized,
            "unsatisfiable window present_mode {:?}: CPU software presentation offers only DisplaySynchronized",
            presentation.present_mode
        );
        if let Some(WindowColorSpace::Required(
            WindowColorRange::WideGamut | WindowColorRange::HighDynamicRange,
        )) = presentation.color_space
        {
            panic!(
                "unsatisfiable window color_space {:?}: CPU software presentation offers only Standard (sRGB)",
                presentation.color_space
            );
        }
        let inner = super::SoftwareWindowSurface::new(handle.clone(), handle, state, initial_size)?;
        Ok(Self {
            inner,
            before_present,
        })
    }

    pub(crate) const fn resize(&mut self, width: u32, height: u32) {
        self.inner.resize(width, height);
    }

    pub(crate) fn present_frame(
        &mut self,
        renderer: &mut crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
    ) -> Result<crate::runner::window::SurfaceRenderResult, crate::runner::window::FrameFailure>
    {
        let before_present = Rc::clone(&self.before_present);
        self.inner
            .present_frame(renderer, clear_color, display_scale, move || {
                before_present();
            })
    }
}

/// The painter selected once for the process's Linux windows.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum LinuxPainter {
    /// Vulkan presentation through one shared device chain.
    #[cfg(hydrolysis_gpu_painter)]
    Gpu(EngineGpuContext),
    /// CPU presentation through softbuffer.
    #[cfg(hydrolysis_cpu_painter)]
    Cpu(Rc<crate::engine::RasterEngineState>),
}

/// One window's selected presentation.
#[derive(Debug)]
#[non_exhaustive]
pub enum LinuxPresentation {
    /// Vulkan swapchain presentation.
    #[cfg(hydrolysis_gpu_painter)]
    Gpu(Box<LinuxSurface>),
    /// CPU software presentation.
    #[cfg(hydrolysis_cpu_painter)]
    Cpu(LinuxRasterSurface),
}

impl LinuxPresentation {
    pub(crate) fn resize(&mut self, width: u32, height: u32) {
        match self {
            #[cfg(hydrolysis_gpu_painter)]
            Self::Gpu(surface) => PresentationSurface::resize(&mut **surface, width, height),
            #[cfg(hydrolysis_cpu_painter)]
            Self::Cpu(surface) => surface.resize(width, height),
        }
    }

    pub(crate) fn set_transparent(&mut self, transparent: bool) {
        match self {
            #[cfg(hydrolysis_gpu_painter)]
            Self::Gpu(surface) => surface.set_transparent(transparent),
            #[cfg(hydrolysis_cpu_painter)]
            Self::Cpu(_) => {
                let _ = transparent;
            }
        }
    }

    /// Opens the first or a shared presentation for `handle`, preferring a
    /// hardware Vulkan adapter and using the CPU painter where both painters
    /// are compiled in and no hardware adapter qualifies.
    ///
    /// # Errors
    /// [`PainterUnavailable`] when the selected painter cannot open.
    pub(crate) fn open(
        handle: LinuxSurfaceHandle,
        shared_painter: Option<&LinuxPainter>,
        initial_size: (u32, u32),
        transparent: bool,
        presentation: WindowPresentation,
        before_present: Rc<dyn Fn()>,
    ) -> Result<(Self, LinuxPainter), PainterUnavailable> {
        if let Some(painter) = shared_painter {
            return match painter {
                #[cfg(hydrolysis_gpu_painter)]
                LinuxPainter::Gpu(gpu) => {
                    let (surface, gpu) = pollster::block_on(LinuxSurface::new(
                        handle,
                        Some(gpu),
                        initial_size.0,
                        initial_size.1,
                        transparent,
                        presentation,
                        before_present,
                    ))?;
                    Ok((Self::Gpu(Box::new(surface)), LinuxPainter::Gpu(gpu)))
                }
                #[cfg(hydrolysis_cpu_painter)]
                LinuxPainter::Cpu(cpu) => {
                    let surface = LinuxRasterSurface::new(
                        handle,
                        Rc::clone(cpu),
                        presentation,
                        initial_size,
                        before_present,
                    )?;
                    Ok((Self::Cpu(surface), LinuxPainter::Cpu(Rc::clone(cpu))))
                }
            };
        }

        #[cfg(hydrolysis_both_painters)]
        {
            if !super::should_force_fallback_adapter()
                && let Ok((surface, gpu)) = pollster::block_on(LinuxSurface::new(
                    handle.clone(),
                    None,
                    initial_size.0,
                    initial_size.1,
                    transparent,
                    presentation,
                    before_present.clone(),
                ))
            {
                tracing::info!(target: "hydrolysis::gpu", "window painter: GPU");
                return Ok((Self::Gpu(Box::new(surface)), LinuxPainter::Gpu(gpu)));
            }
            tracing::info!(target: "hydrolysis::gpu", "window painter: CPU, no usable hardware GPU");
            let cpu = crate::engine::RasterEngineState::new().map_err(PainterUnavailable::Cpu)?;
            let surface = LinuxRasterSurface::new(
                handle,
                Rc::clone(&cpu),
                presentation,
                initial_size,
                before_present,
            )?;
            Ok((Self::Cpu(surface), LinuxPainter::Cpu(cpu)))
        }

        #[cfg(all(hydrolysis_gpu_painter, not(hydrolysis_both_painters)))]
        {
            let (surface, gpu) = pollster::block_on(LinuxSurface::new(
                handle,
                None,
                initial_size.0,
                initial_size.1,
                transparent,
                presentation,
                before_present,
            ))?;
            Ok((Self::Gpu(Box::new(surface)), LinuxPainter::Gpu(gpu)))
        }

        #[cfg(all(hydrolysis_cpu_painter, not(hydrolysis_both_painters)))]
        {
            let cpu = crate::engine::RasterEngineState::new().map_err(PainterUnavailable::Cpu)?;
            let surface = LinuxRasterSurface::new(
                handle,
                Rc::clone(&cpu),
                presentation,
                initial_size,
                before_present,
            )?;
            Ok((Self::Cpu(surface), LinuxPainter::Cpu(cpu)))
        }
    }
}

impl crate::runner::window::PaintedFrame for LinuxPresentation {
    fn render_frame(
        &mut self,
        renderer: &mut crate::renderer::HydrolysisRenderer<crate::text::ParleyEngine>,
        clear_color: peniko::Color,
        display_scale: f64,
    ) -> Result<crate::runner::window::SurfaceRenderResult, crate::runner::window::FrameFailure>
    {
        match self {
            #[cfg(hydrolysis_gpu_painter)]
            Self::Gpu(surface) => crate::runner::window::PaintedFrame::render_frame(
                &mut **surface,
                renderer,
                clear_color,
                display_scale,
            ),
            #[cfg(hydrolysis_cpu_painter)]
            Self::Cpu(surface) => surface.present_frame(renderer, clear_color, display_scale),
        }
    }
}
