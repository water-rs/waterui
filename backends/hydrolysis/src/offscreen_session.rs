//! [`OffscreenSession`] for Hydrolysis's headless runtimes: [`HeadlessRuntime`]
//! renders every frame, [`SemanticRuntime`] builds semantics only.

use std::time::{Duration, Instant};

use accesskit::ActionRequest;
use waterui_backend_core::input::InputEvent;
use waterui_backend_core::offscreen::{
    HdrFrame, MountRequest, OffscreenMount, OffscreenSession, PumpOutcome,
};
use waterui_capture::RenderResult;
use waterui_capture::view_renderer::RenderError;
use waterui_core::Environment;
use waterui_core::handler::{AnyViewBuilder, ViewBuilder};

use crate::view_renderer::HydrolysisOffscreenRenderer;
use crate::{FrameProfile, HeadlessColorFormat, HeadlessRuntime, RuntimeStyle, SemanticRuntime};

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

impl OffscreenMount for HydrolysisOffscreenRenderer {
    type Session = HeadlessRuntime;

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
    ) -> Result<HeadlessRuntime, RenderError> {
        let family_resolution = self
            .family_resolution()
            .map_err(|reason| RenderError::Capture(Box::new(OffscreenUnavailable(reason))))?;
        let style = env
            .get::<RuntimeStyle>()
            .map(|installed| std::rc::Rc::clone(installed.style()))
            .ok_or_else(|| RenderError::Capture(Box::new(MissingRuntimeStyle)))?;
        let color_format = if request.hdr() {
            HeadlessColorFormat::HdrLinearDisplayP3
        } else {
            HeadlessColorFormat::SdrDisplayP3
        };
        let size = request.size();
        let runtime = HeadlessRuntime::new_erased_with_format(
            env.clone(),
            AnyViewBuilder::new(content).erase(),
            crate::num_cast::f32_as_u32(size.width.round()),
            crate::num_cast::f32_as_u32(size.height.round()),
            style,
            family_resolution,
            color_format,
        )
        .map_err(|error| RenderError::Capture(Box::new(error)))?;
        Ok(runtime.with_scale_factor(f64::from(request.scale())))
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
    use waterui_backend_core::offscreen::{
        MountRequest, OffscreenMount as _, OffscreenSession,
    };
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
