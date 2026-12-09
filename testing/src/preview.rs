//! Semantic preview test runner generic over any [`MountedSession`].
//!
//! A backend's `preview::run_session` brings up the platform and mounts the
//! view, then passes the live session to [`drive_semantic`] so `water preview
//! test` runs the same assertions and video recording on every backend.

use std::cell::RefCell;
use std::rc::Rc;

use waterui_backend_core::offscreen::MountedSession;
use waterui_preview_host::{PreviewHostError, png_alpha};
use waterui_preview_protocol::run::{PreviewRunConfig, PreviewRunMode, RawFrameStreamWriter};

use crate::SemanticApp;

/// Runs a `water preview test` semantic session on `session`, optionally
/// recording SDR or HDR video frames to the configured stream.
///
/// # Errors
/// [`PreviewHostError`] when `config` is not a semantic run or video stream
/// creation/finalization fails.
///
/// # Panics
/// Panics if the configured dimensions are non-positive/non-finite, if initial
/// semantic mounting fails, or if writing a recorded video frame fails.
pub fn drive_semantic<S: MountedSession>(
    session: S,
    config: &PreviewRunConfig,
    automation: impl FnOnce(&mut SemanticApp<S>),
) -> Result<(), PreviewHostError<S::Failure>> {
    let PreviewRunMode::Semantic { video } = config.mode() else {
        return Err(PreviewHostError::UnsupportedMode("non-semantic"));
    };
    let alpha = png_alpha(session.frame_alpha());
    let width = dimension_to_u32(config.width());
    let height = dimension_to_u32(config.height());
    let mut app = SemanticApp::from_session(session, (width, height));
    let writer = video
        .as_ref()
        .map(|video| {
            if config.hdr() {
                RawFrameStreamWriter::create_hdr(video.output(), video.fps())
            } else {
                RawFrameStreamWriter::create(video.output(), video.fps())
            }
        })
        .transpose()?;
    let writer_cell = writer.map(|writer| Rc::new(RefCell::new(Some(writer))));
    if let (Some(video), Some(cell)) = (video.as_ref(), writer_cell.as_ref()) {
        let sink_writer = Rc::clone(cell);
        if config.hdr() {
            app.start_hdr_frame_recording(video.fps(), move |snapshot, timestamp| {
                let (frame_w, frame_h, rgba_f32) = snapshot.into_parts();
                if let Some(writer) = sink_writer.borrow_mut().as_mut() {
                    writer
                        .write_hdr_frame_f32(frame_w, frame_h, &rgba_f32, alpha, timestamp)
                        .unwrap_or_else(|error| panic!("preview semantic video: {error}"));
                }
            });
        } else {
            app.start_frame_recording(video.fps(), move |snapshot, timestamp| {
                let (frame_w, frame_h, rgba8) = snapshot.into_parts();
                if let Some(writer) = sink_writer.borrow_mut().as_mut() {
                    writer
                        .write_frame(frame_w, frame_h, rgba8, alpha, timestamp)
                        .unwrap_or_else(|error| panic!("preview semantic video: {error}"));
                }
            });
        }
    }
    automation(&mut app);
    app.finish_frame_recording();
    if let Some(cell) = writer_cell
        && let Some(writer) = cell.borrow_mut().take()
    {
        let _ = writer.finish()?;
    }
    Ok(())
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "preview dimensions are validated positive finite logical points"
)]
fn dimension_to_u32(value: f32) -> u32 {
    assert!(
        value.is_finite() && value > 0.0,
        "preview semantic dimension must be finite and positive"
    );
    value.round() as u32
}
