//! The preview host `water preview` runs on every backend.
//!
//! A backend's preview binary brings its platform up, mounts the view through
//! its [`OffscreenMount`](waterui_backend_core::offscreen::OffscreenMount)
//! with the request [`mount_request`] derives from the run, and hands the
//! session to [`drive`]. The host does the rest the same way for every
//! backend: it settles the tree and its owed content, replays a scenario's
//! input on the session's virtual timeline, and writes PNG captures and raw
//! video frames.

use std::path::Path;
use std::time::{Duration, Instant};

use waterui_backend_core::Size;
use waterui_backend_core::input::InputEvent;
use waterui_backend_core::offscreen::{
    Capture, CaptureColor, CapturedFrame, FrameAlpha, MountRequest, MountedSession,
};
use waterui_capture::content_ledger::ContentError;
use waterui_preview_protocol::run::{
    Alpha, PngError, PreviewRunConfig, PreviewRunMode, RawFrameError, RawFrameStreamWriter,
    ScenarioEvent, VideoCaptureConfig, plan_scenario_timeline, write_hdr_png, write_png,
};

/// Why a preview run failed.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PreviewHostError<F> {
    /// The run asks for a mode the preview binary does not run.
    #[error("a preview binary does not run {0} runs")]
    UnsupportedMode(&'static str),
    /// A view still owed content when the run's content deadline passed, or
    /// its content failed to load.
    #[error(transparent)]
    Content(#[from] ContentError),
    /// The session could not read its frame back.
    #[error(transparent)]
    Capture(F),
    /// Encoding or writing a capture PNG failed.
    #[error(transparent)]
    Write(#[from] PngError),
    /// Recording raw video frames or planning the scenario timeline failed.
    #[error(transparent)]
    RawFrame(#[from] RawFrameError),
    /// The scenario's capture directory could not be created.
    #[error("failed to create the scenario capture directory `{}`", .path.display())]
    OutputDir {
        /// The directory.
        path: std::path::PathBuf,
        /// Why it could not be created.
        #[source]
        source: std::io::Error,
    },
}

/// The surface a run's session mounts: the run's size and scale, Display P3
/// for a standard run and extended linear Display P3 for an HDR one.
#[must_use]
pub const fn mount_request(config: &PreviewRunConfig) -> MountRequest {
    MountRequest::new(Size::new(config.width(), config.height()), config.scale()).with_color(
        if config.hdr() {
            CaptureColor::HdrDisplayP3
        } else {
            CaptureColor::SdrDisplayP3
        },
    )
}

/// Runs `mode` on `session`, waiting up to `content_deadline` for owed
/// content before every capture.
///
/// # Errors
/// [`PreviewHostError`] when the mode is unsupported, content is still owed
/// at the deadline or fails to load, a capture fails, or an output cannot be
/// written.
pub fn drive<S: MountedSession>(
    session: &mut S,
    mode: &PreviewRunMode,
    content_deadline: Duration,
) -> Result<(), PreviewHostError<S::Failure>> {
    match mode {
        PreviewRunMode::Image { output } => write_image(session, output, content_deadline),
        PreviewRunMode::Scenario {
            output_dir,
            captures_ms,
            events,
            video,
        } => render_scenario(
            session,
            &Scenario {
                content_deadline,
                output_dir: output_dir.as_deref(),
                captures_ms,
                events,
                video: video.as_ref(),
            },
        ),
        PreviewRunMode::Semantic { .. } => Err(PreviewHostError::UnsupportedMode("semantic")),
    }
}

/// Settles the tree and writes its frame to `output`.
fn write_image<S: MountedSession>(
    session: &mut S,
    output: &Path,
    content_deadline: Duration,
) -> Result<(), PreviewHostError<S::Failure>> {
    let started = Instant::now();
    let at = Instant::now();
    session.await_content(at, content_deadline)?;
    let capture = session.capture_at(at).map_err(PreviewHostError::Capture)?;
    tracing::info!(
        phase = "render",
        elapsed_ms = started.elapsed().as_millis(),
        "preview phase"
    );
    let encode_started = Instant::now();
    write_capture_png(capture, output)?;
    tracing::info!(
        phase = "encode",
        elapsed_ms = encode_started.elapsed().as_millis(),
        "preview phase"
    );
    Ok(())
}

/// A scenario run's input replay and outputs.
struct Scenario<'a> {
    content_deadline: Duration,
    output_dir: Option<&'a Path>,
    captures_ms: &'a [u64],
    events: &'a [ScenarioEvent],
    video: Option<&'a VideoCaptureConfig>,
}

/// Replays the scenario's input on the session's timeline and writes a
/// capture at every sample instant.
fn render_scenario<S: MountedSession>(
    session: &mut S,
    scenario: &Scenario<'_>,
) -> Result<(), PreviewHostError<S::Failure>> {
    let samples = plan_scenario_timeline(scenario.captures_ms, scenario.video, scenario.events)?;
    if let Some(output_dir) = scenario.output_dir
        && !scenario.captures_ms.is_empty()
    {
        std::fs::create_dir_all(output_dir).map_err(|source| PreviewHostError::OutputDir {
            path: output_dir.to_path_buf(),
            source,
        })?;
    }
    let mut video_writer = None;
    let start = Instant::now();
    let _ = session.pump_at(start, false);
    let mut events = scenario.events.iter().copied().peekable();
    for sample in samples {
        while let Some(event) =
            events.next_if(|event| Duration::from_millis(event.at_ms()) <= sample.offset())
        {
            session.push_input_event(InputEvent::from(event));
            let _ = session.pump_at(start + Duration::from_millis(event.at_ms()), false);
        }
        let at = start + sample.offset();
        session.await_content(at, scenario.content_deadline)?;
        let capture = session.capture_at(at).map_err(PreviewHostError::Capture)?;
        if sample.record_video()
            && let Some(video) = scenario.video
        {
            if video_writer.is_none() {
                video_writer = Some(match &capture.frame {
                    CapturedFrame::Hdr(_) => {
                        RawFrameStreamWriter::create_hdr(video.output(), video.fps())?
                    }
                    CapturedFrame::Sdr(_) => {
                        RawFrameStreamWriter::create(video.output(), video.fps())?
                    }
                });
            }
            if let Some(writer) = video_writer.as_mut() {
                write_video_frame(writer, &capture, sample.offset())?;
            }
        }
        if let (Some(capture_ms), Some(output_dir)) = (sample.png_capture_ms(), scenario.output_dir)
        {
            write_capture_png(
                capture,
                &output_dir.join(format!("frame-{capture_ms:04}ms.png")),
            )?;
        }
    }
    if let Some(writer) = video_writer {
        let _ = writer.finish()?;
    }
    Ok(())
}

/// The PNG alpha convention of a captured frame.
#[must_use]
pub const fn png_alpha(alpha: FrameAlpha) -> Alpha {
    match alpha {
        FrameAlpha::Premultiplied => Alpha::Premultiplied,
        FrameAlpha::Straight => Alpha::Straight,
    }
}

/// Encodes `capture` to `path`: 8-bit for a standard frame, 16-bit float for
/// an HDR one.
fn write_capture_png(capture: Capture, path: &Path) -> Result<(), PngError> {
    let alpha = png_alpha(capture.alpha);
    match capture.frame {
        CapturedFrame::Sdr(frame) => {
            let (rgba, width, height) = frame.into_parts();
            write_png(path, width, height, rgba, alpha)
        }
        CapturedFrame::Hdr(frame) => {
            let (width, height, rgba, _headroom) = frame.into_parts();
            write_hdr_png(path, width, height, rgba, alpha)
        }
    }
}

/// Appends `capture` to the raw video stream at `offset`.
fn write_video_frame(
    writer: &mut RawFrameStreamWriter,
    capture: &Capture,
    offset: Duration,
) -> Result<(), RawFrameError> {
    let alpha = png_alpha(capture.alpha);
    match &capture.frame {
        CapturedFrame::Sdr(frame) => writer.write_frame(
            frame.width(),
            frame.height(),
            frame.rgba_data().to_vec(),
            alpha,
            offset,
        ),
        CapturedFrame::Hdr(frame) => {
            writer.write_hdr_frame_f32(frame.width(), frame.height(), frame.rgba(), alpha, offset)
        }
    }
}
