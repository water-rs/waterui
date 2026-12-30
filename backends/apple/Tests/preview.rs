//! The preview entry's own suite — `preview::run` end to end, one run per
//! child process, for the `AppKit` realization on macOS.
//!
//! `run` initializes the process exactly once — startup installs the panic
//! hook, the tracing subscriber and the executors, and a second call fails
//! loudly — so every trial launches this executable again
//! (`std::env::current_exe()`) as a child that performs exactly one
//! `preview::run`, selected by `--preview-child <slug>`. The parent samples
//! the child's `CGWindowList` for the child's whole lifetime — no window it
//! owns may ever be on screen — compares the workspace's frontmost
//! application before and after, and checks the child's exit status, its
//! stderr and the PNG it wrote.

// The suite runs the in-process macOS `AppKit` preview entry. A target must
// still own a `main` on every other OS, so the whole suite sits behind the
// gate and the entry point stays unconditional.
#[cfg(target_os = "macos")]
mod suite {

    use std::error::Error as StdError;
    use std::ffi::c_void;
    use std::fs;
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    #[cfg(target_os = "macos")]
    use cocoa_ui::MainThreadMarker;
    #[cfg(target_os = "macos")]
    use cocoa_ui::objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSWorkspace};
    use cocoa_ui::objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFNumberType};
    use cocoa_ui::objc2_core_graphics::{
        CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID, kCGWindowIsOnscreen,
        kCGWindowNumber, kCGWindowOwnerPID,
    };
    use half::f16;
    use libtest_mimic::{Arguments, Trial};
    use png::{BitDepth, ColorType, Decoder};
    use waterui::prelude::*;
    use waterui::{AnyView, Bundle, ImageAsset, ResourceContext};
    use waterui_apple::preview::{PreviewError, capture_hdr};
    use waterui_preview_protocol::run::{
        DEFAULT_CONTENT_DEADLINE, DEFAULT_PREVIEW_SCALE, PREVIEW_RUN_CONFIG_ENV, PreviewEdgeInsets,
        PreviewRunConfig, PreviewRunMode, RawFrameStreamReader, RawPixelFormat, RunConfigError,
        VideoCaptureConfig,
    };

    /// The argument that turns a spawned copy of this binary into a
    /// one-trial child — intercepted in `run` before `libtest_mimic`
    /// parses the command line.
    const CHILD_FLAG: &str = "--preview-child";

    /// The parent's bound on one child: a preview run answers in seconds,
    /// so a child alive past this is hung, not slow.
    const CHILD_DEADLINE: Duration = Duration::from_secs(60);

    /// How often the parent samples the child's window list — the only
    /// sleep the wait takes.
    const SAMPLE_INTERVAL: Duration = Duration::from_millis(10);

    /// The mimic entry — `main` below dispatches here on `AppKit`.
    pub fn run() {
        // The child role intercepts before `libtest_mimic` parses: one
        // spawned copy performs exactly one trial's `preview::run`.
        let mut args = std::env::args();
        let _ = args.next();
        if args.next().is_some_and(|flag| flag == CHILD_FLAG) {
            let slug = args
                .next()
                .expect("a spawned child names its trial after --preview-child");
            // A GPU-surface run waits on presented frames, which a
            // sleeping display never delivers (#3529) — the child holds
            // the display awake for its `preview::run`.
            #[cfg(target_os = "macos")]
            let _display_awake = cocoa_ui::native_test::DisplayAwake::hold();
            std::process::exit(child(&slug));
        }
        let mut args = Arguments::from_args();
        // Native objects may only be built on the real main thread; `run`
        // executes sequentially in the calling thread at one thread.
        args.test_threads = Some(1);
        libtest_mimic::run(&args, trials()).exit();
    }

    /// The real main thread — this binary runs every case there.
    #[cfg(target_os = "macos")]
    fn mtm() -> MainThreadMarker {
        MainThreadMarker::new().expect("the suite runs on the process's main thread")
    }

    fn png_trial(name: &'static str, slug: &'static str, check: Option<fn(&Path)>) -> Trial {
        Trial::test(name, move || {
            run_trial(slug, Expect::Png);
            if let Some(check) = check {
                check(&output_dir().join(format!("{slug}.png")));
            }
            Ok(())
        })
    }

    fn failure_trial(name: &'static str, slug: &'static str, needle: &'static str) -> Trial {
        Trial::test(name, move || {
            run_trial(slug, Expect::Failure(&[needle]));
            Ok(())
        })
    }

    #[cfg(any(feature = "video", feature = "webview"))]
    fn failure_trial_all(
        name: &'static str,
        slug: &'static str,
        needles: &'static [&'static str],
    ) -> Trial {
        Trial::test(name, move || {
            run_trial(slug, Expect::Failure(needles));
            Ok(())
        })
    }

    /// The registered trials — one PNG per image run, written to
    /// `target/preview-captures/<trial>.png` for visual review.
    fn trials() -> Vec<Trial> {
        let mut all = vec![
            png_trial(
                "preview::captures_the_issue_view_set_windowless",
                "view_set",
                None,
            ),
            png_trial("preview::awaits_an_image_asset_decode", "image_asset", None),
            // Its first pass runs at layout, before the view has a window;
            // joining the window changes the backing scale and rebuilds the
            // installed layer tree (#4209).
            #[cfg(feature = "canvas")]
            png_trial(
                "preview::captures_a_canvas_that_joins_a_window",
                "canvas",
                None,
            ),
            failure_trial(
                "preview::fails_naming_content_still_owed_at_the_deadline",
                "content_deadline",
                "still owes content after 200ms",
            ),
            #[cfg(feature = "map")]
            failure_trial(
                "preview::fails_naming_map_still_owed_at_the_deadline",
                "map_content_deadline",
                "Map (first full render) still owes content after",
            ),
            failure_trial(
                "preview::fails_naming_content_that_failed_to_load",
                "content_failed",
                "failed to load its content",
            ),
            #[cfg(feature = "gpu_surface")]
            png_trial("preview::captures_gpu_surfaces_windowless", "gpu_set", None),
            png_trial(
                "preview::captures_liquid_glass_windowless",
                "liquid_glass",
                Some(assert_liquid_glass_png),
            ),
            #[cfg(feature = "gpu_surface")]
            png_trial(
                "preview::captures_liquid_glass_with_gpu_surface_windowless",
                "liquid_glass_gpu",
                Some(assert_liquid_glass_gpu_png),
            ),
            png_trial(
                "preview::captures_tabs_windowless",
                "tabs",
                Some(assert_tabs_png),
            ),
            png_trial(
                "preview::captures_navigation_windowless",
                "navigation",
                Some(assert_navigation_png),
            ),
            png_trial(
                "preview::captures_checkbox_toggle_windowless",
                "checkbox_toggle",
                Some(assert_checkbox_toggle_png),
            ),
        ];
        #[cfg(all(
            feature = "gpu_surface",
            feature = "offscreen-session",
            target_os = "macos"
        ))]
        all.extend(offscreen_session_trials());
        all.extend([
            #[cfg(feature = "gpu_surface")]
            png_trial(
                "preview::offscreen_renderer_captures_tabs_nav_checkbox",
                "offscreen_tabs_nav_checkbox",
                None,
            ),
            Trial::test("preview::captures_a_scenario_windowless", || {
                run_trial("scenario", Expect::Success);
                assert_scenario_output(&output_dir().join("scenario"));
                Ok(())
            }),
            failure_trial(
                "preview::rejects_a_semantic_run",
                "semantic",
                "a preview binary does not run semantic runs",
            ),
            failure_trial(
                "preview::errors_when_the_run_config_is_missing",
                "missing_config",
                "WATERUI_PREVIEW_RUN_CONFIG is not set",
            ),
            failure_trial(
                "preview::errors_when_the_run_config_is_malformed",
                "malformed_config",
                "cannot parse preview run configuration",
            ),
        ]);
        all.extend(env_override_trials());
        all.extend(hdr_and_color_trials());
        #[cfg(feature = "video")]
        all.extend(video_trials());
        #[cfg(feature = "webview")]
        all.extend(webview_trials());
        all
    }

    fn env_override_trials() -> Vec<Trial> {
        vec![
            png_trial(
                "preview::applies_locale_override_into_environment",
                "locale_override_ar",
                None,
            ),
            failure_trial(
                "preview::rejects_invalid_locale_override",
                "invalid_locale",
                "invalid preview locale",
            ),
            failure_trial(
                "preview::rejects_macos_safe_area_override",
                "macos_safe_area",
                "do not support non-zero window safe-area",
            ),
        ]
    }

    #[cfg(all(
        feature = "gpu_surface",
        feature = "offscreen-session",
        target_os = "macos"
    ))]
    fn offscreen_session_trials() -> Vec<Trial> {
        vec![
            png_trial(
                "preview::animation_frame_follows_virtual_time_and_active_demand",
                "offscreen_session_animation_frame",
                None,
            ),
            png_trial(
                "preview::offscreen_session_toggles_through_accessibility_and_captures",
                "offscreen_session_toggle",
                None,
            ),
            png_trial(
                "preview::offscreen_session_samples_core_animation_at_pumped_instants",
                "offscreen_session_rotation_end",
                None,
            ),
            png_trial(
                "preview::offscreen_session_samples_a_perpetual_canvas_animation_at_pumped_instants",
                "offscreen_session_morph_late",
                None,
            ),
        ]
    }

    #[cfg(feature = "video")]
    fn video_trials() -> Vec<Trial> {
        vec![
            png_trial(
                "preview::awaits_a_video_first_frame",
                "video_first_frame",
                Some(assert_video_first_frame_png),
            ),
            png_trial(
                "preview::awaits_a_video_player_first_frame",
                "video_player_first_frame",
                Some(assert_video_first_frame_png),
            ),
            failure_trial_all(
                "preview::fails_naming_a_video_that_failed_to_load",
                "video_failed",
                &["Video (", "failed to load its content"],
            ),
            failure_trial_all(
                "preview::fails_naming_a_video_player_that_failed_to_load",
                "video_player_failed",
                &["VideoPlayer (", "failed to load its content"],
            ),
            failure_trial_all(
                "preview::fails_naming_a_video_still_owed_at_the_deadline",
                "video_deadline",
                &["Video (", "still owes content after 200ms"],
            ),
            failure_trial_all(
                "preview::fails_naming_a_video_player_still_owed_at_the_deadline",
                "video_player_deadline",
                &["VideoPlayer (", "still owes content after 200ms"],
            ),
            Trial::test(
                "preview::video_source_updates_and_unmount_maintain_ledger",
                || {
                    run_trial("video_ledger_lifecycle", Expect::Success);
                    Ok(())
                },
            ),
        ]
    }

    #[cfg(feature = "webview")]
    fn webview_trials() -> Vec<Trial> {
        vec![
            png_trial(
                "preview::waits_for_a_web_view_page_load",
                "webview_load",
                None,
            ),
            failure_trial_all(
                "preview::fails_naming_a_web_view_still_loading_at_the_deadline",
                "webview_deadline",
                &[
                    "WebView (http://127.0.0.1:",
                    "still owes content after 200ms",
                ],
            ),
            failure_trial_all(
                "preview::fails_naming_a_web_view_whose_navigation_fails",
                "webview_failed",
                &["WebView (http://127.0.0.1:", "failed to load its content"],
            ),
        ]
    }

    fn hdr_and_color_trials() -> Vec<Trial> {
        vec![
            Trial::test("preview::captures_hdr_edr_highlights_windowless", || {
                run_trial("hdr_edr", Expect::Success);
                Ok(())
            }),
            #[cfg(feature = "gpu_surface")]
            Trial::test(
                "preview::captures_hdr_liquid_glass_with_gpu_surface_windowless",
                || {
                    run_trial("hdr_glass_gpu", Expect::Success);
                    Ok(())
                },
            ),
            png_trial(
                "preview::captures_hdr_pq_png_windowless",
                "hdr_image",
                Some(assert_hdr_pq_png),
            ),
            Trial::test("preview::captures_hdr_scenario_windowless", || {
                run_trial("hdr_scenario", Expect::Success);
                assert_hdr_scenario_output(&output_dir().join("hdr_scenario"));
                Ok(())
            }),
            png_trial(
                "preview::captures_p3_color_matching_windowless",
                "p3_color_matching",
                Some(assert_p3_color_matching_png),
            ),
            #[cfg(feature = "gpu_surface")]
            png_trial(
                "preview::captures_p3_color_matching_gpu_windowless",
                "p3_color_matching_gpu",
                Some(assert_p3_color_matching_gpu_png),
            ),
            Trial::test("preview::captures_hdr_p3_color_matching_windowless", || {
                run_trial("hdr_p3_color_matching", Expect::Success);
                Ok(())
            }),
        ]
    }

    fn assert_scenario_output(dir: &Path) {
        let png = dir.join("frame-0000ms.png");
        assert!(
            fs::metadata(&png).is_ok_and(|meta| meta.len() > 0),
            "scenario PNG frame must exist at {}",
            png.display()
        );
        let stream_path = dir.join("frames.wuirf");
        let mut reader =
            RawFrameStreamReader::open(&stream_path).expect("scenario raw frame stream must open");
        assert_eq!(reader.fps(), 20);
        assert!(reader.width() > 0 && reader.height() > 0);
        let expected_bytes = (reader.width() * reader.height() * 4) as usize;
        let mut buf = Vec::new();
        let mut count = 0usize;
        while reader
            .next_frame(&mut buf)
            .expect("read raw frame")
            .is_some()
        {
            assert_eq!(buf.len(), expected_bytes);
            count += 1;
        }
        assert_eq!(count, 3, "20fps over 100ms must record 3 frames");
    }

    fn assert_hdr_pq_png(path: &Path) {
        let bytes = fs::read(path).expect("captured HDR PNG is readable");
        let decoder = Decoder::new(Cursor::new(&bytes));
        let mut reader = decoder.read_info().expect("HDR PNG header decodes");
        let info = reader.info();
        assert_eq!(info.bit_depth, BitDepth::Sixteen);
        assert_eq!(info.color_type, ColorType::Rgba);
        let cicp = info
            .coding_independent_code_points
            .expect("HDR PNG must carry a cICP chunk");
        assert_eq!(
            (
                cicp.color_primaries,
                cicp.transfer_function,
                cicp.matrix_coefficients,
                cicp.is_video_full_range_image,
            ),
            (12, 16, 0, true),
            "HDR PNG must carry Display P3 SMPTE ST 2084 PQ full-range cICP"
        );
        let mut pixels = vec![0_u8; reader.output_buffer_size().expect("PNG buffer size")];
        let output = reader.next_frame(&mut pixels).expect("HDR PNG decodes");
        assert!(output.width >= 160 && output.height >= 120);
        // ITU-R BT.2408 SDR reference white (203 nits) maps to PQ code ~38,055
        // in 16-bit full range; `headroom = 1.0` (~406 nits) exceeds 41,000.
        let max_pq = pixels[..output.buffer_size()]
            .as_chunks::<8>()
            .0
            .iter()
            .flat_map(|px| {
                [
                    u16::from_be_bytes([px[0], px[1]]),
                    u16::from_be_bytes([px[2], px[3]]),
                    u16::from_be_bytes([px[4], px[5]]),
                ]
            })
            .max()
            .unwrap_or(0);
        assert!(
            max_pq > 40_000,
            "16-bit PQ HDR PNG must preserve >1.0 EDR highlights above SDR white (~38055), got max_pq={max_pq}"
        );
    }

    fn assert_hdr_scenario_output(dir: &Path) {
        let png = dir.join("frame-0000ms.png");
        assert_hdr_pq_png(&png);
        let stream_path = dir.join("frames.wuirf");
        let mut reader = RawFrameStreamReader::open(&stream_path)
            .expect("HDR scenario raw frame stream must open");
        assert_eq!(reader.fps(), 20);
        assert_eq!(
            reader.pixel_format(),
            RawPixelFormat::Rgba16FloatLinearDisplayP3
        );
        assert!(reader.width() >= 160 && reader.height() >= 120);
        let expected_bytes = (reader.width() * reader.height() * 8) as usize;
        let mut buf = Vec::new();
        let mut count = 0_usize;
        let mut max_channel = 0.0_f32;
        while reader
            .next_frame(&mut buf)
            .expect("read HDR raw frame")
            .is_some()
        {
            assert_eq!(buf.len(), expected_bytes);
            for px in buf.as_chunks::<8>().0 {
                for ch in [
                    f16::from_le_bytes([px[0], px[1]]).to_f32(),
                    f16::from_le_bytes([px[2], px[3]]).to_f32(),
                    f16::from_le_bytes([px[4], px[5]]).to_f32(),
                ] {
                    if ch.is_finite() {
                        max_channel = max_channel.max(ch);
                    }
                }
            }
            count += 1;
        }
        assert_eq!(count, 3, "20fps over 100ms must record 3 HDR frames");
        assert!(
            max_channel > 1.9,
            "WUIRF002 HDR stream must preserve unclamped 2.0x linear Display P3 highlights, got max_channel={max_channel}"
        );
    }

    fn assert_display_p3_cicp_and_decode(path: &Path) -> (Vec<u8>, usize, usize) {
        let bytes = fs::read(path).expect("captured P3 PNG is readable");
        let decoder = Decoder::new(Cursor::new(&bytes));
        let mut reader = decoder.read_info().expect("P3 PNG header decodes");
        let info = reader.info();
        assert_eq!(info.bit_depth, BitDepth::Eight);
        assert_eq!(info.color_type, ColorType::Rgba);
        let cicp = info
            .coding_independent_code_points
            .expect("SDR PNG must carry Display P3 cICP chunk");
        assert_eq!(
            (
                cicp.color_primaries,
                cicp.transfer_function,
                cicp.matrix_coefficients,
                cicp.is_video_full_range_image,
            ),
            (12, 13, 0, true),
            "SDR PNG must carry Display P3 full-range cICP"
        );
        let mut pixels = vec![0_u8; reader.output_buffer_size().expect("PNG buffer size")];
        let output = reader.next_frame(&mut pixels).expect("P3 PNG decodes");
        pixels.truncate(output.buffer_size());
        (pixels, output.width as usize, output.height as usize)
    }

    fn assert_p3_color_matching_png(path: &Path) {
        let (pixels, width, height) = assert_display_p3_cicp_and_decode(path);
        let sample = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * width + x) * 4;
            [
                pixels[offset],
                pixels[offset + 1],
                pixels[offset + 2],
                pixels[offset + 3],
            ]
        };
        let cx = width / 2;
        // Top band: sRGB (234, 67, 53) maps in Display P3 to ~(216, 81, 64).
        let [r, g, b, a] = sample(cx, height / 4);
        assert!(
            r.abs_diff(216) <= 2 && g.abs_diff(81) <= 2 && b.abs_diff(64) <= 2 && a == 255,
            "SDR Display P3 PNG must color-match sRGB (234, 67, 53) to Display P3 ~(216, 81, 64), got ({r}, {g}, {b}, {a})"
        );
        // Bottom band: pure Display P3 red must stay wide-gamut ~(255, 0, 0).
        let [pr, pg, pb, pa] = sample(cx, (3 * height) / 4);
        assert!(
            pr >= 253 && pg <= 2 && pb <= 2 && pa == 255,
            "SDR Display P3 PNG must preserve wide-gamut Display P3 red ~(255, 0, 0) without sRGB clipping, got ({pr}, {pg}, {pb}, {pa})"
        );
    }

    #[cfg(feature = "gpu_surface")]
    fn assert_p3_color_matching_gpu_png(path: &Path) {
        let (pixels, width, height) = assert_display_p3_cicp_and_decode(path);
        let sample = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * width + x) * 4;
            [
                pixels[offset],
                pixels[offset + 1],
                pixels[offset + 2],
                pixels[offset + 3],
            ]
        };
        let cx = width / 2;
        // Top third: sRGB (234, 67, 53) -> Display P3 ~(216, 81, 64).
        let [r, g, b, a] = sample(cx, height / 6);
        assert!(
            r.abs_diff(216) <= 2 && g.abs_diff(81) <= 2 && b.abs_diff(64) <= 2 && a == 255,
            "GPU+native SDR Display P3 PNG must color-match sRGB (234, 67, 53) to ~(216, 81, 64), got ({r}, {g}, {b}, {a})"
        );
        // Middle third: pure Display P3 red -> ~(255, 0, 0).
        let [pr, pg, pb, pa] = sample(cx, height / 2);
        assert!(
            pr >= 253 && pg <= 2 && pb <= 2 && pa == 255,
            "GPU+native SDR Display P3 PNG must preserve wide-gamut Display P3 red ~(255, 0, 0), got ({pr}, {pg}, {pb}, {pa})"
        );
    }

    /// What the parent checks after the child exits.
    #[derive(Clone, Copy)]
    enum Expect<'a> {
        /// Exit status 0 and `target/preview-captures/<slug>.png` written
        /// non-empty.
        Png,
        /// Exit status 0; trial inspects its own outputs.
        Success,
        /// A non-zero exit status and every error fragment on the child's
        /// stderr — the contract a generated preview binary keeps.
        Failure(&'a [&'static str]),
    }

    /// One trial end to end: launch the child that performs the trial's
    /// `preview::run`, sample the child's window list for its whole
    /// lifetime on a bounded deadline, then check the windowless, focus
    /// and outcome contracts.
    fn run_trial(slug: &str, expect: Expect<'_>) {
        let frontmost = frontmost_application();
        assert_ne!(
            frontmost,
            Some(i64::from(std::process::id().cast_signed())),
            "the suite must not already be the frontmost application"
        );

        let dir = output_dir();
        fs::create_dir_all(&dir).expect("the preview capture directory is creatable");
        let stderr_path = dir.join(format!("{slug}.stderr"));
        let stderr_file = fs::File::create(&stderr_path).expect("the child's stderr file writes");
        let exe = std::env::current_exe().expect("the test executable resolves");
        // `WATERUI_LOG` at info turns the child's stderr file into a
        // readable run log — the written PNG's path lands there through
        // `tracing`.
        let mut child = std::process::Command::new(exe)
            .args([CHILD_FLAG, slug])
            .env("WATERUI_LOG", "info")
            .stderr(std::process::Stdio::from(stderr_file))
            .spawn()
            .expect("the trial child spawns");
        let child_pid = i64::from(child.id().cast_signed());

        let mut onscreen = Vec::new();
        let deadline = Instant::now() + CHILD_DEADLINE;
        let status = loop {
            onscreen.extend(onscreen_window_numbers(child_pid));
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(error) => {
                    let _ = child.kill();
                    panic!("waiting for the {slug} child failed: {error}");
                }
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                panic!(
                    "the {slug} child outlived its {}-second deadline",
                    CHILD_DEADLINE.as_secs()
                );
            }
            std::thread::sleep(SAMPLE_INTERVAL);
        };
        assert!(
            onscreen.is_empty(),
            "the {slug} child ordered windows on screen: {onscreen:?}"
        );
        assert_eq!(
            frontmost_application(),
            frontmost,
            "the {slug} trial must never change the frontmost application"
        );

        let stderr = fs::read_to_string(&stderr_path).unwrap_or_default();
        match expect {
            Expect::Png => {
                assert!(
                    status.success(),
                    "the {slug} child exits 0, got {status:?}; stderr:\n{stderr}"
                );
                let output = dir.join(format!("{slug}.png"));
                let bytes = fs::metadata(&output)
                    .unwrap_or_else(|error| {
                        panic!(
                            "the capture PNG exists at {}: {error}; stderr:\n{stderr}",
                            output.display()
                        )
                    })
                    .len();
                assert!(
                    bytes > 0,
                    "the capture PNG at {} is not empty",
                    output.display()
                );
            }
            Expect::Success => {
                assert!(
                    status.success(),
                    "the {slug} child exits 0, got {status:?}; stderr:\n{stderr}"
                );
            }
            Expect::Failure(needles) => {
                assert!(
                    !status.success(),
                    "the {slug} child exits non-zero, got {status:?}"
                );
                for text in needles {
                    assert!(
                        stderr.contains(text),
                        "the {slug} child's stderr must carry {text:?} — stderr:\n{stderr}"
                    );
                }
            }
        }
    }

    /// Runs one trial's work inside a child process — returns its exit
    /// code: 0 on success; on an error the message reaches stderr and the
    /// process exits non-zero, the way a generated preview binary's
    /// `main` reports it.
    fn child(slug: &str) -> i32 {
        let result: Result<(), Box<dyn std::error::Error>> = match slug {
            "view_set" => image_run("view_set", 390.0, 760.0, issue_view_set).map_err(Into::into),
            "image_asset" => {
                image_run("image_asset", 200.0, 200.0, image_asset_view).map_err(Into::into)
            }
            #[cfg(feature = "canvas")]
            "canvas" => image_run("canvas", 200.0, 200.0, canvas_view).map_err(Into::into),
            "content_deadline" => content_run(
                "content_deadline",
                Duration::from_millis(200),
                never_loading_view,
            )
            .map_err(Into::into),
            #[cfg(feature = "map")]
            "map_content_deadline" => content_run(
                "map_content_deadline",
                Duration::from_millis(1),
                map_preview_view,
            )
            .map_err(Into::into),
            "content_failed" => content_run(
                "content_failed",
                DEFAULT_CONTENT_DEADLINE,
                missing_image_view,
            )
            .map_err(Into::into),
            #[cfg(feature = "webview")]
            "webview_load" => webview_load_run(),
            #[cfg(feature = "webview")]
            "webview_deadline" => webview_deadline_run(),
            #[cfg(feature = "webview")]
            "webview_failed" => webview_failed_run(),
            #[cfg(feature = "gpu_surface")]
            "gpu_set" => image_run("gpu_set", 390.0, 760.0, gpu_set).map_err(Into::into),
            "liquid_glass" => {
                image_run("liquid_glass", 280.0, 160.0, liquid_glass_view).map_err(Into::into)
            }
            #[cfg(feature = "gpu_surface")]
            "liquid_glass_gpu" => {
                image_run("liquid_glass_gpu", 280.0, 200.0, liquid_glass_gpu_view)
                    .map_err(Into::into)
            }
            "tabs" => image_run("tabs", 400.0, 260.0, tabs_view).map_err(Into::into),
            "navigation" => {
                image_run("navigation", 400.0, 260.0, navigation_view).map_err(Into::into)
            }
            "checkbox_toggle" => {
                image_run("checkbox_toggle", 220.0, 80.0, checkbox_toggle_view).map_err(Into::into)
            }
            #[cfg(feature = "gpu_surface")]
            "offscreen_tabs_nav_checkbox" => offscreen_tabs_nav_checkbox_run(),
            "hdr_edr" => hdr_edr_run(),
            #[cfg(feature = "gpu_surface")]
            "hdr_glass_gpu" => hdr_glass_gpu_run(),
            "hdr_image" => {
                hdr_image_run("hdr_image", 160.0, 120.0, hdr_edr_view).map_err(Into::into)
            }
            "hdr_scenario" => {
                hdr_scenario_run("hdr_scenario", 160.0, 120.0, hdr_edr_view).map_err(Into::into)
            }
            "p3_color_matching" => {
                image_run("p3_color_matching", 120.0, 120.0, p3_color_matching_view)
                    .map_err(Into::into)
            }
            #[cfg(feature = "gpu_surface")]
            "p3_color_matching_gpu" => image_run(
                "p3_color_matching_gpu",
                120.0,
                120.0,
                p3_color_matching_gpu_view,
            )
            .map_err(Into::into),
            "hdr_p3_color_matching" => hdr_p3_color_matching_run(),
            "scenario" => {
                scenario_run("scenario", 200.0, 120.0, liquid_glass_view).map_err(Into::into)
            }
            "semantic" => error_run("semantic", |_dir| PreviewRunMode::Semantic { video: None })
                .map_err(Into::into),
            "missing_config" => missing_config_run().map_err(Into::into),
            "malformed_config" => malformed_config_run().map_err(Into::into),
            "locale_override_ar" => locale_override_run().map_err(Into::into),
            "invalid_locale" => invalid_locale_run().map_err(Into::into),
            "macos_safe_area" => macos_safe_area_run().map_err(Into::into),
            #[cfg(feature = "video")]
            other if video_child_slug(other) => video_child(other),
            #[cfg(all(
                feature = "gpu_surface",
                feature = "offscreen-session",
                target_os = "macos"
            ))]
            other if offscreen_session_child_slug(other) => offscreen_session_child(other),
            other => panic!("unknown preview child trial {other}"),
        };
        match result {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        }
    }

    /// One image run, end to end: writes the run-configuration file `run`
    /// would be handed, lets `run` reload it through `PREVIEW_RUN_CONFIG_ENV`,
    /// then checks the captured process's activation contract and names the
    /// written PNG through `tracing`.
    fn image_run<V: View>(
        slug: &str,
        width: f32,
        height: f32,
        view: impl Fn() -> V + 'static,
    ) -> Result<(), PreviewError> {
        let output = output_dir().join(format!("{slug}.png"));
        let result = run_with_config(
            slug,
            PreviewRunMode::Image {
                output: output.clone(),
            },
            width,
            height,
            view,
        );
        if result.is_ok() {
            tracing::info!("preview capture written to {}", output.display());
            assert_background_application();
        }
        result
    }

    /// One scenario run, end to end: captures a PNG at `t = 0ms` and a 20fps
    /// raw RGBA8 video stream across 100ms (3 frames) with zero on-screen windows.
    fn scenario_run<V: View>(
        slug: &str,
        width: f32,
        height: f32,
        view: impl Fn() -> V + 'static,
    ) -> Result<(), PreviewError> {
        let dir = output_dir().join(slug);
        let result = run_with_config(
            slug,
            PreviewRunMode::Scenario {
                output_dir: Some(dir.clone()),
                captures_ms: vec![0],
                events: Vec::new(),
                video: Some(
                    VideoCaptureConfig::new(dir.join("frames.wuirf"), 20)
                        .with_duration_ms(Some(100)),
                ),
            },
            width,
            height,
            view,
        );
        if result.is_ok() {
            assert_background_application();
        }
        result
    }

    /// The capture process holds the `Prohibited` activation policy and
    /// never took focus.
    #[cfg(target_os = "macos")]
    fn assert_background_application() {
        let application = NSApplication::sharedApplication(mtm());
        assert_eq!(
            application.activationPolicy(),
            NSApplicationActivationPolicy::Prohibited,
            "the capture process must hold the Prohibited activation policy"
        );
        assert!(
            !application.isActive(),
            "the capture process must never take focus"
        );
    }

    /// The capture process holds the `Prohibited` activation policy and
    /// never took focus — read from the process's `NSApplication` by name,
    /// since the iOS SDK declares no `AppKit` binding.
    #[cfg(catalyst)]
    fn assert_background_application() {
        use cocoa_ui::objc2::msg_send;
        use cocoa_ui::objc2::rc::Retained;
        use cocoa_ui::objc2::runtime::{AnyClass, AnyObject};
        /// `NSApplicationActivationPolicyProhibited`.
        const PROHIBITED: isize = 2;
        let class = AnyClass::get(c"NSApplication").expect("Catalyst loads AppKit");
        // SAFETY: `+sharedApplication`, `-activationPolicy` and `-isActive`
        // are `NSApplication`'s, called on the main thread with the
        // signatures `AppKit` declares.
        let (policy, active) = unsafe {
            let application: Retained<AnyObject> = msg_send![class, sharedApplication];
            let policy: isize = msg_send![&*application, activationPolicy];
            let active: bool = msg_send![&*application, isActive];
            (policy, active)
        };
        assert_eq!(
            policy, PROHIBITED,
            "the capture process must hold the Prohibited activation policy"
        );
        assert!(!active, "the capture process must never take focus");
    }

    /// A run that must fail: `mode` is written to a real run-configuration
    /// file like an image run's, and `preview::run`'s `Err` propagates to
    /// the child's stderr and exit status. The view builder never runs —
    /// an unsupported mode answers before the mount.
    fn error_run(
        slug: &str,
        mode: impl FnOnce(&PathBuf) -> PreviewRunMode,
    ) -> Result<(), PreviewError> {
        let dir = output_dir();
        run_with_config(slug, mode(&dir), 848.0, 120.0, issue_view_set)
    }

    /// `load_from_env` with the variable removed — the missing-config path
    /// a generated binary fails on.
    fn missing_config_run() -> Result<(), RunConfigError> {
        // SAFETY: the child owns its process on `main` — nothing else
        // reads the environment while the variable changes.
        unsafe { std::env::remove_var(PREVIEW_RUN_CONFIG_ENV) };
        PreviewRunConfig::load_from_env().map(|_| ())
    }

    /// `load_from_env` over a malformed file — the parse-error path a
    /// generated binary fails on.
    fn malformed_config_run() -> Result<(), RunConfigError> {
        let dir = output_dir();
        fs::create_dir_all(&dir).expect("the preview capture directory is creatable");
        let config_path = dir.join("malformed_config.run-config.json");
        fs::write(&config_path, "{ not json").expect("the malformed file writes");
        // SAFETY: the child owns its process on `main`.
        unsafe { std::env::set_var(PREVIEW_RUN_CONFIG_ENV, &config_path) };
        PreviewRunConfig::load_from_env().map(|_| ())
    }

    fn hdr_image_run<V: View>(
        slug: &str,
        width: f32,
        height: f32,
        view: impl Fn() -> V + 'static,
    ) -> Result<(), PreviewError> {
        let output = output_dir().join(format!("{slug}.png"));
        let result = run_with_options(
            slug,
            PreviewRunMode::Image {
                output: output.clone(),
            },
            width,
            height,
            DEFAULT_CONTENT_DEADLINE,
            true,
            view,
        );
        if result.is_ok() {
            tracing::info!("HDR preview capture written to {}", output.display());
            assert_background_application();
        }
        result
    }

    fn hdr_scenario_run<V: View>(
        slug: &str,
        width: f32,
        height: f32,
        view: impl Fn() -> V + 'static,
    ) -> Result<(), PreviewError> {
        let dir = output_dir().join(slug);
        let result = run_with_options(
            slug,
            PreviewRunMode::Scenario {
                output_dir: Some(dir.clone()),
                captures_ms: vec![0],
                events: Vec::new(),
                video: Some(
                    VideoCaptureConfig::new(dir.join("frames.wuirf"), 20)
                        .with_duration_ms(Some(100)),
                ),
            },
            width,
            height,
            DEFAULT_CONTENT_DEADLINE,
            true,
            view,
        );
        if result.is_ok() {
            assert_background_application();
        }
        result
    }

    /// Drives `preview::run` once against a `mode`/`size` configuration,
    /// written to a real run-configuration file and reloaded through
    /// `PREVIEW_RUN_CONFIG_ENV` — the path a generated preview binary
    /// takes. Also materializes the image asset's directory: the suite's
    /// `ImageAsset` resolves `image.png` against the `ResourceContext`
    /// `resources` gives the run.
    fn run_with_config<V: View>(
        slug: &str,
        mode: PreviewRunMode,
        width: f32,
        height: f32,
        view: impl Fn() -> V + 'static,
    ) -> Result<(), PreviewError> {
        run_with_options(
            slug,
            mode,
            width,
            height,
            DEFAULT_CONTENT_DEADLINE,
            false,
            view,
        )
    }

    /// [`run_with_config`] with an explicit content deadline.
    fn run_with_deadline<V: View>(
        slug: &str,
        mode: PreviewRunMode,
        width: f32,
        height: f32,
        content_deadline: Duration,
        view: impl Fn() -> V + 'static,
    ) -> Result<(), PreviewError> {
        run_with_options(slug, mode, width, height, content_deadline, false, view)
    }

    fn run_with_options<V: View>(
        slug: &str,
        mode: PreviewRunMode,
        width: f32,
        height: f32,
        content_deadline: Duration,
        hdr: bool,
        view: impl Fn() -> V + 'static,
    ) -> Result<(), PreviewError> {
        run_with_loaded_config(
            slug,
            &PreviewRunConfig::new(width, height, mode, content_deadline).with_hdr(hdr),
            view,
        )
    }

    fn run_with_loaded_config<V: View>(
        slug: &str,
        written_config: &PreviewRunConfig,
        view: impl Fn() -> V + 'static,
    ) -> Result<(), PreviewError> {
        let dir = output_dir();
        fs::create_dir_all(&dir).expect("the preview capture directory is creatable");
        let config_path = dir.join(format!("{slug}.run-config.json"));
        fs::write(
            &config_path,
            serde_json::to_string_pretty(written_config).expect("a run configuration serializes"),
        )
        .expect("the run configuration writes");
        // SAFETY: the child owns its process on `main` — `run` has not
        // brought the executors up yet, so no other thread observes the
        // environment while the variable changes.
        unsafe { std::env::set_var(PREVIEW_RUN_CONFIG_ENV, &config_path) };
        let config =
            PreviewRunConfig::load_from_env().expect("the written run configuration parses");

        let assets_dir = dir.join("assets");
        fs::create_dir_all(&assets_dir).expect("the asset directory is creatable");
        write_test_image(&assets_dir.join("image.png"));
        let fonts_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("Tests/fonts");
        waterui_apple::preview::run(
            |env| env,
            move || AnyView::new(view()),
            ResourceContext::new(assets_dir, fonts_dir),
            config,
        )
    }

    struct LocaleAssertionView;

    impl View for LocaleAssertionView {
        fn body(self, env: &Environment) -> impl View {
            assert_eq!(
                waterui::locale::locale_binding(env)
                    .snapshot()
                    .canonical_tag(),
                "ar",
                "preview locale override must update locale_binding"
            );
            assert_eq!(
                waterui::layout::layout_direction(env).snapshot(),
                waterui::layout::LayoutDirection::RightToLeft,
                "Arabic preview locale override must install RightToLeft layout direction"
            );
            text("ok")
        }
    }

    fn locale_override_run() -> Result<(), PreviewError> {
        let output = output_dir().join("locale_override_ar.png");
        let result = run_with_loaded_config(
            "locale_override_ar",
            &PreviewRunConfig::new(
                160.0,
                80.0,
                PreviewRunMode::Image { output },
                DEFAULT_CONTENT_DEADLINE,
            )
            .with_locale("ar"),
            || LocaleAssertionView,
        );
        if result.is_ok() {
            assert_background_application();
        }
        result
    }

    fn invalid_locale_run() -> Result<(), PreviewError> {
        let output = output_dir().join("invalid_locale.png");
        run_with_loaded_config(
            "invalid_locale",
            &PreviewRunConfig::new(
                160.0,
                80.0,
                PreviewRunMode::Image { output },
                DEFAULT_CONTENT_DEADLINE,
            )
            .with_locale("not a valid locale!"),
            || text("unreachable"),
        )
    }

    fn macos_safe_area_run() -> Result<(), PreviewError> {
        let output = output_dir().join("macos_safe_area.png");
        run_with_loaded_config(
            "macos_safe_area",
            &PreviewRunConfig::new(
                160.0,
                80.0,
                PreviewRunMode::Image { output },
                DEFAULT_CONTENT_DEADLINE,
            )
            .with_safe_area(PreviewEdgeInsets::all(20.0)),
            || text("unreachable"),
        )
    }

    /// The directory suite artifacts land in — `target/preview-captures`,
    /// so the run's own build output is all it leaves behind.
    fn output_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/preview-captures")
    }

    /// Writes a 16x16 opaque square PNG — generated at run time, so no binary
    /// asset sits in the repository.
    fn write_test_image(path: &Path) {
        let mut pixels = vec![0_u8; 16 * 16 * 4];
        for chunk in pixels.as_chunks_mut::<4>().0 {
            chunk.copy_from_slice(&[235, 128, 40, 255]);
        }
        let png = waterui_preview_protocol::run::encode_png(16, 16, pixels)
            .expect("a 16x16 RGBA image encodes");
        fs::write(path, png).expect("the generated image asset writes");
    }

    /// `pid` of the workspace's frontmost application — `NSWorkspace`'s
    /// answer for "who holds focus".
    #[cfg(target_os = "macos")]
    fn frontmost_application() -> Option<i64> {
        NSWorkspace::sharedWorkspace()
            .frontmostApplication()
            .map(|app| i64::from(app.processIdentifier()))
    }

    /// See the macOS function — `NSWorkspace` read by name, since the iOS
    /// SDK declares no `AppKit` binding.
    #[cfg(catalyst)]
    fn frontmost_application() -> Option<i64> {
        use cocoa_ui::objc2::msg_send;
        use cocoa_ui::objc2::rc::Retained;
        use cocoa_ui::objc2::runtime::{AnyClass, AnyObject};
        let class = AnyClass::get(c"NSWorkspace").expect("Catalyst loads AppKit");
        // SAFETY: `+sharedWorkspace`, `-frontmostApplication` and
        // `-processIdentifier` are `NSWorkspace`'s and
        // `NSRunningApplication`'s, called with the signatures `AppKit`
        // declares.
        unsafe {
            let workspace: Retained<AnyObject> = msg_send![class, sharedWorkspace];
            let frontmost: Option<Retained<AnyObject>> =
                msg_send![&*workspace, frontmostApplication];
            frontmost.map(|app| {
                let pid: libc::pid_t = msg_send![&*app, processIdentifier];
                i64::from(pid)
            })
        }
    }

    /// `kCGWindowNumber` of every onscreen window `pid` owns — empty when
    /// the process holds only windows it never ordered.
    fn onscreen_window_numbers(pid: i64) -> Vec<i64> {
        let windows = CGWindowListCopyWindowInfo(
            CGWindowListOption(
                CGWindowListOption::OptionAll.0 | CGWindowListOption::ExcludeDesktopElements.0,
            ),
            kCGNullWindowID,
        )
        .expect("the window server answers the window list");
        let mut onscreen = Vec::new();
        for index in 0..windows.count() {
            // SAFETY: the window list holds CFDictionary entries.
            let info = unsafe { &*windows.value_at_index(index).cast::<CFDictionary>() };
            // SAFETY: `kCGWindowOwnerPID` is an extern CFString the window
            // server owns.
            if window_entry_i64(info, unsafe { kCGWindowOwnerPID }) != Some(pid) {
                continue;
            }
            // SAFETY: `kCGWindowIsOnscreen` is an extern CFString the window
            // server owns; a present entry is a CFBoolean.
            let value =
                unsafe { info.value(std::ptr::from_ref(kCGWindowIsOnscreen).cast::<c_void>()) };
            // SAFETY: a present `IsOnscreen` entry is a CFBoolean the
            // dictionary owns — the borrow lives as long as `info`.
            if !value.is_null() && unsafe { (*value.cast::<CFBoolean>()).value() } {
                // SAFETY: `kCGWindowNumber` is an extern CFString the window
                // server owns.
                onscreen
                    .push(window_entry_i64(info, unsafe { kCGWindowNumber }).unwrap_or_default());
            }
        }
        onscreen
    }

    /// A `CFNumber` entry of a window-list dictionary, or `None` when absent
    /// — `kCGWindowOwnerPID`/`kCGWindowNumber`-style numeric values.
    fn window_entry_i64(
        info: &cocoa_ui::objc2_core_foundation::CFDictionary,
        key: &'static cocoa_ui::objc2_core_foundation::CFString,
    ) -> Option<i64> {
        // SAFETY: `key` is a live CFString constant.
        let value = unsafe { info.value(std::ptr::from_ref(key).cast::<c_void>()) };
        if value.is_null() {
            return None;
        }
        let mut number = 0i64;
        // SAFETY: the entry is a CFNumber and `number` is a live i64.
        let read = unsafe {
            (*value.cast::<CFNumber>())
                .value(CFNumberType::SInt64Type, (&raw mut number).cast::<c_void>())
        };
        read.then_some(number)
    }

    /// The issue's plain native set: text and a wrapped paragraph, buttons
    /// both styles, toggle, slider, stepper, a text field with text, picker,
    /// progress, an image asset, filled shapes and a gradient, a material
    /// background and a scroll view.
    fn issue_view_set() -> impl View {
        use waterui::form::picker::picker;
        use waterui::gradient::Gradient;
        use waterui::shape::{Circle, CornerRadius, Rectangle, RoundedRectangle, ShapeExt};

        // `image.png` is generated into the run's assets directory by
        // `run_with_config` before `run` mounts this view — the same
        // directory the run's explicit `ResourceContext` mounts as
        // `Bundle::main()`'s root. `ImageAsset` resolves there and loads
        // through `Photo`'s asynchronous decode, which the capture awaits
        // through the content ledger.
        let wifi = Binding::bool(true);
        let level = Binding::f64(0.6);
        let count = Binding::i32(1);
        let email = Binding::container(Str::from_static("user@example.com"));
        let choice = Binding::container("M");
        let sky = Color::srgb_hex("#38BDF8");
        let rose = Color::srgb_hex("#FB7185");

        vstack((
        text("Preview Set").title(),
        text("monospaced styled text").monospaced(true),
        text("A longer paragraph that is meant to wrap across several lines once the column gets narrow, so the capture shows real line breaking rather than a single clipped run."),
        hstack((
            button("Bordered").action(|| {}),
            button("Plain").style(ButtonStyle::Plain).action(|| {}),
        ))
        .spacing(12.0),
        toggle("Wi-Fi", &wifi),
        slider("Volume", &level),
        hstack((stepper(text!("Count: {count}"), &count), spacer())),
        field("Email", &email),
        picker(
            "Size",
            [
                text("Small").tag("S"),
                text("Medium").tag("M"),
                text("Large").tag("L"),
            ],
            &choice,
        ),
        progress(0.35).label("Downloading"),
        hstack((
            waterui_apple::SfSymbol::STAR_FILL.size(48.0, 48.0),
            photo(ImageAsset::new(Bundle::main(), "image.png")).size(48.0, 48.0),
            Circle.fill(Color::srgb_hex("#3B82F6")).size(48.0, 48.0),
            Rectangle.fill(Color::srgb_hex("#10B981")).size(64.0, 48.0),
            RoundedRectangle::new(CornerRadius::fraction(0.25))
                .fill(Color::srgb_hex("#F59E0B"))
                .size(64.0, 48.0),
            Gradient::linear(
                [rose, sky],
                waterui::layout::UnitPoint::TOP_LEADING,
                waterui::layout::UnitPoint::BOTTOM_TRAILING,
            )
            .size(64.0, 48.0),
        ))
        .spacing(8.0),
        text("material row").padding().background(Material::Regular),
        scroll(vstack((
            text("scroll row 1"),
            text("scroll row 2"),
            text("scroll row 3"),
            text("scroll row 4"),
            text("scroll row 5"),
            text("scroll row 6"),
        )))
        .height(80.0),
    ))
    .padding()
    }

    /// One image asset, large enough to read: the capture must show the
    /// decoded image, not the empty slot its asynchronous load starts as.
    fn image_asset_view() -> impl View {
        photo(ImageAsset::new(Bundle::main(), "image.png"))
            .size(160.0, 160.0)
            .padding()
    }

    /// A red square drawn by a `Canvas`.
    #[cfg(feature = "canvas")]
    fn canvas_view() -> impl View {
        use waterui::color::WorkingColor;
        use waterui::graphics::canvas::Canvas;
        use waterui::layout::{Rect, Size};

        Canvas::new(|cx| {
            cx.fill(
                Rect::from_size(Size::new(100.0, 100.0)),
                WorkingColor::new([1.0, 0.0, 0.0, 1.0]),
            );
        })
        .intrinsic_size(Size::new(100.0, 100.0))
    }

    /// A `Suspense` whose content never arrives: the capture fails at its
    /// content deadline, naming it.
    fn never_loading_view() -> impl View {
        waterui::widget::suspense::Suspense::new(core::future::pending::<waterui::text::Text>())
            .loading(text("loading"))
    }

    /// A `MapKit` map whose first full render is owed under the capture's
    /// `ContentLedger`: with a 1ms deadline the capture fails naming `Map`.
    #[cfg(feature = "map")]
    fn map_preview_view() -> impl View {
        let coord = waterui_map::Coordinate::from_degrees(37.7749, -122.4194)
            .expect("valid test coordinate");
        let camera = Binding::container(waterui_map::Region::new(coord, 0.05, 0.05));
        waterui_map::Map::new(&camera)
    }

    /// An image asset whose file does not exist: its load fails and the
    /// capture reports the failure, naming it.
    fn missing_image_view() -> impl View {
        photo(ImageAsset::new(Bundle::main(), "missing.png")).size(48.0, 48.0)
    }

    #[cfg(all(
        feature = "gpu_surface",
        feature = "offscreen-session",
        target_os = "macos"
    ))]
    fn offscreen_session_child_slug(slug: &str) -> bool {
        matches!(
            slug,
            "offscreen_session_toggle"
                | "offscreen_session_animation_frame"
                | "offscreen_session_rotation_end"
                | "offscreen_session_morph_late"
        )
    }

    #[cfg(all(
        feature = "gpu_surface",
        feature = "offscreen-session",
        target_os = "macos"
    ))]
    fn offscreen_session_child(slug: &str) -> Result<(), Box<dyn StdError>> {
        match slug {
            "offscreen_session_toggle" => offscreen_session_toggle_run(),
            "offscreen_session_animation_frame" => offscreen_animation_frame_run(),
            "offscreen_session_rotation_end" => offscreen_session_rotation_run(),
            "offscreen_session_morph_late" => offscreen_session_morph_run(),
            other => panic!("unknown offscreen-session preview child trial {other}"),
        }
    }

    #[cfg(feature = "video")]
    fn video_child_slug(slug: &str) -> bool {
        matches!(
            slug,
            "video_first_frame"
                | "video_player_first_frame"
                | "video_failed"
                | "video_player_failed"
                | "video_deadline"
                | "video_player_deadline"
                | "video_ledger_lifecycle"
        )
    }

    #[cfg(feature = "video")]
    fn video_child(slug: &str) -> Result<(), Box<dyn StdError>> {
        match slug {
            "video_first_frame" => video_first_frame_run("video_first_frame", false),
            "video_player_first_frame" => video_first_frame_run("video_player_first_frame", true),
            "video_failed" => content_run("video_failed", DEFAULT_CONTENT_DEADLINE, || {
                missing_video_view(false)
            })
            .map_err(Into::into),
            "video_player_failed" => {
                content_run("video_player_failed", DEFAULT_CONTENT_DEADLINE, || {
                    missing_video_view(true)
                })
                .map_err(Into::into)
            }
            "video_deadline" => stalled_video_deadline_run("video_deadline", false),
            "video_player_deadline" => stalled_video_deadline_run("video_player_deadline", true),
            "video_ledger_lifecycle" => {
                video_ledger_lifecycle_run();
                Ok(())
            }
            other => panic!("unknown video preview child trial {other}"),
        }
    }

    #[cfg(feature = "video")]
    fn assert_video_first_frame_png(path: &Path) {
        let (pixels, width, height) = decode_png_rgba(path);
        assert!(
            width >= 160 && height >= 160,
            "unexpected video capture size {width}x{height}"
        );
        let offset = ((height / 2) * width + (width / 2)) * 4;
        let [r, g, b, a] = [
            pixels[offset],
            pixels[offset + 1],
            pixels[offset + 2],
            pixels[offset + 3],
        ];
        assert!(
            a == 255 && g > 200 && g > r.saturating_add(60) && g > b.saturating_add(100),
            "captured video first frame must show the decoded green frame, got rgba=({r}, {g}, {b}, {a})"
        );
    }

    #[cfg(feature = "video")]
    fn video_first_frame_run(slug: &str, player_controls: bool) -> Result<(), Box<dyn StdError>> {
        let assets_dir = output_dir().join("assets");
        fs::create_dir_all(&assets_dir).expect("the asset directory is creatable");
        let clip_path = assets_dir.join("test-video.mp4");
        write_test_video(&clip_path);
        let url = waterui_video::Url::from_file_path(&clip_path);
        if player_controls {
            image_run(slug, 160.0, 160.0, move || {
                waterui_video::video_player(url.clone())
                    .show_controls(false)
                    .size(160.0, 160.0)
            })
            .map_err(Into::into)
        } else {
            image_run(slug, 160.0, 160.0, move || {
                waterui_video::video(url.clone()).size(160.0, 160.0)
            })
            .map_err(Into::into)
        }
    }

    #[cfg(feature = "video")]
    fn missing_video_view(player_controls: bool) -> AnyView {
        let missing = output_dir().join("does-not-exist-video.mp4");
        let url = waterui_video::Url::from_file_path(&missing);
        if player_controls {
            AnyView::new(
                waterui_video::video_player(url)
                    .show_controls(false)
                    .size(160.0, 160.0),
            )
        } else {
            AnyView::new(waterui_video::video(url).size(160.0, 160.0))
        }
    }

    /// Binds a loopback TCP listener that accepts connections and holds them
    /// open without answering, so `AVPlayer` stays in `Unknown` past the
    /// capture's content deadline without touching the network.
    #[cfg(feature = "video")]
    fn stalled_video_deadline_run(
        slug: &str,
        player_controls: bool,
    ) -> Result<(), Box<dyn StdError>> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("loopback listener binds for stalled video trial");
        let port = listener
            .local_addr()
            .expect("bound listener reports its port")
            .port();
        std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                // Keep accepted sockets open until this short-lived trial child
                // exits so `AVPlayer` stays waiting on headers.
                std::mem::forget(stream);
            }
        });
        let url = waterui_video::Url::parse(format!("http://127.0.0.1:{port}/stalled.mp4"))
            .expect("loopback HTTP URL parses");
        content_run(slug, Duration::from_millis(200), move || {
            if player_controls {
                AnyView::new(
                    waterui_video::video_player(url.clone())
                        .show_controls(false)
                        .size(160.0, 160.0),
                )
            } else {
                AnyView::new(waterui_video::video(url.clone()).size(160.0, 160.0))
            }
        })
        .map_err(Into::into)
    }

    /// Serves one local HTML response and proves `preview::run` awaited the
    /// `WKWebView` page load before returning.
    #[cfg(feature = "webview")]
    fn webview_load_run() -> Result<(), Box<dyn StdError>> {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let responded = Arc::new(AtomicBool::new(false));
        let server_responded = Arc::clone(&responded);
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req = [0_u8; 1024];
                let _ = stream.read(&mut req);
                let body = b"<!doctype html><html><body style=\"margin:0;background:#ff2244\"><h1>Loaded</h1></body></html>";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.write_all(body);
                let _ = stream.flush();
                server_responded.store(true, Ordering::Release);
            }
        });
        let url: waterui_webview::Url = format!("http://127.0.0.1:{port}/").parse()?;
        let result = image_run("webview_load", 200.0, 200.0, move || {
            waterui_webview::WebView::open(url.clone()).size(200.0, 200.0)
        });
        let _ = server.join();
        result?;
        assert!(
            responded.load(Ordering::Acquire),
            "preview capture must wait until the local WebView page response is served"
        );
        Ok(())
    }

    /// Accepts the TCP connection and withholds the HTTP response until the
    /// capture hits its content deadline, proving the capture waits and fails
    /// naming `WebView`.
    #[cfg(feature = "webview")]
    fn webview_deadline_run() -> Result<(), Box<dyn StdError>> {
        use std::net::TcpListener;
        use std::sync::mpsc;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            if let Ok((_stream, _)) = listener.accept() {
                let _ = release_rx.recv();
            }
        });
        let url: waterui_webview::Url = format!("http://127.0.0.1:{port}/slow").parse()?;
        let result = content_run("webview_deadline", Duration::from_millis(200), move || {
            waterui_webview::WebView::open(url.clone()).size(200.0, 200.0)
        });
        drop(release_tx);
        // Connect once in case `WKWebView` had not connected before the
        // deadline so the accept thread exits promptly.
        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
        let _ = server.join();
        result.map_err(Into::into)
    }

    /// Points a `WebView` at an unbound loopback port so provisional
    /// navigation fails immediately and the capture reports the failure naming
    /// `WebView`.
    #[cfg(feature = "webview")]
    fn webview_failed_run() -> Result<(), Box<dyn StdError>> {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let url: waterui_webview::Url = format!("http://127.0.0.1:{port}/unreachable").parse()?;
        content_run("webview_failed", DEFAULT_CONTENT_DEADLINE, move || {
            waterui_webview::WebView::open(url.clone()).size(200.0, 200.0)
        })
        .map_err(Into::into)
    }

    /// Verifies reactive source changes, unmount release, and immediate load
    /// failures (unsupported DASH delivery) against the `ContentLedger`
    /// directly on the main thread.
    #[cfg(feature = "video")]
    fn video_ledger_lifecycle_run() {
        use cocoa_ui::appkit::{ActivationPolicy, Application};
        use waterui_apple::native_test_support::window_environment;
        use waterui_capture::ContentLedger;
        use waterui_video::{Delivery, MediaItem, PlaybackSession, Playlist, Video, VideoPlayer};

        let mtm = mtm();
        let app = Application::shared(mtm);
        if app.activation_policy() != ActivationPolicy::Prohibited {
            assert!(app.set_activation_policy(ActivationPolicy::Prohibited));
        }

        let (base_env, _theme) = window_environment(mtm);
        let ledger = ContentLedger::new();
        let env = base_env.extending(ledger.clone());

        let url_a = "http://127.0.0.1:1/source-a.mp4";
        let url_b = "http://127.0.0.1:1/source-b.mp4";
        let session = PlaybackSession::new(Playlist::single(MediaItem::from(url_a)));
        let controller = session.controller();
        let leaf = waterui_apple::dispatch::render(Video::new(session), &env, mtm);

        let outstanding = ledger.outstanding();
        assert_eq!(outstanding.len(), 1);
        assert_eq!(outstanding[0].view(), "Video");
        assert_eq!(outstanding[0].detail().as_ref(), url_a);

        // Switching to a new source replaces the previous owed token.
        controller.replace_playlist(Playlist::single(MediaItem::from(url_b)));
        let outstanding = ledger.outstanding();
        assert_eq!(outstanding.len(), 1);
        assert_eq!(outstanding[0].view(), "Video");
        assert_eq!(outstanding[0].detail().as_ref(), url_b);

        // Unmounting while a load is pending releases the owed token without failing.
        drop(leaf);
        assert_eq!(ledger.outstanding().len(), 0);
        pollster::block_on(ledger.settled())
            .expect("unmounting before first frame must not record a ledger failure");

        // Unsupported DASH delivery fails the ledger naming `VideoPlayer`.
        let dash_ledger = ContentLedger::new();
        let dash_env = base_env.extending(dash_ledger.clone());
        let dash_item =
            MediaItem::from("https://example.com/manifest.mpd").delivery(Delivery::Dash);
        let dash_session = PlaybackSession::new(Playlist::single(dash_item));
        let _dash_leaf =
            waterui_apple::dispatch::render(VideoPlayer::new(dash_session), &dash_env, mtm);
        let failure = pollster::block_on(dash_ledger.settled())
            .expect_err("DASH delivery must report a ContentLedger failure");
        assert_eq!(failure.view(), "VideoPlayer");
        assert_eq!(
            failure.detail().as_ref(),
            "https://example.com/manifest.mpd"
        );
    }

    #[cfg(feature = "video")]
    fn mp4_box(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(8 + body.len()).expect("MP4 box fits in u32");
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(body);
        out
    }

    #[cfg(feature = "video")]
    fn mp4_full_box(kind: [u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut full = Vec::with_capacity(4 + body.len());
        full.push(version);
        full.extend_from_slice(&flags.to_be_bytes()[1..4]);
        full.extend_from_slice(body);
        mp4_box(kind, &full)
    }

    #[cfg(feature = "video")]
    fn mp4_sample_table(
        sps: &[u8],
        pps: &[u8],
        sample_len: usize,
        mdat_data_offset: u32,
    ) -> Vec<u8> {
        let mut decoder_cfg = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
        decoder_cfg.extend_from_slice(
            &u16::try_from(sps.len())
                .expect("SPS fits in u16")
                .to_be_bytes(),
        );
        decoder_cfg.extend_from_slice(sps);
        decoder_cfg.push(1);
        decoder_cfg.extend_from_slice(
            &u16::try_from(pps.len())
                .expect("PPS fits in u16")
                .to_be_bytes(),
        );
        decoder_cfg.extend_from_slice(pps);
        let decoder_cfg_box = mp4_box(*b"avcC", &decoder_cfg);

        let mut visual_entry = Vec::new();
        visual_entry.extend_from_slice(&[0_u8; 6]);
        visual_entry.extend_from_slice(&1_u16.to_be_bytes());
        visual_entry.extend_from_slice(&[0_u8; 16]);
        visual_entry.extend_from_slice(&16_u16.to_be_bytes());
        visual_entry.extend_from_slice(&16_u16.to_be_bytes());
        visual_entry.extend_from_slice(&0x0048_0000_u32.to_be_bytes());
        visual_entry.extend_from_slice(&0x0048_0000_u32.to_be_bytes());
        visual_entry.extend_from_slice(&0_u32.to_be_bytes());
        visual_entry.extend_from_slice(&1_u16.to_be_bytes());
        visual_entry.extend_from_slice(&[0_u8; 32]);
        visual_entry.extend_from_slice(&0x0018_u16.to_be_bytes());
        visual_entry.extend_from_slice(&(-1_i16).to_be_bytes());
        visual_entry.extend_from_slice(&decoder_cfg_box);
        let visual_entry_box = mp4_box(*b"avc1", &visual_entry);

        let mut descriptions = Vec::new();
        descriptions.extend_from_slice(&1_u32.to_be_bytes());
        descriptions.extend_from_slice(&visual_entry_box);
        let sample_desc_box = mp4_full_box(*b"stsd", 0, 0, &descriptions);

        let time_to_sample = mp4_full_box(
            *b"stts",
            0,
            0,
            &[
                1_u32.to_be_bytes(),
                1_u32.to_be_bytes(),
                1000_u32.to_be_bytes(),
            ]
            .concat(),
        );
        let sync_samples = mp4_full_box(
            *b"stss",
            0,
            0,
            &[1_u32.to_be_bytes(), 1_u32.to_be_bytes()].concat(),
        );
        let sample_to_chunk = mp4_full_box(
            *b"stsc",
            0,
            0,
            &[
                1_u32.to_be_bytes(),
                1_u32.to_be_bytes(),
                1_u32.to_be_bytes(),
                1_u32.to_be_bytes(),
            ]
            .concat(),
        );
        let sample_sizes = mp4_full_box(
            *b"stsz",
            0,
            0,
            &[
                u32::try_from(sample_len)
                    .expect("sample size fits in u32")
                    .to_be_bytes(),
                1_u32.to_be_bytes(),
            ]
            .concat(),
        );
        let chunk_offsets = mp4_full_box(
            *b"stco",
            0,
            0,
            &[1_u32.to_be_bytes(), mdat_data_offset.to_be_bytes()].concat(),
        );

        let mut table_body = Vec::new();
        table_body.extend_from_slice(&sample_desc_box);
        table_body.extend_from_slice(&time_to_sample);
        table_body.extend_from_slice(&sync_samples);
        table_body.extend_from_slice(&sample_to_chunk);
        table_body.extend_from_slice(&sample_sizes);
        table_body.extend_from_slice(&chunk_offsets);
        mp4_box(*b"stbl", &table_body)
    }

    #[cfg(feature = "video")]
    fn mp4_moov(sps: &[u8], pps: &[u8], sample_len: usize, mdat_data_offset: u32) -> Vec<u8> {
        let identity_matrix: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

        let mut movie_hdr = Vec::new();
        movie_hdr.extend_from_slice(&0_u32.to_be_bytes());
        movie_hdr.extend_from_slice(&0_u32.to_be_bytes());
        movie_hdr.extend_from_slice(&1000_u32.to_be_bytes());
        movie_hdr.extend_from_slice(&1000_u32.to_be_bytes());
        movie_hdr.extend_from_slice(&0x0001_0000_u32.to_be_bytes());
        movie_hdr.extend_from_slice(&0x0100_u16.to_be_bytes());
        movie_hdr.extend_from_slice(&[0_u8; 10]);
        for value in identity_matrix {
            movie_hdr.extend_from_slice(&value.to_be_bytes());
        }
        movie_hdr.extend_from_slice(&[0_u8; 24]);
        movie_hdr.extend_from_slice(&2_u32.to_be_bytes());
        let movie_hdr_box = mp4_full_box(*b"mvhd", 0, 0, &movie_hdr);

        let mut track_hdr = Vec::new();
        track_hdr.extend_from_slice(&0_u32.to_be_bytes());
        track_hdr.extend_from_slice(&0_u32.to_be_bytes());
        track_hdr.extend_from_slice(&1_u32.to_be_bytes());
        track_hdr.extend_from_slice(&0_u32.to_be_bytes());
        track_hdr.extend_from_slice(&1000_u32.to_be_bytes());
        track_hdr.extend_from_slice(&[0_u8; 8]);
        track_hdr.extend_from_slice(&0_u16.to_be_bytes());
        track_hdr.extend_from_slice(&0_u16.to_be_bytes());
        track_hdr.extend_from_slice(&0_u16.to_be_bytes());
        track_hdr.extend_from_slice(&0_u16.to_be_bytes());
        for value in identity_matrix {
            track_hdr.extend_from_slice(&value.to_be_bytes());
        }
        track_hdr.extend_from_slice(&(16_u32 << 16).to_be_bytes());
        track_hdr.extend_from_slice(&(16_u32 << 16).to_be_bytes());
        let track_hdr_box = mp4_full_box(*b"tkhd", 0, 0x0003, &track_hdr);

        let mut media_hdr = Vec::new();
        media_hdr.extend_from_slice(&0_u32.to_be_bytes());
        media_hdr.extend_from_slice(&0_u32.to_be_bytes());
        media_hdr.extend_from_slice(&1000_u32.to_be_bytes());
        media_hdr.extend_from_slice(&1000_u32.to_be_bytes());
        media_hdr.extend_from_slice(&0x55C4_u16.to_be_bytes());
        media_hdr.extend_from_slice(&0_u16.to_be_bytes());
        let media_hdr_box = mp4_full_box(*b"mdhd", 0, 0, &media_hdr);

        let mut handler = Vec::new();
        handler.extend_from_slice(&0_u32.to_be_bytes());
        handler.extend_from_slice(b"vide");
        handler.extend_from_slice(&[0_u8; 12]);
        handler.extend_from_slice(b"VideoHandler\0");
        let handler_box = mp4_full_box(*b"hdlr", 0, 0, &handler);

        let vmhd = mp4_full_box(*b"vmhd", 0, 1, &[0_u8; 8]);
        let url_box = mp4_full_box(*b"url ", 0, 1, &[]);
        let mut dref_body = Vec::new();
        dref_body.extend_from_slice(&1_u32.to_be_bytes());
        dref_body.extend_from_slice(&url_box);
        let dinf = mp4_box(*b"dinf", &mp4_full_box(*b"dref", 0, 0, &dref_body));
        let stbl = mp4_sample_table(sps, pps, sample_len, mdat_data_offset);

        let mut minf_body = Vec::new();
        minf_body.extend_from_slice(&vmhd);
        minf_body.extend_from_slice(&dinf);
        minf_body.extend_from_slice(&stbl);
        let minf = mp4_box(*b"minf", &minf_body);

        let mut mdia_body = Vec::new();
        mdia_body.extend_from_slice(&media_hdr_box);
        mdia_body.extend_from_slice(&handler_box);
        mdia_body.extend_from_slice(&minf);
        let mdia = mp4_box(*b"mdia", &mdia_body);

        let mut trak_body = Vec::new();
        trak_body.extend_from_slice(&track_hdr_box);
        trak_body.extend_from_slice(&mdia);
        let trak = mp4_box(*b"trak", &trak_body);

        let mut moov_body = Vec::new();
        moov_body.extend_from_slice(&movie_hdr_box);
        moov_body.extend_from_slice(&trak);
        mp4_box(*b"moov", &moov_body)
    }

    /// Writes a minimal valid 16x16 H.264 Baseline (`avc1`, single `I_PCM`
    /// IDR frame in solid green) ISO BMFF `.mp4` generated at run time so no
    /// binary fixture sits in the repository.
    #[cfg(feature = "video")]
    fn write_test_video(path: &Path) {
        // Constrained Baseline profile (0x42, 0xC0), Level 1.0 (0x0A), 1x1 MB (16x16).
        let sps: &[u8] = &[0x67, 0x42, 0xC0, 0x0A, 0xFB, 0x88];
        // Minimal CAVLC PPS (pps_id=0, sps_id=0, default QP).
        let pps: &[u8] = &[0x68, 0xCE, 0x38, 0x80];

        // Single IDR I-slice with one I_PCM macroblock (16x16 YUV 4:2:0 solid green:
        // Y=145, Cb=54, Cr=34 — non-zero bytes avoid start-code emulation).
        let mut idr_nal = Vec::with_capacity(5 + 256 + 64 + 64 + 1);
        idr_nal.extend_from_slice(&[0x65, 0x88, 0x84, 0x08, 0x68]);
        idr_nal.resize(5 + 256, 0x91);
        idr_nal.resize(5 + 256 + 64, 0x36);
        idr_nal.resize(5 + 256 + 64 + 64, 0x22);
        idr_nal.push(0x80);

        let mut sample = Vec::with_capacity(4 + idr_nal.len());
        sample.extend_from_slice(
            &u32::try_from(idr_nal.len())
                .expect("IDR NAL fits in u32")
                .to_be_bytes(),
        );
        sample.extend_from_slice(&idr_nal);

        let mut ftyp_body = Vec::new();
        ftyp_body.extend_from_slice(b"isom");
        ftyp_body.extend_from_slice(&0x0000_0200_u32.to_be_bytes());
        ftyp_body.extend_from_slice(b"isomiso2avc1mp41");
        let ftyp = mp4_box(*b"ftyp", &ftyp_body);

        let moov_size = mp4_moov(sps, pps, sample.len(), 0).len();
        let mdat_data_offset =
            u32::try_from(ftyp.len() + moov_size + 8).expect("MP4 mdat payload offset fits in u32");
        let moov = mp4_moov(sps, pps, sample.len(), mdat_data_offset);
        let mdat = mp4_box(*b"mdat", &sample);

        let mut mp4 = Vec::with_capacity(ftyp.len() + moov.len() + mdat.len());
        mp4.extend_from_slice(&ftyp);
        mp4.extend_from_slice(&moov);
        mp4.extend_from_slice(&mdat);
        fs::write(path, mp4).expect("generated test MP4 writes");
    }

    /// A content-ledger run that must fail: an image run whose `view` owes
    /// content the capture never receives, under `content_deadline`.
    fn content_run<V: View>(
        slug: &str,
        content_deadline: Duration,
        view: impl Fn() -> V + 'static,
    ) -> Result<(), PreviewError> {
        run_with_deadline(
            slug,
            PreviewRunMode::Image {
                output: output_dir().join(format!("{slug}.png")),
            },
            200.0,
            200.0,
            content_deadline,
            view,
        )
    }

    /// The GPU-surface set: a shader canvas and filtered views — the content
    /// the `cacheDisplay` capture only shows once the surfaces' first frames
    /// have presented.
    #[cfg(feature = "gpu_surface")]
    fn gpu_set() -> impl View {
        // The checkerboard shader lives beside the suite — shaders in separate
        // files.
        use waterui::Angle;
        const SHADER: &str = include_str!("gpu_set.wgsl");
        vstack((
            text("GPU canvas + filtered views").title(),
            waterui::graphics::ShaderPaintView::new(SHADER)
                .expect("gpu_set.wgsl is valid")
                .size(320.0, 96.0),
            text("filtered: grayscale + blur")
                .grayscale(0.8_f32)
                .blur(2.0_f32),
            text("filtered: hue rotation").hue_rotation(Angle::degrees(120.0)),
        ))
        .padding()
    }

    /// Decodes a written PNG file into top-down premultiplied RGBA8 pixels via
    /// `Core Graphics` (zero extra test dependencies on macOS and Mac Catalyst).
    fn decode_png_rgba(path: &Path) -> (Vec<u8>, usize, usize) {
        use core::ptr::null;

        use cocoa_ui::Rect;
        use cocoa_ui::bitmap::{bitmap_context, draw_image};
        use cocoa_ui::objc2_core_foundation::CFData;
        use cocoa_ui::objc2_core_graphics::{CGColorRenderingIntent, CGDataProvider, CGImage};

        let bytes = fs::read(path).expect("captured PNG is readable");
        let data = CFData::from_bytes(&bytes);
        let provider =
            CGDataProvider::with_cf_data(Some(&data)).expect("PNG data provider constructs");
        // SAFETY: `decode` is null and `provider` is a live `CGDataProvider` over the PNG bytes.
        let image = unsafe {
            CGImage::with_png_data_provider(
                Some(&provider),
                null(),
                false,
                CGColorRenderingIntent::RenderingIntentDefault,
            )
        }
        .expect("captured PNG decodes cleanly");
        let width = CGImage::width(Some(&image));
        let height = CGImage::height(Some(&image));
        let mut pixels = vec![0_u8; width * height * 4];
        let context =
            bitmap_context(&mut pixels, width, height).expect("RGBA8 bitmap context constructs");
        #[expect(
            clippy::cast_precision_loss,
            reason = "preview capture dimensions are a few hundred pixels"
        )]
        draw_image(
            &context,
            &image,
            Rect::new(0.0, 0.0, width as f64, height as f64),
        );
        (pixels, width, height)
    }

    /// Pure-native Liquid Glass scene: red/green split backdrop behind a
    /// prominent glass button and a regular material badge, driven with zero
    /// special API.
    fn liquid_glass_view() -> impl View {
        use waterui::color::Color;
        use waterui::shape::{Rectangle, ShapeExt};

        zstack((
            vstack((
                Rectangle.fill(Color::srgb_hex("#FF3B30")).height(80.0),
                Rectangle.fill(Color::srgb_hex("#34C759")).height(80.0),
            ))
            .spacing(0.0),
            vstack((
                button("Continue")
                    .style(ButtonStyle::BorderedProminent)
                    .action(|| {}),
                text("Glass").padding().background(Material::Regular),
            ))
            .spacing(16.0),
        ))
    }

    fn assert_liquid_glass_png(path: &Path) {
        let (pixels, width, height) = decode_png_rgba(path);
        assert!(
            width >= 280 && height >= 160,
            "unexpected size {width}x{height}"
        );
        let pixel_at = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * width + x) * 4;
            [
                pixels[offset],
                pixels[offset + 1],
                pixels[offset + 2],
                pixels[offset + 3],
            ]
        };
        let top = pixel_at(4, 4);
        assert!(
            top[0] > 200 && top[1] < 110 && top[2] < 110 && top[3] == 255,
            "top-left must be red (top-down orientation), got {top:?}"
        );
        let bottom = pixel_at(4, height - 5);
        assert!(
            bottom[1] > 150 && bottom[0] < 110 && bottom[2] < 120 && bottom[3] == 255,
            "bottom-left must be green (top-down orientation), got {bottom:?}"
        );
        let (mut glass_blue, mut white_glyph) = (0_usize, 0_usize);
        for y in 0..height / 2 {
            for x in 0..width {
                let [r, g, b, a] = pixel_at(x, y);
                glass_blue += usize::from(a >= 200 && b >= 180 && g >= 70 && r <= 100);
                white_glyph += usize::from(a >= 200 && r >= 220 && g >= 220 && b >= 220);
            }
        }
        assert!(
            glass_blue > 500,
            "prominent glass button in pure-native preview must render real blue glass fill, got {glass_blue}"
        );
        assert!(
            white_glyph > 40,
            "prominent glass button in pure-native preview must render crisp white title glyphs, got {white_glyph}"
        );
    }

    /// Mixed native Liquid Glass + Metal `ShaderPaintView` scene: proves
    /// `ViewCapture`'s render-server path composites real native glass alongside
    /// GPU surfaces in one preview capture.
    #[cfg(feature = "gpu_surface")]
    fn liquid_glass_gpu_view() -> impl View {
        use waterui::graphics::ShaderPaintView;

        const SHADER: &str = include_str!("gpu_set.wgsl");
        vstack((
            button("Continue")
                .style(ButtonStyle::BorderedProminent)
                .action(|| {}),
            ShaderPaintView::new(SHADER)
                .expect("gpu_set.wgsl is valid")
                .size(240.0, 96.0),
        ))
        .spacing(16.0)
        .padding()
    }

    #[cfg(feature = "gpu_surface")]
    fn assert_liquid_glass_gpu_png(path: &Path) {
        let (pixels, width, height) = decode_png_rgba(path);
        assert!(
            width >= 280 && height >= 200,
            "unexpected size {width}x{height}"
        );
        let pixel_at = |x: usize, y: usize| -> [u8; 4] {
            let offset = (y * width + x) * 4;
            [
                pixels[offset],
                pixels[offset + 1],
                pixels[offset + 2],
                pixels[offset + 3],
            ]
        };
        let mut glass_blue = 0_usize;
        for y in 0..height / 2 {
            for x in 0..width {
                let [r, g, b, a] = pixel_at(x, y);
                glass_blue += usize::from(a >= 200 && b >= 180 && g >= 70 && r <= 100);
            }
        }
        assert!(
            glass_blue > 500,
            "prominent glass button alongside GPU surface must render real blue glass fill, got {glass_blue}"
        );
        // `gpu_set.wgsl` paints pink (top) -> blue (bottom) vertical bars
        // alternating at 0.6x and 1.0x brightness.
        let (mut pink_top, mut blue_bottom) = (0_usize, 0_usize);
        for y in (height / 3)..(height - 16) {
            for x in 20..(width - 20) {
                let [r, _, b, a] = pixel_at(x, y);
                if a == 255 {
                    pink_top += usize::from(r > 180 && b < 180 && r > b + 40);
                    blue_bottom += usize::from(b > 180 && r < 150 && b > r + 40);
                }
            }
        }
        assert!(
            pink_top > 500 && blue_bottom > 500,
            "ShaderPaintView gradient bars must composite alongside glass (pink_top={pink_top}, blue_bottom={blue_bottom})"
        );
    }

    fn tabs_view() -> impl View {
        use waterui::navigation::{NavigationView, Tab, Tabs};
        use waterui::theme::color::Background;

        let selection = Binding::container(0_usize);
        zstack((
            Background,
            Tabs::new(
                &selection,
                (
                    Tab::new("Home", || {
                        NavigationView::new("Home", text("Home Content").title())
                    }),
                    Tab::new("Search", || {
                        NavigationView::new("Search", text("Search Content").title())
                    }),
                ),
            ),
        ))
        .size(400.0, 260.0)
    }

    fn navigation_view() -> impl View {
        use waterui::navigation::{NavigationStack, NavigationView};
        use waterui::theme::color::Background;

        zstack((
            Background,
            NavigationStack::new(NavigationView::new("Root", text("Root Body").title())),
        ))
        .size(400.0, 260.0)
    }

    fn checkbox_toggle_view() -> impl View {
        use waterui::component::toggle::ToggleStyle;
        use waterui::theme::color::Background;

        let on = Binding::bool(true);
        zstack((
            Background,
            toggle("Wi-Fi", &on).style(ToggleStyle::Checkbox).padding(),
        ))
        .size(220.0, 80.0)
    }

    fn count_ink_pixels(pixels: &[u8], width: usize, height: usize, bg: [u8; 4]) -> usize {
        let mut count = 0_usize;
        for y in 0..height {
            for x in 0..width {
                let offset = (y * width + x) * 4;
                let dr = pixels[offset].abs_diff(bg[0]);
                let dg = pixels[offset + 1].abs_diff(bg[1]);
                let db = pixels[offset + 2].abs_diff(bg[2]);
                if usize::from(dr) + usize::from(dg) + usize::from(db) >= 90 {
                    count += 1;
                }
            }
        }
        count
    }

    fn assert_tabs_png(path: &Path) {
        let (pixels, width, height) = decode_png_rgba(path);
        let bg = [pixels[0], pixels[1], pixels[2], pixels[3]];
        let ink = count_ink_pixels(&pixels, width, height, bg);
        assert!(
            ink > 300,
            "tabs capture must render visible tab bar and selected pane content, got {ink} ink pixels in {width}x{height}"
        );
    }

    fn assert_navigation_png(path: &Path) {
        let (pixels, width, height) = decode_png_rgba(path);
        let bg = [pixels[0], pixels[1], pixels[2], pixels[3]];
        let ink = count_ink_pixels(&pixels, width, height, bg);
        assert!(
            ink > 300,
            "navigation capture must render visible navigation bar and root page content, got {ink} ink pixels in {width}x{height}"
        );
    }

    fn assert_checkbox_toggle_png(path: &Path) {
        let (pixels, width, height) = decode_png_rgba(path);
        // The checkbox sits to the left of the centered "Wi-Fi" label; require
        // a compact, clearly saturated accent-tinted checkmark box (rejecting
        // both an invisible box and UIButtonType::System's oversized legacy
        // selection plate) with a bright interior checkmark.
        let mut accent_px = 0_usize;
        let (mut min_x, mut max_x, mut min_y, mut max_y) =
            (usize::MAX, 0_usize, usize::MAX, 0_usize);
        for y in 0..height {
            for x in 0..(width / 2) {
                let offset = (y * width + x) * 4;
                let [r, g, b, a] = [
                    pixels[offset],
                    pixels[offset + 1],
                    pixels[offset + 2],
                    pixels[offset + 3],
                ];
                if a >= 200 && b >= 140 && b > r.saturating_add(40) && g >= 60 {
                    accent_px += 1;
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(
            accent_px > 200 && accent_px < 2200,
            "checked checkbox toggle must render a compact accent-tinted checkmark box, got {accent_px} accent pixels in {width}x{height}"
        );
        let mut inner_white = 0_usize;
        for y in (min_y + 2)..max_y.saturating_sub(1) {
            for x in (min_x + 2)..max_x.saturating_sub(1) {
                let offset = (y * width + x) * 4;
                let [r, g, b, a] = [
                    pixels[offset],
                    pixels[offset + 1],
                    pixels[offset + 2],
                    pixels[offset + 3],
                ];
                if a >= 200 && r >= 220 && g >= 220 && b >= 220 {
                    inner_white += 1;
                }
            }
        }
        assert!(
            inner_white >= 15,
            "checked checkbox toggle must render a bright checkmark glyph inside the accent box, got {inner_white} white pixels"
        );
    }

    /// Rotates a tile through a one-second linear animation in an Apple
    /// offscreen session and pumps it at fixed instants: the session's virtual
    /// timeline, not the wall clock, decides where Core Animation is. Halfway
    /// the animation is still in flight and the tile stands at 45 degrees;
    /// past the end the session settles at 90. The mount asks for 3x, which
    /// no Mac screen has, and each frame comes back at that scale. Both
    /// frames are written for review.
    #[cfg(all(
        feature = "gpu_surface",
        feature = "offscreen-session",
        target_os = "macos"
    ))]
    fn offscreen_session_rotation_run() -> Result<(), Box<dyn StdError>> {
        use cocoa_ui::appkit::{ActivationPolicy, Application};
        use waterui::reactive::binding;
        use waterui_apple::native_test_support::gpu_surface;
        use waterui_apple::native_test_support::view_renderer::{
            AppleOffscreenRenderer, GpuRuntime,
        };
        use waterui_apple::native_test_support::{block_on_main, install_gpu, window_environment};
        use waterui_backend_core::offscreen::{MountRequest, OffscreenMount, OffscreenSession};
        use waterui_preview_protocol::run::{Alpha, write_png};

        let mtm = mtm();
        gpu_surface::initialize_process();
        let app = Application::shared(mtm);
        if app.activation_policy() != ActivationPolicy::Prohibited {
            assert!(app.set_activation_policy(ActivationPolicy::Prohibited));
        }
        let (mut env, _theme) = window_environment(mtm);
        let runtime = block_on_main(30.0, GpuRuntime::new())
            .map_err(|error| format!("GPU runtime failed: {error:?}"))?;
        install_gpu(&mut env, runtime);

        let angle = binding(Angle::degrees(0.0));
        let tile = {
            let angle = angle.clone();
            move || {
                text("旋转 回転 회전")
                    .padding()
                    .background(Color::srgb(37, 99, 235))
                    .foreground(Color::srgb(255, 255, 255))
                    .rotation(angle.with(Animation::linear(Duration::from_secs(1))))
                    .padding_with(40.0)
            }
        };
        let mut session = AppleOffscreenRenderer::new(mtm).mount(
            tile,
            &env,
            MountRequest::new(waterui::layout::Size::new(320.0, 200.0), 3.0),
        )?;
        let start = Instant::now();
        session.pump_at(start, false);
        assert!(session.is_settled(), "the tile mounts at rest");

        angle.set(Angle::degrees(90.0));
        session.pump_at(start + Duration::from_millis(16), false);
        let halfway = session.pump_at(start + Duration::from_millis(516), true);
        assert!(
            !session.is_settled(),
            "halfway through the second the rotation is still in flight"
        );
        let end = session.pump_at(start + Duration::from_millis(1100), true);
        assert!(
            session.is_settled(),
            "past its second the rotation has ended"
        );

        for (frame, name) in [
            (halfway.frame, "offscreen_session_rotation_halfway"),
            (end.frame, "offscreen_session_rotation_end"),
        ] {
            let (rgba, width, height) = frame
                .ok_or("a capture pump returns its frame")?
                .into_parts();
            assert_eq!(
                (width, height),
                (960, 600),
                "the frame is the 320x200-point mount at the requested 3x, whatever the screen's scale"
            );
            write_png(
                &output_dir().join(format!("{name}.png")),
                width,
                height,
                rgba,
                Alpha::Premultiplied,
            )?;
        }
        Ok(())
    }

    /// Mounts a shape morph that repeats forever, which the canvas renders
    /// itself, and samples it at instants a quarter and three quarters into
    /// its cycle: every pump returns, and each frame shows the morph at the
    /// instant pumped.
    #[cfg(all(
        feature = "gpu_surface",
        feature = "offscreen-session",
        target_os = "macos"
    ))]
    fn offscreen_session_morph_run() -> Result<(), Box<dyn StdError>> {
        use cocoa_ui::appkit::{ActivationPolicy, Application};
        use waterui::animation::Repeat;
        use waterui::shape::{Circle, CornerRadius, RoundedRectangle, ShapeExt};
        use waterui_apple::native_test_support::gpu_surface;
        use waterui_apple::native_test_support::view_renderer::{
            AppleOffscreenRenderer, GpuRuntime,
        };
        use waterui_apple::native_test_support::{block_on_main, install_gpu, window_environment};
        use waterui_backend_core::offscreen::{MountRequest, OffscreenMount, OffscreenSession};
        use waterui_preview_protocol::run::{Alpha, write_png};

        let mtm = mtm();
        gpu_surface::initialize_process();
        let app = Application::shared(mtm);
        if app.activation_policy() != ActivationPolicy::Prohibited {
            assert!(app.set_activation_policy(ActivationPolicy::Prohibited));
        }
        let (mut env, _theme) = window_environment(mtm);
        let runtime = block_on_main(30.0, GpuRuntime::new())
            .map_err(|error| format!("GPU runtime failed: {error:?}"))?;
        install_gpu(&mut env, runtime);

        let morph = || {
            Circle
                .morph_to(
                    RoundedRectangle::new(CornerRadius::fraction(0.22)),
                    Color::srgb_hex("#3B82F6"),
                )
                .animation(
                    Animation::linear(Duration::from_secs(1))
                        .repeat(Repeat::Forever { autoreverse: true }),
                )
                .size(120.0, 120.0)
                .padding_with(40.0)
        };
        let mut session = AppleOffscreenRenderer::new(mtm).mount(
            morph,
            &env,
            MountRequest::new(waterui::layout::Size::new(200.0, 200.0), 2.0),
        )?;
        let start = Instant::now();
        session.pump_at(start, false);
        let early = session.pump_at(start + Duration::from_millis(250), true);
        let late = session.pump_at(start + Duration::from_millis(750), true);
        for (frame, name) in [
            (early.frame, "offscreen_session_morph_early"),
            (late.frame, "offscreen_session_morph_late"),
        ] {
            let (rgba, width, height) = frame
                .ok_or("a capture pump returns its frame")?
                .into_parts();
            write_png(
                &output_dir().join(format!("{name}.png")),
                width,
                height,
                rgba,
                Alpha::Premultiplied,
            )?;
        }
        Ok(())
    }

    #[cfg(all(
        feature = "gpu_surface",
        feature = "offscreen-session",
        target_os = "macos"
    ))]
    fn offscreen_animation_frame_run() -> Result<(), Box<dyn StdError>> {
        use cocoa_ui::appkit::{ActivationPolicy, Application};
        use std::{cell::RefCell, rc::Rc};
        use waterui::{AnimationFrame, ViewExt as _};
        use waterui_apple::native_test_support::gpu_surface;
        use waterui_apple::native_test_support::view_renderer::{
            AppleOffscreenRenderer, GpuRuntime,
        };
        use waterui_apple::native_test_support::{block_on_main, install_gpu, window_environment};
        use waterui_backend_core::offscreen::{MountRequest, OffscreenMount, OffscreenSession};
        use waterui_preview_protocol::run::{Alpha, write_png};

        let mtm = mtm();
        gpu_surface::initialize_process();
        let app = Application::shared(mtm);
        if app.activation_policy() != ActivationPolicy::Prohibited {
            assert!(app.set_activation_policy(ActivationPolicy::Prohibited));
        }
        let (mut env, _theme) = window_environment(mtm);
        let runtime = block_on_main(30.0, GpuRuntime::new())
            .map_err(|error| format!("GPU runtime failed: {error:?}"))?;
        install_gpu(&mut env, runtime);
        let enabled = nami::Binding::bool(true);
        let events = Rc::new(RefCell::new(Vec::<AnimationFrame>::new()));
        let content = {
            let enabled = enabled.clone();
            let events = Rc::clone(&events);
            move || {
                let seen = Rc::clone(&events);
                waterui::prelude::text("Animation clock").on_animation_frame(
                    enabled.clone(),
                    move |frame: AnimationFrame| {
                        seen.borrow_mut().push(frame);
                    },
                )
            }
        };
        let mut session = AppleOffscreenRenderer::new(mtm).mount(
            content,
            &env,
            MountRequest::new(waterui::layout::Size::new(200.0, 100.0), 2.0),
        )?;
        let start = Instant::now();
        session.pump_at(start, false);
        session.pump_at(start + Duration::from_millis(125), false);
        enabled.set(false);
        session.pump_at(start + Duration::from_secs(1), false);
        enabled.set(true);
        let last = session.pump_at(start + Duration::from_secs(2), true);
        let samples = events.borrow();
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[0].delta(), Duration::ZERO);
        assert_eq!(samples[1].delta(), Duration::from_millis(125));
        assert_eq!(samples[2].delta(), Duration::ZERO);
        assert_eq!(
            samples[2]
                .presentation_time()
                .unwrap()
                .duration_since(samples[0].presentation_time().unwrap()),
            Duration::from_secs(2)
        );
        drop(samples);
        drop(session);
        assert_eq!(
            Rc::strong_count(&events),
            1,
            "detaching must release the handler"
        );
        let (rgba, width, height) = last.frame.ok_or("missing frame")?.into_parts();
        write_png(
            &output_dir().join("offscreen_session_animation_frame.png"),
            width,
            height,
            rgba,
            Alpha::Premultiplied,
        )?;
        Ok(())
    }

    /// Mounts a switch in an Apple offscreen session, toggles it through its
    /// accessibility press, and captures the result: the session's semantics
    /// come from `NSAccessibility` and its frame from the capture drive.
    #[cfg(all(
        feature = "gpu_surface",
        feature = "offscreen-session",
        target_os = "macos"
    ))]
    fn offscreen_session_toggle_run() -> Result<(), Box<dyn StdError>> {
        use accesskit::{Action, ActionRequest, Role, Toggled, TreeUpdate};
        use cocoa_ui::appkit::{ActivationPolicy, Application};
        use waterui::reactive::binding;
        use waterui_apple::native_test_support::gpu_surface;
        use waterui_apple::native_test_support::view_renderer::{
            AppleOffscreenRenderer, GpuRuntime,
        };
        use waterui_apple::native_test_support::{block_on_main, install_gpu, window_environment};
        use waterui_backend_core::offscreen::{MountRequest, OffscreenMount, OffscreenSession};
        use waterui_preview_protocol::run::{Alpha, write_png};

        /// The toggle labelled `Wi-Fi` in `update` (a checkbox under `AppKit`'s
        /// automatic style) and its toggle state.
        fn wifi(update: &TreeUpdate) -> Option<(accesskit::NodeId, Option<Toggled>)> {
            update.nodes.iter().find_map(|(id, node)| {
                (matches!(node.role(), Role::Switch | Role::CheckBox)
                    && node.label() == Some("Wi-Fi"))
                .then(|| (*id, node.toggled()))
            })
        }

        let mtm = mtm();
        gpu_surface::initialize_process();
        let app = Application::shared(mtm);
        if app.activation_policy() != ActivationPolicy::Prohibited {
            assert!(app.set_activation_policy(ActivationPolicy::Prohibited));
        }
        let (mut env, _theme) = window_environment(mtm);
        let runtime = block_on_main(30.0, GpuRuntime::new())
            .map_err(|error| format!("GPU runtime failed: {error:?}"))?;
        install_gpu(&mut env, runtime);

        let mut session = AppleOffscreenRenderer::new(mtm).mount(
            || toggle("Wi-Fi", &binding(true)).padding(),
            &env,
            MountRequest::new(waterui::layout::Size::new(240.0, 80.0), 2.0),
        )?;
        let start = Instant::now();
        let first = session.pump_at(start, false);
        let update = first.tree_update.ok_or("the first pump reports a tree")?;
        let (switch, toggled) = wifi(&update).ok_or_else(|| {
            let nodes: Vec<String> = update
                .nodes
                .iter()
                .map(|(_, node)| {
                    format!(
                        "{:?} {:?} {:?}",
                        node.role(),
                        node.class_name(),
                        node.label()
                    )
                })
                .collect();
            format!("the tree exposes the Wi-Fi switch; it holds {nodes:#?}")
        })?;
        assert_eq!(toggled, Some(Toggled::True), "the switch starts on");

        assert!(
            session.perform_accessibility_action(ActionRequest {
                action: Action::Click,
                target_tree: accesskit::TreeId::ROOT,
                target_node: switch,
                data: None,
            }),
            "the switch handles its accessibility press"
        );
        let second = session.pump_at(start + Duration::from_millis(16), true);
        let update = second.tree_update.ok_or("the second pump reports a tree")?;
        assert_eq!(
            wifi(&update).map(|(_, toggled)| toggled),
            Some(Some(Toggled::False)),
            "the press turns the switch off"
        );
        let frame = second.frame.ok_or("a capture pump returns its frame")?;
        let (rgba, width, height) = frame.into_parts();
        write_png(
            &output_dir().join("offscreen_session_toggle.png"),
            width,
            height,
            rgba,
            Alpha::Premultiplied,
        )?;

        assert_visibility_preserved_after_toggle(mtm, &env, Instant::now())?;
        Ok(())
    }

    /// The second mount of `offscreen_session_toggle_run`: a `selected`
    /// container keeps its accessibility subtree and `a11y_id` reaches the
    /// tree's `author_id`; `a11y_hidden` removes and restores it.
    #[cfg(all(
        feature = "gpu_surface",
        feature = "offscreen-session",
        target_os = "macos"
    ))]
    fn assert_visibility_preserved_after_toggle(
        mtm: MainThreadMarker,
        env: &Environment,
        start: Instant,
    ) -> Result<(), Box<dyn StdError>> {
        use accesskit::{Role, TreeUpdate};
        use waterui_apple::native_test_support::view_renderer::AppleOffscreenRenderer;
        use waterui_backend_core::offscreen::{MountRequest, OffscreenMount, OffscreenSession};

        let hidden = binding(false);
        let selected = binding(true);
        let mut session = AppleOffscreenRenderer::new(mtm).mount(
            {
                let hidden = hidden.clone();
                let selected = selected.clone();
                move || {
                    hstack((
                        button("Close")
                            .action(|| {})
                            .width(80.0)
                            .height(26.0)
                            .a11y_id("tab.close"),
                        button("Other").action(|| {}),
                    ))
                    .a11y_id("tab.group")
                    .selected(selected.clone())
                    .a11y_hidden(hidden.clone())
                }
            },
            env,
            MountRequest::new(waterui::layout::Size::new(240.0, 80.0), 2.0),
        )?;
        let close_button = |update: &TreeUpdate| {
            update.nodes.iter().any(|(_, node)| {
                node.role() == Role::Button
                    && node.label() == Some("Close")
                    && node.author_id() == Some("tab.close")
            })
        };
        let has_button = |update: &TreeUpdate| {
            update
                .nodes
                .iter()
                .any(|(_, node)| node.role() == Role::Button)
        };
        let update = session
            .pump_at(start, false)
            .tree_update
            .ok_or("the second mount's first pump reports a tree")?;
        assert!(
            close_button(&update),
            "a sized control keeps its own identifier under selection"
        );
        assert!(
            update.nodes.iter().any(|(_, node)| {
                node.role() == Role::Button
                    && node.label() == Some("Other")
                    && node.author_id() != Some("tab.group")
            }),
            "a stack's identifier never lands on a child"
        );
        hidden.set(true);
        let update = session
            .pump_at(start + Duration::from_millis(16), false)
            .tree_update
            .ok_or("the hidden pump reports a tree")?;
        assert!(!has_button(&update), "a11y_hidden removes the subtree");
        selected.set(false);
        let update = session
            .pump_at(start + Duration::from_millis(32), false)
            .tree_update
            .ok_or("the selection-only pump reports a tree")?;
        assert!(
            !has_button(&update),
            "a selected delivery stays hidden under an explicit a11y_hidden"
        );
        hidden.set(false);
        let update = session
            .pump_at(start + Duration::from_millis(48), false)
            .tree_update
            .ok_or("the restored pump reports a tree")?;
        assert!(
            close_button(&update),
            "unhiding restores the subtree with selection left a property"
        );
        Ok(())
    }

    #[cfg(feature = "gpu_surface")]
    fn offscreen_tabs_nav_checkbox_run() -> Result<(), Box<dyn StdError>> {
        use cocoa_ui::MainThreadMarker;
        #[cfg(target_os = "macos")]
        use cocoa_ui::appkit::{ActivationPolicy, Application};
        #[cfg(catalyst)]
        use cocoa_ui::uikit::catalyst::BackgroundApplication;
        use waterui::layout::Size;
        #[cfg(target_os = "macos")]
        use waterui_apple::native_test_support::gpu_surface;
        #[cfg(catalyst)]
        use waterui_apple::native_test_support::initialize_process;
        use waterui_apple::native_test_support::view_renderer::{
            AppleOffscreenRenderer, GpuRuntime,
        };
        use waterui_apple::native_test_support::{block_on_main, install_gpu, window_environment};
        use waterui_capture::view_renderer::{RenderRequest, ViewRenderer};
        use waterui_preview_protocol::run::{Alpha, write_png};

        let mtm = MainThreadMarker::new().ok_or("must run on main thread")?;
        #[cfg(catalyst)]
        let _bg = {
            initialize_process();
            BackgroundApplication::bring_up(mtm)
        };
        #[cfg(target_os = "macos")]
        {
            gpu_surface::initialize_process();
            let app = Application::shared(mtm);
            if app.activation_policy() != ActivationPolicy::Prohibited {
                assert!(app.set_activation_policy(ActivationPolicy::Prohibited));
            }
        }
        let (mut env, _theme) = window_environment(mtm);
        let runtime = block_on_main(30.0, GpuRuntime::new())
            .map_err(|error| format!("GPU runtime failed: {error:?}"))?;
        install_gpu(&mut env, runtime);
        let renderer = AppleOffscreenRenderer::new(mtm);

        let dir = output_dir();
        let (tabs_png, nav_png, checkbox_png) = (
            dir.join("offscreen_tabs.png"),
            dir.join("offscreen_nav.png"),
            dir.join("offscreen_checkbox.png"),
        );
        let out_marker = dir.join("offscreen_tabs_nav_checkbox.png");

        block_on_main(60.0, async {
            let tabs = renderer
                .render_to_rgba(
                    tabs_view(),
                    &env,
                    RenderRequest::new(Size::new(400.0, 260.0), DEFAULT_CONTENT_DEADLINE),
                )
                .await?;
            let (rgba, w, h) = tabs.into_parts();
            write_png(&tabs_png, w, h, rgba, Alpha::Premultiplied)?;

            let nav = renderer
                .render_to_rgba(
                    navigation_view(),
                    &env,
                    RenderRequest::new(Size::new(400.0, 260.0), DEFAULT_CONTENT_DEADLINE),
                )
                .await?;
            let (rgba, w, h) = nav.into_parts();
            write_png(&nav_png, w, h, rgba, Alpha::Premultiplied)?;

            let cb = renderer
                .render_to_rgba(
                    checkbox_toggle_view(),
                    &env,
                    RenderRequest::new(Size::new(220.0, 80.0), DEFAULT_CONTENT_DEADLINE),
                )
                .await?;
            let (rgba, w, h) = cb.into_parts();
            write_png(&checkbox_png, w, h, rgba.clone(), Alpha::Premultiplied)?;
            write_png(&out_marker, w, h, rgba, Alpha::Premultiplied)?;
            Ok::<_, Box<dyn StdError>>(())
        })?;

        assert_tabs_png(&tabs_png);
        assert_navigation_png(&nav_png);
        assert_checkbox_toggle_png(&checkbox_png);
        assert_background_application();
        Ok(())
    }

    fn hdr_edr_view() -> impl View {
        let hdr_white = Color::srgb(255, 255, 255).with_headroom(1.0);
        let sdr_blue = Color::srgb(13, 38, 115);
        vstack((hdr_white.size(160.0, 60.0), sdr_blue.size(160.0, 60.0)))
            .spacing(0.0)
            .size(160.0, 120.0)
    }

    fn p3_color_matching_view() -> impl View {
        vstack((
            Color::srgb(234, 67, 53).size(120.0, 60.0),
            Color::p3(1.0, 0.0, 0.0).size(120.0, 60.0),
        ))
        .spacing(0.0)
        .size(120.0, 120.0)
    }

    #[cfg(feature = "gpu_surface")]
    fn p3_color_matching_gpu_view() -> impl View {
        use waterui::graphics::ShaderPaintView;

        const SHADER: &str = include_str!("gpu_set.wgsl");
        vstack((
            Color::srgb(234, 67, 53).size(120.0, 40.0),
            Color::p3(1.0, 0.0, 0.0).size(120.0, 40.0),
            ShaderPaintView::new(SHADER)
                .expect("gpu_set.wgsl is valid")
                .size(120.0, 40.0),
        ))
        .spacing(0.0)
        .size(120.0, 120.0)
    }

    fn hdr_p3_color_matching_view() -> impl View {
        vstack((
            Color::srgb(234, 67, 53).size(120.0, 60.0),
            Color::p3(1.0, 0.0, 0.0).size(120.0, 60.0),
            Color::srgb(255, 255, 255)
                .with_headroom(1.0)
                .size(120.0, 60.0),
        ))
        .spacing(0.0)
        .size(120.0, 180.0)
    }

    fn hdr_p3_color_matching_run() -> Result<(), Box<dyn StdError>> {
        let hdr = capture_hdr(
            |env| env,
            || AnyView::new(hdr_p3_color_matching_view()),
            ResourceContext::new(PathBuf::new(), PathBuf::new()),
            waterui::layout::Size::new(120.0, 180.0),
            DEFAULT_PREVIEW_SCALE,
            None,
            DEFAULT_CONTENT_DEADLINE,
        )?;
        let width = hdr.width as usize;
        let height = hdr.height as usize;
        let sample = |x: usize, y: usize| -> [f32; 4] {
            let offset = (y * width + x) * 4;
            [
                hdr.pixels[offset],
                hdr.pixels[offset + 1],
                hdr.pixels[offset + 2],
                hdr.pixels[offset + 3],
            ]
        };
        let cx = width / 2;

        // Band 0: sRGB (234, 67, 53) in linear Display P3 is ~[0.6866, 0.0816, 0.0505, 1.0].
        let srgb_px = sample(cx, height / 6);
        assert!(
            (srgb_px[0] - 0.6866).abs() < 0.015
                && (srgb_px[1] - 0.0816).abs() < 0.015
                && (srgb_px[2] - 0.0505).abs() < 0.015
                && (srgb_px[3] - 1.0).abs() < 0.01,
            "HDR capture must convert sRGB (234, 67, 53) to linear Display P3 ~[0.687, 0.082, 0.051, 1.0], got {srgb_px:?}"
        );

        // Band 1: pure Display P3 red in linear Display P3 is ~[1.0, 0.0, 0.0, 1.0].
        let p3_px = sample(cx, height / 2);
        assert!(
            (p3_px[0] - 1.0).abs() < 0.015
                && p3_px[1].abs() < 0.015
                && p3_px[2].abs() < 0.015
                && (p3_px[3] - 1.0).abs() < 0.01,
            "HDR capture must preserve wide-gamut Display P3 red as linear Display P3 ~[1.0, 0.0, 0.0, 1.0], got {p3_px:?}"
        );

        // Band 2: SDR white with headroom = 1.0 (2^1 = 2.0x SDR white) is ~[2.0, 2.0, 2.0, 1.0].
        let edr_px = sample(cx, (5 * height) / 6);
        assert!(
            (edr_px[0] - 2.0).abs() < 0.05
                && (edr_px[1] - 2.0).abs() < 0.05
                && (edr_px[2] - 2.0).abs() < 0.05
                && (edr_px[3] - 1.0).abs() < 0.01,
            "HDR capture must preserve linear 2.0x EDR headroom ~[2.0, 2.0, 2.0, 1.0], got {edr_px:?}"
        );
        assert_background_application();
        Ok(())
    }

    fn hdr_edr_run() -> Result<(), Box<dyn StdError>> {
        let raster = capture_hdr(
            |env| env,
            || AnyView::new(hdr_edr_view()),
            ResourceContext::new(PathBuf::new(), PathBuf::new()),
            waterui::layout::Size::new(160.0, 120.0),
            DEFAULT_PREVIEW_SCALE,
            None,
            DEFAULT_CONTENT_DEADLINE,
        )?;
        assert!(
            raster.width >= 160 && raster.height >= 120,
            "HDR capture dimensions must be at least 160x120, got {}x{}",
            raster.width,
            raster.height
        );
        assert_eq!(
            raster.pixels.len(),
            raster.width as usize * raster.height as usize * 4
        );
        let max_channel = raster.max_channel();
        let max_headroom = raster.max_edr_headroom();
        tracing::info!(
            max_channel,
            max_headroom,
            width = raster.width,
            height = raster.height,
            "Apple HDR render-server capture stats"
        );
        assert!(
            max_channel > 1.9,
            "ExtendedLinearDisplayP3 HDR capture must preserve unclamped 2.0x EDR highlights, got max_channel={max_channel}"
        );
        assert!(
            max_headroom > 1.9,
            "HDR capture max_edr_headroom must reach ~2.0, got {max_headroom}"
        );
        assert_background_application();
        Ok(())
    }

    #[cfg(feature = "gpu_surface")]
    fn hdr_glass_gpu_run() -> Result<(), Box<dyn StdError>> {
        let hdr_white = Color::srgb(255, 255, 255).with_headroom(1.0);
        let raster = capture_hdr(
            |env| env,
            move || {
                AnyView::new(
                    zstack((liquid_glass_gpu_view(), hdr_white.clone().size(80.0, 40.0)))
                        .size(280.0, 200.0),
                )
            },
            ResourceContext::new(PathBuf::new(), PathBuf::new()),
            waterui::layout::Size::new(280.0, 200.0),
            DEFAULT_PREVIEW_SCALE,
            None,
            DEFAULT_CONTENT_DEADLINE,
        )?;
        let max_channel = raster.max_channel();
        tracing::info!(
            max_channel,
            width = raster.width,
            height = raster.height,
            "Apple HDR GPU+glass capture stats"
        );
        assert!(
            max_channel > 1.9,
            "HDR GPU+glass capture must preserve unclamped 2.0x EDR highlights, got max_channel={max_channel}"
        );
        assert_background_application();
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn main() {
    suite::run();
}

#[cfg(not(target_os = "macos"))]
fn main() {}
