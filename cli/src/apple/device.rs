use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};

use eyre::{Context as _, bail, eyre};
use jiff::Timestamp;
use semver::Version;
use serde::Deserialize;
use smol::{
    Timer,
    channel::Sender,
    io::{AsyncBufReadExt, BufReader},
    process::Stdio,
    spawn,
    stream::StreamExt,
};
use tracing::{debug as trace_debug, info, warn};

use std::path::Path;

use crate::{
    apple::{physical::ApplePhysicalDevice, platform::apple_deployment_target},
    debug,
    device::{
        ApplicationExit, Artifact, Crash, CrashCause, Device, DeviceEvent, FailToRun, Local,
        LogLevel, PANIC_LOG_QUERY_DEADLINE, PanicInfo, Running, StopRequest, report_monitor_error,
        within,
    },
    platform::TargetPlatform,
    project::Project,
    toolchain::Host,
    utils::parse_semver_version,
};

use smol::channel::Receiver;

pub(crate) async fn install_simulator_artifact(
    host: &Host,
    udid: &str,
    artifact_path: &Path,
) -> Result<(), FailToRun> {
    let install_output = host
        .command("xcrun")
        .map_err(|error| FailToRun::Install(eyre!("Failed to install app: {error}")))?
        .args(["simctl", "install", udid])
        .arg(artifact_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|error| FailToRun::Install(eyre!("Failed to install app: {error}")))?;
    if install_output.status.success() {
        return Ok(());
    }

    Err(FailToRun::Install(eyre!(
        "Failed to install app:\n{}\n{}",
        String::from_utf8_lossy(&install_output.stdout).trim(),
        String::from_utf8_lossy(&install_output.stderr).trim(),
    )))
}

fn simulator_process_name(artifact: &Artifact) -> Result<String, FailToRun> {
    if let Some(executable) =
        crate::workflows::artifact::read_apple_bundle_executable(artifact.path())
            .map_err(FailToRun::Run)?
    {
        return Ok(executable);
    }
    artifact
        .path()
        .file_stem()
        .ok_or_else(|| {
            FailToRun::Run(eyre!(
                "Artifact path has no filename: {}",
                artifact.path().display()
            ))
        })?
        .to_str()
        .ok_or_else(|| {
            FailToRun::Run(eyre!(
                "Artifact filename is not valid UTF-8: {}",
                artifact.path().display()
            ))
        })
        .map(std::string::ToString::to_string)
}

fn simulator_env_vars(options: &crate::device::RunOptions) -> Vec<(String, String)> {
    options
        .env_vars()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

/// The longest launch may take to report the app's pid on the console.
///
/// The pid line precedes the application's own output; a simctl that exits
/// without printing it is a launch failure, and a launch that produces no
/// output at all is bounded rather than waited on forever.
const LAUNCH_PID_DEADLINE: Duration = Duration::from_secs(60);

async fn launch_simulator_app(
    host: &Host,
    udid: &str,
    bundle_id: &str,
    env_vars: &[(String, String)],
    arguments: &[String],
    sender: Sender<DeviceEvent>,
) -> Result<(smol::process::Child, u32), FailToRun> {
    let mut launch = host
        .command("xcrun")
        .map_err(|error| FailToRun::Launch(eyre!("Failed to launch app: {error}")))?;
    launch
        .arg("simctl")
        .arg("launch")
        // `--console` keeps the simctl process as the application's console
        // attachment: it stays alive exactly as long as the app does, and the
        // signals a monitor sends simctl are passed through to the
        // application — the owned process the stop contract needs.
        .arg("--console")
        .arg("--terminate-running-process")
        .arg(udid)
        .arg(bundle_id);
    for argument in arguments {
        launch.arg(argument);
    }

    for (key, value) in env_vars {
        launch.env(format!("SIMCTL_CHILD_{key}"), value);
    }

    launch
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = launch
        .spawn()
        .map_err(|error| FailToRun::Launch(eyre!("Failed to launch app: {error}")))?;

    let stdout = child
        .stdout
        .take()
        .expect("stdout is piped for simctl launch --console");
    let mut lines = BufReader::new(stdout).lines();

    // `simctl launch` reports the launched pid on stdout as
    // `<bundle id>: <pid>` before the application's console output starts.
    // simctl diagnostics ride stderr, drained off-stream so the pipe never
    // stalls the child.
    let stderr = child
        .stderr
        .take()
        .expect("stderr is piped for simctl launch --console");
    spawn(drain_simctl_diagnostics(stderr, sender.clone())).detach();

    let pid = match within(
        LAUNCH_PID_DEADLINE,
        read_simctl_launch_pid(&mut lines, bundle_id, &sender),
    )
    .await
    {
        Some(Some(pid)) => pid,
        Some(None) => {
            let status = child.status().await;
            return Err(FailToRun::Launch(eyre!(
                "simctl launch for {bundle_id} ended before reporting the app pid: {status:?}"
            )));
        }
        None => {
            return Err(FailToRun::Launch(eyre!(
                "simctl launch for {bundle_id} did not report the app pid within {LAUNCH_PID_DEADLINE:?}"
            )));
        }
    };

    // The rest of the pipe is the application's console output; forward it
    // as log events so a full pipe can never stall the app.
    spawn(forward_simulator_console(lines, sender)).detach();

    Ok((child, pid))
}

/// The launch report inside a `simctl launch` console line,
/// `<bundle id>: <pid>` — normally the whole line, but `simctl` can print
/// it joined onto the application's last unterminated line. Returns the
/// pid and, when the report is a suffix, the application text before it.
fn simctl_launch_pid<'a>(line: &'a str, bundle_id: &str) -> Option<(u32, Option<&'a str>)> {
    let marker = format!("{bundle_id}: ");
    let position = line.rfind(&marker)?;
    // A '.' right before the marker means our bundle id is the suffix of a
    // *longer* identifier — `com.example.app` reports for `example.app` — not a launch
    // report for this bundle.
    if position > 0 && line.as_bytes()[position - 1] == b'.' {
        return None;
    }
    let pid = line[position + marker.len()..].trim().parse().ok()?;
    let prefix = line[..position].trim_end();
    Some((pid, (!prefix.is_empty()).then_some(prefix)))
}

async fn read_simctl_launch_pid(
    lines: &mut smol::io::Lines<BufReader<smol::process::ChildStdout>>,
    bundle_id: &str,
    sender: &Sender<DeviceEvent>,
) -> Option<u32> {
    while let Some(Ok(line)) = lines.next().await {
        match simctl_launch_pid(&line, bundle_id) {
            Some((pid, prefix)) => {
                if let Some(prefix) = prefix {
                    let _ = sender.try_send(DeviceEvent::Log {
                        level: tracing::Level::INFO,
                        message: prefix.to_string(),
                    });
                }
                return Some(pid);
            }
            // Every line before the report is console output, not chatter:
            // when simctl reports the pid only at exit, this is the only
            // path the application's output takes.
            None => {
                if sender
                    .try_send(DeviceEvent::Log {
                        level: tracing::Level::INFO,
                        message: line,
                    })
                    .is_err()
                {
                    return None;
                }
            }
        }
    }
    None
}

/// Forward the application's console output — the lines that follow the
/// `simctl launch` pid report — as log events.
async fn forward_simulator_console(
    mut lines: smol::io::Lines<BufReader<smol::process::ChildStdout>>,
    sender: Sender<DeviceEvent>,
) {
    while let Some(Ok(line)) = lines.next().await {
        if sender
            .try_send(DeviceEvent::Log {
                level: tracing::Level::INFO,
                message: line,
            })
            .is_err()
        {
            break;
        }
    }
}

/// Forward `simctl`'s stderr — which under `--console` is also the
/// application's stderr — so panic hooks and `NSLog` reach the caller.
async fn drain_simctl_diagnostics(stderr: smol::process::ChildStderr, sender: Sender<DeviceEvent>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Some(Ok(line)) = lines.next().await {
        trace_debug!("simctl launch: {line}");
        if sender
            .try_send(DeviceEvent::Stderr { message: line })
            .is_err()
        {
            break;
        }
    }
}

/// How long the monitor polls for a crash report after the app exits.
const CRASH_REPORT_POLL_DEADLINE: Duration = Duration::from_secs(10);

struct SimulatorExitContext {
    pub device_name: String,
    pub device_identifier: String,
    pub bundle_id: String,
    pub process_name: String,
    pub pid: u32,
    pub start_time: Timestamp,
    pub start_instant: Instant,
}

/// Bounds the remote `simctl terminate` and the local `SIGKILL` to the owned
/// `simctl` child, together. Reaping it follows.
const KILL_BOUND: Duration = Duration::from_secs(10);

fn spawn_simulator_exit_monitor(
    host: &Host,
    sender: Sender<DeviceEvent>,
    panic_rx: Receiver<PanicInfo>,
    context: SimulatorExitContext,
    control: Receiver<StopRequest>,
    mut child: smol::process::Child,
) {
    let host = host.clone();
    spawn(async move {
        // The `simctl launch --console` child is the application's owned
        // attachment: it lives exactly as long as the app does, so the exit
        // notification is `child.status()`, and the signals a monitor sends
        // it are passed through to the application.
        let mut control = Some(control);
        let (status, stopped) = simulator_stop_reap(
            &mut child,
            &mut control,
            &host,
            &context.device_identifier,
            &context.bundle_id,
            &sender,
        )
        .await;

        if let Err(error) = status {
            report_monitor_error(
                &sender,
                format!("Could not wait for the simulator app: {error}"),
            );
        }

        report_simulator_exit(&host, &context, &panic_rx, &sender, stopped).await;
    })
    .detach();
}

/// The stop-and-reap loop both simulator monitors share: the owned
/// `simctl` child is awaited while `StopRequest`s escalate Terminate →
/// `SIGTERM` (grace, then `simctl terminate` + `SIGKILL`) and Kill →
/// terminate + `SIGKILL`. Returns the child's exit status and whether a
/// stop was requested.
async fn simulator_stop_reap(
    child: &mut smol::process::Child,
    control: &mut Option<Receiver<StopRequest>>,
    host: &Host,
    device_identifier: &str,
    bundle_id: &str,
    sender: &Sender<DeviceEvent>,
) -> (std::io::Result<std::process::ExitStatus>, bool) {
    use futures_util::future::{Either, select};

    let mut stopped = false;
    let status = loop {
        let status = std::pin::pin!(child.status());
        let Some(control_receiver) = control.as_mut() else {
            break status.await;
        };
        let request = std::pin::pin!(control_receiver.recv());
        match select(status, request).await {
            Either::Left((status, _)) => break status,
            Either::Right((Err(_), _)) => *control = None,
            Either::Right((Ok(StopRequest::Terminate), _)) => {
                stopped = true;
                // Windows has no termination signal: the stop kills once.
                #[cfg(unix)]
                {
                    crate::device::signal_child(
                        child,
                        nix::sys::signal::Signal::SIGTERM,
                        sender,
                        "simctl",
                    );
                    if let crate::device::TerminationOutcome::Exited(status) =
                        crate::device::await_termination(
                            child,
                            control,
                            crate::device::TERMINATION_GRACE_PERIOD,
                            sender,
                        )
                        .await
                    {
                        break status;
                    }
                }
                break kill_simulator_session(child, host, device_identifier, bundle_id, sender)
                    .await;
            }
            Either::Right((Ok(StopRequest::Kill), _)) => {
                stopped = true;
                break kill_simulator_session(child, host, device_identifier, bundle_id, sender)
                    .await;
            }
        }
    };
    (status, stopped)
}

/// Hard-stop the application: `simctl terminate` names it by bundle
/// identifier on the device — never a pid the run merely looked up — and the
/// owned `simctl` child is killed and reaped so the console session ends.
async fn kill_simulator_session(
    child: &mut smol::process::Child,
    host: &Host,
    device_identifier: &str,
    bundle_id: &str,
    sender: &Sender<DeviceEvent>,
) -> std::io::Result<std::process::ExitStatus> {
    let remote_kill = async {
        let terminate = match host.command("xcrun") {
            Ok(mut command) => {
                command.args(["simctl", "terminate", device_identifier, bundle_id]);
                command.output().await
            }
            Err(error) => Err(error),
        };
        match terminate {
            Ok(output) if output.status.success() => {}
            Ok(output) => report_monitor_error(
                sender,
                format!(
                    "simctl terminate failed with status {}: {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
            ),
            Err(error) => {
                report_monitor_error(sender, format!("simctl terminate failed: {error}"));
            }
        }
    };
    if within(KILL_BOUND, remote_kill).await.is_none() {
        report_monitor_error(
            sender,
            format!("Killing the app on the simulator did not finish within {KILL_BOUND:?}"),
        );
    }
    #[cfg(unix)]
    crate::device::signal_child(child, nix::sys::signal::Signal::SIGKILL, sender, "simctl");
    #[cfg(not(unix))]
    if let Err(error) = child.kill() {
        report_monitor_error(sender, format!("Could not kill simctl: {error}"));
    }
    child.status().await
}

/// Report a simulator app's exit. A delivered stop is not a crash: check once
/// for a crash report and treat the exit as clean when none is available.
async fn report_simulator_exit(
    host: &Host,
    context: &SimulatorExitContext,
    panic_rx: &Receiver<PanicInfo>,
    sender: &Sender<DeviceEvent>,
    stopped: bool,
) {
    if let Ok(info) = panic_rx.try_recv() {
        let _ = sender.try_send(DeviceEvent::Crashed(Crash::new(CrashCause::Panic(info))));
        return;
    }

    let report = if stopped {
        let Some(report) = find_crash_report(host, context).await else {
            let _ = sender.try_send(DeviceEvent::Exited(ApplicationExit::user_closed()));
            return;
        };
        Some(report)
    } else if let Some(report) =
        poll_for_crash_report(host, context, CRASH_REPORT_POLL_DEADLINE).await
    {
        let _ = sender.try_send(DeviceEvent::Crashed(Crash::new(CrashCause::Report(
            Box::new(report),
        ))));
        return;
    } else {
        None
    };

    let panic = query_simulator_panic_logs(host, context, sender).await;
    let event = match (report, panic) {
        (Some(report), Some(panic)) => {
            let mut crash = Crash::new(CrashCause::Panic(panic));
            crash.set_report(Some(Box::new(report)));
            DeviceEvent::Crashed(crash)
        }
        (Some(report), None) => {
            DeviceEvent::Crashed(Crash::new(CrashCause::Report(Box::new(report))))
        }
        (None, Some(panic)) => DeviceEvent::Crashed(Crash::new(CrashCause::Panic(panic))),
        (None, None) => DeviceEvent::Exited(ApplicationExit::user_closed()),
    };
    let _ = sender.try_send(event);
}

async fn query_simulator_panic_logs(
    host: &Host,
    context: &SimulatorExitContext,
    sender: &Sender<DeviceEvent>,
) -> Option<PanicInfo> {
    within(
        PANIC_LOG_QUERY_DEADLINE,
        fetch_recent_panic_logs(
            host,
            &context.device_identifier,
            context.start_instant,
            Some(context.pid),
        ),
    )
    .await
    .unwrap_or_else(|| {
        report_monitor_error(
            sender,
            format!(
                "The simulator panic log query timed out after {PANIC_LOG_QUERY_DEADLINE:?}; a panic may be unreported"
            ),
        );
        None
    })
}

async fn find_crash_report(
    host: &Host,
    context: &SimulatorExitContext,
) -> Option<debug::CrashReport> {
    debug::find_macos_ips_crash_report_since(
        host,
        &context.device_name,
        &context.device_identifier,
        &context.bundle_id,
        &context.process_name,
        Some(context.pid),
        context.start_time,
    )
    .await
}

/// Start streaming logs from a `WaterUI` app.
///
/// This uses `log stream` with a predicate to filter logs.
/// - By default, filters by the `WaterUI` subsystem ("dev.waterui").
/// - If `native_logs` is true, captures all native output from the process.
///
/// The predicate keys on the process name rather than the PID so the stream
/// can attach to the simulator's logd before `simctl launch` returns a PID —
/// attaching after launch loses the app's first `os_log` entries.
///
/// Returns a receiver for panic info that fires if a panic is detected, and
/// the `log stream` process. It is spawned with `kill_on_drop` and the reader
/// task only holds its stdout, so the caller retains the handle in its
/// [`Running`] to end the stream with the run instead of leaving it behind.
fn start_log_stream(
    host: &Host,
    sender: Sender<DeviceEvent>,
    log_level: Option<LogLevel>,
    process_name: &str,
    native_logs: bool,
    udid: &str,
) -> eyre::Result<(Receiver<PanicInfo>, smol::process::Child)> {
    // Bounded channel with capacity 1 acts as oneshot - only first panic is captured
    let (panic_tx, panic_rx) = smol::channel::bounded::<PanicInfo>(1);

    // Always stream at default level to capture errors/faults, even if user didn't request logs
    let stream_level = log_level.map_or("default", |l| l.to_apple_level());

    // Build predicate: process alone for native logs, process plus the
    // WaterUI subsystem otherwise. `process` resolves before launch so the
    // stream attaches while the app is still starting; a PID-keyed predicate
    // could only be built after `simctl launch` returned, by which time the
    // launch window's entries are already past.
    let predicate = if native_logs {
        format!("process == \"{process_name}\"")
    } else {
        format!("process == \"{process_name}\" AND subsystem == \"dev.waterui\"")
    };

    // The stream runs inside the simulator: the host logd records nothing for
    // sim processes on these systems, so a host-side `log stream` sees zero
    // entries while `simctl spawn <udid> log stream` sees them all.
    #[cfg(unix)]
    let mut log_cmd = host.command_in_own_process_group("xcrun")?;
    #[cfg(not(unix))]
    let mut log_cmd = host.command("xcrun")?;
    log_cmd
        .args(["simctl", "spawn", udid, "log", "stream"])
        .arg("--predicate")
        .arg(&predicate)
        .arg("--level")
        .arg(stream_level)
        .arg("--style")
        .arg("compact")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut log_child = log_cmd
        .spawn()
        .map_err(|error| eyre!("Failed to start simulator log stream: {error}"))?;
    let stdout = log_child
        .stdout
        .take()
        .expect("stdout is piped for the simulator log stream");

    // `log stream` only forwards entries written after it attaches to logd, and
    // a fast first paint routinely beats the attach — the launch marker (and a
    // fast crash's panic payload) would be permanently lost. `log show` reads
    // the persisted store, so replay the recent window once shortly after the
    // stream starts; consumers take the first matching marker, so a line that
    // also arrives through the stream is harmless.
    replay_log_history(
        host.clone(),
        udid.to_string(),
        predicate,
        sender.clone(),
        panic_tx.clone(),
        log_level,
    );

    spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Some(Ok(line)) = lines.next().await {
            // Skip header lines from `log stream`
            if line.starts_with("Filtering") || line.starts_with("Timestamp") {
                continue;
            }

            // Extract panic info from log line if present (only first panic via try_send)
            if line.contains("panic.payload=")
                && let Some(info) = extract_panic_info_from_log(&line)
            {
                let _ = panic_tx.try_send(info);
            }

            // Only send log events to display if user requested logs
            if log_level.is_some()
                && sender
                    .try_send(DeviceEvent::Log {
                        level: compact_log_level(&line),
                        message: line,
                    })
                    .is_err()
            {
                break;
            }
        }
    })
    .detach();

    Ok((panic_rx, log_child))
}

/// Parse log level from `log`'s compact format: "timestamp Ty Process..." where
/// Ty is F (fault), E (error), W (warning), I (info), or D (debug). Fault is
/// Apple's highest severity - used by the panic handler.
fn compact_log_level(line: &str) -> tracing::Level {
    if line.contains(" F ") || line.contains(" E ") {
        tracing::Level::ERROR
    } else if line.contains(" W ") {
        tracing::Level::WARN
    } else if line.contains(" D ") {
        tracing::Level::DEBUG
    } else {
        tracing::Level::INFO
    }
}

/// Launch + monitor an app on the simulator: [`launch_simulator_app`]
/// followed by the exit monitor — everything `AppleSimulator::run` does
/// after install, minus the `log stream` attachment a per-case runner does
/// not need.
#[cfg(target_os = "macos")]
pub(crate) fn launch_simulator_app_monitored(
    host: &Host,
    udid: &str,
    bundle_id: &str,
    env_vars: &[(String, String)],
    arguments: &[String],
) -> Result<crate::device::Running, FailToRun> {
    let (running, sender, control) = Running::new();
    let console = launch_test_app(host, udid, bundle_id, env_vars, arguments, sender.clone())?;
    spawn_simulator_test_monitor(
        host,
        sender,
        udid.to_string(),
        bundle_id.to_string(),
        control,
        console,
    );
    Ok(running)
}

/// The `simctl launch --console` command both launch paths build.
#[cfg(target_os = "macos")]
fn simctl_launch_command(
    host: &Host,
    udid: &str,
    bundle_id: &str,
    env_vars: &[(String, String)],
    arguments: &[String],
) -> Result<smol::process::Command, FailToRun> {
    let mut launch = host
        .command("xcrun")
        .map_err(|error| FailToRun::Launch(eyre!("Failed to launch app: {error}")))?;
    launch
        .arg("simctl")
        .arg("launch")
        // `--console` keeps the simctl process as the application's console
        // attachment: it stays alive exactly as long as the app does, and the
        // signals a monitor sends simctl are passed through to the
        // application — the owned process the stop contract needs.
        .arg("--console")
        .arg("--terminate-running-process")
        .arg(udid)
        .arg(bundle_id);
    for argument in arguments {
        launch.arg(argument);
    }
    for (key, value) in env_vars {
        launch.env(format!("SIMCTL_CHILD_{key}"), value);
    }
    launch
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    Ok(launch)
}

/// The test launch's owned child and the EOF handshakes of its two pipe
/// forwarders — what [`spawn_simulator_test_monitor`] joins before it may
/// report the run's end.
#[cfg(target_os = "macos")]
struct TestConsole {
    child: smol::process::Child,
    stdout_eof: smol::Task<()>,
    stderr_eof: smol::Task<()>,
}

/// The test runner's launch: unlike [`launch_simulator_app`] it does not
/// wait for simctl's `<bundle id>: <pid>` report — the script this replaces
/// documented that simctl may print it only once the app *exits*, so a wait
/// would bound every case to the launch deadline. The console forwarder
/// strips the report whenever it arrives instead, and the returned task
/// handles are the EOF handshake the monitor joins before reporting the
/// run's end.
#[cfg(target_os = "macos")]
fn launch_test_app(
    host: &Host,
    udid: &str,
    bundle_id: &str,
    env_vars: &[(String, String)],
    arguments: &[String],
    sender: Sender<DeviceEvent>,
) -> Result<TestConsole, FailToRun> {
    let mut child = simctl_launch_command(host, udid, bundle_id, env_vars, arguments)?
        .spawn()
        .map_err(|error| FailToRun::Launch(eyre!("Failed to launch app: {error}")))?;

    let stdout = child
        .stdout
        .take()
        .expect("stdout is piped for simctl launch --console");
    let stderr = child
        .stderr
        .take()
        .expect("stderr is piped for simctl launch --console");

    let stdout_eof = spawn(forward_test_console(
        BufReader::new(stdout).lines(),
        bundle_id.to_string(),
        sender.clone(),
    ));
    let stderr_eof = spawn(drain_simctl_diagnostics(stderr, sender));
    Ok(TestConsole {
        child,
        stdout_eof,
        stderr_eof,
    })
}

/// Forward the test app's console output, stripping simctl's
/// `<bundle id>: <pid>` report wherever it lands — at launch, or joined
/// onto the last unterminated line at exit.
#[cfg(target_os = "macos")]
async fn forward_test_console(
    mut lines: smol::io::Lines<BufReader<smol::process::ChildStdout>>,
    bundle_id: String,
    sender: Sender<DeviceEvent>,
) {
    let mut report_seen = false;
    while let Some(Ok(line)) = lines.next().await {
        let message = if report_seen {
            Some(line)
        } else if let Some((_pid, prefix)) = simctl_launch_pid(&line, &bundle_id) {
            report_seen = true;
            prefix.map(str::to_string)
        } else {
            Some(line)
        };
        let Some(message) = message else {
            continue;
        };
        if sender
            .try_send(DeviceEvent::Log {
                level: tracing::Level::INFO,
                message,
            })
            .is_err()
        {
            break;
        }
    }
}

/// A lean simulator monitor for the test runner: it reports `Exited` the
/// moment the console child exits — the run's verdict comes from the
/// status file, so crash classification and panic-log scraping are waste —
/// while keeping the same stop contract as
/// [`spawn_simulator_exit_monitor`].
#[cfg(target_os = "macos")]
fn spawn_simulator_test_monitor(
    host: &Host,
    sender: Sender<DeviceEvent>,
    device_identifier: String,
    bundle_id: String,
    control: Receiver<StopRequest>,
    console: TestConsole,
) {
    let TestConsole {
        mut child,
        stdout_eof,
        stderr_eof,
    } = console;
    let host = host.clone();
    spawn(async move {
        let mut control = Some(control);
        let (status, _stopped) = simulator_stop_reap(
            &mut child,
            &mut control,
            &host,
            &device_identifier,
            &bundle_id,
            &sender,
        )
        .await;

        // EOF handshake: the console child is dead, but the detached
        // forwarders may still hold queued lines — the libtest summary and
        // the panic message of a failing case included. `Exited` reports
        // the run's end, so it goes out only after both pipes drained.
        stdout_eof.await;
        stderr_eof.await;

        match status {
            Ok(_) => {
                let _ = sender.try_send(DeviceEvent::Exited(ApplicationExit::completed()));
            }
            Err(error) => {
                report_monitor_error(
                    &sender,
                    format!("Could not wait for the simulator app: {error}"),
                );
            }
        }
    })
    .detach();
}

/// Forward `log show` output for the recent window into the same event path as
/// the live stream, a few seconds after the stream starts. Reads the persisted
/// store, so it recovers entries emitted before the stream attached to logd.
fn replay_log_history(
    host: Host,
    udid: String,
    predicate: String,
    sender: Sender<DeviceEvent>,
    panic_tx: Sender<PanicInfo>,
    log_level: Option<LogLevel>,
) {
    spawn(async move {
        Timer::after(Duration::from_secs(4)).await;
        let Ok(mut command) = host.command("xcrun") else {
            return;
        };
        let Ok(output) = command
            .args(["simctl", "spawn", &udid, "log", "show"])
            .args(["--last", "2m", "--predicate", &predicate])
            .args(["--style", "compact"])
            .output()
            .await
        else {
            return;
        };
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            if line.starts_with("Filtering") || line.starts_with("Timestamp") {
                continue;
            }
            if line.contains("panic.payload=")
                && let Some(info) = extract_panic_info_from_log(line)
            {
                let _ = panic_tx.try_send(info);
            }
            if log_level.is_some() {
                let _ = sender.try_send(DeviceEvent::Log {
                    level: compact_log_level(line),
                    message: line.to_string(),
                });
            }
        }
    })
    .detach();
}

/// Extract panic information from a log line containing panic.payload and panic.location fields.
fn extract_panic_info_from_log(line: &str) -> Option<PanicInfo> {
    let mut payload = None;
    let mut location = None;

    // Extract panic.payload="..."
    if let Some(start) = line.find("panic.payload=\"") {
        let start = start + 15;
        if let Some(end) = line[start..].find('"') {
            payload = Some(line[start..start + end].to_string());
        }
    }

    // Extract panic.location="..."
    if let Some(start) = line.find("panic.location=\"") {
        let start = start + 16;
        if let Some(end) = line[start..].find('"') {
            location = Some(line[start..start + end].to_string());
        }
    }

    payload.map(|p| PanicInfo::new(p, location))
}

/// Fetch recent panic logs from the unified logging system.
///
/// This uses `log show` to retrieve logs from the last few seconds that contain panic info.
/// Returns the panic message if found, along with location and payload.
async fn fetch_recent_panic_logs(
    host: &Host,
    udid: &str,
    started_at: Instant,
    pid: Option<u32>,
) -> Option<PanicInfo> {
    let last = started_at.elapsed() + Duration::from_secs(2);
    let last_arg = format!("{}s", last.as_secs().max(5));

    let predicate = pid.map_or_else(|| "subsystem == \"dev.waterui\" AND eventMessage CONTAINS \"panic\"".to_string(), |pid| format!(
            "processID == {pid} AND subsystem == \"dev.waterui\" AND eventMessage CONTAINS \"panic\""
        ));

    // Same simulator-side domain as the live stream: the host logd does not
    // record sim app entries, so `log show` must run inside the device.
    let output = host
        .output(
            "xcrun",
            [
                "simctl",
                "spawn",
                udid,
                "log",
                "show",
                "--predicate",
                predicate.as_str(),
                "--style",
                "compact",
                "--last",
                last_arg.as_str(),
            ],
        )
        .await
        .ok()?;

    let stdout = String::from_utf8(output.stdout).ok()?;

    // Parse the log output to extract panic information
    for line in stdout.lines() {
        // Skip header lines
        if line.starts_with("Filtering") || line.starts_with("Timestamp") || line.is_empty() {
            continue;
        }

        // Extract panic.payload and panic.location from structured log fields
        // Format: ... panic.location="path:line:col" ... panic.payload="message"
        let mut location = None;
        let mut payload = None;

        if let Some(loc_start) = line.find("panic.location=\"") {
            let start = loc_start + 16;
            if let Some(end) = line[start..].find('"') {
                location = Some(&line[start..start + end]);
            }
        }

        if let Some(pay_start) = line.find("panic.payload=\"") {
            let start = pay_start + 15;
            if let Some(end) = line[start..].find('"') {
                payload = Some(&line[start..start + end]);
            }
        }

        if payload.is_some() || location.is_some() {
            return Some(PanicInfo::new(
                payload.unwrap_or_default().to_string(),
                location.map(str::to_string),
            ));
        }
    }

    None
}

/// Poll for a crash report after the app exits.
async fn poll_for_crash_report(
    host: &Host,
    context: &SimulatorExitContext,
    timeout: Duration,
) -> Option<debug::CrashReport> {
    trace_debug!(
        "Polling for crash report: bundle_id={}, process_name={}, pid={:?}, timeout={:?}",
        context.bundle_id,
        context.process_name,
        context.pid,
        timeout
    );

    let deadline = Instant::now() + timeout;
    let mut poll_count = 0;
    loop {
        poll_count += 1;
        if let Some(report) = find_crash_report(host, context).await {
            trace_debug!(
                "Found crash report after {} polls: {}",
                poll_count,
                report.summary()
            );
            return Some(report);
        }

        if Instant::now() >= deadline {
            trace_debug!(
                "No crash report found after {} polls within {:?}",
                poll_count,
                timeout
            );
            return None;
        }

        Timer::after(Duration::from_millis(250)).await;
    }
}

/// Represents an Apple device available to the CLI.
#[derive(Debug)]
#[non_exhaustive]
pub enum AppleDevice {
    /// An Apple Simulator device
    Simulator(Box<AppleSimulator>),

    /// A paired physical iOS device reachable over USB or the LAN.
    Physical(ApplePhysicalDevice),

    /// The current physical `macOS` device
    ///
    /// Apple do not provide macOS simulator, so this represents the current physical machine.
    /// Uses the shared `Local` device which handles both `.app` bundles and binaries.
    Current(Local),
}

impl Device for AppleDevice {
    fn name(&self) -> &str {
        match self {
            Self::Simulator(simulator) => simulator.name(),
            Self::Physical(device) => device.name(),
            Self::Current(mac_os) => mac_os.name(),
        }
    }

    async fn launch(&self, host: &Host) -> eyre::Result<()> {
        match self {
            Self::Simulator(simulator) => simulator.launch(host).await,
            Self::Physical(device) => device.launch(host).await,
            Self::Current(_) => {
                // No need to launch anything for MacOS physical device
                // This is the current machine
                Ok(())
            }
        }
    }

    fn device_udid(&self) -> Option<&str> {
        match self {
            Self::Physical(device) => device.device_udid(),
            Self::Simulator(_) | Self::Current(_) => None,
        }
    }

    async fn run(
        &self,
        host: &Host,
        artifact: Artifact,
        options: crate::device::RunOptions,
    ) -> Result<crate::device::Running, crate::device::FailToRun> {
        match self {
            Self::Simulator(simulator) => simulator.run(host, artifact, options).await,
            Self::Physical(device) => device.run(host, artifact, options).await,
            Self::Current(mac_os) => mac_os.run(host, artifact, options).await,
        }
    }

    async fn scan(host: &Host) -> eyre::Result<Vec<Self>> {
        // Aggregate all available Apple devices: simulators + physical + local
        let mut devices = Vec::new();

        // Add available simulators
        let simulators = AppleSimulator::scan(host).await?;
        for sim in simulators {
            devices.push(Self::Simulator(Box::new(sim)));
        }

        // Add paired physical devices; a devicectl failure is non-fatal —
        // the simulator list is still useful on its own.
        match ApplePhysicalDevice::scan(host).await {
            Ok(physical) => devices.extend(physical.into_iter().map(Self::Physical)),
            Err(error) => warn!("devicectl device scan failed: {error:#}"),
        }

        // Add local machine
        devices.push(Self::Current(Local));

        Ok(devices)
    }
}

/// Represents an Apple Simulator device
///
/// Fields are deserialized from `xcrun simctl list devices --json` output
#[derive(Debug, Deserialize, Clone)]
pub struct AppleSimulator {
    /// Path to the simulator data directory
    #[serde(rename = "dataPath")]
    data_path: PathBuf,

    /// Size of the simulator data directory in bytes
    #[serde(rename = "dataPathSize")]
    data_path_size: Option<u64>,

    /// Path to the simulator log directory
    #[serde(rename = "logPath")]
    log_path: PathBuf,

    /// Size of the simulator log directory in bytes
    #[serde(rename = "logPathSize")]
    log_path_size: Option<u64>,

    /// Unique device identifier
    ///
    /// Note: not `uuid` but `udid`!
    udid: String,

    /// Indicates if the simulator is available
    #[serde(rename = "isAvailable")]
    pub is_available: bool,

    /// Device type identifier
    #[serde(rename = "deviceTypeIdentifier")]
    pub device_type_identifier: String,

    /// Current state of the simulator (e.g., Shutdown, Booted)
    pub state: String,
    /// Name of the simulator device
    pub name: String,

    /// Timestamp of the last boot time
    #[serde(rename = "lastBootedAt")]
    pub last_booted_at: Option<String>,

    /// Runtime identifier key from `simctl` (e.g. `com.apple.CoreSimulator.SimRuntime.iOS-26-2`).
    ///
    /// This is not part of the simulator device object itself; it comes from the map key in
    /// `xcrun simctl list --json`.
    #[serde(skip)]
    runtime_identifier: Option<String>,

    /// Version of the runtime this simulator runs (e.g. iOS 26.5 -> `26.5.0`).
    ///
    /// Like [`Self::runtime_identifier`], this is attached by `scan()` from the
    /// `runtimes` list of `xcrun simctl list --json`, not deserialized from the
    /// device object. `None` when `simctl` reports no usable version for the
    /// runtime — such a simulator can never satisfy a deployment target.
    #[serde(skip)]
    runtime_version: Option<Version>,
}

impl AppleSimulator {
    /// Path to the simulator data directory.
    #[must_use]
    pub fn data_path(&self) -> &Path {
        &self.data_path
    }

    /// Size of the simulator data directory in bytes.
    #[must_use]
    pub const fn data_path_size(&self) -> Option<u64> {
        self.data_path_size
    }

    /// Path to the simulator log directory.
    #[must_use]
    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    /// Size of the simulator log directory in bytes.
    #[must_use]
    pub const fn log_path_size(&self) -> Option<u64> {
        self.log_path_size
    }

    /// Unique device identifier (note: not `uuid` but `udid`!).
    #[must_use]
    pub fn udid(&self) -> &str {
        &self.udid
    }

    /// Whether the simulator is available.
    #[must_use]
    pub const fn is_available(&self) -> bool {
        self.is_available
    }

    /// Device type identifier.
    #[must_use]
    pub fn device_type_identifier(&self) -> &str {
        &self.device_type_identifier
    }

    /// Current state of the simulator (e.g., `Shutdown`, `Booted`).
    #[must_use]
    pub fn state(&self) -> &str {
        &self.state
    }

    /// Name of the simulator device.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Timestamp of the last boot time.
    #[must_use]
    pub fn last_booted_at(&self) -> Option<&str> {
        self.last_booted_at.as_deref()
    }

    /// Runtime identifier key from `simctl`, attached by `scan()` from the
    /// `runtimes` list rather than deserialized from the device object.
    #[must_use]
    pub fn runtime_identifier(&self) -> Option<&str> {
        self.runtime_identifier.as_deref()
    }

    /// Version of the runtime this simulator runs, or `None` when `simctl`
    /// reports no usable version for the runtime.
    #[must_use]
    pub const fn runtime_version(&self) -> Option<&Version> {
        self.runtime_version.as_ref()
    }
}

impl Device for AppleSimulator {
    fn name(&self) -> &str {
        &self.name
    }

    /// Launch the Apple simulator (boot it)
    async fn launch(&self, host: &Host) -> eyre::Result<()> {
        // Only boot if not already booted
        if self.state != "Booted" {
            host.run("xcrun", ["simctl", "boot", self.udid.as_str()])
                .await?;
        }
        Ok(())
    }

    /// Run an artifact on the Apple simulator
    ///
    /// Please launch the device before calling this method
    async fn run(
        &self,
        host: &Host,
        artifact: Artifact,
        options: crate::device::RunOptions,
    ) -> Result<crate::device::Running, crate::device::FailToRun> {
        info!("Installing app on apple simulator {}", self.name);
        install_simulator_artifact(host, &self.udid, artifact.path()).await?;

        info!("Launching app on apple simulator {}", self.name);

        let start_time = Timestamp::now();
        let start_instant = Instant::now();
        let bundle_id = artifact.bundle_id().to_string();
        let process_name = simulator_process_name(&artifact)?;
        let log_level = options.log_level();
        let native_logs = options.native_logs();
        let env_vars = simulator_env_vars(&options);
        let (mut running, sender, control) = Running::new();

        // Attach the log stream before launching: `log stream` only forwards
        // entries written after it reaches logd, so streaming that starts
        // post-launch misses the launch window — the run marker, a fast
        // panic, and the first os_log lines. The process-name predicate
        // resolves without a PID, so nothing has to wait on launch.
        let (panic_rx, log_child) = start_log_stream(
            host,
            sender.clone(),
            log_level,
            &process_name,
            native_logs,
            &self.udid,
        )
        .map_err(FailToRun::Launch)?;
        running.retain(log_child);

        let (child, pid) = launch_simulator_app(
            host,
            &self.udid,
            &bundle_id,
            &env_vars,
            options.arguments(),
            sender.clone(),
        )
        .await?;

        // Monitor the actual app process and classify crash vs normal exit.
        spawn_simulator_exit_monitor(
            host,
            sender,
            panic_rx,
            SimulatorExitContext {
                device_name: self.name.clone(),
                device_identifier: self.udid.clone(),
                bundle_id,
                process_name,
                pid,
                start_time,
                start_instant,
            },
            control,
            child,
        );

        Ok(running)
    }

    async fn scan(host: &Host) -> eyre::Result<Vec<Self>> {
        #[derive(Deserialize)]
        struct Runtime {
            identifier: String,
            version: Option<String>,
        }

        #[derive(Deserialize)]
        struct Root {
            devices: HashMap<String, Vec<AppleSimulator>>,
            runtimes: Vec<Runtime>,
        }

        let content = host.run("xcrun", ["simctl", "list", "--json"]).await?;

        let root = serde_json::from_str::<Root>(&content)?;

        let mut runtime_versions = HashMap::with_capacity(root.runtimes.len());
        for runtime in root.runtimes {
            let Some(version) = runtime.version.as_deref() else {
                warn!("simctl runtime {} reports no version", runtime.identifier);
                continue;
            };
            match parse_semver_version(version) {
                Ok(version) => {
                    runtime_versions.insert(runtime.identifier, version);
                }
                Err(error) => {
                    warn!("Ignoring simctl runtime {}: {error}", runtime.identifier);
                }
            }
        }

        let mut simulators = Vec::new();
        for (runtime_identifier, sims) in root.devices {
            for mut sim in sims {
                sim.runtime_version = runtime_versions.get(&runtime_identifier).cloned();
                sim.runtime_identifier = Some(runtime_identifier.clone());
                simulators.push(sim);
            }
        }

        Ok(simulators)
    }
}

impl AppleSimulator {
    /// Scan iOS simulators only.
    ///
    /// # Errors
    /// Returns an error if `simctl` cannot be queried for available simulators.
    pub async fn scan_ios(host: &Host) -> eyre::Result<Vec<Self>> {
        let ios_filter = |s: &Self| {
            s.is_available
                && s.runtime_identifier
                    .as_deref()
                    .is_some_and(|r| r.contains("SimRuntime.iOS-"))
        };

        let simulators = Self::scan(host).await?;
        let mut ios_sims: Vec<Self> = simulators.into_iter().filter(ios_filter).collect();
        let mut healthy: Vec<Self> = ios_sims
            .iter()
            .filter(|s| s.data_path.exists())
            .cloned()
            .collect();
        if !healthy.is_empty() {
            return Ok(healthy);
        }

        if ios_sims.is_empty() {
            return Ok(Vec::new());
        }

        warn!(
            "No healthy iOS simulators found (missing data paths). Attempting automatic simulator repair."
        );

        // Best-effort cleanup first: remove stale entries from unavailable runtimes.
        if let Err(error) = host.run("xcrun", ["simctl", "delete", "unavailable"]).await {
            warn!("Failed to delete unavailable simulators: {error}");
        }

        // Re-scan after cleanup.
        ios_sims = Self::scan(host)
            .await?
            .into_iter()
            .filter(ios_filter)
            .collect();
        healthy = ios_sims
            .iter()
            .filter(|s| s.data_path.exists())
            .cloned()
            .collect();
        if !healthy.is_empty() {
            return Ok(healthy);
        }

        // If still broken, create a fresh simulator from a template.
        if let Some(template) = ios_sims
            .iter()
            .find(|s| s.device_type_identifier.contains("iPhone"))
            .or_else(|| ios_sims.first())
            .cloned()
            && let Some(runtime) = template.runtime_identifier.as_deref()
        {
            let generated_name = format!("{} (WaterUI)", template.name);
            match host
                .run(
                    "xcrun",
                    [
                        "simctl",
                        "create",
                        &generated_name,
                        &template.device_type_identifier,
                        runtime,
                    ],
                )
                .await
            {
                Ok(udid) => {
                    info!(
                        "Created replacement iOS simulator: {} ({})",
                        generated_name,
                        udid.trim()
                    );
                }
                Err(error) => {
                    warn!("Failed to create replacement iOS simulator: {error}");
                }
            }
        }

        // Final re-scan: return only healthy simulators.
        Ok(Self::scan(host)
            .await?
            .into_iter()
            .filter(ios_filter)
            .filter(|s| s.data_path.exists())
            .collect())
    }

    /// Whether this simulator's runtime can run an app that requires `deployment_target`.
    ///
    /// A simulator `simctl` reported no runtime version for is treated as
    /// incapable: selection must never pick a runtime it cannot prove satisfies
    /// the app's deployment target.
    #[must_use]
    pub fn supports_deployment_target(&self, deployment_target: &Version) -> bool {
        self.runtime_version
            .as_ref()
            .is_some_and(|runtime| runtime >= deployment_target)
    }

    /// Select the iOS simulator to run `project`'s app on.
    ///
    /// Reads the app's `IPHONEOS_DEPLOYMENT_TARGET` from the project and
    /// considers only simulators whose runtime satisfies it, so an app is never
    /// built for minutes only to be rejected by `simctl install`.
    ///
    /// `device` is the `--device` query: a UDID, or a device name. A matched
    /// simulator whose runtime is below the target is rejected; a name matching
    /// several qualifying simulators is an error listing the candidates. With
    /// `None`, the first booted qualifying simulator wins, else the first
    /// qualifying one.
    ///
    /// # Errors
    /// Returns an error when the deployment target cannot be read from the
    /// project, when `simctl` cannot be queried, when a `device` query matches
    /// nothing or only simulators below the target or several qualifying ones,
    /// or when no simulator satisfies the target.
    pub async fn select_ios(project: &Project, device: Option<&str>) -> eyre::Result<Self> {
        let host = project.host();
        let (_, target) = apple_deployment_target(project, TargetPlatform::IOSSimulator).await?;
        let deployment_target = parse_semver_version(&target).wrap_err_with(|| {
            format!("Failed to parse the project's IPHONEOS_DEPLOYMENT_TARGET `{target}`")
        })?;
        Self::select_ios_with_target(host, Some(&deployment_target), device).await
    }

    /// Select an iOS simulator on `host`, optionally enforcing `deployment_target`.
    ///
    /// # Errors
    /// Returns an error when `simctl` cannot be queried, when a `device` query
    /// matches nothing or only simulators below `deployment_target` or several
    /// qualifying ones, or when no simulator satisfies `deployment_target`.
    pub async fn select_ios_with_target(
        host: &Host,
        deployment_target: Option<&Version>,
        device: Option<&str>,
    ) -> eyre::Result<Self> {
        let simulators = Self::scan_ios(host).await?;
        Self::select_with_target(&simulators, deployment_target, device)
    }

    /// Select a simulator from `simulators` able to run an app that requires
    /// `deployment_target`.
    #[cfg_attr(not(test), expect(dead_code))]
    fn select(
        simulators: &[Self],
        deployment_target: &Version,
        device: Option<&str>,
    ) -> eyre::Result<Self> {
        Self::select_with_target(simulators, Some(deployment_target), device)
    }

    /// Select a simulator from `simulators` able to run an app that requires
    /// `deployment_target` (when `Some`).
    fn select_with_target(
        simulators: &[Self],
        deployment_target: Option<&Version>,
        device: Option<&str>,
    ) -> eyre::Result<Self> {
        if let Some(query) = device {
            return Self::select_matching(simulators, deployment_target, query);
        }

        simulators
            .iter()
            .filter(|sim| {
                deployment_target.is_none_or(|target| sim.supports_deployment_target(target))
            })
            .min_by_key(|sim| usize::from(sim.state != "Booted"))
            .cloned()
            .ok_or_else(|| {
                deployment_target.map_or_else(
                    || eyre!("No iOS simulators available. Create one in Xcode."),
                    |target| no_qualifying_simulator_error(simulators, target),
                )
            })
    }

    /// Resolve an explicit `--device` query — a UDID or a device name — against
    /// `simulators`, honoring `deployment_target` when `Some`.
    fn select_matching(
        simulators: &[Self],
        deployment_target: Option<&Version>,
        query: &str,
    ) -> eyre::Result<Self> {
        let matches: Vec<&Self> = simulators
            .iter()
            .filter(|sim| sim.udid == query || sim.name == query)
            .collect();
        if matches.is_empty() {
            bail!("Device not found: {query}");
        }

        let qualifying: Vec<&Self> = matches
            .iter()
            .copied()
            .filter(|sim| {
                deployment_target.is_none_or(|target| sim.supports_deployment_target(target))
            })
            .collect();
        match qualifying.as_slice() {
            [sim] => Ok((*sim).clone()),
            [] => {
                let target = deployment_target
                    .expect("without a deployment target every matched simulator qualifies");
                Err(unqualified_simulator_error(&matches, target, query))
            }
            candidates => deployment_target.map_or_else(
                || {
                    Err(eyre!(
                        "Device \"{query}\" matches {} simulators; select one by UDID:{}",
                        candidates.len(),
                        simulator_candidates(candidates.iter().copied()),
                    ))
                },
                |target| Err(ambiguous_simulator_error(candidates, target, query)),
            ),
        }
    }

    /// `iOS <version>` when `simctl` reported one, else the raw runtime identifier.
    fn runtime_label(&self) -> String {
        self.runtime_version.as_ref().map_or_else(
            || {
                self.runtime_identifier
                    .clone()
                    .unwrap_or_else(|| String::from("an unknown runtime"))
            },
            |version| format!("iOS {version}"),
        )
    }
}

/// One line per simulator: `name (udid) — iOS version`.
fn simulator_candidates<'a>(simulators: impl IntoIterator<Item = &'a AppleSimulator>) -> String {
    use std::fmt::Write as _;
    simulators.into_iter().fold(String::new(), |mut out, sim| {
        write!(
            out,
            "\n  {} ({}) — {}",
            sim.name,
            sim.udid,
            sim.runtime_label()
        )
        .expect("writing to a String cannot fail");
        out
    })
}

/// Error for an explicit `--device` query whose matches all run a runtime below
/// `deployment_target`.
fn unqualified_simulator_error(
    matches: &[&AppleSimulator],
    deployment_target: &Version,
    query: &str,
) -> eyre::Report {
    if let [sim] = matches {
        return eyre!(
            "Simulator \"{}\" ({}) runs {}, but this app requires iOS {deployment_target} (IPHONEOS_DEPLOYMENT_TARGET)",
            sim.name,
            sim.udid,
            sim.runtime_label(),
        );
    }
    eyre!(
        "Device \"{query}\" matches {} simulators, but none can run this app, which requires iOS {deployment_target} (IPHONEOS_DEPLOYMENT_TARGET):{}",
        matches.len(),
        simulator_candidates(matches.iter().copied()),
    )
}

/// Error for a `--device` name matching several simulators that all satisfy
/// `deployment_target`: picking silently would ignore which device the user meant.
fn ambiguous_simulator_error(
    candidates: &[&AppleSimulator],
    deployment_target: &Version,
    query: &str,
) -> eyre::Report {
    eyre!(
        "Device \"{query}\" matches {} simulators that can run this app (iOS {deployment_target} or newer); select one by UDID:{}",
        candidates.len(),
        simulator_candidates(candidates.iter().copied()),
    )
}

/// Error for automatic selection when nothing in `simulators` satisfies
/// `deployment_target`.
fn no_qualifying_simulator_error(
    simulators: &[AppleSimulator],
    deployment_target: &Version,
) -> eyre::Report {
    if simulators.is_empty() {
        return eyre!("No iOS simulators available. Create one in Xcode.");
    }
    eyre!(
        "No iOS simulator can run this app: it requires iOS {deployment_target} (IPHONEOS_DEPLOYMENT_TARGET). Available simulators:{}",
        simulator_candidates(simulators.iter()),
    )
}

/// Capture a screenshot from an iOS simulator.
///
/// Uses `xcrun simctl io <udid> screenshot <output_path>` to capture
/// the current screen of the simulator.
///
/// # Errors
///
/// Returns an error if the screenshot command fails or the simulator
/// is not available.
pub async fn screenshot(host: &Host, udid: &str, output: &Path) -> eyre::Result<()> {
    host.run(
        "xcrun",
        [
            "simctl",
            "io",
            udid,
            "screenshot",
            output
                .to_str()
                .ok_or_else(|| eyre!("Invalid output path"))?,
        ],
    )
    .await?;
    Ok(())
}

/// Capture a screenshot from an iOS simulator and return the raw PNG bytes.
///
/// This is used for the diff workflow where we need in-memory screenshots.
///
/// # Errors
///
/// Returns an error if the screenshot command fails or the simulator is not available.
pub async fn screenshot_bytes(host: &Host, udid: &str) -> eyre::Result<Vec<u8>> {
    // Use "-" to output to stdout
    let output = host
        .output("xcrun", ["simctl", "io", udid, "screenshot", "-"])
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eyre::bail!("Failed to capture screenshot: {}", stderr.trim());
    }

    Ok(output.stdout)
}

/// Check if IDB (iOS Development Bridge) is installed.
///
/// IDB is required for gesture automation on iOS simulators.
async fn check_idb_installed(host: &Host) -> eyre::Result<()> {
    if host.which("idb").await.is_err() {
        eyre::bail!(
            "IDB (iOS Development Bridge) is not installed.\n\n\
            Gesture commands require IDB for iOS simulator automation.\n\n\
            To install IDB:\n\
            \x20 brew tap facebook/fb && brew install idb-companion\n\
            \x20 pipx install fb-idb --python python3.12\n\n\
            For more information: https://fbidb.io/"
        );
    }

    Ok(())
}

/// Perform a tap gesture on an iOS simulator at the specified coordinates.
///
/// Uses IDB (iOS Development Bridge) to send touch events to the simulator.
///
/// # Arguments
///
/// * `udid` - The simulator's unique device identifier
/// * `x` - X coordinate within the simulator screen
/// * `y` - Y coordinate within the simulator screen
///
/// # Errors
///
/// Returns an error if IDB is not installed or the tap fails.
pub async fn tap(host: &Host, udid: &str, x: u32, y: u32) -> eyre::Result<()> {
    check_idb_installed(host).await?;

    let output = host
        .output(
            "idb",
            ["ui", "tap", "--udid", udid, &x.to_string(), &y.to_string()],
        )
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eyre::bail!("Failed to tap: {}", stderr.trim());
    }

    Ok(())
}

/// Perform a swipe gesture on an iOS simulator.
///
/// Uses IDB (iOS Development Bridge) to send swipe events to the simulator.
///
/// # Arguments
///
/// * `udid` - The simulator's unique device identifier
/// * `from` - Starting coordinates (x, y)
/// * `to` - Ending coordinates (x, y)
/// * `duration_ms` - Duration of the swipe in milliseconds (optional)
///
/// # Errors
///
/// Returns an error if IDB is not installed or the swipe fails.
pub async fn swipe(
    host: &Host,
    udid: &str,
    from: (u32, u32),
    to: (u32, u32),
    duration_ms: Option<u32>,
) -> eyre::Result<()> {
    check_idb_installed(host).await?;

    let mut args = vec![
        "ui".to_string(),
        "swipe".to_string(),
        "--udid".to_string(),
        udid.to_string(),
        from.0.to_string(),
        from.1.to_string(),
        to.0.to_string(),
        to.1.to_string(),
    ];

    if let Some(duration) = duration_ms {
        // IDB uses duration in seconds as a float
        let duration_sec = f64::from(duration) / 1000.0;
        args.push("--duration".to_string());
        args.push(format!("{duration_sec:.2}"));
    }

    let output = host.output("idb", args).await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eyre::bail!("Failed to swipe: {}", stderr.trim());
    }

    Ok(())
}

/// Input text on an iOS simulator.
///
/// Uses IDB (iOS Development Bridge) to send text input to the simulator.
///
/// # Errors
///
/// Returns an error if IDB is not installed or the text input fails.
pub async fn text(host: &Host, udid: &str, input: &str) -> eyre::Result<()> {
    check_idb_installed(host).await?;

    let output = host
        .output("idb", ["ui", "text", "--udid", udid, input])
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eyre::bail!("Failed to input text: {}", stderr.trim());
    }

    Ok(())
}

/// Describe UI elements on the screen.
///
/// Uses IDB to get accessibility information about all UI elements.
/// Returns JSON string with element details (frame, label, type, etc.).
///
/// # Errors
///
/// Returns an error if IDB is not installed or the command fails.
pub async fn describe(host: &Host, udid: &str) -> eyre::Result<String> {
    check_idb_installed(host).await?;

    let output = host
        .output("idb", ["ui", "describe-all", "--udid", udid, "--json"])
        .await?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        eyre::bail!("Failed to describe UI: {}", stderr.trim());
    }

    let json = String::from_utf8_lossy(&output.stdout).to_string();
    Ok(json)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use semver::Version;

    use super::{AppleSimulator, simctl_launch_pid};
    use crate::utils::parse_semver_version;

    fn ios_simulator(name: &str, udid: &str, state: &str, runtime: &str) -> AppleSimulator {
        AppleSimulator {
            data_path: PathBuf::new(),
            data_path_size: None,
            log_path: PathBuf::new(),
            log_path_size: None,
            udid: udid.to_string(),
            is_available: true,
            device_type_identifier: "com.apple.CoreSimulator.SimDeviceType.iPhone-16-Pro"
                .to_string(),
            state: state.to_string(),
            name: name.to_string(),
            last_booted_at: None,
            runtime_identifier: Some(format!(
                "com.apple.CoreSimulator.SimRuntime.iOS-{}",
                runtime.replace('.', "-")
            )),
            runtime_version: Some(
                parse_semver_version(runtime).expect("test runtime version should parse"),
            ),
        }
    }

    fn target(version: &str) -> Version {
        parse_semver_version(version).expect("test target should parse")
    }

    #[test]
    fn simctl_launch_pid_parses_the_bundle_id_report() {
        assert_eq!(
            simctl_launch_pid("com.example.app: 12345", "com.example.app"),
            Some((12345, None))
        );
    }

    #[test]
    fn simctl_launch_pid_splits_a_report_joined_onto_app_output() {
        // simctl can print `<bundle id>: <pid>` joined onto the
        // application's last unterminated line: the pid is the report, the
        // text before it is application output.
        assert_eq!(
            simctl_launch_pid("last linecom.example.app: 12345", "com.example.app"),
            Some((12345, Some("last line")))
        );
    }

    #[test]
    fn simctl_launch_pid_rejects_a_longer_identifier() {
        // `com.example.app`'s report must not parse as `example.app`'s: the
        // bundle id is a dotted suffix of a longer identifier. (An undotted
        // overlap cannot be told apart from a report joined onto
        // unterminated application output, which is the case that matters.)
        assert_eq!(simctl_launch_pid("com.example.app: 5", "example.app"), None);
    }

    #[test]
    fn simctl_launch_pid_requires_the_bundle_id_prefix() {
        // Another bundle's report — and any application line that merely
        // ends in a number — is not this run's launch report.
        assert_eq!(
            simctl_launch_pid("com.other.app: 12345", "com.example.app"),
            None
        );
        assert_eq!(simctl_launch_pid("12345", "com.example.app"), None);
        assert_eq!(
            simctl_launch_pid("a log line: 12345", "com.example.app"),
            None
        );
    }

    #[test]
    fn simctl_launch_pid_returns_none_without_a_pid() {
        assert_eq!(
            simctl_launch_pid("com.example.app: not-a-pid", "com.example.app"),
            None
        );
    }

    #[cfg(unix)]
    #[test]
    fn delivered_stop_without_a_crash_report_exits_at_once() {
        use std::os::unix::fs::PermissionsExt as _;

        use crate::toolchain::testing::TestMachine;

        let machine = TestMachine::new();
        let invocations = machine.root().join("xcrun-invocations");
        let xcrun = machine.file(
            "bin/xcrun",
            "#!/bin/sh\n\
             printf '%s\\n' \"$*\" >> \"$WATERUI_TEST_XCRUN_LOG\"\n\
             exit 1\n",
        );
        std::fs::set_permissions(&xcrun, std::fs::Permissions::from_mode(0o755))
            .expect("make the xcrun recorder executable");
        let host = machine.host([("WATERUI_TEST_XCRUN_LOG", invocations.display().to_string())]);
        let crash_dir = machine.home().join("Library/Logs/DiagnosticReports");
        assert!(
            !crash_dir.exists(),
            "the test host has no crash reports from the real machine"
        );

        let context = super::SimulatorExitContext {
            device_name: "Test Simulator".to_string(),
            device_identifier: "TEST-UDID".to_string(),
            bundle_id: "dev.waterui.test".to_string(),
            process_name: "test-app".to_string(),
            pid: 1234,
            start_time: jiff::Timestamp::now(),
            start_instant: std::time::Instant::now(),
        };
        let (_panic_tx, panic_rx) = smol::channel::unbounded();
        let (sender, receiver) = smol::channel::unbounded();

        smol::block_on(super::report_simulator_exit(
            &host, &context, &panic_rx, &sender, true,
        ));

        assert!(matches!(
            receiver.try_recv(),
            Ok(crate::device::DeviceEvent::Exited(_))
        ));
        assert!(receiver.try_recv().is_err(), "the exit is the only event");
        assert!(
            !invocations.exists(),
            "a delivered stop without a crash report skips the log query"
        );
    }

    #[test]
    fn simulator_below_target_does_not_qualify() {
        let sim = ios_simulator("iPhone 16 Pro", "UDID-18", "Booted", "18.5");
        assert!(!sim.supports_deployment_target(&target("26.0")));
        assert!(sim.supports_deployment_target(&target("18.5")));
        assert!(sim.supports_deployment_target(&target("17.0")));
    }

    #[test]
    fn simulator_without_runtime_version_never_qualifies() {
        let mut sim = ios_simulator("iPhone 16 Pro", "UDID-X", "Booted", "18.5");
        sim.runtime_version = None;
        assert!(!sim.supports_deployment_target(&target("1.0")));
    }

    #[test]
    fn automatic_selection_prefers_booted_qualifying_simulator() {
        let sims = vec![
            ios_simulator("iPhone 16 Pro", "UDID-18-BOOTED", "Booted", "18.5"),
            ios_simulator("iPhone 16 Pro", "UDID-26-BOOTED", "Booted", "26.5"),
            ios_simulator("iPhone 16 Pro", "UDID-26-SHUTDOWN", "Shutdown", "26.5"),
        ];
        let selected = AppleSimulator::select(&sims, &target("26.0"), None)
            .expect("a qualifying booted simulator exists");
        assert_eq!(selected.udid, "UDID-26-BOOTED");
    }

    #[test]
    fn automatic_selection_falls_back_to_shutdown_qualifying_simulator() {
        let sims = vec![
            ios_simulator("iPhone 16 Pro", "UDID-18-BOOTED", "Booted", "18.5"),
            ios_simulator("iPhone 16 Pro", "UDID-26-SHUTDOWN", "Shutdown", "26.5"),
        ];
        let selected = AppleSimulator::select(&sims, &target("26.0"), None)
            .expect("a qualifying simulator exists");
        assert_eq!(selected.udid, "UDID-26-SHUTDOWN");
    }

    #[test]
    fn automatic_selection_names_target_when_nothing_qualifies() {
        let sims = vec![ios_simulator("iPhone 16 Pro", "UDID-18", "Booted", "18.5")];
        let error = AppleSimulator::select(&sims, &target("26.0"), None).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("26.0.0"), "{message}");
        assert!(message.contains("UDID-18"), "{message}");
    }

    #[test]
    fn explicit_device_below_target_is_rejected() {
        let sims = vec![ios_simulator("iPhone 16 Pro", "UDID-18", "Booted", "18.5")];
        let error = AppleSimulator::select(&sims, &target("26.0"), Some("UDID-18")).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("iPhone 16 Pro"), "{message}");
        assert!(message.contains("UDID-18"), "{message}");
        assert!(message.contains("18.5"), "{message}");
        assert!(message.contains("26.0.0"), "{message}");
    }

    #[test]
    fn explicit_name_selects_the_qualifying_simulator() {
        // Two same-named simulators on different runtimes: only the one
        // satisfying the target is a usable pick.
        let sims = vec![
            ios_simulator("iPhone 16 Pro", "UDID-18", "Booted", "18.5"),
            ios_simulator("iPhone 16 Pro", "UDID-26", "Shutdown", "26.5"),
        ];
        let selected = AppleSimulator::select(&sims, &target("26.0"), Some("iPhone 16 Pro"))
            .expect("exactly one match qualifies");
        assert_eq!(selected.udid, "UDID-26");
    }

    #[test]
    fn explicit_name_matching_several_qualifying_simulators_is_ambiguous() {
        let sims = vec![
            ios_simulator("iPhone 16 Pro", "UDID-26-A", "Booted", "26.5"),
            ios_simulator("iPhone 16 Pro", "UDID-26-B", "Shutdown", "26.5"),
        ];
        let error =
            AppleSimulator::select(&sims, &target("26.0"), Some("iPhone 16 Pro")).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("UDID-26-A"), "{message}");
        assert!(message.contains("UDID-26-B"), "{message}");
    }

    #[test]
    fn explicit_device_not_found() {
        let sims = vec![ios_simulator("iPhone 16 Pro", "UDID-26", "Booted", "26.5")];
        let error = AppleSimulator::select(&sims, &target("26.0"), Some("iPhone 17")).unwrap_err();
        assert!(error.to_string().contains("iPhone 17"));
    }
}
