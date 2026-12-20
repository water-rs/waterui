//! Headless Weston/Wayland smoke runner baked into the Hydrolysis Docker image.
//!
//! Launches a headless Weston compositor, builds and runs a Hydrolysis example
//! against it, captures the first rendered frame via `weston-screenshooter`
//! once the framebuffer diverges from a stabilized compositor baseline, and
//! reports typed early failures with the relevant logs attached.

use std::env;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const DEFAULT_EXAMPLE: &str = "wayland_smoke";
const DEFAULT_RUN_SECONDS: u64 = 15;
const DEFAULT_OUTPUT_WIDTH: u32 = 1920;
const DEFAULT_OUTPUT_HEIGHT: u32 = 1080;
const DEFAULT_OUTPUT_SCALE: u32 = 1;
const DEFAULT_WGPU_BACKEND: &str = "vulkan";
const DEFAULT_WORK_DIR: &str = "/work";
const DEFAULT_TMP_DIR: &str = "/tmp";
const CONTAINER_CARGO: &str = "/usr/local/cargo/bin/cargo";
const WAYLAND_SOCKET_NAME: &str = "wayland-1";
const POLL_ATTEMPTS: usize = 120;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const SCREENSHOOTER_TIMEOUT: Duration = Duration::from_millis(500);

fn main() -> ExitCode {
    match run_cli() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("hydrolysis-smoke failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run_cli() -> Result<(), SmokeError> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print_usage();
        return Ok(());
    }
    let config = SmokeConfig::from_lookup_and_args(|key| env::var(key).ok(), &args)?;
    run_smoke(&config)
}

fn print_usage() {
    println!(
        "Usage: hydrolysis-smoke [OPTIONS]\n\n\
         Options:\n  \
           --example <NAME>        Hydrolysis example to build and run (env: HYDROLYSIS_WAYLAND_EXAMPLE)\n  \
           --artifact <NAME>       Output artifact prefix (env: HYDROLYSIS_WAYLAND_ARTIFACT)\n  \
           --seconds <N>           Example run lifetime in seconds (env: HYDROLYSIS_WAYLAND_SECONDS)\n  \
           --width <PX>            Headless Weston output width (env: HYDROLYSIS_WAYLAND_OUTPUT_WIDTH)\n  \
           --height <PX>           Headless Weston output height (env: HYDROLYSIS_WAYLAND_OUTPUT_HEIGHT)\n  \
           --scale <N>             Headless Weston output scale (env: HYDROLYSIS_WAYLAND_OUTPUT_SCALE)\n  \
           --wgpu-backend <NAME>   WGPU_BACKEND value (env: HYDROLYSIS_WAYLAND_WGPU_BACKEND)\n  \
           --work-dir <PATH>       Repository root inside container (env: HYDROLYSIS_WAYLAND_WORK_DIR)\n  \
           -h, --help              Show this help message"
    );
}

/// Configuration for one headless Wayland smoke run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SmokeConfig {
    example: String,
    artifact: String,
    run_seconds: u64,
    output_width: u32,
    output_height: u32,
    output_scale: u32,
    wgpu_backend: String,
    work_dir: PathBuf,
    target_dir: PathBuf,
    runtime_tmp_dir: PathBuf,
    cargo_bin: PathBuf,
}

struct ParsedConfigInputs {
    example: String,
    artifact: Option<String>,
    run_seconds: u64,
    output_width: u32,
    output_height: u32,
    output_scale: u32,
    wgpu_backend: String,
    work_dir: PathBuf,
    target_dir: Option<PathBuf>,
    runtime_tmp_dir: PathBuf,
    cargo_bin: PathBuf,
}

impl ParsedConfigInputs {
    fn from_lookup(lookup: &impl Fn(&str) -> Option<String>) -> Result<Self, SmokeError> {
        Ok(Self {
            example: lookup_nonempty(lookup, "HYDROLYSIS_WAYLAND_EXAMPLE")
                .unwrap_or_else(|| DEFAULT_EXAMPLE.to_owned()),
            artifact: lookup_nonempty(lookup, "HYDROLYSIS_WAYLAND_ARTIFACT"),
            run_seconds: parse_u64_env(
                "HYDROLYSIS_WAYLAND_SECONDS",
                lookup_nonempty(lookup, "HYDROLYSIS_WAYLAND_SECONDS").as_deref(),
                DEFAULT_RUN_SECONDS,
            )?,
            output_width: parse_u32_env(
                "HYDROLYSIS_WAYLAND_OUTPUT_WIDTH",
                lookup_nonempty(lookup, "HYDROLYSIS_WAYLAND_OUTPUT_WIDTH").as_deref(),
                DEFAULT_OUTPUT_WIDTH,
            )?,
            output_height: parse_u32_env(
                "HYDROLYSIS_WAYLAND_OUTPUT_HEIGHT",
                lookup_nonempty(lookup, "HYDROLYSIS_WAYLAND_OUTPUT_HEIGHT").as_deref(),
                DEFAULT_OUTPUT_HEIGHT,
            )?,
            output_scale: parse_u32_env(
                "HYDROLYSIS_WAYLAND_OUTPUT_SCALE",
                lookup_nonempty(lookup, "HYDROLYSIS_WAYLAND_OUTPUT_SCALE").as_deref(),
                DEFAULT_OUTPUT_SCALE,
            )?,
            wgpu_backend: lookup_nonempty(lookup, "HYDROLYSIS_WAYLAND_WGPU_BACKEND")
                .unwrap_or_else(|| DEFAULT_WGPU_BACKEND.to_owned()),
            work_dir: lookup_nonempty(lookup, "HYDROLYSIS_WAYLAND_WORK_DIR")
                .map_or_else(|| PathBuf::from(DEFAULT_WORK_DIR), PathBuf::from),
            target_dir: lookup_nonempty(lookup, "CARGO_TARGET_DIR").map(PathBuf::from),
            runtime_tmp_dir: lookup_nonempty(lookup, "HYDROLYSIS_WAYLAND_TMP_DIR")
                .map_or_else(|| PathBuf::from(DEFAULT_TMP_DIR), PathBuf::from),
            cargo_bin: lookup_nonempty(lookup, "CARGO")
                .map_or_else(default_cargo_bin, PathBuf::from),
        })
    }

    fn apply_args(&mut self, args: &[String]) -> Result<(), SmokeError> {
        let mut index = 0;
        while index < args.len() {
            let flag = args[index].as_str();
            let value =
                args.get(index + 1)
                    .map(String::as_str)
                    .ok_or_else(|| SmokeError::InvalidArg {
                        arg: flag.to_owned(),
                        reason: "expected a value after flag".to_owned(),
                    })?;
            match flag {
                "--example" => value.clone_into(&mut self.example),
                "--artifact" => self.artifact = (!value.is_empty()).then(|| value.to_owned()),
                "--seconds" => self.run_seconds = parse_u64_arg("--seconds", value)?,
                "--width" => self.output_width = parse_u32_arg("--width", value)?,
                "--height" => self.output_height = parse_u32_arg("--height", value)?,
                "--scale" => self.output_scale = parse_u32_arg("--scale", value)?,
                "--wgpu-backend" => value.clone_into(&mut self.wgpu_backend),
                "--work-dir" => self.work_dir = PathBuf::from(value),
                "--target-dir" => self.target_dir = Some(PathBuf::from(value)),
                other => {
                    return Err(SmokeError::InvalidArg {
                        arg: other.to_owned(),
                        reason: "unknown option".to_owned(),
                    });
                }
            }
            index += 2;
        }
        Ok(())
    }
}

impl SmokeConfig {
    fn from_lookup_and_args(
        lookup: impl Fn(&str) -> Option<String>,
        args: &[String],
    ) -> Result<Self, SmokeError> {
        let mut inputs = ParsedConfigInputs::from_lookup(&lookup)?;
        inputs.apply_args(args)?;

        let resolved_target_dir = inputs
            .target_dir
            .unwrap_or_else(|| inputs.work_dir.join("target"));
        let resolved_artifact = inputs.artifact.unwrap_or_else(|| inputs.example.clone());

        Ok(Self {
            example: inputs.example,
            artifact: resolved_artifact,
            run_seconds: inputs.run_seconds,
            output_width: inputs.output_width,
            output_height: inputs.output_height,
            output_scale: inputs.output_scale,
            wgpu_backend: inputs.wgpu_backend,
            work_dir: inputs.work_dir,
            target_dir: resolved_target_dir,
            runtime_tmp_dir: inputs.runtime_tmp_dir,
            cargo_bin: inputs.cargo_bin,
        })
    }

    fn paths(&self) -> SmokePaths {
        let scripts_dir = self.work_dir.join("backends/hydrolysis/scripts");
        let xdg_runtime_dir = self.runtime_tmp_dir.join("xdg-runtime");
        let wayland_socket = xdg_runtime_dir.join(WAYLAND_SOCKET_NAME);
        let example_binary = self
            .target_dir
            .join("debug")
            .join("examples")
            .join(&self.example);

        SmokePaths {
            screenshot: scripts_dir.join(format!("{}.png", self.artifact)),
            app_log: scripts_dir.join(format!("{}_app.log", self.artifact)),
            weston_log_out: scripts_dir.join(format!("{}_weston.log", self.artifact)),
            screenshooter_log_out: scripts_dir.join(format!("{}_screenshooter.log", self.artifact)),
            weston_log: self.runtime_tmp_dir.join("weston.log"),
            screenshooter_log: self.runtime_tmp_dir.join("weston-screenshot.log"),
            weston_config: self.runtime_tmp_dir.join("weston-smoke.ini"),
            baseline_screenshot: scripts_dir.join(format!("{}_baseline.png", self.artifact)),
            probe_screenshot: scripts_dir.join(format!("{}_probe.png", self.artifact)),
            candidate_screenshot: scripts_dir.join(format!("{}_candidate.png", self.artifact)),
            scripts_dir,
            xdg_runtime_dir,
            wayland_socket,
            example_binary,
        }
    }
}

fn default_cargo_bin() -> PathBuf {
    let container_cargo = Path::new(CONTAINER_CARGO);
    if container_cargo.is_file() {
        container_cargo.to_path_buf()
    } else {
        PathBuf::from("cargo")
    }
}

fn lookup_nonempty(lookup: &impl Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    lookup(key).filter(|value| !value.is_empty())
}

fn parse_u64_env(name: &str, value: Option<&str>, default: u64) -> Result<u64, SmokeError> {
    value.map_or(Ok(default), |raw| {
        raw.parse::<u64>().map_err(|err| SmokeError::InvalidEnv {
            name: name.to_owned(),
            value: raw.to_owned(),
            reason: err.to_string(),
        })
    })
}

fn parse_u32_env(name: &str, value: Option<&str>, default: u32) -> Result<u32, SmokeError> {
    value.map_or(Ok(default), |raw| {
        raw.parse::<u32>().map_err(|err| SmokeError::InvalidEnv {
            name: name.to_owned(),
            value: raw.to_owned(),
            reason: err.to_string(),
        })
    })
}

fn parse_u64_arg(arg: &str, raw: &str) -> Result<u64, SmokeError> {
    raw.parse::<u64>().map_err(|err| SmokeError::InvalidArg {
        arg: arg.to_owned(),
        reason: err.to_string(),
    })
}

fn parse_u32_arg(arg: &str, raw: &str) -> Result<u32, SmokeError> {
    raw.parse::<u32>().map_err(|err| SmokeError::InvalidArg {
        arg: arg.to_owned(),
        reason: err.to_string(),
    })
}

/// Filesystem paths used throughout a smoke run.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SmokePaths {
    scripts_dir: PathBuf,
    screenshot: PathBuf,
    app_log: PathBuf,
    weston_log_out: PathBuf,
    screenshooter_log_out: PathBuf,
    weston_log: PathBuf,
    screenshooter_log: PathBuf,
    weston_config: PathBuf,
    baseline_screenshot: PathBuf,
    probe_screenshot: PathBuf,
    candidate_screenshot: PathBuf,
    xdg_runtime_dir: PathBuf,
    wayland_socket: PathBuf,
    example_binary: PathBuf,
}

/// Named failure modes for `hydrolysis-smoke`.
#[derive(Debug)]
#[non_exhaustive]
enum SmokeError {
    InvalidEnv {
        name: String,
        value: String,
        reason: String,
    },
    InvalidArg {
        arg: String,
        reason: String,
    },
    PrepareRuntimeDir {
        path: PathBuf,
        source: io::Error,
    },
    WriteWestonConfig {
        path: PathBuf,
        source: io::Error,
    },
    SpawnWeston {
        source: io::Error,
    },
    WestonExitedEarly {
        status: ExitStatus,
        weston_log: String,
    },
    WestonSocketTimeout {
        socket: PathBuf,
        weston_log: String,
    },
    BuildExampleFailed {
        example: String,
        status: Option<ExitStatus>,
        reason: Option<io::Error>,
    },
    BaselineTimeout {
        screenshooter_log: String,
        weston_log: String,
    },
    SpawnExample {
        binary: PathBuf,
        source: io::Error,
    },
    ExampleExitedEarly {
        example: String,
        status: ExitStatus,
        app_log: String,
        weston_log: String,
    },
    FirstFrameTimeout {
        example: String,
        app_log: String,
        screenshooter_log: String,
        weston_log: String,
    },
    ExampleFailed {
        example: String,
        status: ExitStatus,
        app_log: String,
    },
    Io {
        context: String,
        source: io::Error,
    },
}

impl fmt::Display for SmokeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidEnv {
                name,
                value,
                reason,
            } => write!(f, "invalid environment variable {name}={value:?}: {reason}"),
            Self::InvalidArg { arg, reason } => write!(f, "invalid argument {arg}: {reason}"),
            Self::PrepareRuntimeDir { path, source } => {
                write!(
                    f,
                    "failed to prepare XDG_RUNTIME_DIR {}: {source}",
                    path.display()
                )
            }
            Self::WriteWestonConfig { path, source } => {
                write!(
                    f,
                    "failed to write Weston config {}: {source}",
                    path.display()
                )
            }
            Self::SpawnWeston { source } => write!(f, "failed to spawn weston: {source}"),
            Self::WestonExitedEarly { status, weston_log } => {
                write!(
                    f,
                    "weston exited before creating socket ({status})\n--- weston log ---\n{weston_log}"
                )
            }
            Self::WestonSocketTimeout { socket, weston_log } => {
                write!(
                    f,
                    "weston did not create socket {}\n--- weston log ---\n{weston_log}",
                    socket.display()
                )
            }
            Self::BuildExampleFailed {
                example,
                status,
                reason,
            } => match (status, reason) {
                (Some(status), _) => {
                    write!(f, "cargo build failed for example {example} ({status})")
                }
                (None, Some(err)) => write!(
                    f,
                    "failed to invoke cargo build for example {example}: {err}"
                ),
                (None, None) => write!(f, "cargo build failed for example {example}"),
            },
            Self::BaselineTimeout {
                screenshooter_log,
                weston_log,
            } => write!(
                f,
                "failed to capture baseline wayland screenshot\n--- screenshooter log ---\n{screenshooter_log}\n--- weston log ---\n{weston_log}"
            ),
            Self::SpawnExample { binary, source } => {
                write!(f, "failed to spawn example {}: {source}", binary.display())
            }
            Self::ExampleExitedEarly {
                example,
                status,
                app_log,
                weston_log,
            } => write!(
                f,
                "{example} exited before screenshot capture ({status})\n--- app log ---\n{app_log}\n--- weston log ---\n{weston_log}"
            ),
            Self::FirstFrameTimeout {
                example,
                app_log,
                screenshooter_log,
                weston_log,
            } => write!(
                f,
                "{example} timed out waiting for a non-baseline screenshot\n--- app log ---\n{app_log}\n--- screenshooter log ---\n{screenshooter_log}\n--- weston log ---\n{weston_log}"
            ),
            Self::ExampleFailed {
                example,
                status,
                app_log,
            } => write!(
                f,
                "{example} exited with failure status ({status})\n--- app log ---\n{app_log}"
            ),
            Self::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for SmokeError {}

/// RAII cleanup guard ensuring child processes are stopped, logs are persisted,
/// and transient screenshot files are removed regardless of exit path.
struct SmokeGuard<'a> {
    paths: &'a SmokePaths,
    weston: Option<Child>,
    app: Option<Child>,
}

impl<'a> SmokeGuard<'a> {
    const fn new(paths: &'a SmokePaths) -> Self {
        Self {
            paths,
            weston: None,
            app: None,
        }
    }

    fn terminate_child(slot: &mut Option<Child>) {
        if let Some(mut child) = slot.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for SmokeGuard<'_> {
    fn drop(&mut self) {
        Self::terminate_child(&mut self.app);
        Self::terminate_child(&mut self.weston);

        copy_if_present(&self.paths.weston_log, &self.paths.weston_log_out);
        copy_if_present(
            &self.paths.screenshooter_log,
            &self.paths.screenshooter_log_out,
        );

        let _ = fs::remove_file(&self.paths.baseline_screenshot);
        let _ = fs::remove_file(&self.paths.probe_screenshot);
        let _ = fs::remove_file(&self.paths.candidate_screenshot);
        remove_raw_weston_screenshots(&self.paths.scripts_dir);
    }
}

fn copy_if_present(src: &Path, dst: &Path) {
    if src.exists() {
        let _ = fs::copy(src, dst);
    }
}

fn run_smoke(config: &SmokeConfig) -> Result<(), SmokeError> {
    let paths = config.paths();
    let mut guard = SmokeGuard::new(&paths);

    prepare_runtime_dir(&paths.xdg_runtime_dir)?;
    let _ = fs::remove_file(&paths.wayland_socket);
    write_weston_config(config, &paths.weston_config)?;

    guard.weston = Some(spawn_weston(&paths)?);
    wait_for_wayland_socket(&mut guard, &paths)?;

    build_example(config)?;

    for path in [
        &paths.screenshot,
        &paths.baseline_screenshot,
        &paths.probe_screenshot,
        &paths.candidate_screenshot,
    ] {
        let _ = fs::remove_file(path);
    }

    capture_baseline(&paths)?;
    stabilize_baseline(&paths)?;

    guard.app = Some(spawn_example(config, &paths)?);
    capture_first_frame(&mut guard, config, &paths)?;

    let app_child = guard
        .app
        .take()
        .expect("app child remains present until waited");
    wait_for_example_exit(app_child, config, &paths)?;

    println!(
        "{} screenshot: {}",
        config.example,
        paths.screenshot.display()
    );
    Ok(())
}

fn prepare_runtime_dir(dir: &Path) -> Result<(), SmokeError> {
    let prepare_error = |source| SmokeError::PrepareRuntimeDir {
        path: dir.to_path_buf(),
        source,
    };
    fs::create_dir_all(dir).map_err(prepare_error)?;
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(prepare_error)?;
    Ok(())
}

#[cfg(unix)]
fn is_unix_socket(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    fs::metadata(path).is_ok_and(|meta| meta.file_type().is_socket())
}

#[cfg(not(unix))]
fn is_unix_socket(path: &Path) -> bool {
    path.exists()
}

fn weston_config_contents(config: &SmokeConfig) -> String {
    format!(
        "[core]\n\
         backend=headless-backend.so\n\
         shell=kiosk-shell.so\n\
         idle-time=0\n\
         modules=screen-share.so\n\n\
         [output]\n\
         name=headless\n\
         mode={}x{}\n\
         scale={}\n",
        config.output_width, config.output_height, config.output_scale
    )
}

fn write_weston_config(config: &SmokeConfig, path: &Path) -> Result<(), SmokeError> {
    fs::write(path, weston_config_contents(config)).map_err(|source| {
        SmokeError::WriteWestonConfig {
            path: path.to_path_buf(),
            source,
        }
    })
}

fn spawn_weston(paths: &SmokePaths) -> Result<Child, SmokeError> {
    let mut cmd = Command::new("weston");
    cmd.arg(format!("--socket={WAYLAND_SOCKET_NAME}"))
        .arg("--renderer=pixman")
        .arg(format!("--config={}", paths.weston_config.display()))
        .arg("--debug")
        .arg(format!("--log={}", paths.weston_log.display()))
        .env("XDG_RUNTIME_DIR", &paths.xdg_runtime_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
        .map_err(|source| SmokeError::SpawnWeston { source })
}

fn wait_for_wayland_socket(
    guard: &mut SmokeGuard<'_>,
    paths: &SmokePaths,
) -> Result<(), SmokeError> {
    for _ in 0..POLL_ATTEMPTS {
        if is_unix_socket(&paths.wayland_socket) {
            return Ok(());
        }
        if let Some(weston) = guard.weston.as_mut()
            && let Some(status) = weston.try_wait().map_err(|source| SmokeError::Io {
                context: "failed to poll weston status".to_owned(),
                source,
            })?
        {
            guard.weston = None;
            return Err(SmokeError::WestonExitedEarly {
                status,
                weston_log: read_log_lossy(&paths.weston_log),
            });
        }
        thread::sleep(POLL_INTERVAL);
    }

    Err(SmokeError::WestonSocketTimeout {
        socket: paths.wayland_socket.clone(),
        weston_log: read_log_lossy(&paths.weston_log),
    })
}

fn build_example(config: &SmokeConfig) -> Result<(), SmokeError> {
    let status = Command::new(&config.cargo_bin)
        .current_dir(&config.work_dir)
        .args([
            "build",
            "--locked",
            "-p",
            "hydrolysis",
            "--example",
            &config.example,
            "--features",
            "gpu,testing",
        ])
        .status()
        .map_err(|err| SmokeError::BuildExampleFailed {
            example: config.example.clone(),
            status: None,
            reason: Some(err),
        })?;
    if !status.success() {
        return Err(SmokeError::BuildExampleFailed {
            example: config.example.clone(),
            status: Some(status),
            reason: None,
        });
    }
    Ok(())
}

fn capture_baseline(paths: &SmokePaths) -> Result<(), SmokeError> {
    for _ in 0..POLL_ATTEMPTS {
        if capture_screenshot(paths, &paths.baseline_screenshot)
            && is_nonempty_file(&paths.baseline_screenshot)
        {
            return Ok(());
        }
        thread::sleep(POLL_INTERVAL);
    }
    Err(SmokeError::BaselineTimeout {
        screenshooter_log: read_log_lossy(&paths.screenshooter_log),
        weston_log: read_log_lossy(&paths.weston_log),
    })
}

fn stabilize_baseline(paths: &SmokePaths) -> Result<(), SmokeError> {
    for _ in 0..POLL_ATTEMPTS {
        let captured = capture_screenshot(paths, &paths.probe_screenshot);
        if captured && files_equal(&paths.baseline_screenshot, &paths.probe_screenshot)? {
            let _ = fs::remove_file(&paths.probe_screenshot);
            return Ok(());
        }
        if is_nonempty_file(&paths.probe_screenshot) {
            fs::rename(&paths.probe_screenshot, &paths.baseline_screenshot).map_err(|source| {
                SmokeError::Io {
                    context: format!(
                        "failed to promote {} to {}",
                        paths.probe_screenshot.display(),
                        paths.baseline_screenshot.display()
                    ),
                    source,
                }
            })?;
        }
        thread::sleep(POLL_INTERVAL);
    }
    Ok(())
}

fn spawn_example(config: &SmokeConfig, paths: &SmokePaths) -> Result<Child, SmokeError> {
    let log_stdout = File::create(&paths.app_log).map_err(|source| SmokeError::Io {
        context: format!("failed to create app log {}", paths.app_log.display()),
        source,
    })?;
    let log_stderr = log_stdout.try_clone().map_err(|source| SmokeError::Io {
        context: format!("failed to clone app log handle {}", paths.app_log.display()),
        source,
    })?;

    Command::new(&paths.example_binary)
        .current_dir(&config.work_dir)
        .env("XDG_RUNTIME_DIR", &paths.xdg_runtime_dir)
        .env("WAYLAND_DISPLAY", WAYLAND_SOCKET_NAME)
        .env("WGPU_BACKEND", &config.wgpu_backend)
        .env("HYDROLYSIS_WAYLAND_SECONDS", config.run_seconds.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_stdout))
        .stderr(Stdio::from(log_stderr))
        .spawn()
        .map_err(|source| SmokeError::SpawnExample {
            binary: paths.example_binary.clone(),
            source,
        })
}

fn capture_first_frame(
    guard: &mut SmokeGuard<'_>,
    config: &SmokeConfig,
    paths: &SmokePaths,
) -> Result<(), SmokeError> {
    for _ in 0..POLL_ATTEMPTS {
        if let Some(app) = guard.app.as_mut()
            && let Some(status) = app.try_wait().map_err(|source| SmokeError::Io {
                context: format!("failed to poll {} exit status", config.example),
                source,
            })?
        {
            guard.app = None;
            return Err(SmokeError::ExampleExitedEarly {
                example: config.example.clone(),
                status,
                app_log: read_log_lossy(&paths.app_log),
                weston_log: read_log_lossy(&paths.weston_log),
            });
        }

        if capture_screenshot(paths, &paths.candidate_screenshot)
            && !files_equal(&paths.baseline_screenshot, &paths.candidate_screenshot)?
        {
            fs::rename(&paths.candidate_screenshot, &paths.screenshot).map_err(|source| {
                SmokeError::Io {
                    context: format!(
                        "failed to move {} to {}",
                        paths.candidate_screenshot.display(),
                        paths.screenshot.display()
                    ),
                    source,
                }
            })?;
            return Ok(());
        }
        thread::sleep(POLL_INTERVAL);
    }

    Err(SmokeError::FirstFrameTimeout {
        example: config.example.clone(),
        app_log: read_log_lossy(&paths.app_log),
        screenshooter_log: read_log_lossy(&paths.screenshooter_log),
        weston_log: read_log_lossy(&paths.weston_log),
    })
}

fn wait_for_example_exit(
    mut app: Child,
    config: &SmokeConfig,
    paths: &SmokePaths,
) -> Result<(), SmokeError> {
    let status = app.wait().map_err(|source| SmokeError::Io {
        context: format!("failed to wait for {}", config.example),
        source,
    })?;
    if !status.success() {
        return Err(SmokeError::ExampleFailed {
            example: config.example.clone(),
            status,
            app_log: read_log_lossy(&paths.app_log),
        });
    }
    Ok(())
}

fn capture_screenshot(paths: &SmokePaths, output_path: &Path) -> bool {
    remove_raw_weston_screenshots(&paths.scripts_dir);
    let Ok(log_stdout) = File::create(&paths.screenshooter_log) else {
        return false;
    };
    let Ok(log_stderr) = log_stdout.try_clone() else {
        return false;
    };

    let Ok(child) = Command::new("weston-screenshooter")
        .current_dir(&paths.scripts_dir)
        .env("XDG_RUNTIME_DIR", &paths.xdg_runtime_dir)
        .env("WAYLAND_DISPLAY", WAYLAND_SOCKET_NAME)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_stdout))
        .stderr(Stdio::from(log_stderr))
        .spawn()
    else {
        return false;
    };

    let Ok(Some(status)) = wait_with_timeout(child, SCREENSHOOTER_TIMEOUT) else {
        return false;
    };
    if !status.success() {
        return false;
    }

    let Some(latest) = find_latest_nonempty_screenshot(&paths.scripts_dir) else {
        return false;
    };
    fs::rename(latest, output_path).is_ok()
}

fn wait_with_timeout(mut child: Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn is_weston_raw_screenshot_name(name: &OsStr) -> bool {
    let Some(text) = name.to_str() else {
        return false;
    };
    text.starts_with("wayland-screenshot-")
        && Path::new(text)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("png"))
}

fn remove_raw_weston_screenshots(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if is_weston_raw_screenshot_name(&entry.file_name()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn find_latest_nonempty_screenshot(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        if !is_weston_raw_screenshot_name(&entry.file_name()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let replace = best.as_ref().is_none_or(|(best_time, best_path)| {
            modified > *best_time || (modified == *best_time && entry.path() > *best_path)
        });
        if replace {
            best = Some((modified, entry.path()));
        }
    }
    best.map(|(_, path)| path)
}

fn is_nonempty_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() > 0)
}

fn files_equal(a: &Path, b: &Path) -> Result<bool, SmokeError> {
    let left = fs::read(a).map_err(|source| SmokeError::Io {
        context: format!("failed to read {}", a.display()),
        source,
    })?;
    let right = fs::read(b).map_err(|source| SmokeError::Io {
        context: format!("failed to read {}", b.display()),
        source,
    })?;
    Ok(left == right)
}

fn read_log_lossy(path: &Path) -> String {
    fs::read(path).map_or_else(
        |_| String::from("<missing>"),
        |bytes| String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(prefix: &str) -> PathBuf {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!(
            "hydrolysis-smoke-test-{prefix}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        path
    }

    #[cfg(unix)]
    #[test]
    fn preparing_an_existing_runtime_directory_restricts_its_permissions() {
        let dir = temp_dir("runtime");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("set initial mode");
        prepare_runtime_dir(&dir).expect("prepare runtime directory");
        let mode = fs::metadata(&dir)
            .expect("runtime directory")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
        fs::remove_dir(&dir).expect("remove empty runtime directory");
    }

    #[test]
    fn config_uses_defaults_and_falls_back_artifact_to_example() {
        let env_map: HashMap<&str, &str> = HashMap::from([("HYDROLYSIS_WAYLAND_ARTIFACT", "")]);
        let config =
            SmokeConfig::from_lookup_and_args(|key| env_map.get(key).map(|v| (*v).to_owned()), &[])
                .expect("default config resolves");

        assert_eq!(config.example, "wayland_smoke");
        assert_eq!(config.artifact, "wayland_smoke");
        assert_eq!(config.run_seconds, 15);
        assert_eq!(config.output_width, 1920);
        assert_eq!(config.output_height, 1080);
        assert_eq!(config.output_scale, 1);
        assert_eq!(config.wgpu_backend, "vulkan");
        assert_eq!(config.work_dir, PathBuf::from("/work"));
        assert_eq!(config.target_dir, PathBuf::from("/work/target"));
    }

    #[test]
    fn config_applies_env_and_cli_overrides_and_rejects_invalid_numbers() {
        let env_map = HashMap::from([
            ("HYDROLYSIS_WAYLAND_EXAMPLE", "wayland_showcase"),
            ("HYDROLYSIS_WAYLAND_SECONDS", "9"),
            ("CARGO_TARGET_DIR", "/cache/target"),
        ]);
        let args = vec![
            "--artifact".to_owned(),
            "custom_shot".to_owned(),
            "--width".to_owned(),
            "1280".to_owned(),
            "--height".to_owned(),
            "720".to_owned(),
            "--scale".to_owned(),
            "2".to_owned(),
        ];
        let config = SmokeConfig::from_lookup_and_args(
            |key| env_map.get(key).map(|v| (*v).to_owned()),
            &args,
        )
        .expect("overridden config resolves");

        assert_eq!(config.example, "wayland_showcase");
        assert_eq!(config.artifact, "custom_shot");
        assert_eq!(config.run_seconds, 9);
        assert_eq!(config.output_width, 1280);
        assert_eq!(config.output_height, 720);
        assert_eq!(config.output_scale, 2);
        assert_eq!(config.target_dir, PathBuf::from("/cache/target"));

        let bad_env = HashMap::from([("HYDROLYSIS_WAYLAND_SECONDS", "not-a-number")]);
        let err =
            SmokeConfig::from_lookup_and_args(|key| bad_env.get(key).map(|v| (*v).to_owned()), &[])
                .expect_err("invalid integer env should fail");
        assert!(matches!(
            err,
            SmokeError::InvalidEnv { ref name, .. } if name == "HYDROLYSIS_WAYLAND_SECONDS"
        ));
    }

    #[test]
    fn weston_config_matches_headless_kiosk_settings() {
        let config = SmokeConfig::from_lookup_and_args(|_| None, &[]).expect("default config");
        let ini = weston_config_contents(&config);
        assert!(ini.contains("backend=headless-backend.so\n"));
        assert!(ini.contains("shell=kiosk-shell.so\n"));
        assert!(ini.contains("modules=screen-share.so\n"));
        assert!(ini.contains("mode=1920x1080\n"));
        assert!(ini.contains("scale=1\n"));
    }

    #[test]
    fn find_latest_nonempty_screenshot_ignores_empty_and_unrelated_files() {
        let dir = temp_dir("latest");
        fs::write(dir.join("wayland-screenshot-000.png"), b"").expect("write empty png");
        fs::write(dir.join("other.png"), b"123").expect("write unrelated png");
        let first = dir.join("wayland-screenshot-001.png");
        fs::write(&first, b"first").expect("write first png");
        thread::sleep(Duration::from_millis(20));
        let second = dir.join("wayland-screenshot-002.png");
        fs::write(&second, b"second").expect("write second png");

        let found =
            find_latest_nonempty_screenshot(&dir).expect("finds newest non-empty screenshot");
        assert_eq!(found, second);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn smoke_guard_persists_logs_and_cleans_transient_screenshots_on_drop() {
        let root = temp_dir("guard");
        let tmp = root.join("tmp");
        fs::create_dir_all(&tmp).expect("create tmp");

        let env_map = HashMap::from([
            (
                "HYDROLYSIS_WAYLAND_WORK_DIR",
                root.to_string_lossy().into_owned(),
            ),
            (
                "HYDROLYSIS_WAYLAND_TMP_DIR",
                tmp.to_string_lossy().into_owned(),
            ),
        ]);
        let config =
            SmokeConfig::from_lookup_and_args(|k| env_map.get(k).cloned(), &[]).expect("config");
        let paths = config.paths();
        fs::create_dir_all(&paths.scripts_dir).expect("create scripts dir");

        fs::write(&paths.weston_log, b"weston ok").expect("write weston log");
        fs::write(&paths.screenshooter_log, b"shot ok").expect("write shooter log");
        fs::write(&paths.baseline_screenshot, b"base").expect("write baseline");
        fs::write(&paths.probe_screenshot, b"probe").expect("write probe");
        fs::write(&paths.candidate_screenshot, b"cand").expect("write candidate");
        let stray = paths.scripts_dir.join("wayland-screenshot-123.png");
        fs::write(&stray, b"stray").expect("write stray");
        fs::write(&paths.screenshot, b"final").expect("write final");

        {
            let _guard = SmokeGuard::new(&paths);
        }

        assert_eq!(
            fs::read_to_string(&paths.weston_log_out).expect("weston log persisted"),
            "weston ok"
        );
        assert_eq!(
            fs::read_to_string(&paths.screenshooter_log_out).expect("shooter log persisted"),
            "shot ok"
        );
        assert!(!paths.baseline_screenshot.exists());
        assert!(!paths.probe_screenshot.exists());
        assert!(!paths.candidate_screenshot.exists());
        assert!(!stray.exists());
        assert!(paths.screenshot.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn files_equal_compares_bytes() {
        let dir = temp_dir("cmp");
        let a = dir.join("a.png");
        let b = dir.join("b.png");
        let c = dir.join("c.png");
        fs::write(&a, b"abc").expect("write a");
        fs::write(&b, b"abc").expect("write b");
        fs::write(&c, b"abd").expect("write c");

        assert!(files_equal(&a, &b).expect("compare a and b"));
        assert!(!files_equal(&a, &c).expect("compare a and c"));

        let _ = fs::remove_dir_all(&dir);
    }
}
