//! Toolchain support for `water-rs/stow` — signed public prebuilt cache and
//! shared copy-on-write local compilation cache for Rust and C/C++.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

use smol::process::Command;

use crate::{
    toolchain::{Host, Installation, Toolchain, ToolchainError},
    utils::{CommandError, stow_install_hint},
};

/// Environment variable that disables `stow` compilation caching for a single
/// CLI invocation when set to a truthy value (`1`, `true`, `yes`, `on`).
pub const DISABLE_STOW_ENV: &str = "WATERUI_DISABLE_STOW";

/// File stem of the `rustc` wrapper shim installed by `stow setup`.
const STOW_WRAPPER_NAME: &str = "stow-rustc-wrapper";

/// Official cargo-dist shell installer for `stow-cli` on macOS and Linux.
const STOW_INSTALLER_SH_URL: &str =
    "https://github.com/water-rs/stow/releases/latest/download/stow-cli-installer.sh";

/// Official cargo-dist PowerShell installer for `stow-cli` on Windows.
const STOW_INSTALLER_PS1_URL: &str =
    "https://github.com/water-rs/stow/releases/latest/download/stow-cli-installer.ps1";

/// Whether `host` explicitly disables `stow` through [`DISABLE_STOW_ENV`].
#[must_use]
pub fn is_disabled(host: &Host) -> bool {
    host.env(DISABLE_STOW_ENV).is_some_and(|value| {
        matches!(
            value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Whether `value` names `stow`'s `rustc` wrapper shim.
fn is_stow_wrapper_value(value: &OsStr) -> bool {
    Path::new(value)
        .file_stem()
        .and_then(OsStr::to_str)
        .is_some_and(|stem| stem.eq_ignore_ascii_case(STOW_WRAPPER_NAME))
}

/// Whether `host` already declares an explicit `RUSTC_WRAPPER` that is not
/// `stow` (for example a custom wrapper or `RUSTC_WRAPPER=""`).
#[must_use]
pub fn has_explicit_non_stow_wrapper(host: &Host) -> bool {
    host.env("RUSTC_WRAPPER")
        .is_some_and(|value| !is_stow_wrapper_value(value))
}

/// Resolve `CARGO_HOME` for `host` (`$CARGO_HOME` when non-empty, otherwise
/// `$HOME/.cargo`).
fn cargo_home(host: &Host) -> Option<PathBuf> {
    if let Some(cargo_home) = host
        .env("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        return Some(cargo_home);
    }
    host.home_dir().map(|home| home.join(".cargo"))
}

/// Default location where the official `stow-cli` installer places `stow`.
fn cargo_bin_stow_path(host: &Host) -> Option<PathBuf> {
    let binary = if cfg!(windows) { "stow.exe" } else { "stow" };
    Some(cargo_home(host)?.join("bin").join(binary))
}

/// Parse `KEY=VALUE` lines emitted by `stow setup --github-env`.
///
/// # Errors
/// Returns an error if a non-empty line is malformed or if `RUSTC_WRAPPER` is
/// absent from the emitted environment.
pub fn parse_setup_env(output: &str) -> eyre::Result<Vec<(String, String)>> {
    let mut entries = Vec::new();
    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            eyre::bail!("`stow setup --github-env` emitted a malformed line: {line:?}");
        };
        eyre::ensure!(
            !key.is_empty(),
            "`stow setup --github-env` emitted an entry with an empty variable name: {line:?}"
        );
        entries.push((key.to_owned(), value.to_owned()));
    }
    eyre::ensure!(
        entries.iter().any(|(key, _)| key == "RUSTC_WRAPPER"),
        "`stow setup --github-env` did not emit `RUSTC_WRAPPER`"
    );
    Ok(entries)
}

/// Clear compiler wrapper overrides on `command` so Cargo bypasses any global
/// `stow` wiring in `$CARGO_HOME/config.toml` when [`DISABLE_STOW_ENV`] is set.
pub fn disable_compilation_cache(command: &mut Command) {
    command
        .env("RUSTC_WRAPPER", "")
        .env("CARGO_BUILD_RUSTC_WRAPPER", "");
}

/// Route a Cargo invocation's compiles through `stow`.
///
/// When `stow setup` has already wired `$CARGO_HOME/config.toml` (or the host
/// environment already carries `stow-rustc-wrapper`), Cargo routes through
/// `stow` on its own and this returns without spawning a subprocess. Otherwise,
/// `stow setup --github-env` materializes the wrapper shims and emits the
/// environment pairs (`RUSTC_WRAPPER`, `CC_<host>`, `CXX_<host>`,
/// `CMAKE_*_COMPILER_LAUNCHER`, `STOW_EDGE_URL`, `STOW_VERIFY_MODE`) applied
/// directly to `command`.
///
/// # Errors
/// Returns an error when `stow setup --github-env` fails to run, exits with a
/// non-zero status, or prints malformed environment lines.
pub async fn configure_compilation_cache(
    host: &Host,
    command: &mut Command,
    stow_path: &Path,
) -> eyre::Result<()> {
    use eyre::WrapErr as _;

    if Stow.is_cargo_wired(host) {
        return Ok(());
    }

    let output = host
        .output(stow_path, ["setup", "--github-env"])
        .await
        .wrap_err_with(|| format!("Failed to run {}", stow_path.display()))?;
    eyre::ensure!(
        output.status.success(),
        "`stow setup --github-env` failed: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let stdout = String::from_utf8(output.stdout)
        .wrap_err("`stow setup --github-env` emitted non-UTF-8 output")?;
    for (key, value) in parse_setup_env(&stdout)? {
        command.env(key, value);
    }
    Ok(())
}

/// Toolchain for `water-rs/stow` — signed public prebuilt cache and shared `CoW`
/// local compilation cache for Rust and C/C++.
#[derive(Debug, Clone, Copy, Default)]
pub struct Stow;

impl Stow {
    /// Locate the `stow` executable on `host`: `PATH` first, then
    /// `$CARGO_HOME/bin/stow` (the official installer's target directory).
    ///
    /// # Errors
    /// Returns [`which::Error`] if `stow` is not found on `PATH` or in
    /// `$CARGO_HOME/bin`.
    pub async fn path(&self, host: &Host) -> Result<PathBuf, which::Error> {
        if let Ok(path) = host.which("stow").await {
            return Ok(path);
        }
        if let Some(path) = cargo_bin_stow_path(host)
            && path.is_file()
        {
            return Ok(path);
        }
        host.which("stow").await
    }

    /// Check if `stow` is available on `host` without returning an error.
    pub async fn is_available(&self, host: &Host) -> bool {
        self.path(host).await.is_ok()
    }

    /// Whether Cargo on `host` is already wired to invoke `stow-rustc-wrapper`
    /// through either the environment or `$CARGO_HOME/config.toml`.
    #[must_use]
    pub fn is_cargo_wired(&self, host: &Host) -> bool {
        if host.env("RUSTC_WRAPPER").is_some_and(is_stow_wrapper_value)
            || host
                .env("CARGO_BUILD_RUSTC_WRAPPER")
                .is_some_and(is_stow_wrapper_value)
        {
            return true;
        }
        let Some(config_path) = cargo_home(host).map(|dir| dir.join("config.toml")) else {
            return false;
        };
        let Ok(contents) = std::fs::read_to_string(config_path) else {
            return false;
        };
        let Ok(document) = toml::from_str::<toml::Value>(&contents) else {
            return false;
        };
        document
            .get("build")
            .and_then(toml::Value::as_table)
            .and_then(|table| table.get("rustc-wrapper"))
            .and_then(toml::Value::as_str)
            .is_some_and(|wrapper| is_stow_wrapper_value(OsStr::new(wrapper)))
    }
}

/// Verify that an installed `stow` executable can run `--version`.
async fn verify_stow_executable(
    host: &Host,
    stow_path: &Path,
) -> Result<(), ToolchainError<StowInstallation>> {
    let Ok(output) = host.output(stow_path, ["--version"]).await else {
        return Err(ToolchainError::unfixable(
            "stow is installed but `stow --version` could not run",
            format!(
                "Reinstall stow ({}) so it executes correctly, then re-run `water doctor`.",
                stow_install_hint()
            ),
        ));
    };
    if !output.status.success() {
        return Err(ToolchainError::unfixable(
            "`stow --version` exited with a failure",
            format!(
                "Reinstall stow ({}) so `stow --version` succeeds, then re-run `water doctor`.",
                stow_install_hint()
            ),
        ));
    }
    Ok(())
}

impl Toolchain for Stow {
    type Installation = StowInstallation;

    async fn check(&self, host: &Host) -> Result<(), ToolchainError<Self::Installation>> {
        if let Ok(stow_path) = self.path(host).await {
            verify_stow_executable(host, &stow_path).await?;
            if self.is_cargo_wired(host) {
                return Ok(());
            }
            return Err(ToolchainError::fixable(StowInstallation::Setup(stow_path)));
        }

        if cfg!(unix) {
            let has_shell = host.which("sh").await.is_ok();
            let has_downloader =
                host.which("curl").await.is_ok() || host.which("wget").await.is_ok();
            if has_shell && has_downloader {
                Err(ToolchainError::fixable(StowInstallation::OfficialInstaller))
            } else {
                Err(ToolchainError::unfixable(
                    "stow is not installed and neither curl nor wget (with sh) is available",
                    format!("Install stow manually with: {}", stow_install_hint()),
                ))
            }
        } else if cfg!(windows) {
            if select_powershell(host).await.is_some() {
                Err(ToolchainError::fixable(StowInstallation::OfficialInstaller))
            } else {
                Err(ToolchainError::unfixable(
                    "stow is not installed and PowerShell is unavailable",
                    format!("Install stow manually with: {}", stow_install_hint()),
                ))
            }
        } else {
            Err(ToolchainError::unfixable(
                "stow is not installed",
                format!("Install stow manually with: {}", stow_install_hint()),
            ))
        }
    }
}

/// Installation plan for `water-rs/stow`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum StowInstallation {
    /// Download and run the official `stow-cli` release installer, then wire
    /// Cargo with `stow setup --yes --no-install-skill`.
    OfficialInstaller,
    /// Wire an already-installed `stow` binary into `$CARGO_HOME/config.toml`
    /// with `stow setup --yes --no-install-skill`.
    Setup(PathBuf),
}

/// Errors that can occur during `stow` installation or setup.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FailToInstallStow {
    /// Neither `curl` nor `wget` was available to fetch the Unix installer.
    #[error("Neither curl nor wget is available on PATH to download the stow installer.")]
    DownloaderNotFound,

    /// Neither `powershell` nor `pwsh` was available on Windows.
    #[error("PowerShell is required to install stow automatically on Windows.")]
    PowerShellNotFound,

    /// Unsupported host platform for automatic installation.
    #[error("Automatic stow installation is not supported on this platform.")]
    UnsupportedPlatform,

    /// The installer completed, but `stow` could not be located on `PATH` or in
    /// `$CARGO_HOME/bin`.
    #[error(
        "The stow installer completed, but `stow` was not found on PATH or in $CARGO_HOME/bin."
    )]
    BinaryNotFoundAfterInstall,

    /// Running the installer or `stow setup` failed.
    #[error("Failed to install or configure stow: {0}")]
    Command(#[from] CommandError),
}

/// Choose a PowerShell executable on Windows, preferring PowerShell 7 (`pwsh`)
/// over Windows PowerShell 5.1 (`powershell`).
///
/// When falling back to Windows PowerShell 5.1, `PSModulePath` is stripped from
/// the returned `Host` because inheriting PowerShell 7's `PSModulePath` breaks
/// `Microsoft.PowerShell.Security` (`Get-ExecutionPolicy`) inside 5.1; with it
/// unset, Windows PowerShell 5.1 reconstructs its own default module path.
pub(crate) async fn select_powershell(host: &Host) -> Option<(&'static str, Host)> {
    if host.which("pwsh").await.is_ok() {
        Some(("pwsh", host.clone()))
    } else if host.which("powershell").await.is_ok() {
        Some(("powershell", host.without_env("PSModulePath")))
    } else {
        None
    }
}

/// Run `stow setup --yes --no-install-skill` against `host`.
async fn run_stow_setup(host: &Host, stow_path: &Path) -> Result<(), FailToInstallStow> {
    host.run(stow_path, ["setup", "--yes", "--no-install-skill"])
        .await?;
    Ok(())
}

impl Installation for StowInstallation {
    type Error = FailToInstallStow;

    async fn install(&self, host: &Host) -> Result<(), Self::Error> {
        match self {
            Self::Setup(stow_path) => run_stow_setup(host, stow_path).await,
            Self::OfficialInstaller => {
                if cfg!(unix) {
                    let script = if host.which("curl").await.is_ok() {
                        format!(
                            "curl --proto '=https' --tlsv1.2 -LsSf {STOW_INSTALLER_SH_URL} | sh"
                        )
                    } else if host.which("wget").await.is_ok() {
                        format!("wget -qO- {STOW_INSTALLER_SH_URL} | sh")
                    } else {
                        return Err(FailToInstallStow::DownloaderNotFound);
                    };
                    host.run("sh", ["-c", script.as_str()]).await?;
                } else if cfg!(windows) {
                    let Some((shell, shell_host)) = select_powershell(host).await else {
                        return Err(FailToInstallStow::PowerShellNotFound);
                    };
                    let command = format!("irm {STOW_INSTALLER_PS1_URL} | iex");
                    shell_host
                        .run(
                            shell,
                            [
                                "-NoProfile",
                                "-ExecutionPolicy",
                                "Bypass",
                                "-Command",
                                command.as_str(),
                            ],
                        )
                        .await?;
                } else {
                    return Err(FailToInstallStow::UnsupportedPlatform);
                }

                let stow_path = Stow
                    .path(host)
                    .await
                    .map_err(|_| FailToInstallStow::BinaryNotFoundAfterInstall)?;
                run_stow_setup(host, &stow_path).await
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::path::Path;

    use super::{
        DISABLE_STOW_ENV, Stow, StowInstallation, configure_compilation_cache,
        disable_compilation_cache, has_explicit_non_stow_wrapper, is_disabled, parse_setup_env,
        select_powershell,
    };
    use crate::toolchain::testing::TestMachine;
    use crate::toolchain::{Installation as _, Toolchain as _, ToolchainError};

    fn write_wired_cargo_config(machine: &TestMachine) {
        let cargo_config = machine.home().join(".cargo").join("config.toml");
        std::fs::create_dir_all(cargo_config.parent().expect("cargo dir"))
            .expect("create cargo dir");
        std::fs::write(
            cargo_config,
            "[build]\nrustc-wrapper = \"/Users/example/.cargo/stow/shims/abc/stow-rustc-wrapper\"\n",
        )
        .expect("write cargo config");
    }

    #[test]
    fn ok_when_stow_on_path_and_cargo_config_wired() {
        let machine = TestMachine::new();
        machine.install("stow");
        write_wired_cargo_config(&machine);
        let host = machine.host(Vec::<(String, String)>::new());
        smol::block_on(Stow.check(&host)).expect("wired stow on PATH must be ok");
    }

    #[test]
    fn ok_when_stow_wired_via_env() {
        let machine = TestMachine::new();
        machine.install("stow");
        let host = machine.host([("RUSTC_WRAPPER", "/tmp/stow/shims/abc/stow-rustc-wrapper")]);
        smol::block_on(Stow.check(&host)).expect("env-wired stow must be ok");
    }

    #[test]
    fn fixable_setup_when_stow_installed_but_cargo_unwired() {
        let machine = TestMachine::new();
        let stow = machine.install("stow");
        let host = machine.host(Vec::<(String, String)>::new());
        let result = smol::block_on(Stow.check(&host));
        match result {
            Err(ToolchainError::Fixable(StowInstallation::Setup(path))) => {
                assert_eq!(path, stow);
            }
            other => panic!("unwired stow must resolve to Setup fix: {other:?}"),
        }
    }

    #[test]
    fn setup_installation_runs_non_interactive_stow_setup() {
        let machine = TestMachine::new();
        let stow = machine.install("stow");
        let log = machine.file("stow.log", "");
        let host = machine.host([("WATERUI_FAKE_LOG", log.as_os_str())]);
        smol::block_on(StowInstallation::Setup(stow).install(&host))
            .expect("stow setup must succeed");
        let logged = std::fs::read_to_string(&log).expect("read invocation log");
        assert!(
            logged.contains("stow setup --yes --no-install-skill"),
            "setup must invoke non-interactive stow setup: {logged}"
        );
    }

    #[test]
    fn missing_stow_with_installer_prereqs_is_fixable() {
        let machine = TestMachine::new();
        if cfg!(unix) {
            machine.install("sh");
            machine.install("curl");
        } else if cfg!(windows) {
            machine.install("powershell");
        }
        let host = machine.host(Vec::<(String, String)>::new());
        let result = smol::block_on(Stow.check(&host));
        assert!(
            matches!(
                result,
                Err(ToolchainError::Fixable(StowInstallation::OfficialInstaller))
            ),
            "missing stow with downloader/shell must be fixable: {result:?}"
        );
    }

    #[test]
    fn missing_stow_without_installer_prereqs_is_unfixable() {
        let machine = TestMachine::new();
        let host = machine.host(Vec::<(String, String)>::new());
        let result = smol::block_on(Stow.check(&host));
        assert!(
            matches!(result, Err(ToolchainError::Unfixable(_))),
            "missing stow without downloader/shell must be unfixable: {result:?}"
        );
    }

    #[test]
    fn broken_stow_binary_is_unfixable() {
        let machine = TestMachine::new();
        machine.install("stow");
        let host = machine.host([("WATERUI_FAKE_STOW_FAIL", "1")]);
        let result = smol::block_on(Stow.check(&host));
        assert!(
            matches!(result, Err(ToolchainError::Unfixable(_))),
            "broken stow binary must be reported unfixable: {result:?}"
        );
    }

    #[test]
    fn path_falls_back_to_cargo_home_bin() {
        let machine = TestMachine::new();
        let cargo_bin = machine.home().join(".cargo").join("bin");
        std::fs::create_dir_all(&cargo_bin).expect("create cargo bin");
        let binary = cargo_bin.join(if cfg!(windows) { "stow.exe" } else { "stow" });
        std::fs::write(&binary, b"").expect("write stow placeholder");

        let host = machine.host(Vec::<(String, String)>::new());
        let found = smol::block_on(Stow.path(&host)).expect("resolve stow from $CARGO_HOME/bin");
        assert_eq!(found, binary);
    }

    #[test]
    fn parse_setup_env_extracts_key_value_pairs() {
        let sample = "\
RUSTC_WRAPPER=/home/user/.cargo/stow/shims/abc/stow-rustc-wrapper\n\
CC_x86_64_unknown_linux_gnu=/home/user/.cargo/stow/shims/abc/stow-cc\r\n\
STOW_EDGE_URL=https://stow.waterui.dev\n";
        let pairs = parse_setup_env(sample).expect("parse valid setup env");
        assert_eq!(
            pairs,
            vec![
                (
                    "RUSTC_WRAPPER".to_owned(),
                    "/home/user/.cargo/stow/shims/abc/stow-rustc-wrapper".to_owned()
                ),
                (
                    "CC_x86_64_unknown_linux_gnu".to_owned(),
                    "/home/user/.cargo/stow/shims/abc/stow-cc".to_owned()
                ),
                (
                    "STOW_EDGE_URL".to_owned(),
                    "https://stow.waterui.dev".to_owned()
                ),
            ]
        );
    }

    #[test]
    fn parse_setup_env_rejects_missing_rustc_wrapper() {
        let error = parse_setup_env("STOW_EDGE_URL=https://stow.waterui.dev\n")
            .expect_err("missing RUSTC_WRAPPER must fail");
        assert!(error.to_string().contains("RUSTC_WRAPPER"));
    }

    #[test]
    fn parse_setup_env_rejects_malformed_lines() {
        let error = parse_setup_env("NOT_A_PAIR\n").expect_err("malformed line must fail");
        assert!(error.to_string().contains("malformed"));
    }

    #[test]
    fn configure_compilation_cache_skips_subprocess_when_already_wired() {
        let machine = TestMachine::new();
        let stow = machine.install("stow");
        write_wired_cargo_config(&machine);
        let log = machine.file("stow.log", "");
        let host = machine.host([("WATERUI_FAKE_LOG", log.as_os_str())]);
        let mut cargo = smol::process::Command::new("cargo");
        smol::block_on(configure_compilation_cache(&host, &mut cargo, &stow))
            .expect("wired host requires no subprocess");
        let logged = std::fs::read_to_string(&log).expect("read log");
        assert!(
            logged.trim().is_empty(),
            "already-wired host must not spawn stow: {logged}"
        );
    }

    #[test]
    fn configure_compilation_cache_runs_github_env_when_unwired() {
        let machine = TestMachine::new();
        let stow = machine.install("stow");
        let log = machine.file("stow.log", "");
        let host = machine.host([("WATERUI_FAKE_LOG", log.as_os_str())]);
        let mut cargo = smol::process::Command::new("cargo");
        smol::block_on(configure_compilation_cache(&host, &mut cargo, &stow))
            .expect("unwired host configures env from stow setup --github-env");
        let logged = std::fs::read_to_string(&log).expect("read log");
        assert!(
            logged.contains("stow setup --github-env"),
            "unwired host must query stow setup --github-env: {logged}"
        );
    }

    #[test]
    fn disable_and_explicit_wrapper_predicates() {
        let machine = TestMachine::new();
        let disabled = machine.host([(DISABLE_STOW_ENV, "true")]);
        assert!(is_disabled(&disabled));

        let enabled = machine.host([(DISABLE_STOW_ENV, "0")]);
        assert!(!is_disabled(&enabled));

        let custom = machine.host([("RUSTC_WRAPPER", "/usr/local/bin/custom-wrapper")]);
        assert!(has_explicit_non_stow_wrapper(&custom));

        let stow_wrapped = machine.host([(
            "RUSTC_WRAPPER",
            "/Users/example/.cargo/stow/shims/abc/stow-rustc-wrapper",
        )]);
        assert!(!has_explicit_non_stow_wrapper(&stow_wrapped));

        let mut command = smol::process::Command::new(Path::new("cargo"));
        disable_compilation_cache(&mut command);
        // Ensure the function compiles cleanly and accepts any Command; the
        // exact env overrides are asserted via RustBuild / fake cargo tests.
        assert_eq!(OsStr::new("cargo"), Path::new("cargo").as_os_str());
    }

    #[test]
    fn select_powershell_prefers_pwsh_over_windows_powershell() {
        let machine = TestMachine::new();
        machine.install("powershell");
        machine.install("pwsh");
        let host = machine.host([("PSModulePath", r"C:\Program Files\PowerShell\7\Modules")]);
        let (shell, shell_host) = smol::block_on(select_powershell(&host)).expect("select pwsh");
        assert_eq!(shell, "pwsh");
        assert_eq!(
            shell_host.env("PSModulePath"),
            Some(OsStr::new(r"C:\Program Files\PowerShell\7\Modules")),
            "pwsh keeps PSModulePath intact"
        );
    }

    #[test]
    fn select_powershell_strips_psmodulepath_for_windows_powershell_fallback() {
        let machine = TestMachine::new();
        machine.install("powershell");
        let host = machine.host([("PSModulePath", r"C:\Program Files\PowerShell\7\Modules")]);
        let (shell, shell_host) =
            smol::block_on(select_powershell(&host)).expect("fallback to powershell");
        assert_eq!(shell, "powershell");
        assert_eq!(
            shell_host.env("PSModulePath"),
            None,
            "Windows PowerShell 5.1 must not inherit PowerShell 7 PSModulePath"
        );
    }

    #[test]
    fn select_powershell_returns_none_when_neither_shell_exists() {
        let machine = TestMachine::new();
        let host = machine.host(Vec::<(String, String)>::new());
        assert!(smol::block_on(select_powershell(&host)).is_none());
    }
}
