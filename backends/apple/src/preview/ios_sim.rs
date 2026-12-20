//! Headless `aarch64-apple-ios-sim` preview runner driven by `UIApplicationMain`
//! against an in-process `CAWindowServer` (`SimFramebuffer`) and `FBSWorkspace`
//! scene host.

use std::cell::Cell;
use std::ffi::{CStr, c_char, c_void};
use std::process;
use std::ptr;
use std::rc::Rc;
use std::str::FromStr as _;
use std::time::{Duration, Instant};

use cocoa_ui::bitmap::{ExtendedColorSpace, HdrRaster};
use cocoa_ui::objc2::Message as _;
use cocoa_ui::objc2::rc::Retained;
use cocoa_ui::objc2_core_foundation::{CFRunLoop, kCFRunLoopDefaultMode};
use cocoa_ui::objc2_ui_kit::UIWindow;
use cocoa_ui::uikit::{HostView, ViewController, current_scheme, window_root};
use cocoa_ui::{ColorScheme, MainThreadMarker};
use half::f16;
use waterui_backend_core::Environment;
#[cfg(feature = "inspector")]
use waterui_backend_core::inspector::{InspectorRuntime, install as install_inspector};
use waterui_backend_core::offscreen::{CaptureColor, HdrFrame};
use waterui_capture::ContentLedger;
use waterui_capture::view_renderer::RenderResult;
use waterui_core::layout::Size;
use waterui_layout::AutomaticLayoutDirection;
use waterui_locale::{Locale, layout_direction, layout_direction_computed};
use waterui_preview_protocol::run::{PreviewColorScheme, PreviewRunConfig};
use waterui_resources::ResourceContext;
use waterui_text::install_system_font_collection;

use crate::contract::KeepAlive;
use crate::dispatch::install as install_dispatch;
use crate::embedding::mount_content;
use crate::fonts::FontRegistrations;
#[cfg(feature = "gpu_surface")]
use crate::gpu_runtime::install_lazy as install_lazy_gpu;
use crate::locale::install as install_locale;
use crate::offscreen_session::{self, AppleOffscreenSession, SessionHost};
use crate::preview::{ComposeFn, DriveFn, PreviewError, ViewFn};
use crate::reduce_motion::install as install_reduce_motion;
use crate::resources::install_application;
use crate::startup::initialize_for_preview;
use crate::theme;

const TOUCH_BEGAN: i32 = 0;
const TOUCH_MOVED: i32 = 1;
const TOUCH_ENDED: i32 = 2;
const TOUCH_CANCELLED: i32 = 3;

const FOURCC_RGHA: u32 = u32::from_be_bytes(*b"RGhA");
const FOURCC_BGRA: u32 = u32::from_be_bytes(*b"BGRA");

type SceneReadyCallback = extern "C" fn(window_ptr: *mut c_void, user_data: *mut c_void);

unsafe extern "C" {
    fn waterui_ios_sim_preview_bootstrap(
        logical_width: f64,
        logical_height: f64,
        scale: f64,
        color_scheme_override: i32,
        has_safe_area_override: bool,
        safe_area_top: f64,
        safe_area_left: f64,
        safe_area_bottom: f64,
        safe_area_right: f64,
    ) -> i32;
    fn waterui_ios_sim_preview_enter_app(
        on_scene_ready: SceneReadyCallback,
        user_data: *mut c_void,
    ) -> i32;
    fn waterui_ios_sim_dispatch_touch(phase: i32, x: f32, y: f32);
    fn waterui_ios_sim_dispatch_scroll(x: f32, y: f32, dx: f32, dy: f32);
    fn waterui_ios_sim_frame_count() -> u64;
    fn waterui_ios_sim_has_hosted_layers() -> bool;
    fn waterui_ios_sim_request_present();
    fn waterui_ios_sim_copy_latest_frame(
        out_buf: *mut u8,
        out_capacity: usize,
        out_width: *mut u32,
        out_height: *mut u32,
        out_pixel_format: *mut u32,
        out_bytes_per_element: *mut u32,
        out_seq: *mut u64,
    ) -> bool;
    fn waterui_ios_sim_copy_colorspace_name(out_buf: *mut c_char, out_capacity: usize) -> usize;
}

struct LaunchPayload {
    compose: ComposeFn,
    view: ViewFn,
    resources: ResourceContext,
    color_scheme: Option<ColorScheme>,
    locale_override: Option<Locale>,
    color: CaptureColor,
    config: PreviewRunConfig,
    drive: DriveFn,
    load_started: Instant,
    #[cfg(feature = "inspector")]
    inspector: Option<InspectorRuntime>,
}

/// Runs the iOS Simulator preview inside `UIApplicationMain`.
pub(super) fn drive(
    compose: ComposeFn,
    view: ViewFn,
    resources: ResourceContext,
    config: PreviewRunConfig,
    drive: DriveFn,
) -> Result<(), PreviewError> {
    let load_started = Instant::now();
    let _mtm = MainThreadMarker::new().ok_or(PreviewError::NotMainThread)?;

    let locale_override = config
        .locale()
        .map(|tag| {
            Locale::from_str(tag).map_err(|error| PreviewError::InvalidLocale {
                tag: tag.to_owned(),
                reason: error.to_string(),
            })
        })
        .transpose()?;
    let logical_width = f64::from(config.width());
    let logical_height = f64::from(config.height());
    let scale = f64::from(config.scale().round().max(1.0));
    let color_scheme = config.color_scheme().map(|scheme| match scheme {
        PreviewColorScheme::Light => ColorScheme::Light,
        PreviewColorScheme::Dark => ColorScheme::Dark,
    });
    let scheme_code = match color_scheme {
        None => 0,
        Some(ColorScheme::Light) => 1,
        Some(ColorScheme::Dark) => 2,
    };
    let rtl = locale_override
        .as_ref()
        .is_some_and(|locale| layout_direction(locale).is_right_to_left());
    let (has_safe_area_override, safe_top, safe_left, safe_bottom, safe_right) = config
        .safe_area()
        .map_or((false, 0.0, 0.0, 0.0, 0.0), |insets| {
            let (left, right) = if rtl {
                (insets.trailing(), insets.leading())
            } else {
                (insets.leading(), insets.trailing())
            };
            (
                true,
                f64::from(insets.top()),
                f64::from(left),
                f64::from(insets.bottom()),
                f64::from(right),
            )
        });

    let color = waterui_preview_host::mount_request(&config).color();

    // Bootstrap CAWindowServer + BKS/FBS interposers BEFORE `initialize_for_preview()`
    // so `UIScreen.mainScreen` binds to our SimFramebuffer CADisplay on first access.
    // SAFETY: called once on the main thread before UIKit initializes UIScreen.
    let boot_status = unsafe {
        waterui_ios_sim_preview_bootstrap(
            logical_width,
            logical_height,
            scale,
            scheme_code,
            has_safe_area_override,
            safe_top,
            safe_left,
            safe_bottom,
            safe_right,
        )
    };
    if boot_status != 0 {
        return Err(PreviewError::SimulatorBootstrap(format!(
            "iOS Simulator preview bootstrap failed with status {boot_status}"
        )));
    }

    #[cfg(feature = "inspector")]
    let inspector = initialize_for_preview();
    #[cfg(not(feature = "inspector"))]
    initialize_for_preview();

    let payload = Box::new(LaunchPayload {
        compose,
        view,
        resources,
        color_scheme,
        locale_override,
        color,
        config,
        drive,
        load_started,
        #[cfg(feature = "inspector")]
        inspector,
    });
    let user_data = Box::into_raw(payload).cast::<c_void>();

    // SAFETY: called on the main thread with a valid callback and owned heap payload.
    let status = unsafe { waterui_ios_sim_preview_enter_app(on_scene_ready, user_data) };
    if status != 0 {
        return Err(PreviewError::SimulatorBootstrap(format!(
            "iOS Simulator preview UIApplicationMain failed with status {status}"
        )));
    }
    Err(PreviewError::RunLoopExited)
}

extern "C" fn on_scene_ready(window_ptr: *mut c_void, user_data: *mut c_void) {
    // SAFETY: `user_data` was produced by `Box::into_raw` in `drive` and is invoked once.
    let payload = unsafe { Box::from_raw(user_data.cast::<LaunchPayload>()) };
    // SAFETY: `window_ptr` is a live `UIWindow` passed from `WaterUIPreviewSceneDelegate`.
    let window = unsafe {
        Retained::retain(window_ptr.cast::<UIWindow>())
            .expect("scene delegate must pass a valid UIWindow")
    };
    let mtm = MainThreadMarker::new().expect("scene connection runs on the main thread");

    let mut keepers = KeepAlive::default();
    let mut env = Environment::new();
    #[cfg(feature = "inspector")]
    install_inspector(&mut env, payload.inspector);
    install_system_font_collection(&mut env);
    let mut fonts = FontRegistrations::default();
    env.insert(payload.resources);
    install_application(&mut env, &mut fonts);
    install_dispatch(&mut env);

    let initial_scheme = payload.color_scheme.unwrap_or_else(current_scheme);
    let installed_theme = Rc::new(theme::install(&mut env, initial_scheme));
    if let Some(locale) = payload.locale_override {
        crate::locale::install_override(&mut env, locale);
        env.insert(AutomaticLayoutDirection(layout_direction_computed(&env)));
    } else {
        let locale = install_locale(&mut env, mtm);
        keepers.keep(locale);
    }
    keepers.keep(install_reduce_motion(&mut env, mtm));
    crate::accessibility_announcer::install(&mut env);
    keepers.keep(fonts);
    #[cfg(feature = "gpu_surface")]
    install_lazy_gpu(&mut env, mtm);

    let compose = payload.compose;
    let view = payload.view;
    let color_scheme = payload.color_scheme;
    let color = payload.color;
    let config = payload.config;
    let drive = payload.drive;
    let load_started = payload.load_started;

    let env = compose(env);
    tracing::info!(
        phase = "load",
        elapsed_ms = load_started.elapsed().as_millis(),
        "Apple iOS Simulator preview phase"
    );
    perform_on_run_loop(move || {
        let result = execute(
            &env,
            mtm,
            window,
            &installed_theme,
            &view,
            SceneRun {
                color_scheme,
                color,
                config,
                drive,
            },
        );
        drop(keepers);
        match result {
            Ok(()) => process::exit(0),
            Err(error) => {
                tracing::error!("preview run failed: {error}");
                process::exit(1);
            }
        }
    });
}

/// Runs `work` from the main run loop's own block queue rather than from a
/// main-queue callout: the session `work` drives turns the run loop itself,
/// and a turn nested inside a main-queue block runs no other main-queue
/// block, so the capture and executor work it waits on would never run.
fn perform_on_run_loop(work: impl FnOnce() + 'static) {
    let work = Cell::new(Some(work));
    let block = block2::RcBlock::new(move || {
        if let Some(work) = work.take() {
            work();
        }
    });
    let run_loop =
        CFRunLoop::main().expect("the preview runs on the main thread, which has a run loop");
    // SAFETY: `kCFRunLoopDefaultMode` is a CoreFoundation constant.
    let mode = unsafe { kCFRunLoopDefaultMode }.expect("CoreFoundation exports the default mode");
    // SAFETY: the block runs on the main run loop's thread, which created it.
    unsafe { run_loop.perform_block(Some(mode.as_ref()), Some(&block)) };
    run_loop.wake_up();
}

/// What a scene run captures, decided before the scene connected.
struct SceneRun {
    color_scheme: Option<ColorScheme>,
    color: CaptureColor,
    config: PreviewRunConfig,
    drive: DriveFn,
}

/// Mounts the preview in the scene's `window` and runs its task on the
/// `UIKit` session.
fn execute(
    env: &Environment,
    mtm: MainThreadMarker,
    window: Retained<UIWindow>,
    installed_theme: &Rc<theme::ThemeSignals>,
    view: &ViewFn,
    run: SceneRun,
) -> Result<(), PreviewError> {
    let controller = ViewController::new(mtm, window_root(mtm));
    window.setRootViewController(Some(&**controller));
    let root = controller.host_view().retain();
    window.makeKeyAndVisible();

    let resolved_scheme = run
        .color_scheme
        .unwrap_or_else(|| controller.color_scheme());
    theme::refresh(installed_theme, resolved_scheme);
    let _appearance = run.color_scheme.is_none().then(|| {
        controller.observe_color_scheme({
            let installed_theme = Rc::clone(installed_theme);
            move |scheme| theme::refresh(&installed_theme, scheme)
        })
    });

    let session = SimSceneHost::mount(
        env,
        mtm,
        window,
        controller,
        root,
        view,
        run.config.content_deadline(),
        run.color,
    );
    Ok((run.drive)(session, run.config)?)
}

/// Reading a frame the simulator composited failed or timed out.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct SimFramebufferError(String);

/// The scene's key window, read back from `SimFramebuffer`: the frame the
/// simulator itself composites, which the simulator's HID touches reach.
pub struct SimSceneHost {
    /// Declared first because Rust drops fields in declaration order: the
    /// mounted subtree detaches while its root, the controller and the
    /// window are still retained, as `Mount` does.
    _mounted: Rc<crate::contract::Mounted>,
    _keepalive: KeepAlive,
    root: Retained<HostView>,
    _controller: Retained<ViewController>,
    window: Retained<UIWindow>,
    content_deadline: Duration,
}

impl core::fmt::Debug for SimSceneHost {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SimSceneHost").finish_non_exhaustive()
    }
}

impl SimSceneHost {
    /// Mounts `view` in `controller`'s host view `root`, the root of the
    /// scene's `window`, and returns the session driving it.
    #[expect(
        clippy::too_many_arguments,
        reason = "the scene's window, controller and root arrive separately from its connection"
    )]
    fn mount(
        env: &Environment,
        mtm: MainThreadMarker,
        window: Retained<UIWindow>,
        controller: Retained<ViewController>,
        root: Retained<HostView>,
        view: &ViewFn,
        content_deadline: Duration,
        color: CaptureColor,
    ) -> AppleOffscreenSession<Self> {
        let ledger = ContentLedger::new();
        let content_env = env.extending(ledger.clone());
        let mut keepalive = KeepAlive::default();
        let mounted = mount_content(&root, view(), &content_env, &mut keepalive, mtm);
        let bounds = window.bounds();
        #[expect(
            clippy::cast_possible_truncation,
            reason = "the scene's logical size fits f32"
        )]
        let size = Size::new(bounds.size.width as f32, bounds.size.height as f32);
        let timeline = offscreen_session::prepare(
            &window,
            &root,
            &content_env,
            size,
            color == CaptureColor::HdrDisplayP3,
            mtm,
        );
        window.layoutIfNeeded();
        let host = Self {
            _mounted: mounted,
            _keepalive: keepalive,
            root,
            _controller: controller,
            window,
            content_deadline,
        };
        AppleOffscreenSession::new(host, ledger, timeline, size, color)
    }

    /// Has the simulator composite a fresh frame of the settled tree.
    fn present(&self) -> Result<(), SimFramebufferError> {
        // The scene's `CALayerHost` contexts attach once; every capture
        // after the first finds them attached.
        wait_for_hosted_layers(self.content_deadline)?;
        let seq_before = frame_count();
        // SAFETY: called on the main thread after CAWindowServer initialized.
        unsafe { waterui_ios_sim_request_present() };
        wait_for_frames(seq_before.saturating_add(1), self.content_deadline)
    }
}

impl SessionHost for SimSceneHost {
    type Failure = SimFramebufferError;

    fn window(&self) -> &UIWindow {
        &self.window
    }

    fn root(&self) -> &cocoa_ui::PlatformView {
        &self.root
    }

    /// The framebuffer composites Display P3; it has no sRGB frame to read.
    fn capture_sdr(&self, color: CaptureColor) -> Result<RenderResult, SimFramebufferError> {
        if color != CaptureColor::SdrDisplayP3 {
            return Err(SimFramebufferError(format!(
                "the simulator framebuffer composites Display P3; it has no {color:?} frame"
            )));
        }
        self.present()?;
        read_latest_frame()?.into_sdr_render_result()
    }

    fn capture_hdr(&self) -> Result<HdrFrame, SimFramebufferError> {
        self.present()?;
        let raster = read_latest_frame()?.into_hdr_raster()?;
        // The framebuffer holds the composited extended-range values as
        // read: no headroom bounds the frame.
        Ok(HdrFrame::new(
            raster.width,
            raster.height,
            raster.pixels,
            f32::INFINITY,
        ))
    }
}

/// The phase of a touch the simulator's HID path injects.
#[derive(Debug, Clone, Copy)]
pub enum TouchPhase {
    Began,
    Moved,
    Ended,
    Cancelled,
}

/// Injects a touch at screen point `(x, y)` through the simulator's HID
/// path, the route a real finger takes.
pub fn inject_touch(phase: TouchPhase, x: f32, y: f32) {
    let phase = match phase {
        TouchPhase::Began => TOUCH_BEGAN,
        TouchPhase::Moved => TOUCH_MOVED,
        TouchPhase::Ended => TOUCH_ENDED,
        TouchPhase::Cancelled => TOUCH_CANCELLED,
    };
    // SAFETY: called on the main thread after UIApplicationMain started.
    unsafe { waterui_ios_sim_dispatch_touch(phase, x, y) };
}

/// Injects a scroll of `(dx, dy)` points at screen point `(x, y)` through
/// the simulator's HID path.
pub fn inject_scroll(x: f32, y: f32, dx: f32, dy: f32) {
    // SAFETY: called on the main thread after UIApplicationMain started.
    unsafe { waterui_ios_sim_dispatch_scroll(x, y, dx, dy) };
}

fn frame_count() -> u64 {
    // SAFETY: thread-safe atomic/locked read in `SimFramebuffer`.
    unsafe { waterui_ios_sim_frame_count() }
}

fn has_hosted_layers() -> bool {
    // SAFETY: called on the main thread where `gHostedContextIDs` is mutated.
    unsafe { waterui_ios_sim_has_hosted_layers() }
}

fn wait_for_hosted_layers(deadline: Duration) -> Result<(), SimFramebufferError> {
    let start = Instant::now();
    let max_wait = deadline.max(Duration::from_secs(5));
    // SAFETY: `kCFRunLoopDefaultMode` is a CoreFoundation constant.
    let mode = unsafe { kCFRunLoopDefaultMode };
    while !has_hosted_layers() {
        let Some(remaining) = max_wait
            .checked_sub(start.elapsed())
            .filter(|remaining| !remaining.is_zero())
        else {
            return Err(SimFramebufferError(format!(
                "scene layers did not attach to CAWindowServer after {}ms",
                start.elapsed().as_millis()
            )));
        };
        CFRunLoop::run_in_mode(mode, remaining.as_secs_f64(), true);
    }
    Ok(())
}

fn wait_for_frames(target_seq: u64, deadline: Duration) -> Result<(), SimFramebufferError> {
    let start = Instant::now();
    let max_wait = deadline.max(Duration::from_secs(5));
    // SAFETY: `kCFRunLoopDefaultMode` is a CoreFoundation constant.
    let mode = unsafe { kCFRunLoopDefaultMode };
    while frame_count() < target_seq {
        let Some(remaining) = max_wait
            .checked_sub(start.elapsed())
            .filter(|remaining| !remaining.is_zero())
        else {
            return Err(SimFramebufferError(format!(
                "SimFramebuffer produced {} frame(s) after {}ms (expected >= {target_seq})",
                frame_count(),
                start.elapsed().as_millis()
            )));
        };
        CFRunLoop::run_in_mode(mode, remaining.as_secs_f64(), true);
    }
    Ok(())
}

struct CapturedSimFrame {
    bytes: Vec<u8>,
    width: u32,
    height: u32,
    pixel_format: u32,
    bytes_per_element: u32,
    colorspace: String,
}

fn read_latest_frame() -> Result<CapturedSimFrame, SimFramebufferError> {
    let mut width = 0u32;
    let mut height = 0u32;
    let mut pixel_format = 0u32;
    let mut bpe = 0u32;
    let mut seq = 0u64;

    // Query dimensions first.
    // SAFETY: passing null buffer queries the latest frame metadata without copying.
    let ok = unsafe {
        waterui_ios_sim_copy_latest_frame(
            ptr::null_mut(),
            0,
            &raw mut width,
            &raw mut height,
            &raw mut pixel_format,
            &raw mut bpe,
            &raw mut seq,
        )
    };
    if !ok || width == 0 || height == 0 || bpe == 0 {
        return Err(SimFramebufferError(
            "SimFramebuffer has no presented frame available".to_string(),
        ));
    }

    let required = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(bpe as usize))
        .ok_or_else(|| SimFramebufferError("SimFramebuffer dimensions overflow".to_string()))?;
    let mut bytes = vec![0u8; required];
    // SAFETY: `bytes` has capacity `required` matching the queried frame size.
    let copied = unsafe {
        waterui_ios_sim_copy_latest_frame(
            bytes.as_mut_ptr(),
            bytes.len(),
            &raw mut width,
            &raw mut height,
            &raw mut pixel_format,
            &raw mut bpe,
            &raw mut seq,
        )
    };
    if !copied {
        return Err(SimFramebufferError(
            "SimFramebuffer frame copy failed".to_string(),
        ));
    }

    let mut cs_buf = [0 as c_char; 128];
    // SAFETY: `cs_buf` is a writable NUL-terminated buffer of 128 bytes.
    let cs_len = unsafe { waterui_ios_sim_copy_colorspace_name(cs_buf.as_mut_ptr(), cs_buf.len()) };
    let colorspace = if cs_len > 0 {
        // SAFETY: `waterui_simfb_copy_colorspace_name` uses `strlcpy` and always NUL-terminates.
        unsafe { CStr::from_ptr(cs_buf.as_ptr()) }
            .to_string_lossy()
            .into_owned()
    } else {
        String::new()
    };

    Ok(CapturedSimFrame {
        bytes,
        width,
        height,
        pixel_format,
        bytes_per_element: bpe,
        colorspace,
    })
}

impl CapturedSimFrame {
    fn into_hdr_raster(self) -> Result<HdrRaster, SimFramebufferError> {
        if self.pixel_format == FOURCC_RGHA && self.bytes_per_element == 8 {
            let mut pixels = Vec::with_capacity((self.width as usize) * (self.height as usize));
            for chunk in self.bytes.as_chunks::<8>().0 {
                let r = f16::from_le_bytes([chunk[0], chunk[1]]).to_f32();
                let g = f16::from_le_bytes([chunk[2], chunk[3]]).to_f32();
                let b = f16::from_le_bytes([chunk[4], chunk[5]]).to_f32();
                let a = f16::from_le_bytes([chunk[6], chunk[7]]).to_f32();
                pixels.push([r, g, b, a]);
            }
            let space = iosurface_color_space(&self.colorspace);
            return Ok(HdrRaster::from_extended_rgba(
                pixels,
                self.width,
                self.height,
                space,
            ));
        }
        if self.pixel_format == FOURCC_BGRA && self.bytes_per_element == 4 {
            let mut pixels = Vec::with_capacity((self.width as usize) * (self.height as usize));
            for chunk in self.bytes.as_chunks::<4>().0 {
                pixels.push([
                    f32::from(chunk[2]) / 255.0,
                    f32::from(chunk[1]) / 255.0,
                    f32::from(chunk[0]) / 255.0,
                    f32::from(chunk[3]) / 255.0,
                ]);
            }
            return Ok(HdrRaster::from_extended_rgba(
                pixels,
                self.width,
                self.height,
                ExtendedColorSpace::ExtendedDisplayP3,
            ));
        }
        Err(SimFramebufferError(format!(
            "unsupported SimFramebuffer pixel format 0x{:08x} (bpe={})",
            self.pixel_format, self.bytes_per_element
        )))
    }

    fn into_sdr_render_result(self) -> Result<RenderResult, SimFramebufferError> {
        if self.pixel_format == FOURCC_BGRA && self.bytes_per_element == 4 {
            let mut rgba = Vec::with_capacity(self.bytes.len());
            for chunk in self.bytes.as_chunks::<4>().0 {
                rgba.extend_from_slice(&[chunk[2], chunk[1], chunk[0], chunk[3]]);
            }
            return Ok(RenderResult::new(rgba, self.width, self.height));
        }
        let raster = self.into_hdr_raster()?;
        let rgba = raster.to_display_p3_rgba8();
        Ok(RenderResult::new(rgba, raster.width, raster.height))
    }
}

fn iosurface_color_space(name: &str) -> ExtendedColorSpace {
    if name.contains("LinearDisplayP3") {
        ExtendedColorSpace::ExtendedLinearDisplayP3
    } else if name.contains("LinearSRGB") {
        ExtendedColorSpace::ExtendedLinearSrgb
    } else if name.contains("DisplayP3") {
        ExtendedColorSpace::ExtendedDisplayP3
    } else {
        // Core Animation's simulator `RGhA` swapchain defaults to extended sRGB.
        ExtendedColorSpace::ExtendedSrgb
    }
}
