use core::{
    any::type_name,
    fmt,
    future::Future,
    num::NonZeroU32,
    pin::Pin,
    task::{Context, Poll},
};
use std::{
    backtrace::Backtrace,
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

#[cfg(all(feature = "cpu-time", any(unix, windows)))]
use cpu_time::ThreadTime;
use executor_core::LocalExecutor;

use crate::time::Instant;

/// The refresh rate a monitored executor derives its frame budget from.
///
/// It is supplied by the host that owns the main loop and the displays — the
/// same host that supplies the [`LocalExecutor`] itself. The executor never
/// queries a display: a headless or test host has none to query, and a
/// display-server connection opened from an arbitrary thread is exactly the
/// kind of process-global side effect an executor constructor must not have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RefreshRate {
    millihertz: NonZeroU32,
}

impl RefreshRate {
    /// The rate for a host that drives no display — a test pump, a headless
    /// runner, a preview session. Frames there are paced by the host, not by a
    /// panel, so the budget is the conventional 60 Hz.
    pub const HEADLESS: Self = Self::from_hz(NonZeroU32::new(60).expect("60 is not zero"));

    /// A rate in millihertz, the unit windowing systems report
    /// (`winit::monitor::MonitorHandle::refresh_rate_millihertz`).
    #[must_use]
    pub const fn from_millihertz(millihertz: NonZeroU32) -> Self {
        Self { millihertz }
    }

    /// A whole-hertz rate.
    ///
    /// A rate too large to express in millihertz as a `u32` (above about
    /// 4.29 MHz) saturates at the largest rate that fits.
    #[must_use]
    pub const fn from_hz(hz: NonZeroU32) -> Self {
        Self {
            millihertz: hz.saturating_mul(NonZeroU32::MIN.saturating_add(999)),
        }
    }

    /// The rate in hertz.
    #[must_use]
    pub fn hz(self) -> f64 {
        f64::from(self.millihertz.get()) / 1000.0
    }

    /// The time one frame may take at this rate.
    #[must_use]
    pub fn frame_budget(self) -> Duration {
        Duration::from_secs_f64(1000.0 / f64::from(self.millihertz.get()))
    }
}

#[cfg(all(feature = "cpu-time", any(unix, windows)))]
type CpuClockSample = ThreadTime;

/// Stands in for `ThreadTime` on targets with no per-thread CPU clock or when
/// `cpu-time` is disabled, so the sample a poll carries is a named "no CPU
/// clock" type rather than a bare `()`.
#[cfg(not(all(feature = "cpu-time", any(unix, windows))))]
#[derive(Debug, Clone, Copy)]
struct NoCpuClock;

#[cfg(not(all(feature = "cpu-time", any(unix, windows))))]
type CpuClockSample = NoCpuClock;

#[cfg(all(feature = "cpu-time", any(unix, windows)))]
fn cpu_clock_now() -> CpuClockSample {
    ThreadTime::now()
}

#[cfg(not(all(feature = "cpu-time", any(unix, windows))))]
const fn cpu_clock_now() -> CpuClockSample {
    NoCpuClock
}

#[cfg(all(feature = "cpu-time", any(unix, windows)))]
fn cpu_clock_elapsed(start: CpuClockSample) -> Duration {
    start.elapsed()
}

#[cfg(not(all(feature = "cpu-time", any(unix, windows))))]
const fn cpu_clock_elapsed(_start: CpuClockSample) -> Duration {
    Duration::ZERO
}

/// Configuration for main-thread stall detection.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct MainThreadStallProbeConfig {
    /// Emit `info` once this ratio of frame budget is reached.
    info_ratio: f64,
    /// Emit `warn` once this ratio of frame budget is reached.
    warn_ratio: f64,
    /// Per-task cool-down for `info` logs.
    info_cooldown: Duration,
    /// Per-task cool-down for `warn` logs.
    warn_cooldown: Duration,
}

impl MainThreadStallProbeConfig {
    /// Emit `info` once this ratio of frame budget is reached.
    #[must_use]
    pub const fn info_ratio(&self) -> f64 {
        self.info_ratio
    }

    /// Emit `warn` once this ratio of frame budget is reached.
    #[must_use]
    pub const fn warn_ratio(&self) -> f64 {
        self.warn_ratio
    }

    /// Per-task cool-down for `info` logs.
    #[must_use]
    pub const fn info_cooldown(&self) -> Duration {
        self.info_cooldown
    }

    /// Per-task cool-down for `warn` logs.
    #[must_use]
    pub const fn warn_cooldown(&self) -> Duration {
        self.warn_cooldown
    }
}

impl Default for MainThreadStallProbeConfig {
    fn default() -> Self {
        Self {
            info_ratio: 0.60,
            warn_ratio: 0.90,
            info_cooldown: Duration::from_secs(2),
            warn_cooldown: Duration::from_secs(1),
        }
    }
}

/// Per-poll runtime sample captured from a local task on the main thread.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct TaskPollSample {
    /// Type name of the spawned future.
    task_type: &'static str,
    /// Whether this poll finished the future.
    poll_ready: bool,
    /// Wall-clock duration spent in this poll.
    wall: Duration,
    /// CPU time consumed by this thread during this poll.
    cpu: Duration,
    /// Frame budget used for thresholding.
    frame_budget: Duration,
    /// Refresh rate used to derive frame budget.
    refresh_hz: f64,
}

impl TaskPollSample {
    /// Creates a `TaskPollSample` from its parts.
    #[must_use]
    pub const fn new(
        task_type: &'static str,
        poll_ready: bool,
        wall: Duration,
        cpu: Duration,
        frame_budget: Duration,
        refresh_hz: f64,
    ) -> Self {
        Self {
            task_type,
            poll_ready,
            wall,
            cpu,
            frame_budget,
            refresh_hz,
        }
    }

    /// Type name of the spawned future.
    #[must_use]
    pub const fn task_type(&self) -> &'static str {
        self.task_type
    }

    /// Whether this poll finished the future.
    #[must_use]
    pub const fn poll_ready(&self) -> bool {
        self.poll_ready
    }

    /// Wall-clock duration spent in this poll.
    #[must_use]
    pub const fn wall(&self) -> Duration {
        self.wall
    }

    /// CPU time consumed by this thread during this poll.
    #[must_use]
    pub const fn cpu(&self) -> Duration {
        self.cpu
    }

    /// Frame budget used for thresholding.
    #[must_use]
    pub const fn frame_budget(&self) -> Duration {
        self.frame_budget
    }

    /// Refresh rate used to derive frame budget.
    #[must_use]
    pub const fn refresh_hz(&self) -> f64 {
        self.refresh_hz
    }
}

/// Extension point for runtime diagnostics based on per-poll samples.
pub trait RuntimeProbe: Send + Sync + 'static {
    /// Consumes one per-poll sample.
    fn on_poll_sample(&self, sample: &TaskPollSample);
}

#[cfg(all(feature = "inspector", not(target_arch = "wasm32")))]
impl RuntimeProbe for waterui_inspector_runtime::TaskProbe {
    fn on_poll_sample(&self, sample: &TaskPollSample) {
        self.record_poll(
            sample.task_type(),
            sample.poll_ready(),
            sample.wall(),
            sample.cpu(),
            sample.frame_budget(),
            sample.refresh_hz(),
        );
    }
}

/// A local executor wrapper that instruments per-poll main-thread occupancy.
///
/// The wrapper measures each `poll()` slice of spawned futures and emits
/// `tracing` logs when wall time approaches/exceeds frame budget.
pub struct MonitoredLocalExecutor<E> {
    inner: E,
    state: Arc<MonitorState>,
}

impl<E> fmt::Debug for MonitoredLocalExecutor<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MonitoredLocalExecutor")
            .finish_non_exhaustive()
    }
}

impl<E> MonitoredLocalExecutor<E>
where
    E: LocalExecutor,
{
    /// Creates a monitored executor with default thresholds, budgeting each
    /// frame for the host-supplied `refresh` rate.
    #[must_use]
    pub fn new(inner: E, refresh: RefreshRate) -> Self {
        Self::with_config(inner, refresh, MainThreadStallProbeConfig::default())
    }

    /// Creates a monitored executor with custom thresholds.
    #[must_use]
    pub fn with_config(inner: E, refresh: RefreshRate, config: MainThreadStallProbeConfig) -> Self {
        Self::with_config_and_probes(inner, refresh, config, [])
    }

    /// Creates a monitored executor with custom thresholds and additional
    /// explicitly owned runtime probes.
    #[must_use]
    pub fn with_config_and_probes(
        inner: E,
        refresh: RefreshRate,
        config: MainThreadStallProbeConfig,
        probes: impl IntoIterator<Item = Arc<dyn RuntimeProbe>>,
    ) -> Self {
        let probes =
            core::iter::once(Arc::new(MainThreadStallProbe::new(config)) as Arc<dyn RuntimeProbe>)
                .chain(probes)
                .collect();

        Self {
            inner,
            state: Arc::new(MonitorState {
                refresh_hz: refresh.hz(),
                frame_budget: refresh.frame_budget(),
                probes,
            }),
        }
    }
}

impl<E> LocalExecutor for MonitoredLocalExecutor<E>
where
    E: LocalExecutor,
{
    type Task<T: 'static> = E::Task<T>;

    fn spawn_local<Fut>(&self, fut: Fut) -> Self::Task<Fut::Output>
    where
        Fut: Future + 'static,
    {
        let guarded = GuardedFuture {
            inner: fut,
            task_type: type_name::<Fut>(),
            state: Arc::clone(&self.state),
        };
        self.inner.spawn_local(guarded)
    }
}

/// Wraps a local executor with main-thread stall instrumentation, budgeting
/// each frame for the host-supplied `refresh` rate.
#[must_use]
pub fn monitored_local_executor<E>(inner: E, refresh: RefreshRate) -> MonitoredLocalExecutor<E>
where
    E: LocalExecutor,
{
    MonitoredLocalExecutor::new(inner, refresh)
}

/// Wraps a local executor with custom main-thread stall settings.
#[must_use]
pub fn monitored_local_executor_with_config<E>(
    inner: E,
    refresh: RefreshRate,
    config: MainThreadStallProbeConfig,
) -> MonitoredLocalExecutor<E>
where
    E: LocalExecutor,
{
    MonitoredLocalExecutor::with_config(inner, refresh, config)
}

/// Wraps a local executor with explicitly owned runtime probes.
#[must_use]
pub fn monitored_local_executor_with_probes<E>(
    inner: E,
    refresh: RefreshRate,
    probes: impl IntoIterator<Item = Arc<dyn RuntimeProbe>>,
) -> MonitoredLocalExecutor<E>
where
    E: LocalExecutor,
{
    MonitoredLocalExecutor::with_config_and_probes(
        inner,
        refresh,
        MainThreadStallProbeConfig::default(),
        probes,
    )
}

struct GuardedFuture<F> {
    inner: F,
    task_type: &'static str,
    state: Arc<MonitorState>,
}

impl<F> Future for GuardedFuture<F>
where
    F: Future,
{
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        // SAFETY: We never move `inner` after pinning `Self`.
        let this = unsafe { self.get_unchecked_mut() };
        let wall_start = Instant::now();
        let cpu_start = cpu_clock_now();

        // SAFETY: `inner` is pinned together with `Self`.
        let poll_result = unsafe { Pin::new_unchecked(&mut this.inner) }.poll(cx);

        let sample = TaskPollSample {
            task_type: this.task_type,
            poll_ready: poll_result.is_ready(),
            wall: wall_start.elapsed(),
            cpu: cpu_clock_elapsed(cpu_start),
            frame_budget: this.state.frame_budget,
            refresh_hz: this.state.refresh_hz,
        };
        for probe in &this.state.probes {
            probe.on_poll_sample(&sample);
        }

        poll_result
    }
}

struct MonitorState {
    refresh_hz: f64,
    frame_budget: Duration,
    probes: Vec<Arc<dyn RuntimeProbe>>,
}

#[derive(Debug)]
struct MainThreadStallProbe {
    config: MainThreadStallProbeConfig,
    last_emitted: Mutex<HashMap<RateLimitKey, Instant>>,
}

impl MainThreadStallProbe {
    fn new(config: MainThreadStallProbeConfig) -> Self {
        Self {
            config,
            last_emitted: Mutex::new(HashMap::new()),
        }
    }

    fn on_main_thread_poll(&self, sample: &TaskPollSample) {
        let frame_budget_secs = sample.frame_budget.as_secs_f64();
        if frame_budget_secs <= 0.0 {
            return;
        }

        let usage_ratio = sample.wall.as_secs_f64() / frame_budget_secs;
        let level = classify_level(usage_ratio, &self.config);
        let Some(level) = level else {
            return;
        };

        if !self.should_emit(sample.task_type, level) {
            return;
        }

        let wall_us = sample.wall.as_micros();
        let cpu_us = sample.cpu.as_micros();
        let budget_us = sample.frame_budget.as_micros();
        let overrun_us = sample.wall.saturating_sub(sample.frame_budget).as_micros();
        let usage_pct = usage_ratio * 100.0;

        match level {
            LogLevel::Info => {
                tracing::info!(
                    target: "waterui::runtime_guard",
                    task_type = sample.task_type,
                    poll_ready = sample.poll_ready,
                    wall_us,
                    cpu_us,
                    budget_us,
                    overrun_us,
                    usage_pct,
                    refresh_hz = sample.refresh_hz,
                    "Main-thread task poll is approaching frame budget"
                );
            }
            LogLevel::Warn => {
                let backtrace = Backtrace::force_capture();
                tracing::warn!(
                    target: "waterui::runtime_guard",
                    task_type = sample.task_type,
                    poll_ready = sample.poll_ready,
                    wall_us,
                    cpu_us,
                    budget_us,
                    overrun_us,
                    usage_pct,
                    refresh_hz = sample.refresh_hz,
                    backtrace = %backtrace,
                    "Main-thread task poll reached frame-budget warning threshold"
                );
            }
        }
    }

    fn should_emit(&self, task_type: &'static str, level: LogLevel) -> bool {
        let cooldown = match level {
            LogLevel::Info => self.config.info_cooldown,
            LogLevel::Warn => self.config.warn_cooldown,
        };
        let now = Instant::now();
        let key = RateLimitKey { task_type, level };

        let mut last_emitted = match self.last_emitted.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let stale_after = self
            .config
            .info_cooldown
            .max(self.config.warn_cooldown)
            .saturating_mul(4);
        last_emitted.retain(|_, previous| now.duration_since(*previous) <= stale_after);

        if let Some(previous) = last_emitted.get(&key)
            && now.duration_since(*previous) < cooldown
        {
            return false;
        }

        last_emitted.insert(key, now);
        true
    }
}

impl RuntimeProbe for MainThreadStallProbe {
    fn on_poll_sample(&self, sample: &TaskPollSample) {
        self.on_main_thread_poll(sample);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RateLimitKey {
    task_type: &'static str,
    level: LogLevel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LogLevel {
    Info,
    Warn,
}

fn classify_level(usage_ratio: f64, config: &MainThreadStallProbeConfig) -> Option<LogLevel> {
    if usage_ratio >= config.warn_ratio {
        Some(LogLevel::Warn)
    } else if usage_ratio >= config.info_ratio {
        Some(LogLevel::Info)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use executor_core::LocalExecutor;

    use super::{LogLevel, MainThreadStallProbeConfig, RefreshRate, classify_level};
    use super::{RuntimeProbe, TaskPollSample};

    #[test]
    fn a_rate_beyond_u32_millihertz_saturates() {
        let rate = RefreshRate::from_hz(core::num::NonZeroU32::MAX);
        assert_eq!(
            rate,
            RefreshRate::from_millihertz(core::num::NonZeroU32::MAX)
        );
        assert!((RefreshRate::from_hz(core::num::NonZeroU32::MIN).hz() - 1.0).abs() < 1e-9);
    }

    #[derive(Debug, Clone, Copy)]
    struct PollOnceExecutor;

    #[derive(Debug)]
    struct ImmediateTask<T>(Option<T>);

    impl<T> core::future::Future for ImmediateTask<T> {
        type Output = T;

        fn poll(
            self: core::pin::Pin<&mut Self>,
            _cx: &mut core::task::Context<'_>,
        ) -> core::task::Poll<Self::Output> {
            // SAFETY: ImmediateTask does not move its inner value after pinning.
            let this = unsafe { self.get_unchecked_mut() };
            core::task::Poll::Ready(
                this.0
                    .take()
                    .expect("ImmediateTask polled after completion"),
            )
        }
    }

    impl<T: 'static> executor_core::Task<T> for ImmediateTask<T> {
        fn poll_result(
            self: core::pin::Pin<&mut Self>,
            _cx: &mut core::task::Context<'_>,
        ) -> core::task::Poll<Result<T, Box<dyn core::any::Any + Send>>> {
            // SAFETY: ImmediateTask does not move its inner value after pinning.
            let this = unsafe { self.get_unchecked_mut() };
            core::task::Poll::Ready(Ok(this
                .0
                .take()
                .expect("ImmediateTask polled after completion")))
        }
    }

    impl LocalExecutor for PollOnceExecutor {
        type Task<T: 'static> = ImmediateTask<T>;

        fn spawn_local<Fut>(&self, fut: Fut) -> Self::Task<Fut::Output>
        where
            Fut: core::future::Future + 'static,
        {
            let waker = core::task::Waker::noop();
            let mut cx = core::task::Context::from_waker(waker);
            let mut fut = std::pin::pin!(fut);
            let output = match fut.as_mut().poll(&mut cx) {
                core::task::Poll::Ready(output) => output,
                core::task::Poll::Pending => {
                    panic!("PollOnceExecutor expects immediately-ready futures in tests")
                }
            };
            ImmediateTask(Some(output))
        }
    }

    #[derive(Debug)]
    struct CountingProbe(Arc<AtomicUsize>);

    impl RuntimeProbe for CountingProbe {
        fn on_poll_sample(&self, _sample: &TaskPollSample) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn level_classification_uses_expected_thresholds() {
        let config = MainThreadStallProbeConfig::default();
        assert_eq!(classify_level(0.59, &config), None);
        assert_eq!(classify_level(0.60, &config), Some(LogLevel::Info));
        assert_eq!(classify_level(0.89, &config), Some(LogLevel::Info));
        assert_eq!(classify_level(0.90, &config), Some(LogLevel::Warn));
    }

    #[test]
    fn explicit_runtime_probe_is_attached_to_executor() {
        let hits = Arc::new(AtomicUsize::new(0));
        let probe = Arc::new(CountingProbe(Arc::clone(&hits))) as Arc<dyn RuntimeProbe>;
        let executor = super::MonitoredLocalExecutor::with_config_and_probes(
            PollOnceExecutor,
            super::RefreshRate::HEADLESS,
            MainThreadStallProbeConfig::default(),
            [probe],
        );
        executor.spawn_local(async {});

        assert!(hits.load(Ordering::Relaxed) >= 1);
    }
}
