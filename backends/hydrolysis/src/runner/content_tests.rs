//! `HydrolysisOffscreenRenderer` captures await the content a view owes: a
//! loader the test resolves by hand stands in for a `Photo` decode, and the
//! render future runs on the pump-driven executor, driven on its wake edge.

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll, Waker};
use core::time::Duration;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

use waterui::ContentLedger;
use waterui::view_renderer::{RenderError, RenderRequest, RenderResult, ViewRenderer as _};
use waterui_core::{AnyView, Environment, View, layout::Size};

use super::executor::HeadlessMainThreadExecutor;
use crate::renderer::FontFamilyResolution;
use crate::renderer::tests::MinimalTestTheme;
use crate::view_renderer::HydrolysisOffscreenRenderer;

/// How a [`Gate`] resolves.
type Outcome = Result<(), String>;

/// The hand-resolved load: the test opens it, the loader's task wakes.
#[derive(Default)]
struct GateState {
    outcome: Option<Outcome>,
    waker: Option<Waker>,
}

#[derive(Clone, Default)]
struct Gate(Rc<RefCell<GateState>>);

impl Gate {
    fn open(&self, outcome: Outcome) {
        let waker = {
            let mut state = self.0.borrow_mut();
            state.outcome = Some(outcome);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

impl Future for Gate {
    type Output = Outcome;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Outcome> {
        let mut state = self.0.borrow_mut();
        if let Some(outcome) = state.outcome.take() {
            return Poll::Ready(outcome);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

/// Why the fake load failed.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct LoadError(String);

/// A `Photo`-shaped loader: it owes its content from mount and resolves the
/// entry when its gate opens.
struct FakeLoader(Gate);

impl View for FakeLoader {
    fn body(self, env: &Environment) -> impl View {
        let owed = ContentLedger::owe::<Self>(env, "fake://image");
        let gate = self.0;
        executor_core::spawn_local(async move {
            let outcome = gate.await;
            if let Some(owed) = owed {
                match outcome {
                    Ok(()) => owed.fulfil(),
                    Err(message) => owed.fail(LoadError(message)),
                }
            }
        })
        .detach();
        // Nothing to typeset: the capture is about the content the body
        // owes, not what it draws.
    }
}

/// A capture of `FakeLoader` running on the thread's pump-driven executor.
struct Capture {
    executor: HeadlessMainThreadExecutor,
    result: Rc<RefCell<Option<Result<RenderResult, RenderError>>>>,
}

/// The environment a capture mounts under: the assembled runner environment
/// a [`HydrolysisOffscreenRenderer`] runs against — theme tokens, so `text`
/// resolves its `Body` slot, and the shared font collection its text engine
/// shapes from.
fn capture_environment() -> Environment {
    capture_environment_with_fonts(crate::text::fonts::from_parley_context(
        parley::FontContext::new(),
    ))
}

/// [`capture_environment`] with `collection` installed as the shared font
/// collection.
fn capture_environment_with_fonts(collection: waterui_text::FontCollection) -> Environment {
    let mut env = crate::renderer::tests::pumped_test_environment();
    collection.install(&mut env);
    env
}

/// A `FontCollection` carrying exactly the faces `blobs` register: built
/// with system discovery off, so what it holds is what was registered into
/// it and nothing of the host's.
fn isolated_collection(blobs: &[&[u8]]) -> waterui_text::FontCollection {
    let mut font_cx = parley::FontContext {
        collection: parley::fontique::Collection::new(parley::fontique::CollectionOptions {
            system_fonts: false,
            ..parley::fontique::CollectionOptions::default()
        }),
        source_cache: parley::fontique::SourceCache::default(),
    };
    for blob in blobs {
        font_cx.collection.register_fonts(
            parley::fontique::Blob::new(std::sync::Arc::new(blob.to_vec())),
            None,
        );
    }
    crate::text::fonts::from_parley_context(font_cx)
}

impl Capture {
    fn start(view: impl View, content_deadline: Duration) -> Self {
        Self::start_in(
            view,
            content_deadline,
            capture_environment(),
            FontFamilyResolution::Lenient,
        )
    }

    fn start_in(
        view: impl View,
        content_deadline: Duration,
        env: Environment,
        family_resolution: FontFamilyResolution,
    ) -> Self {
        let executor = HeadlessMainThreadExecutor::thread_shared();
        let _ = executor_core::try_init_local_executor(executor.clone());
        let renderer = HydrolysisOffscreenRenderer::on_painter(
            &crate::platform::OffscreenPainter::for_tests(),
            Rc::new(MinimalTestTheme::default()),
            family_resolution,
        );
        let result: Rc<RefCell<Option<Result<RenderResult, RenderError>>>> = Rc::default();
        executor_core::spawn_local({
            let result = Rc::clone(&result);
            async move {
                let capture = renderer
                    .render_to_rgba(
                        view,
                        &env,
                        RenderRequest::new(Size::new(64.0, 32.0), content_deadline),
                    )
                    .await;
                *result.borrow_mut() = Some(capture);
            }
        })
        .detach();
        Self { executor, result }
    }

    fn start_loader(gate: &Gate, content_deadline: Duration) -> Self {
        Self::start(FakeLoader(gate.clone()), content_deadline)
    }

    /// Renders `view` to completion, driving the executor on its wake edges.
    fn render(view: impl View) -> Result<RenderResult, RenderError> {
        Self::start(view, Duration::from_secs(30)).finish()
    }

    /// Runs what is queued; the capture's state after the drain.
    fn drain(&self) -> bool {
        let _ = self.executor.drain();
        self.result.borrow().is_some()
    }

    /// Drives the executor on its wake edge until the capture resolves.
    fn finish(self) -> Result<RenderResult, RenderError> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.drain() {
            assert!(
                self.executor
                    .wait_queued(deadline.saturating_duration_since(Instant::now())),
                "the capture stalled with nothing re-queued on the executor"
            );
        }
        self.result
            .borrow_mut()
            .take()
            .expect("the drained capture stored its result")
    }
}

/// A `text` leaf resolves its `Body` font token out of the environment, so
/// a capture mounted under the assembled runner environment renders it
/// instead of panicking on the missing token (water-rs/waterui#2703).
#[test]
fn a_capture_renders_text_under_the_installed_environment() {
    use waterui::prelude::text;

    let rendered = Capture::render(AnyView::new(text("capture me")))
        .expect("a text leaf captures under the installed environment");
    assert_eq!((rendered.width(), rendered.height()), (64, 32));
}

/// A face registered into the installed collection answers a named family
/// inside a capture exactly as it does in a window: the collection built
/// here carries only the registered Roboto — no system faces — so "Roboto"
/// resolving proves the capture's engine shapes from the environment's
/// collection rather than one it built for itself
/// (water-rs/waterui#1963).
#[test]
fn a_capture_resolves_a_family_the_installed_collection_carries() {
    use waterui::prelude::text;
    use waterui_text::font::Font;

    let roboto = crate::text::fonts::installed_font_bytes("Roboto");
    let env = capture_environment_with_fonts(isolated_collection(&[&roboto]));

    let view = text("probe").font(Font::default().family("Roboto"));
    Capture::start_in(
        AnyView::new(view),
        Duration::from_secs(30),
        env,
        FontFamilyResolution::Strict,
    )
    .finish()
    .expect("a capture resolves a family the installed collection carries");
}

/// The installed collection is authoritative: a family the host's system
/// collection answers but the installed one does not fails strict
/// resolution inside the capture. Only an engine built from the installed
/// collection behaves that way — one shaped against a fresh system context,
/// as the capture's was before water-rs/waterui#1963, resolves the family
/// and renders instead.
#[test]
#[cfg_attr(
    debug_assertions,
    should_panic(
        expected = "is neither installed on this host nor provided by a declared font file"
    )
)]
fn a_capture_shapes_only_against_the_installed_collection() {
    use waterui::prelude::text;
    use waterui_text::font::Font;

    let roboto = crate::text::fonts::installed_font_bytes("Roboto");
    let env = capture_environment_with_fonts(isolated_collection(&[&roboto]));
    // Any family the host resolves besides the one the collection carries:
    // `installed_font_bytes` already guarantees "Roboto" itself installed.
    let host_family = parley::FontContext::new()
        .collection
        .family_names()
        .find(|name| !name.eq_ignore_ascii_case("Roboto"))
        .expect("the probe needs a second host-installed family")
        .to_owned();

    let view = text("probe").font(Font::default().family(host_family));
    // A debug build panics on the uninstalled family. A release build reports
    // it and the shape falls through to the next family, so the capture
    // still renders.
    Capture::start_in(
        AnyView::new(view),
        Duration::from_secs(30),
        env,
        FontFamilyResolution::Strict,
    )
    .finish()
    .expect("a release build shapes the uninstalled family through the next family");
}

#[test]
fn a_capture_awaits_content_a_view_owes() {
    let gate = Gate::default();
    let capture = Capture::start_loader(&gate, Duration::from_secs(30));
    assert!(
        !capture.drain(),
        "the capture must not rasterize while the loader still owes content"
    );
    gate.open(Ok(()));
    let rendered = capture
        .finish()
        .expect("the capture renders once the content lands");
    assert_eq!((rendered.width(), rendered.height()), (64, 32));
}

#[test]
fn a_capture_names_the_view_still_owing_at_the_deadline() {
    let capture = Capture::start_loader(&Gate::default(), Duration::from_millis(50));
    let Err(error) = capture.finish() else {
        panic!("a load that never lands fails the capture");
    };
    assert!(
        matches!(&error, RenderError::ContentPending { outstanding, .. } if outstanding.len() == 1),
        "the deadline reports the owed entry: {error}"
    );
    assert_eq!(
        error.to_string(),
        "FakeLoader (fake://image) still owes content after 50ms"
    );
}

#[test]
fn a_capture_reports_a_failed_load() {
    let gate = Gate::default();
    let capture = Capture::start_loader(&gate, Duration::from_secs(30));
    let _ = capture.drain();
    gate.open(Err("decode failed".into()));
    let Err(error) = capture.finish() else {
        panic!("a failed load fails the capture");
    };
    assert!(
        matches!(
            &error,
            RenderError::ContentFailed {
                view: "FakeLoader",
                ..
            }
        ),
        "the failure names the view: {error}"
    );
    assert_eq!(
        core::error::Error::source(&error).map(ToString::to_string),
        Some("decode failed".into())
    );
}

#[test]
fn a_capture_handle_renders_a_typed_view_through_the_headless_backend() {
    use waterui::{CaptureHandle, ViewExt as _};

    let handle = CaptureHandle::new();
    let gate = Gate::default();
    let env = capture_environment();
    let mut runtime = crate::runner::HeadlessRuntime::new_for_tests(
        env.clone(),
        {
            let handle = handle.clone();
            move || ().capture(&handle)
        },
        64,
        32,
        MinimalTestTheme::default(),
    );
    let _ = runtime.pump_offscreen();
    assert!(handle.is_wired());

    let executor = HeadlessMainThreadExecutor::thread_shared();
    let _ = executor_core::try_init_local_executor(executor.clone());
    let result: Rc<RefCell<Option<Result<RenderResult, RenderError>>>> = Rc::default();
    let loader = FakeLoader(gate.clone());
    let capture_future = handle.render_to_rgba_in(
        loader,
        &env,
        RenderRequest::new(Size::new(48.0, 24.0), Duration::from_secs(30)),
    );
    executor_core::spawn_local({
        let result = Rc::clone(&result);
        async move {
            *result.borrow_mut() = Some(capture_future.await);
        }
    })
    .detach();
    let capture = Capture { executor, result };
    assert!(!capture.drain());
    gate.open(Ok(()));
    let rendered = capture
        .finish()
        .expect("CaptureHandle renders a concrete view through HeadlessRuntime");
    assert_eq!((rendered.width(), rendered.height()), (48, 24));
    // Explicit dynamic callers can still invoke render_to_rgba::<AnyView>.
    let erased = Capture::render(AnyView::new(waterui::prelude::text("erased")))
        .expect("render_to_rgba::<AnyView> continues to work for explicit AnyView callers");
    assert_eq!((erased.width(), erased.height()), (64, 32));
}

#[cfg(waterui_feature = "webview")]
#[test]
fn a_capture_waits_for_a_webview_page_load() {
    use waterui_backend_core::webview::WebViewEvent;

    use crate::widgets::platform::webview::ledger_test_support::{MockController, MockWebViewLeaf};

    let (controller, handle) = MockController::succeeding();
    let capture = Capture::start(
        MockWebViewLeaf {
            url: "https://example.test/ready",
            controller,
        },
        Duration::from_secs(10),
    );
    assert!(
        !capture.drain(),
        "capture must wait while WebView page load is still in flight"
    );
    handle.emit(WebViewEvent::Loaded);
    let rendered = capture
        .finish()
        .expect("capture completes once WebView emits Loaded");
    assert_eq!((rendered.width(), rendered.height()), (64, 32));
}

#[cfg(waterui_feature = "webview")]
#[test]
fn a_capture_handles_synchronous_webview_load_during_open() {
    use waterui_backend_core::webview::WebViewEvent;

    use crate::widgets::platform::webview::ledger_test_support::{
        MockController, MockWebViewHandle, MockWebViewLeaf,
    };

    let handle = MockWebViewHandle::with_on_go_to(|handle, _| {
        handle.emit(WebViewEvent::Loaded);
    });
    let rendered = Capture::start(
        MockWebViewLeaf {
            url: "https://example.test/sync",
            controller: MockController::with_handle(handle),
        },
        Duration::from_secs(10),
    )
    .finish()
    .expect("synchronous Loaded during open_with must settle the owed entry");
    assert_eq!((rendered.width(), rendered.height()), (64, 32));
}

#[cfg(waterui_feature = "webview")]
#[test]
fn a_capture_fails_naming_webview_on_load_error() {
    use waterui_backend_core::webview::{WebViewError, WebViewEvent};
    use waterui_core::Str;

    use crate::widgets::platform::webview::ledger_test_support::{MockController, MockWebViewLeaf};

    let (controller, handle) = MockController::succeeding();
    let capture = Capture::start(
        MockWebViewLeaf {
            url: "https://example.test/broken",
            controller,
        },
        Duration::from_secs(10),
    );
    assert!(!capture.drain());
    handle.emit(WebViewEvent::Error(WebViewError::Network(
        Str::from_static("connection refused"),
    )));
    let Err(error) = capture.finish() else {
        panic!("a WebView load error must fail the capture");
    };
    assert!(
        matches!(
            &error,
            RenderError::ContentFailed {
                view: "WebView",
                detail,
                ..
            } if detail == "https://example.test/broken"
        ),
        "failure must name WebView and the URL detail: {error}"
    );
    assert_eq!(
        core::error::Error::source(&error).map(ToString::to_string),
        Some(String::from("Network error: connection refused"))
    );
}

#[cfg(waterui_feature = "webview")]
#[test]
fn a_capture_fails_at_deadline_naming_webview_when_load_never_arrives() {
    use crate::widgets::platform::webview::ledger_test_support::{MockController, MockWebViewLeaf};

    let (controller, _handle) = MockController::succeeding();
    let capture = Capture::start(
        MockWebViewLeaf {
            url: "https://example.test/stalled",
            controller,
        },
        Duration::from_millis(50),
    );
    let Err(error) = capture.finish() else {
        panic!("a WebView that never emits Loaded must fail at the content deadline");
    };
    assert!(
        matches!(&error, RenderError::ContentPending { outstanding, .. } if outstanding.len() == 1),
        "deadline error must report the pending WebView entry: {error}"
    );
    assert_eq!(
        error.to_string(),
        "WebView (https://example.test/stalled) still owes content after 50ms"
    );
}

#[cfg(all(hydrolysis_gpu_video, hydrolysis_gpu_painter))]
mod video_capture_tests {
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, Waker};
    use std::net::TcpListener;
    use std::time::Duration;

    use nami::Binding;
    use waterui::video::{PlaybackSession, Playlist, Url, VideoPlayer, video};
    use waterui::view_renderer::RenderError;
    use waterui::{ContentLedger, ViewExt as _};
    use waterui_core::{AnyView, Dynamic, Environment};

    use super::{Capture, capture_environment};
    use crate::renderer::tests::MinimalTestTheme;

    fn mp4_box(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
        let size = u32::try_from(8 + body.len()).expect("test MP4 box fits in u32");
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(body);
        out
    }

    fn full_box(kind: [u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
        let mut full = Vec::with_capacity(4 + body.len());
        full.push(version);
        full.extend_from_slice(&flags.to_be_bytes()[1..]);
        full.extend_from_slice(body);
        mp4_box(kind, &full)
    }

    /// Baseline profile (66), `constraint_set0|1` (0xC0), level 1.0 (10),
    /// 1x1 macroblock (16x16), `frame_mbs_only=1`.
    const TEST_H264_SPS: [u8; 6] = [0x67, 0x42, 0xC0, 0x0A, 0xFB, 0x88];
    /// CAVLC, 1 slice group, zero QP offsets.
    const TEST_H264_PPS: [u8; 4] = [0x68, 0xCE, 0x38, 0x80];
    /// Unity 3x3 transformation matrix in ISO BMFF fixed-point representation.
    const UNITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

    fn synthetic_green_avc_sample() -> Vec<u8> {
        // IDR slice header + mb_type=25 (I_PCM) + 2 alignment zero bits.
        const IDR_HEADER: [u8; 5] = [0x65, 0x88, 0x84, 0x08, 0x68];

        let mut idr = Vec::with_capacity(IDR_HEADER.len() + 256 + 64 + 64 + 1);
        idr.extend_from_slice(&IDR_HEADER);
        // Bright green in limited-range YCbCr: Y=149, Cb=43, Cr=21.
        idr.resize(idr.len() + 256, 149);
        idr.resize(idr.len() + 64, 43);
        idr.resize(idr.len() + 64, 21);
        idr.push(0x80); // rbsp_stop_one_bit

        let mut sample = Vec::with_capacity(4 + idr.len());
        sample.extend_from_slice(
            &u32::try_from(idr.len())
                .expect("IDR fits in u32")
                .to_be_bytes(),
        );
        sample.extend_from_slice(&idr);
        sample
    }

    fn synthetic_avc_sample_table(sample_size: u32, sample_offset: u32) -> Vec<u8> {
        let mut config_bytes = Vec::with_capacity(11 + TEST_H264_SPS.len() + TEST_H264_PPS.len());
        config_bytes.push(1); // configurationVersion
        config_bytes.push(TEST_H264_SPS[1]); // AVCProfileIndication
        config_bytes.push(TEST_H264_SPS[2]); // profile_compatibility
        config_bytes.push(TEST_H264_SPS[3]); // AVCLevelIndication
        config_bytes.push(0xFF); // 4-byte NAL length prefix
        config_bytes.push(0xE1); // 1 SPS
        config_bytes.extend_from_slice(
            &u16::try_from(TEST_H264_SPS.len())
                .expect("SPS length fits in u16")
                .to_be_bytes(),
        );
        config_bytes.extend_from_slice(&TEST_H264_SPS);
        config_bytes.push(1); // 1 PPS
        config_bytes.extend_from_slice(
            &u16::try_from(TEST_H264_PPS.len())
                .expect("PPS length fits in u16")
                .to_be_bytes(),
        );
        config_bytes.extend_from_slice(&TEST_H264_PPS);
        let avc_config_box = mp4_box(*b"avcC", &config_bytes);

        let mut visual_entry_bytes = Vec::with_capacity(78 + avc_config_box.len());
        visual_entry_bytes.extend_from_slice(&[0_u8; 6]); // reserved
        visual_entry_bytes.extend_from_slice(&1_u16.to_be_bytes()); // data_reference_index
        visual_entry_bytes.extend_from_slice(&[0_u8; 16]); // pre_defined + reserved
        visual_entry_bytes.extend_from_slice(&16_u16.to_be_bytes()); // width
        visual_entry_bytes.extend_from_slice(&16_u16.to_be_bytes()); // height
        visual_entry_bytes.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // horizresolution 72dpi
        visual_entry_bytes.extend_from_slice(&0x0048_0000_u32.to_be_bytes()); // vertresolution 72dpi
        visual_entry_bytes.extend_from_slice(&0_u32.to_be_bytes()); // reserved
        visual_entry_bytes.extend_from_slice(&1_u16.to_be_bytes()); // frame_count
        visual_entry_bytes.extend_from_slice(&[0_u8; 32]); // compressorname
        visual_entry_bytes.extend_from_slice(&0x0018_u16.to_be_bytes()); // depth 24
        visual_entry_bytes.extend_from_slice(&(-1_i16).to_be_bytes()); // pre_defined -1
        visual_entry_bytes.extend_from_slice(&avc_config_box);
        let visual_entry_box = mp4_box(*b"avc1", &visual_entry_bytes);

        let mut description_bytes = Vec::with_capacity(4 + visual_entry_box.len());
        description_bytes.extend_from_slice(&1_u32.to_be_bytes());
        description_bytes.extend_from_slice(&visual_entry_box);
        let sample_descriptions = full_box(*b"stsd", 0, 0, &description_bytes);

        let time_to_sample = full_box(
            *b"stts",
            0,
            0,
            &[
                0, 0, 0, 1, // entry_count = 1
                0, 0, 0, 1, // sample_count = 1
                0, 0, 0, 1, // sample_delta = 1
            ],
        );
        let sync_samples = full_box(*b"stss", 0, 0, &[0, 0, 0, 1, 0, 0, 0, 1]);
        let sample_to_chunk = full_box(
            *b"stsc",
            0,
            0,
            &[
                0, 0, 0, 1, // entry_count = 1
                0, 0, 0, 1, // first_chunk = 1
                0, 0, 0, 1, // samples_per_chunk = 1
                0, 0, 0, 1, // sample_description_index = 1
            ],
        );
        let mut size_table_bytes = Vec::with_capacity(12);
        size_table_bytes.extend_from_slice(&0_u32.to_be_bytes()); // sample_size = 0 (per-sample table)
        size_table_bytes.extend_from_slice(&1_u32.to_be_bytes()); // sample_count = 1
        size_table_bytes.extend_from_slice(&sample_size.to_be_bytes());
        let sample_sizes = full_box(*b"stsz", 0, 0, &size_table_bytes);

        let mut chunk_offset_bytes = Vec::with_capacity(8);
        chunk_offset_bytes.extend_from_slice(&1_u32.to_be_bytes());
        chunk_offset_bytes.extend_from_slice(&sample_offset.to_be_bytes());
        let chunk_offsets = full_box(*b"stco", 0, 0, &chunk_offset_bytes);

        let mut table_body = Vec::new();
        for atom in [
            &sample_descriptions,
            &time_to_sample,
            &sync_samples,
            &sample_to_chunk,
            &sample_sizes,
            &chunk_offsets,
        ] {
            table_body.extend_from_slice(atom);
        }
        mp4_box(*b"stbl", &table_body)
    }

    /// Synthesizes a 1-frame 16x16 H.264 Baseline `I_PCM` solid-green MP4 at
    /// runtime so video capture tests require no committed binary fixtures or
    /// external encoders.
    fn synthetic_green_mp4() -> Vec<u8> {
        let sample = synthetic_green_avc_sample();

        let mut ftyp_body = Vec::with_capacity(24);
        ftyp_body.extend_from_slice(b"isom");
        ftyp_body.extend_from_slice(&0_u32.to_be_bytes());
        for brand in [b"isom", b"iso2", b"avc1", b"mp41"] {
            ftyp_body.extend_from_slice(brand);
        }
        let ftyp = mp4_box(*b"ftyp", &ftyp_body);
        let sample_offset = u32::try_from(ftyp.len() + 8).expect("sample offset fits in u32");
        let sample_size = u32::try_from(sample.len()).expect("sample size fits in u32");
        let mdat = mp4_box(*b"mdat", &sample);

        let mut movie_header_bytes = Vec::with_capacity(96);
        movie_header_bytes.extend_from_slice(&0_u32.to_be_bytes()); // creation_time
        movie_header_bytes.extend_from_slice(&0_u32.to_be_bytes()); // modification_time
        movie_header_bytes.extend_from_slice(&30_u32.to_be_bytes()); // timescale
        movie_header_bytes.extend_from_slice(&1_u32.to_be_bytes()); // duration
        movie_header_bytes.extend_from_slice(&0x0001_0000_u32.to_be_bytes()); // rate 1.0
        movie_header_bytes.extend_from_slice(&0x0100_u16.to_be_bytes()); // volume 1.0
        movie_header_bytes.extend_from_slice(&[0_u8; 10]); // reserved
        for entry in UNITY_MATRIX {
            movie_header_bytes.extend_from_slice(&entry.to_be_bytes());
        }
        movie_header_bytes.extend_from_slice(&[0_u8; 24]); // pre_defined
        movie_header_bytes.extend_from_slice(&2_u32.to_be_bytes()); // next_track_ID
        let movie_header = full_box(*b"mvhd", 0, 0, &movie_header_bytes);

        let mut track_header_bytes = Vec::with_capacity(80);
        track_header_bytes.extend_from_slice(&0_u32.to_be_bytes()); // creation_time
        track_header_bytes.extend_from_slice(&0_u32.to_be_bytes()); // modification_time
        track_header_bytes.extend_from_slice(&1_u32.to_be_bytes()); // track_ID
        track_header_bytes.extend_from_slice(&0_u32.to_be_bytes()); // reserved
        track_header_bytes.extend_from_slice(&1_u32.to_be_bytes()); // duration
        track_header_bytes.extend_from_slice(&[0_u8; 8]); // reserved
        track_header_bytes.extend_from_slice(&0_u16.to_be_bytes()); // layer
        track_header_bytes.extend_from_slice(&0_u16.to_be_bytes()); // alternate_group
        track_header_bytes.extend_from_slice(&0_u16.to_be_bytes()); // volume
        track_header_bytes.extend_from_slice(&0_u16.to_be_bytes()); // reserved
        for entry in UNITY_MATRIX {
            track_header_bytes.extend_from_slice(&entry.to_be_bytes());
        }
        track_header_bytes.extend_from_slice(&(16_u32 << 16).to_be_bytes()); // width 16.0
        track_header_bytes.extend_from_slice(&(16_u32 << 16).to_be_bytes()); // height 16.0
        let track_header = full_box(*b"tkhd", 0, 3, &track_header_bytes);

        let mut media_header_bytes = Vec::with_capacity(20);
        media_header_bytes.extend_from_slice(&0_u32.to_be_bytes()); // creation_time
        media_header_bytes.extend_from_slice(&0_u32.to_be_bytes()); // modification_time
        media_header_bytes.extend_from_slice(&30_u32.to_be_bytes()); // timescale
        media_header_bytes.extend_from_slice(&1_u32.to_be_bytes()); // duration
        media_header_bytes.extend_from_slice(&0x55C4_u16.to_be_bytes()); // language "und"
        media_header_bytes.extend_from_slice(&0_u16.to_be_bytes()); // pre_defined
        let media_header = full_box(*b"mdhd", 0, 0, &media_header_bytes);

        let mut handler_bytes = Vec::with_capacity(33);
        handler_bytes.extend_from_slice(&0_u32.to_be_bytes()); // pre_defined
        handler_bytes.extend_from_slice(b"vide");
        handler_bytes.extend_from_slice(&[0_u8; 12]); // reserved
        handler_bytes.extend_from_slice(b"VideoHandler\0");
        let handler = full_box(*b"hdlr", 0, 0, &handler_bytes);

        let video_media_header = full_box(*b"vmhd", 0, 1, &[0_u8; 8]);
        let url_entry = full_box(*b"url ", 0, 1, &[]);
        let mut dref_bytes = Vec::with_capacity(4 + url_entry.len());
        dref_bytes.extend_from_slice(&1_u32.to_be_bytes());
        dref_bytes.extend_from_slice(&url_entry);
        let data_info = mp4_box(*b"dinf", &full_box(*b"dref", 0, 0, &dref_bytes));
        let sample_table = synthetic_avc_sample_table(sample_size, sample_offset);

        let mut minf_body = Vec::new();
        for atom in [&video_media_header, &data_info, &sample_table] {
            minf_body.extend_from_slice(atom);
        }
        let media_info = mp4_box(*b"minf", &minf_body);

        let mut mdia_body = Vec::new();
        for atom in [&media_header, &handler, &media_info] {
            mdia_body.extend_from_slice(atom);
        }
        let media = mp4_box(*b"mdia", &mdia_body);

        let mut trak_body = Vec::new();
        trak_body.extend_from_slice(&track_header);
        trak_body.extend_from_slice(&media);
        let track = mp4_box(*b"trak", &trak_body);

        let mut moov_body = Vec::new();
        moov_body.extend_from_slice(&movie_header);
        moov_body.extend_from_slice(&track);
        let moov = mp4_box(*b"moov", &moov_body);

        let mut mp4 = Vec::with_capacity(ftyp.len() + mdat.len() + moov.len());
        mp4.extend_from_slice(&ftyp);
        mp4.extend_from_slice(&mdat);
        mp4.extend_from_slice(&moov);
        mp4
    }

    fn write_green_mp4() -> (tempfile::TempDir, Url) {
        let dir = tempfile::tempdir().expect("create tempdir for video test clip");
        let path = dir.path().join("green.mp4");
        std::fs::write(&path, synthetic_green_mp4()).expect("write synthetic MP4 clip");
        let url = Url::from_file_path_str(path.to_string_lossy().into_owned());
        (dir, url)
    }

    fn has_green_pixel(rgba: &[u8]) -> bool {
        rgba.as_chunks::<4>().0.iter().any(|px| {
            px[3] > 200
                && px[1] > 150
                && px[1] > px[0].saturating_add(50)
                && px[1] > px[2].saturating_add(50)
        })
    }

    #[test]
    fn a_capture_waits_for_a_video_first_frame() {
        let (_dir, url) = write_green_mp4();
        let rendered = Capture::start(video(url).size(64.0, 32.0), Duration::from_secs(15))
            .finish()
            .expect("capture must wait for Video's first decoded frame and rasterize it");
        assert_eq!((rendered.width(), rendered.height()), (64, 32));
        assert!(
            has_green_pixel(rendered.rgba_data()),
            "captured Video frame must contain the decoded green first frame, not an empty slot"
        );
    }

    #[test]
    fn a_capture_waits_for_a_video_player_first_frame() {
        let (_dir, url) = write_green_mp4();
        let view = VideoPlayer::new(PlaybackSession::new(Playlist::single(url)))
            .show_controls(false)
            .size(64.0, 32.0);
        let rendered = Capture::start(view, Duration::from_secs(15))
            .finish()
            .expect("capture must wait for VideoPlayer's first decoded frame and rasterize it");
        assert_eq!((rendered.width(), rendered.height()), (64, 32));
        assert!(
            has_green_pixel(rendered.rgba_data()),
            "captured VideoPlayer frame must contain the decoded green first frame"
        );
    }

    #[test]
    fn a_capture_fails_naming_video_on_source_error() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let missing = dir.path().join("does-not-exist-video.mp4");
        let url = Url::from_file_path_str(missing.to_string_lossy().into_owned());
        let expected_detail = url.as_str().to_owned();

        let Err(error) =
            Capture::start(video(url).size(64.0, 32.0), Duration::from_secs(15)).finish()
        else {
            panic!("a missing Video source must fail the capture");
        };
        assert!(
            matches!(
                &error,
                RenderError::ContentFailed {
                    view: "Video",
                    detail,
                    ..
                } if detail == &expected_detail
            ),
            "failure must name Video and the missing source detail: {error}"
        );
    }

    #[test]
    fn a_capture_fails_naming_video_player_on_source_error() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let missing = dir.path().join("does-not-exist-player.mp4");
        let url = Url::from_file_path_str(missing.to_string_lossy().into_owned());
        let expected_detail = url.as_str().to_owned();

        let view = VideoPlayer::new(PlaybackSession::new(Playlist::single(url)))
            .show_controls(false)
            .size(64.0, 32.0);
        let Err(error) = Capture::start(view, Duration::from_secs(15)).finish() else {
            panic!("a missing VideoPlayer source must fail the capture");
        };
        assert!(
            matches!(
                &error,
                RenderError::ContentFailed {
                    view: "VideoPlayer",
                    detail,
                    ..
                } if detail == &expected_detail
            ),
            "failure must name VideoPlayer and the missing source detail: {error}"
        );
    }

    #[test]
    fn a_capture_fails_at_deadline_naming_video_when_first_frame_stalls() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stalling TCP listener");
        let port = listener.local_addr().expect("listener local addr").port();
        let raw_url = format!("http://127.0.0.1:{port}/stalled.mp4");
        let url: Url = raw_url.parse().expect("stalling URL parses");

        let Err(error) =
            Capture::start(video(url).size(64.0, 32.0), Duration::from_millis(150)).finish()
        else {
            panic!("a stalled Video source must fail at the content deadline");
        };
        assert!(
            matches!(
                &error,
                RenderError::ContentPending { outstanding, .. }
                    if outstanding.len() == 1
                        && outstanding[0].view() == "Video"
                        && outstanding[0].detail() == raw_url.as_str()
            ),
            "deadline error must name Video and the stalled URL: {error}"
        );
        drop(listener);
    }

    #[test]
    fn unmounting_a_video_before_first_frame_releases_its_owed_entry() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stalling TCP listener");
        let port = listener.local_addr().expect("listener local addr").port();
        let url: Url = format!("http://127.0.0.1:{port}/unmounted.mp4")
            .parse()
            .expect("stalling URL parses");

        let ledger = ContentLedger::new();
        let env: Environment = capture_environment().extending(ledger.clone());
        let shown = Binding::bool(true);
        let watched = shown.clone();
        let mut runtime = crate::runner::HeadlessRuntime::new_for_tests(
            env,
            move || {
                let url = url.clone();
                Dynamic::watch(watched.clone(), move |visible: bool| {
                    if visible {
                        AnyView::new(video(url.clone()).size(64.0, 32.0))
                    } else {
                        AnyView::new(())
                    }
                })
            },
            64,
            32,
            MinimalTestTheme::default(),
        );
        let _ = runtime.pump_offscreen();
        assert_eq!(ledger.outstanding().len(), 1);
        assert_eq!(ledger.outstanding()[0].view(), "Video");

        shown.set(false);
        let _ = runtime.pump_offscreen();
        assert_eq!(
            ledger.outstanding(),
            [],
            "unmounting Video before its first frame must release its owed entry"
        );
        let mut settled = pin!(ledger.settled());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(
            matches!(settled.as_mut().poll(&mut cx), Poll::Ready(Ok(()))),
            "releasing on unmount must settle cleanly without failure"
        );
        drop((runtime, listener));
    }
}
