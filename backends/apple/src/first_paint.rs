//! First presentation readiness and startup phase markers for an owning application environment.

use cocoa_ui::PlatformView;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{cell::Cell, rc::Rc};
use waterui_backend_core::Environment;

#[derive(Clone, Debug, Default)]
pub struct FirstPaint(Rc<Cell<bool>>);

impl FirstPaint {
    fn claim(&self) -> bool {
        !self.0.replace(true)
    }
}

/// Lifecycle checkpoints emitted as `waterui_phase_ms.<name>=<ms>` over `os_log`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub enum StartupPhase {
    ProcessToMain = 0,
    RootViewMaterialized = 1,
    FirstLayoutDone = 2,
    GpuParticipantsReady = 3,
    FirstFrameCommitted = 4,
}

impl StartupPhase {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ProcessToMain => "process_to_main",
            Self::RootViewMaterialized => "root_view_materialized",
            Self::FirstLayoutDone => "first_layout_done",
            Self::GpuParticipantsReady => "gpu_participants_ready",
            Self::FirstFrameCommitted => "first_frame_committed",
        }
    }

    fn format_marker(self, elapsed_ms: u128) -> String {
        format!("waterui_phase_ms.{}={elapsed_ms}", self.as_str())
    }
}

static PHASE_EMITTED: [AtomicBool; 5] = [const { AtomicBool::new(false) }; 5];

fn claim_phase(phase: StartupPhase) -> bool {
    !PHASE_EMITTED[phase as usize].swap(true, Ordering::Relaxed)
}

/// Records `phase` once per process using elapsed milliseconds since process start.
pub fn record_phase(phase: StartupPhase) {
    if !claim_phase(phase) {
        return;
    }
    match cocoa_ui::process::time_since_start() {
        Ok(elapsed) => cocoa_ui::log::Log::new("dev.waterui", "Startup")
            .notice(&phase.format_marker(elapsed.as_millis())),
        Err(error) => tracing::warn!(
            "could not measure startup phase `{}`: {error}",
            phase.as_str()
        ),
    }
}

fn emit_first_paint_and_layout_stats() {
    let log = cocoa_ui::log::Log::new("dev.waterui", "Startup");
    match cocoa_ui::process::time_since_start() {
        Ok(elapsed) => {
            let ms = elapsed.as_millis();
            if claim_phase(StartupPhase::FirstFrameCommitted) {
                log.notice(&StartupPhase::FirstFrameCommitted.format_marker(ms));
            }
            log.notice(&format!("waterui_first_paint_ms={ms}"));
        }
        Err(error) => tracing::warn!("could not measure first paint: {error}"),
    }
    let stats = crate::measure_memo::take_startup_layout_stats();
    log.notice(&stats.format_marker());
}

pub fn mark(view: &PlatformView, env: &Environment) {
    let state = env.get::<FirstPaint>().expect(
        "`entry::run` and `runtime_create` install the first-paint state with the environment",
    );
    if !state.claim() {
        return;
    }
    let view = cocoa_ui::view::retain_base(view);
    executor_core::spawn_local(async move {
        cocoa_ui::view::layout_immediately(&view);
        record_phase(StartupPhase::FirstLayoutDone);
        #[cfg(feature = "gpu_surface")]
        crate::components::gpu_surface::wait_for_first_frames(&view).await;
        record_phase(StartupPhase::GpuParticipantsReady);
        cocoa_ui::view::display_immediately(&view);
        cocoa_ui::core_animation::flush_transaction();
        emit_first_paint_and_layout_stats();
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::{FirstPaint, StartupPhase};
    use waterui_backend_core::Environment;

    #[test]
    fn mounts_share_one_runtime_launch_marker() {
        let mut runtime = Environment::new();
        runtime.insert(FirstPaint::default());
        let first_mount = runtime.clone();
        let second_mount = runtime.clone();
        assert!(first_mount.get::<FirstPaint>().unwrap().claim());
        drop(first_mount);
        assert!(!second_mount.get::<FirstPaint>().unwrap().claim());
        assert!(!runtime.get::<FirstPaint>().unwrap().claim());
    }

    #[test]
    fn startup_phase_markers_format_expected_keys() {
        assert_eq!(
            StartupPhase::ProcessToMain.format_marker(12),
            "waterui_phase_ms.process_to_main=12"
        );
        assert_eq!(
            StartupPhase::RootViewMaterialized.format_marker(34),
            "waterui_phase_ms.root_view_materialized=34"
        );
        assert_eq!(
            StartupPhase::FirstLayoutDone.format_marker(56),
            "waterui_phase_ms.first_layout_done=56"
        );
        assert_eq!(
            StartupPhase::GpuParticipantsReady.format_marker(78),
            "waterui_phase_ms.gpu_participants_ready=78"
        );
        assert_eq!(
            StartupPhase::FirstFrameCommitted.format_marker(90),
            "waterui_phase_ms.first_frame_committed=90"
        );
    }
}
