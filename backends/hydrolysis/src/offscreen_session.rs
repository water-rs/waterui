//! [`OffscreenSession`] for Hydrolysis's headless runtimes: [`HeadlessRuntime`]
//! renders every frame, [`SemanticRuntime`] builds semantics only.

use std::time::{Duration, Instant};

use accesskit::ActionRequest;
use waterui_backend_core::input::InputEvent;
use waterui_backend_core::offscreen::{HdrFrame, OffscreenSession, PumpOutcome};
use waterui_capture::RenderResult;

use crate::{FrameProfile, HeadlessRuntime, SemanticRuntime};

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
