//! `DirectComposition` presentation for one Win32 window.

use std::fmt;

#[cfg(hydrolysis_cpu_painter)]
use std::num::NonZeroIsize;

#[cfg(hydrolysis_cpu_painter)]
use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawWindowHandle,
    Win32WindowHandle, WindowHandle,
};
use windows::Win32::Foundation::HWND;
#[cfg(hydrolysis_gpu_painter)]
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice2, IDCompositionDesktopDevice, IDCompositionTarget, IDCompositionVisual,
};
#[cfg(hydrolysis_gpu_painter)]
use windows::core::Interface;

use crate::platform::WindowPresentation;
#[cfg(hydrolysis_gpu_painter)]
use crate::platform::{
    DeviceLostError, EngineGpuContext, GpuGeneration, GpuUnavailable, PresentationSurface,
    SurfaceError, SurfaceFrame, SurfaceProvider, acquire_surface_texture, negotiate_host_output,
    reclaim_device,
};
#[cfg(hydrolysis_cpu_painter)]
use waterui_backend_core::window::{PresentMode, WindowColorRange, WindowColorSpace};
use waterui_core::contract_violation;

const CONTEXT: &str = "hydrolysis Win32 DirectComposition surface";

#[cfg(hydrolysis_gpu_painter)]
/// The composition objects binding a wgpu DX12 visual surface below one
/// top-level `HWND`. The root visual owns the child whose swapchain wgpu
/// creates; keeping them separate lets window chrome and hosted layers join
/// the same tree without rebinding the swapchain visual.
pub(super) struct CompositionTree {
    device: IDCompositionDesktopDevice,
    _target: IDCompositionTarget,
    _root: IDCompositionVisual,
    child: IDCompositionVisual,
}

#[cfg(hydrolysis_gpu_painter)]
impl CompositionTree {
    fn new(gpu: &EngineGpuContext, hwnd: HWND) -> Result<Self, GpuUnavailable> {
        let generation = gpu.gpu.generation();
        let device = generation.gpu_context().shared_device.device.clone();
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        let hal = unsafe { device.as_hal::<wgpu::hal::api::Dx12>() }.ok_or_else(|| {
            GpuUnavailable::Output {
                context: CONTEXT,
                adapter: generation
                    .gpu_context()
                    .shared_device
                    .adapter
                    .get_info()
                    .name,
                reason: "the selected adapter is not the DX12 backend".to_owned(),
            }
        })?;
        let raw = hal.raw_device();
        let dcomp: IDCompositionDesktopDevice =
            // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
            unsafe { DCompositionCreateDevice2(raw) }.map_err(|error| GpuUnavailable::Output {
                context: CONTEXT,
                adapter: generation
                    .gpu_context()
                    .shared_device
                    .adapter
                    .get_info()
                    .name,
                reason: format!("DCompositionCreateDevice2 failed: {error}"),
            })?;
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        let (target, root, child) = unsafe {
            let target =
                dcomp
                    .CreateTargetForHwnd(hwnd, false)
                    .map_err(|error| GpuUnavailable::Output {
                        context: CONTEXT,
                        adapter: generation
                            .gpu_context()
                            .shared_device
                            .adapter
                            .get_info()
                            .name,
                        reason: format!(
                            "IDCompositionDesktopDevice::CreateTargetForHwnd failed: {error}"
                        ),
                    })?;
            let root = dcomp
                .CreateVisual()
                .map_err(|error| GpuUnavailable::Output {
                    context: CONTEXT,
                    adapter: generation
                        .gpu_context()
                        .shared_device
                        .adapter
                        .get_info()
                        .name,
                    reason: format!("IDCompositionDevice::CreateVisual(root) failed: {error}"),
                })?;
            let child = dcomp
                .CreateVisual()
                .map_err(|error| GpuUnavailable::Output {
                    context: CONTEXT,
                    adapter: generation
                        .gpu_context()
                        .shared_device
                        .adapter
                        .get_info()
                        .name,
                    reason: format!("IDCompositionDevice::CreateVisual(child) failed: {error}"),
                })?;
            root.AddVisual(&child, true, None)
                .and_then(|()| target.SetRoot(&root))
                .and_then(|()| dcomp.Commit())
                .map_err(|error| GpuUnavailable::Output {
                    context: CONTEXT,
                    adapter: generation
                        .gpu_context()
                        .shared_device
                        .adapter
                        .get_info()
                        .name,
                    reason: format!("DirectComposition tree commit failed: {error}"),
                })?;
            (target, root, child)
        };
        Ok(Self {
            device: dcomp,
            _target: target,
            _root: root.into(),
            child: child.into(),
        })
    }

    fn child_raw(&self) -> *mut core::ffi::c_void {
        self.child.as_raw()
    }

    fn commit(&self) {
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        unsafe {
            if let Err(error) = self.device.Commit() {
                tracing::warn!("hydrolysis Win32 DirectComposition commit failed: {error}");
            }
        }
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl fmt::Debug for CompositionTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompositionTree").finish_non_exhaustive()
    }
}

#[cfg(hydrolysis_gpu_painter)]
/// The host-acquired wgpu surface on the window's `DirectComposition` child
/// visual. The child visual carries premultiplied alpha, so transparent and
/// backdrop-material windows compose without an opaque `HWND` swapchain.
pub(super) struct Win32CompositionSurface {
    surface: wgpu::Surface<'static>,
    gpu: EngineGpuContext,
    handles: GpuGeneration,
    transparent: bool,
    presentation: WindowPresentation,
    config: wgpu::SurfaceConfiguration,
    selection: cherenkov_gpu::interop::OutputSelection,
    content_range: cherenkov_gpu::interop::ColorRange,
    tree: CompositionTree,
}

#[cfg(hydrolysis_gpu_painter)]
impl fmt::Debug for Win32CompositionSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Win32CompositionSurface")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl Win32CompositionSurface {
    pub(super) fn new(
        hwnd: HWND,
        width: u32,
        height: u32,
        gpu: EngineGpuContext,
        transparent: bool,
        presentation: WindowPresentation,
    ) -> Result<Self, GpuUnavailable> {
        let handles = gpu.gpu.generation();
        let tree = CompositionTree::new(&gpu, hwnd)?;
        let instance = &handles.gpu_context().shared_device.instance;
        // SAFETY: `tree.child` is a live IDCompositionVisual owned by this
        // surface and outlives the wgpu surface created from it; wgpu keeps
        // its own reference for the surface lifetime.
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        let surface = unsafe {
            instance.create_surface_unsafe(wgpu::SurfaceTargetUnsafe::CompositionVisual(
                tree.child_raw(),
            ))
        }
        .map_err(|source| GpuUnavailable::Surface {
            context: CONTEXT,
            source,
        })?;
        let selection = negotiate_host_output(
            &surface,
            &handles.gpu_context().shared_device.adapter,
            transparent,
            presentation,
            cherenkov_gpu::interop::ColorRange::WideGamut,
        )
        .map_err(|error| {
            let info = handles.gpu_context().shared_device.adapter.get_info();
            assert!(
                !(matches!(error, cherenkov::SurfaceError::UnsupportedTarget(_))
                    && presentation.has_explicit_request()),
                "unsatisfiable window presentation ({presentation:?}) on {} ({:?}): {error}",
                info.name,
                info.backend
            );
            GpuUnavailable::Output {
                context: CONTEXT,
                adapter: info.name,
                reason: format!("{error} ({:?})", info.backend),
            }
        })?;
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
            tree,
        })
    }

    fn ensure_live(&mut self) -> Result<(), DeviceLostError> {
        let gpu = self.gpu.clone();
        let generation = gpu.gpu.ensure_live(|instance| {
            pollster::block_on(gpu.recreate(instance, Some(&self.surface)))
        })?;
        if generation.gpu_context().context_id == self.handles.gpu_context().context_id {
            return Ok(());
        }
        self.handles = generation;
        let shared = &self.handles.gpu_context().shared_device;
        match negotiate_host_output(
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

    pub(super) fn set_transparent(&mut self, transparent: bool) {
        let selection = match negotiate_host_output(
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

    pub(super) fn commit_composition(&self) {
        self.tree.commit();
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl PresentationSurface for Win32CompositionSurface {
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
        let width = width.max(1);
        let height = height.max(1);
        if self.config.width == width && self.config.height == height {
            return;
        }
        if let Err(error) = self.ensure_live() {
            tracing::debug!(%error, "hydrolysis Win32 surface resized on an unrecoverable device");
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(
            &self.handles.gpu_context().shared_device.device,
            &self.config,
        );
    }

    fn ensure_live(&mut self) -> Result<(), DeviceLostError> {
        Self::ensure_live(self)
    }
}

#[cfg(hydrolysis_gpu_painter)]
impl SurfaceProvider for Win32CompositionSurface {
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
                let shared = &self.handles.gpu_context().shared_device;
                shared.queue.present(output);
                self.commit_composition();
                reclaim_device(&shared.device);
            }
            SurfaceFrame::Offscreen { .. } => {
                contract_violation!(
                    "hydrolysis Win32 surface received an offscreen frame; the frame is dropped"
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

#[cfg(hydrolysis_cpu_painter)]
#[derive(Clone, Copy, Debug)]
pub(super) struct Win32RawWindow(HWND);

#[cfg(hydrolysis_cpu_painter)]
impl HasWindowHandle for Win32RawWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let hwnd =
            NonZeroIsize::new(self.0.0 as isize).expect("a live Win32 window handle is non-zero");
        // SAFETY: the window-handle ownership, COM object lifetimes, and output-pointer validity are upheld by the surrounding Win32 host contract.
        Ok(unsafe {
            WindowHandle::borrow_raw(RawWindowHandle::Win32(Win32WindowHandle::new(hwnd)))
        })
    }
}

#[cfg(hydrolysis_cpu_painter)]
impl HasDisplayHandle for Win32RawWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        Ok(DisplayHandle::windows())
    }
}

/// Software presentation of one Win32 window through `softbuffer` and the
/// Cherenkov CPU rasterizer.
#[cfg(hydrolysis_cpu_painter)]
pub(super) struct Win32RasterSurface {
    inner: crate::platform::SoftwareWindowSurface<Win32RawWindow, Win32RawWindow>,
}

#[cfg(hydrolysis_cpu_painter)]
impl fmt::Debug for Win32RasterSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Win32RasterSurface").finish_non_exhaustive()
    }
}

#[cfg(hydrolysis_cpu_painter)]
impl Win32RasterSurface {
    fn new(
        hwnd: HWND,
        width: u32,
        height: u32,
        state: std::rc::Rc<crate::engine::RasterEngineState>,
        presentation: WindowPresentation,
    ) -> Self {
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
        let raw = Win32RawWindow(hwnd);
        let inner = crate::platform::SoftwareWindowSurface::new(
            raw,
            raw,
            state,
            (width.max(1), height.max(1)),
        )
        .unwrap_or_else(|error| {
            panic!("hydrolysis Win32 software surface creation failed: {error}")
        });
        Self { inner }
    }
}

/// The painter selected once for the Win32 host and shared by its windows.
#[derive(Clone, Debug)]
pub(super) enum Win32Painter {
    #[cfg(hydrolysis_gpu_painter)]
    Gpu(EngineGpuContext),
    #[cfg(hydrolysis_cpu_painter)]
    Cpu(std::rc::Rc<crate::engine::RasterEngineState>),
}

/// Presentation of one Win32 window on the host's selected painter.
#[derive(Debug)]
pub(super) enum Win32Presentation {
    #[cfg(hydrolysis_gpu_painter)]
    Gpu(Box<Win32CompositionSurface>),
    #[cfg(hydrolysis_cpu_painter)]
    Cpu(Win32RasterSurface),
}

impl Win32Presentation {
    pub(super) fn new(
        hwnd: HWND,
        width: u32,
        height: u32,
        painter: Win32Painter,
        transparent: bool,
        presentation: WindowPresentation,
    ) -> Self {
        match painter {
            #[cfg(hydrolysis_gpu_painter)]
            Win32Painter::Gpu(gpu) => Self::Gpu(Box::new(
                Win32CompositionSurface::new(hwnd, width, height, gpu, transparent, presentation)
                    .unwrap_or_else(|error| crate::runner::exit_without_gpu(error)),
            )),
            #[cfg(hydrolysis_cpu_painter)]
            Win32Painter::Cpu(cpu) => {
                let _ = transparent;
                Self::Cpu(Win32RasterSurface::new(
                    hwnd,
                    width,
                    height,
                    cpu,
                    presentation,
                ))
            }
        }
    }

    pub(super) fn resize(&mut self, width: u32, height: u32) {
        match self {
            #[cfg(hydrolysis_gpu_painter)]
            Self::Gpu(surface) => surface.resize(width, height),
            #[cfg(hydrolysis_cpu_painter)]
            Self::Cpu(surface) => surface.inner.resize(width, height),
        }
    }

    pub(super) fn set_transparent(&mut self, transparent: bool) {
        match self {
            #[cfg(hydrolysis_gpu_painter)]
            Self::Gpu(surface) => surface.set_transparent(transparent),
            #[cfg(hydrolysis_cpu_painter)]
            Self::Cpu(_) => {
                let _ = transparent;
            }
        }
    }
}

impl crate::runner::window::PaintedFrame for Win32Presentation {
    #[cfg(all(not(target_arch = "wasm32"), not(hydrolysis_hwui)))]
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
            Self::Cpu(surface) => {
                surface
                    .inner
                    .present_frame(renderer, clear_color, display_scale, || {})
            }
        }
    }
}
