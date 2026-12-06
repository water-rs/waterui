use std::path::PathBuf;
use std::time::{Duration, Instant};

use accesskit::TreeUpdate as AccessibilityTreeUpdate;
use hydrolysis::{
    AccessibilityContentTypes, FrameProfile, InputEvent, KeyCode, KeyState, Modifiers,
    PointerButton, PointerKind, TouchPhase,
};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, get_current_pid};
use waterui_backend_core::offscreen::OffscreenSession;

use crate::semantics::NodeId;
use crate::snapshot::{HdrSnapshot, Snapshot};

const TEST_POINTER_ID: u64 = 0;

/// Virtual frame step applied per pump.
///
/// The animation clock advances by exactly this much on every pump, so
/// transition sampling is deterministic regardless of how fast the host
/// executes pumps — wall-clock scheduling jitter never leaks into captures.
pub const VIRTUAL_FRAME: Duration = Duration::from_millis(16);

/// What one pump produced: whether it rebuilt, the phase timings, the
/// accessibility tree update plus the content types its nodes declared, the
/// captured snapshot when one was requested, whether the runtime's GPU
/// device was lost during the pump, and the UI focus target when the runtime
/// tracks one.
#[derive(Debug)]
pub struct DriverPumpResult<P = FrameProfile> {
    pub(crate) rebuilt: bool,
    pub(crate) profile: P,
    pub(crate) tree_update: Option<AccessibilityTreeUpdate>,
    pub(crate) content_types: AccessibilityContentTypes,
    pub(crate) snapshot: Option<Snapshot>,
    pub(crate) hdr_snapshot: Option<HdrSnapshot>,
    /// A recoverable loss: the next pump recreates the device, and a device
    /// that keeps dying ends in the terminal failure the driver panics with.
    pub(crate) device_lost: bool,
    pub(crate) ui_focus: Option<NodeId>,
}

/// Pumps `session` once at `at` and converts its frames to the snapshots
/// [`crate::SemanticApp`] records.
pub fn pump<R: OffscreenSession>(
    session: &mut R,
    at: Instant,
    capture_snapshot: bool,
) -> DriverPumpResult<R::Profile> {
    let outcome = session.pump_at(at, capture_snapshot);
    DriverPumpResult {
        rebuilt: outcome.rebuilt,
        profile: outcome.profile,
        tree_update: outcome.tree_update,
        content_types: outcome.content_types,
        snapshot: outcome.frame.map(|frame| {
            let (rgba8, width, height) = frame.into_parts();
            Snapshot::new(width, height, rgba8)
        }),
        hdr_snapshot: outcome.hdr_frame.map(|frame| {
            let (width, height, rgba_f32, headroom) = frame.into_parts();
            HdrSnapshot::with_headroom(width, height, rgba_f32, headroom)
                .expect("an HDR frame's buffer length matches its dimensions")
        }),
        device_lost: outcome.device_lost,
        ui_focus: outcome.ui_focus.map(NodeId::from),
    }
}

/// Timing collected for one complete offscreen Hydrolysis frame.
#[derive(Clone, Copy, Debug, Default)]
#[non_exhaustive]
pub struct FrameTiming<P = FrameProfile> {
    /// Wall-clock duration spent advancing one offscreen Hydrolysis frame.
    total: std::time::Duration,
    /// Whether the frame rebuilt scene/layout state.
    rebuilt: bool,
    /// The backend's phase timings and counters.
    profile: P,
    /// Process CPU / memory sample collected immediately after the frame.
    resources: ResourceSample,
}

impl<P: Copy> FrameTiming<P> {
    /// Creates a `FrameTiming` from its parts.
    #[must_use]
    pub const fn new(
        total: std::time::Duration,
        rebuilt: bool,
        profile: P,
        resources: ResourceSample,
    ) -> Self {
        Self {
            total,
            rebuilt,
            profile,
            resources,
        }
    }

    /// Wall-clock duration spent advancing one offscreen Hydrolysis frame.
    #[must_use]
    pub const fn total(&self) -> std::time::Duration {
        self.total
    }

    /// Whether the frame rebuilt scene/layout state.
    #[must_use]
    pub const fn rebuilt(&self) -> bool {
        self.rebuilt
    }

    /// The backend's phase timings and counters.
    #[must_use]
    pub const fn profile(&self) -> P {
        self.profile
    }

    /// Process CPU / memory sample collected immediately after the frame.
    #[must_use]
    pub const fn resources(&self) -> ResourceSample {
        self.resources
    }
}

/// Host process resource sample captured during a perf run.
#[derive(Clone, Copy, Debug, Default)]
pub struct ResourceSample {
    /// Process CPU usage percentage reported by the operating system.
    pub cpu_percent: f32,
    /// Resident memory in bytes.
    pub memory_bytes: u64,
}

/// Samples process CPU and memory for perf frames.
pub struct ResourceSampler {
    system: Option<System>,
    pid: Option<sysinfo::Pid>,
}

impl ResourceSampler {
    pub const fn new() -> Self {
        Self {
            system: None,
            pid: None,
        }
    }

    pub fn sample(&mut self) -> ResourceSample {
        let pid = *self.pid.get_or_insert_with(|| {
            get_current_pid().expect("waterui-testing perf: failed to resolve current process id")
        });
        let system = self.system.get_or_insert_with(|| {
            let mut system = System::new();
            system.refresh_processes_specifics(
                ProcessesToUpdate::Some(&[pid]),
                true,
                ProcessRefreshKind::nothing().with_cpu().with_memory(),
            );
            system
        });
        system.refresh_processes_specifics(
            ProcessesToUpdate::Some(&[pid]),
            true,
            ProcessRefreshKind::nothing().with_cpu().with_memory(),
        );
        let process = system
            .process(pid)
            .expect("waterui-testing perf: current process disappeared during sampling");
        ResourceSample {
            cpu_percent: process.cpu_usage(),
            memory_bytes: process.memory(),
        }
    }
}

/// A primary contact's down/move/up under `kind`. Touch drags are what a
/// real device's finger produces: the scroll claim (`arm_touch_scroll`),
/// the touch slop and the fling all key on the pointer kind, which
/// `PointerKind::Mouse` never reaches.
pub const fn pointer_move_event(kind: PointerKind, x: f32, y: f32) -> InputEvent {
    InputEvent::PointerMove {
        id: TEST_POINTER_ID,
        kind,
        x,
        y,
    }
}

pub const fn pointer_down_event(kind: PointerKind, x: f32, y: f32) -> InputEvent {
    InputEvent::PointerDown {
        id: TEST_POINTER_ID,
        kind,
        x,
        y,
        button: PointerButton::Primary,
    }
}

pub const fn pointer_up_event(kind: PointerKind, x: f32, y: f32) -> InputEvent {
    InputEvent::PointerUp {
        id: TEST_POINTER_ID,
        kind,
        x,
        y,
        button: PointerButton::Primary,
    }
}

/// Presses and releases the secondary button, which is what opens a context
/// menu.
pub const fn secondary_click_events(x: f32, y: f32) -> [InputEvent; 2] {
    [
        InputEvent::PointerDown {
            id: TEST_POINTER_ID,
            kind: PointerKind::Mouse,
            x,
            y,
            button: PointerButton::Secondary,
        },
        InputEvent::PointerUp {
            id: TEST_POINTER_ID,
            kind: PointerKind::Mouse,
            x,
            y,
            button: PointerButton::Secondary,
        },
    ]
}

pub const fn scroll_event(x: f32, y: f32, dx: f32, dy: f32, is_line_delta: bool) -> InputEvent {
    InputEvent::Scroll {
        x,
        y,
        dx,
        dy,
        is_line_delta,
    }
}

pub const fn text_input_event(text: String) -> InputEvent {
    InputEvent::TextInput { text }
}

pub fn key_press_event(key: KeyCode, modifiers: Modifiers) -> InputEvent {
    key_event(key, modifiers, KeyState::Pressed)
}

pub fn key_release_event(key: KeyCode, modifiers: Modifiers) -> InputEvent {
    key_event(key, modifiers, KeyState::Released)
}

fn key_event(key: KeyCode, modifiers: Modifiers, state: KeyState) -> InputEvent {
    InputEvent::Key {
        logical_key: key.to_w3c_key(),
        // A synthesized keystroke has no physical key behind it.
        physical_code: hydrolysis::keyboard_types::Code::Unidentified,
        repeat: false,
        key,
        state,
        modifiers,
    }
}

/// One file of an OS file drag hovering the window — winit `HoveredFile`,
/// emitted once per path the drag carries.
pub const fn file_hovered_event(path: PathBuf) -> InputEvent {
    InputEvent::FileHovered { path }
}

/// One file of an OS file drag dropped on the window — winit `DroppedFile`,
/// emitted once per path after the `HoveredFile` batch.
pub const fn file_dropped_event(path: PathBuf) -> InputEvent {
    InputEvent::FileDropped { path }
}

/// An OS file drag left the window or ended without a drop — winit
/// `HoveredFileCancelled`.
pub const fn file_hover_cancelled_event() -> InputEvent {
    InputEvent::FileHoverCancelled
}

/// The `Started`/`Moved`/`Ended` sequence one magnification (pinch) gesture
/// dispatches; `factor` is the gesture's cumulative scale.
pub fn magnification_events(x: f32, y: f32, factor: f32) -> [InputEvent; 3] {
    [
        InputEvent::Magnification {
            x,
            y,
            delta: 0.0,
            phase: TouchPhase::Started,
        },
        InputEvent::Magnification {
            x,
            y,
            delta: factor - 1.0,
            phase: TouchPhase::Moved,
        },
        InputEvent::Magnification {
            x,
            y,
            delta: 0.0,
            phase: TouchPhase::Ended,
        },
    ]
}
