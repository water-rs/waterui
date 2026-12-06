//! Headless `aarch64-apple-ios-sim` preview runner driven by `UIApplicationMain`
//! against an in-process `CAWindowServer` (`SimFramebuffer`) and `FBSWorkspace`
//! scene host.

use std::cell::Cell;
use std::ffi::{CStr, c_char, c_void};
use std::process;
use std::ptr;
use std::rc::Rc;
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
use waterui_backend_core::offscreen::HdrFrame;
use waterui_backend_core::task::sleep;
use waterui_capture::ContentLedger;
use waterui_capture::view_renderer::RenderResult;
use waterui_core::layout::Size;
use waterui_preview_protocol::run::{PreviewColorScheme, PreviewRunConfig, PreviewRunMode};
use waterui_resources::ResourceContext;
use waterui_text::install_system_font_collection;

use crate::contract::KeepAlive;
use crate::dispatch::install as install_dispatch;
use crate::embedding::mount_content;
use crate::fonts::FontRegistrations;
#[cfg(feature = "gpu_surface")]
use crate::gpu_runtime::prepare as prepare_gpu;
use crate::locale::install as install_locale;
use crate::offscreen_session::{self, AppleOffscreenSession, SessionHost, run_loop};
use crate::preview::{
    ComposeFn, PreviewError, PreviewHost, RunTask, ScenarioRun, ViewFn, render_scenario,
    write_image,
};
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
    content_deadline: Duration,
    hdr: bool,
    task: RunTask,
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
) -> Result<(), PreviewError> {
    let load_started = Instant::now();
    let _mtm = MainThreadMarker::new().ok_or(PreviewError::NotMainThread)?;

    let logical_width = f64::from(config.width());
    let logical_height = f64::from(config.height());
    let scale = f64::from(config.scale().round().max(1.0));
    let content_deadline = config.content_deadline();
    let hdr = config.hdr();
    let color_scheme = config.color_scheme().map(|scheme| match scheme {
        PreviewColorScheme::Light => ColorScheme::Light,
        PreviewColorScheme::Dark => ColorScheme::Dark,
    });
    let scheme_code = match color_scheme {
        None => 0,
        Some(ColorScheme::Light) => 1,
        Some(ColorScheme::Dark) => 2,
    };

    let task = match config.into_mode() {
        PreviewRunMode::Image { output } => RunTask::Image { output },
        PreviewRunMode::Scenario {
            output_dir,
            captures_ms,
            events,
            video,
        } => RunTask::Scenario {
            output_dir,
            captures_ms,
            events,
            video,
        },
        PreviewRunMode::Semantic { .. } => return Err(PreviewError::UnsupportedMode("semantic")),
    };

    // Bootstrap CAWindowServer + BKS/FBS interposers BEFORE `initialize_for_preview()`
    // so `UIScreen.mainScreen` binds to our SimFramebuffer CADisplay on first access.
    // SAFETY: called once on the main thread before UIKit initializes UIScreen.
    let boot_status = unsafe {
        waterui_ios_sim_preview_bootstrap(logical_width, logical_height, scale, scheme_code)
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
        content_deadline,
        hdr,
        task,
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
    let locale = install_locale(&mut env, mtm);
    keepers.keep(locale);
    keepers.keep(install_reduce_motion(&mut env, mtm));
    crate::accessibility_announcer::install(&mut env);
    keepers.keep(fonts);

    let env_box = Box::new(env);
    let env_ptr = Box::into_raw(env_box);

    let compose = payload.compose;
    let view = payload.view;
    let color_scheme = payload.color_scheme;
    let content_deadline = payload.content_deadline;
    let hdr = payload.hdr;
    let task = payload.task;
    let load_started = payload.load_started;

    let launch = move || {
        // SAFETY: `env_ptr` stays allocated until `launch` reclaims it here,
        // once.
        let base_env = unsafe { Box::from_raw(env_ptr) };
        let env = compose(*base_env);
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
                view,
                SceneRun {
                    color_scheme,
                    content_deadline,
                    hdr,
                    task,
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
    };

    #[cfg(feature = "gpu_surface")]
    // SAFETY: `env_ptr` remains valid until `launch` reclaims it.
    unsafe {
        prepare_gpu(env_ptr, launch);
    }
    #[cfg(not(feature = "gpu_surface"))]
    launch();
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
    content_deadline: Duration,
    hdr: bool,
    task: RunTask,
}

/// Mounts the preview in the scene's `window` and runs its task on the
/// `UIKit` session.
fn execute(
    env: &Environment,
    mtm: MainThreadMarker,
    window: Retained<UIWindow>,
    installed_theme: &Rc<theme::ThemeSignals>,
    view: ViewFn,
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

    let render_started = Instant::now();
    let mut session = SimSceneHost::mount(
        env,
        mtm,
        window,
        controller,
        root,
        view,
        run.content_deadline,
        run.hdr,
    );
    session.await_content(run.content_deadline)?;
    match run.task {
        RunTask::Image { output } => write_image(&mut session, run.hdr, &output, render_started),
        RunTask::Scenario {
            output_dir,
            captures_ms,
            events,
            video,
        } => render_scenario(
            &mut session,
            &ScenarioRun {
                content_deadline: run.content_deadline,
                hdr: run.hdr,
                output_dir: output_dir.as_deref(),
                captures_ms: &captures_ms,
                events: &events,
                video: video.as_ref(),
            },
        ),
    }
}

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
        view: ViewFn,
        content_deadline: Duration,
        hdr: bool,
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
        let timeline = offscreen_session::prepare(&window, &root, &content_env, size, hdr, mtm);
        window.layoutIfNeeded();
        let host = Self {
            _mounted: mounted,
            _keepalive: keepalive,
            root,
            _controller: controller,
            window,
            content_deadline,
        };
        AppleOffscreenSession::new(host, ledger, timeline, size, hdr)
    }

    /// Has the simulator composite a fresh frame of the settled tree.
    fn present(&self) -> Result<(), PreviewError> {
        // The scene's `CALayerHost` contexts attach once; every capture
        // after the first finds them attached.
        run_loop::block_on(wait_for_hosted_layers(self.content_deadline))?;
        let seq_before = frame_count();
        // SAFETY: called on the main thread after CAWindowServer initialized.
        unsafe { waterui_ios_sim_request_present() };
        run_loop::block_on(wait_for_frames(
            seq_before.saturating_add(1),
            self.content_deadline,
        ))
    }
}

impl SessionHost for SimSceneHost {
    type Failure = PreviewError;

    fn window(&self) -> &UIWindow {
        &self.window
    }

    fn root(&self) -> &cocoa_ui::PlatformView {
        &self.root
    }

    fn capture_sdr(&self) -> Result<RenderResult, PreviewError> {
        self.present()?;
        read_latest_frame()?.into_sdr_render_result()
    }

    fn capture_hdr(&self) -> Result<HdrFrame, PreviewError> {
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

impl PreviewHost for SimSceneHost {
    fn preview_sdr(&self) -> Result<RenderResult, PreviewError> {
        self.capture_sdr()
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

async fn wait_for_hosted_layers(deadline: Duration) -> Result<(), PreviewError> {
    let start = Instant::now();
    let max_wait = deadline.max(Duration::from_secs(5));
    while !has_hosted_layers() {
        if start.elapsed() >= max_wait {
            return Err(PreviewError::SimulatorFramebuffer(format!(
                "scene layers did not attach to CAWindowServer after {}ms",
                start.elapsed().as_millis()
            )));
        }
        sleep(Duration::from_millis(8)).await;
    }
    Ok(())
}

async fn wait_for_frames(target_seq: u64, deadline: Duration) -> Result<(), PreviewError> {
    let start = Instant::now();
    let max_wait = deadline.max(Duration::from_secs(5));
    while frame_count() < target_seq {
        if start.elapsed() >= max_wait {
            return Err(PreviewError::SimulatorFramebuffer(format!(
                "SimFramebuffer produced {} frame(s) after {}ms (expected >= {target_seq})",
                frame_count(),
                start.elapsed().as_millis()
            )));
        }
        sleep(Duration::from_millis(8)).await;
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

fn read_latest_frame() -> Result<CapturedSimFrame, PreviewError> {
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
        return Err(PreviewError::SimulatorFramebuffer(
            "SimFramebuffer has no presented frame available".to_string(),
        ));
    }

    let required = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(bpe as usize))
        .ok_or_else(|| {
            PreviewError::SimulatorFramebuffer("SimFramebuffer dimensions overflow".to_string())
        })?;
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
        return Err(PreviewError::SimulatorFramebuffer(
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
    fn into_hdr_raster(self) -> Result<HdrRaster, PreviewError> {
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
        Err(PreviewError::SimulatorFramebuffer(format!(
            "unsupported SimFramebuffer pixel format 0x{:08x} (bpe={})",
            self.pixel_format, self.bytes_per_element
        )))
    }

    fn into_sdr_render_result(self) -> Result<RenderResult, PreviewError> {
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
