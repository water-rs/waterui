//! [`OffscreenSession`] for Hydrolysis's headless runtimes: [`HeadlessRuntime`]
//! renders every frame, [`SemanticRuntime`] builds semantics only.

use std::time::{Duration, Instant};

use accesskit::ActionRequest;
use waterui_backend_core::input::InputEvent;
use waterui_backend_core::offscreen::{
    Capture, CaptureColor, CapturedFrame, FrameAlpha, HdrFrame, MountRequest, MountedSession,
    OffscreenMount, OffscreenSession, PumpOutcome,
};
use waterui_capture::ContentLedger;
use waterui_capture::RenderResult;
use waterui_capture::content_ledger::ContentError;
use waterui_capture::view_renderer::RenderError;
use waterui_core::Environment;
use waterui_core::handler::{AnyViewBuilder, ViewBuilder};

use crate::view_renderer::HydrolysisOffscreenRenderer;
use crate::{
    FrameProfile, HeadlessColorFormat, HeadlessRuntime, OutputAlpha, RuntimeStyle, SemanticRuntime,
};

/// A session mount found no [`RuntimeStyle`] in its environment.
#[derive(Debug, thiserror::Error)]
#[error(
    "a Hydrolysis offscreen session draws with the environment's `RuntimeStyle`, and this environment carries none: mount from an environment a Hydrolysis runtime resolved, or install one with `env.install(RuntimeStyle::new(style))`"
)]
pub struct MissingRuntimeStyle;

/// The renderer cannot draw on this build or host.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct OffscreenUnavailable(&'static str);

/// A Hydrolysis capture could not read its frame back.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CaptureFailure {
    /// The window's surface failed for good.
    #[error(transparent)]
    Frame(#[from] crate::renderer::FrameError),
    /// The GPU device was lost during the capture; the next pump recreates
    /// it.
    #[error("the GPU device was lost while the frame was captured")]
    DeviceLost,
}

/// A headless runtime [`OffscreenMount::mount`] mounted, with the ledger its
/// views owe content to.
pub struct HydrolysisSession {
    runtime: HeadlessRuntime,
    ledger: ContentLedger,
    color: CaptureColor,
}

impl core::fmt::Debug for HydrolysisSession {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HydrolysisSession")
            .field("color", &self.color)
            .finish_non_exhaustive()
    }
}

impl OffscreenMount for HydrolysisOffscreenRenderer {
    type Session = HydrolysisSession;

    /// Mounts the tree `content` builds under `env` in a headless runtime
    /// shaped by `request`, drawing with the environment's [`RuntimeStyle`].
    ///
    /// # Errors
    /// [`RenderError`] when the renderer cannot draw here, `env` carries no
    /// [`RuntimeStyle`], or the host has no painter.
    fn mount(
        &self,
        content: impl ViewBuilder,
        env: &Environment,
        request: MountRequest,
    ) -> Result<HydrolysisSession, RenderError> {
        let family_resolution = self
            .family_resolution()
            .map_err(|reason| RenderError::Capture(Box::new(OffscreenUnavailable(reason))))?;
        let style = env
            .get::<RuntimeStyle>()
            .map(|installed| std::rc::Rc::clone(installed.style()))
            .ok_or_else(|| RenderError::Capture(Box::new(MissingRuntimeStyle)))?;
        let color_format = match request.color() {
            CaptureColor::SdrSrgb => HeadlessColorFormat::SdrSrgb,
            CaptureColor::SdrDisplayP3 => HeadlessColorFormat::SdrDisplayP3,
            CaptureColor::HdrDisplayP3 => HeadlessColorFormat::HdrLinearDisplayP3,
        };
        let size = request.size();
        let ledger = ContentLedger::new();
        let runtime = HeadlessRuntime::new_erased_with_format(
            env.extending(ledger.clone()),
            AnyViewBuilder::new(content).erase(),
            crate::num_cast::f32_as_u32(size.width.round()),
            crate::num_cast::f32_as_u32(size.height.round()),
            style,
            family_resolution,
            color_format,
        )
        .map_err(|error| RenderError::Capture(Box::new(error)))?;
        Ok(HydrolysisSession {
            runtime: runtime.with_scale_factor(f64::from(request.scale())),
            ledger,
            color: request.color(),
        })
    }
}

impl OffscreenSession for HydrolysisSession {
    type Profile = FrameProfile;

    fn pump_at(&mut self, at: Instant, capture: bool) -> PumpOutcome<FrameProfile> {
        OffscreenSession::pump_at(&mut self.runtime, at, capture)
    }

    fn is_settled(&self) -> bool {
        self.runtime.is_settled()
    }

    fn is_settled_except_perpetual(&self) -> bool {
        self.runtime.is_settled_except_perpetual()
    }

    fn has_pending_semantic_update(&self) -> bool {
        self.runtime.has_pending_semantic_update()
    }

    fn perform_accessibility_action(&mut self, request: ActionRequest) -> bool {
        self.runtime.perform_accessibility_action(request)
    }

    fn push_input_event(&mut self, event: InputEvent) {
        self.runtime.push_input_event(event);
    }

    fn request_redraw(&mut self) {
        self.runtime.request_redraw();
    }

    fn clear_ui_focus(&mut self) -> bool {
        self.runtime.clear_ui_focus()
    }

    fn wait_for_local_work(&self, timeout: Duration) -> bool {
        self.runtime.wait_for_local_work(timeout)
    }
}

/// Whether `ledger` has settled, polled once: the session's pumps drive
/// settling, so the ledger's own wake is not needed.
fn poll_settled(
    ledger: &ContentLedger,
) -> core::task::Poll<Result<(), waterui_capture::content_ledger::ContentFailure>> {
    use core::future::Future as _;
    core::pin::pin!(ledger.settled()).poll(&mut core::task::Context::from_waker(
        core::task::Waker::noop(),
    ))
}

impl MountedSession for HydrolysisSession {
    type Failure = CaptureFailure;

    fn frame_alpha(&self) -> FrameAlpha {
        FrameAlpha::Straight
    }

    /// Pumps at `at` until a pump stops rebuilding, then, while the ledger
    /// reports content owed, blocks on the local executor's wake edge — a
    /// load re-queues its task when it completes — and pumps what arrived.
    /// The instant never moves: a quiescent scene schedules no frame, and
    /// advancing would carry every animation past the phase asked for.
    ///
    /// # Panics
    /// When the tree rebuilds on every pump: a perpetual animation that
    /// never lets it settle.
    fn await_content(&mut self, at: Instant, deadline: Duration) -> Result<(), ContentError> {
        /// Pumps a tree that keeps rebuilding gets: bounds pump work, not
        /// wall-clock time.
        const MAX_PUMPS: usize = 64;

        let until = Instant::now() + deadline;
        let mut pumps = 0usize;
        loop {
            if self.runtime.pump_at(false, at).rebuilt() {
                pumps += 1;
                assert!(
                    pumps < MAX_PUMPS,
                    "the Hydrolysis session never settled after {MAX_PUMPS} pumps"
                );
                continue;
            }
            loop {
                match poll_settled(&self.ledger) {
                    core::task::Poll::Ready(result) => return result.map_err(ContentError::Failed),
                    core::task::Poll::Pending => {}
                }
                let now = Instant::now();
                if now >= until {
                    return Err(ContentError::Pending {
                        outstanding: self.ledger.outstanding(),
                        deadline,
                    });
                }
                let _ = self.runtime.wait_for_local_work(until - now);
                if self.runtime.pump_at(false, at).rebuilt() {
                    break;
                }
            }
        }
    }

    fn capture_at(&mut self, at: Instant) -> Result<Capture, CaptureFailure> {
        let mut result = self.runtime.pump_at(true, at);
        if let Some(failure) = result.take_failure() {
            return Err(failure.into());
        }
        if result.device_lost() {
            return Err(CaptureFailure::DeviceLost);
        }
        let (frame, alpha) = if self.color == CaptureColor::HdrDisplayP3 {
            let (width, height, rgba, headroom, alpha) = result
                .take_hdr_snapshot()
                .expect("a capture pump of an HDR session returns its HDR snapshot")
                .into_parts();
            (
                CapturedFrame::Hdr(HdrFrame::new(width, height, rgba, headroom)),
                alpha,
            )
        } else {
            let (width, height, rgba, alpha) = result
                .take_snapshot()
                .expect("a capture pump returns its snapshot")
                .into_parts();
            (
                CapturedFrame::Sdr(RenderResult::new(rgba, width, height)),
                alpha,
            )
        };
        Ok(Capture {
            frame,
            alpha: match alpha {
                OutputAlpha::Premultiplied => FrameAlpha::Premultiplied,
                OutputAlpha::Opaque | OutputAlpha::Straight => FrameAlpha::Straight,
            },
        })
    }
}

impl OffscreenSession for HeadlessRuntime {
    type Profile = FrameProfile;

    fn pump_at(&mut self, at: Instant, capture: bool) -> PumpOutcome<FrameProfile> {
        let mut result = Self::pump_at(self, capture, at);
        // A window whose surface failed for good never renders again: the
        // driver cannot go on, and the failure names why.
        if let Some(error) = result.take_failure() {
            panic!(
                "hydrolysis offscreen session: the window's surface failed for good: {:#}",
                waterui_core::Error::from(error)
            );
        }
        PumpOutcome {
            rebuilt: result.rebuilt(),
            profile: result.profile(),
            tree_update: result.take_tree_update(),
            content_types: result.take_content_types(),
            frame: result.take_snapshot().map(|snapshot| {
                let (width, height, rgba, _) = snapshot.into_parts();
                RenderResult::new(rgba, width, height)
            }),
            hdr_frame: result.take_hdr_snapshot().map(|snapshot| {
                let (width, height, rgba, headroom, _) = snapshot.into_parts();
                HdrFrame::new(width, height, rgba, headroom)
            }),
            device_lost: result.device_lost(),
            ui_focus: result.ui_focus(),
        }
    }

    fn is_settled(&self) -> bool {
        Self::is_settled(self)
    }

    fn is_settled_except_perpetual(&self) -> bool {
        Self::is_settled_except_perpetual(self)
    }

    fn has_pending_semantic_update(&self) -> bool {
        Self::has_pending_semantic_update(self)
    }

    fn perform_accessibility_action(&mut self, request: ActionRequest) -> bool {
        Self::perform_accessibility_action(self, request)
    }

    fn push_input_event(&mut self, event: InputEvent) {
        Self::push_input_event(self, event);
    }

    fn request_redraw(&mut self) {
        Self::request_redraw(self);
    }

    fn clear_ui_focus(&mut self) -> bool {
        Self::clear_ui_focus(self)
    }

    fn wait_for_local_work(&self, timeout: Duration) -> bool {
        Self::wait_for_local_work(self, timeout)
    }
}

impl OffscreenSession for SemanticRuntime {
    type Profile = FrameProfile;

    fn pump_at(&mut self, at: Instant, _capture: bool) -> PumpOutcome<FrameProfile> {
        let mut result = Self::pump_at(self, at);
        PumpOutcome {
            rebuilt: result.rebuilt(),
            profile: result.profile(),
            tree_update: result.take_tree_update(),
            content_types: result.take_content_types(),
            frame: None,
            hdr_frame: None,
            device_lost: false,
            ui_focus: result.ui_focus(),
        }
    }

    fn is_settled(&self) -> bool {
        Self::is_settled(self)
    }

    fn is_settled_except_perpetual(&self) -> bool {
        Self::is_settled_except_perpetual(self)
    }

    fn has_pending_semantic_update(&self) -> bool {
        Self::has_pending_semantic_update(self)
    }

    fn perform_accessibility_action(&mut self, request: ActionRequest) -> bool {
        Self::perform_accessibility_action(self, request)
    }

    fn push_input_event(&mut self, event: InputEvent) {
        Self::push_input_event(self, event);
    }

    fn request_redraw(&mut self) {
        Self::request_redraw(self);
    }

    fn clear_ui_focus(&mut self) -> bool {
        Self::clear_ui_focus(self)
    }

    fn wait_for_local_work(&self, timeout: Duration) -> bool {
        Self::wait_for_local_work(self, timeout)
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;
    use std::time::Instant;

    use waterui::prelude::text;
    use waterui_backend_core::offscreen::{MountRequest, OffscreenMount as _, OffscreenSession};
    use waterui_capture::view_renderer::RenderError;
    use waterui_core::Environment;
    use waterui_core::layout::Size;

    use super::MissingRuntimeStyle;
    use crate::testing::TestStyle;
    use crate::view_renderer::HydrolysisOffscreenRenderer;
    use crate::{FontFamilyResolution, RuntimeStyle};

    fn renderer() -> HydrolysisOffscreenRenderer {
        HydrolysisOffscreenRenderer::new(Rc::new(TestStyle::new()), FontFamilyResolution::Lenient)
    }

    #[test]
    fn mount_captures_at_the_requested_scale() {
        let mut env = Environment::new();
        env.install(RuntimeStyle::new(TestStyle::new()));
        let mut session = renderer()
            .mount(
                || text("挂载 マウント 마운트"),
                &env,
                MountRequest::new(Size::new(120.0, 40.0), 2.0),
            )
            .expect("a Hydrolysis renderer mounts under an environment carrying a style");
        let frame = OffscreenSession::pump_at(&mut session, Instant::now(), true)
            .frame
            .expect("a capture pump returns its frame");
        assert_eq!(
            (frame.width(), frame.height()),
            (240, 80),
            "the frame is the 120x40-point mount at 2x"
        );
    }

    #[test]
    fn mount_without_a_runtime_style_names_it() {
        let error = renderer()
            .mount(
                || text("挂载 マウント 마운트"),
                &Environment::new(),
                MountRequest::new(Size::new(120.0, 40.0), 2.0),
            )
            .expect_err("a mount needs the environment's style");
        assert!(
            matches!(&error, RenderError::Capture(source) if source.is::<MissingRuntimeStyle>()),
            "the error names the missing style: {error}"
        );
    }
}
