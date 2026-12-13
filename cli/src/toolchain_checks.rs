//! Shared toolchain checks for the terminal commands and the `water mcp`
//! `preview` tool.

use std::path::{Path, PathBuf};

use eyre::{Result, bail};
use target_lexicon::Triple;

use crate::{
    android::{
        AndroidBuildTools, AndroidNdk, AndroidPlatformTools, AndroidRustTargets, AndroidSdk,
        AndroidSdkPlatforms, Java, Kotlin, KotlinToolchain,
        platform::{ALL_ABIS, AndroidAbi},
    },
    apple::toolchain::{AppleSdk, Xcode},
    gtk4::toolchain::Gtk4Toolchain,
    platform::TargetPlatform,
    toolchain::{
        Host, Installation, Toolchain, ToolchainError,
        cmake::Cmake,
        doctor::{CheckStatus, doctor, ids},
        dxc::Dxc,
        linux::LinuxSystemToolchain,
        msvc::MsvcBuildTools,
        rust::{RustToolchain, SelectedToolchainTargets, host_windows_msvc_target},
        web::web_toolchain,
        windows_arm64_llvm::WindowsArm64LlvmToolchain,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AndroidCheckScope {
    BuildOrPackage,
    Run,
}

pub(crate) fn toolchain_check_message<I: Installation>(
    component: &str,
    error: &ToolchainError<I>,
) -> String {
    match error {
        ToolchainError::Fixable(_) => format!(
            "{component} toolchain check failed: missing dependencies can be fixed automatically with `water doctor --fix`."
        ),
        ToolchainError::Unfixable(unfixable) => {
            format!("{component} toolchain check failed: {unfixable}")
        }
    }
}

fn android_doctor_item_in_scope(id: &str, scope: AndroidCheckScope) -> bool {
    match id {
        ids::ANDROID_SDK
        | ids::ANDROID_SDK_PLATFORMS
        | ids::ANDROID_BUILD_TOOLS
        | ids::ANDROID_NDK
        | ids::ANDROID_RUST_TARGETS
        | ids::CMAKE
        | ids::JAVA
        | ids::KOTLIN => true,
        ids::ANDROID_PLATFORM_TOOLS => scope == AndroidCheckScope::Run,
        _ => false,
    }
}

fn format_path_or_missing(label: &str, path: Option<&Path>) -> String {
    path.map_or_else(
        || format!("- {label}: <not detected>"),
        |path| format!("- {label}: {}", path.display()),
    )
}

async fn android_detection_summary(host: &Host) -> String {
    let sdk_root = AndroidSdk::detect_path(host);
    let d8_jar = AndroidSdk::d8_jar_path(host);
    let ndk_root = AndroidNdk::detect_path(host);
    let java_bin: Option<PathBuf> = Java::detect_path(host).await;
    let java_home: Option<PathBuf> = Java::detect_home(host).await;

    [
        "Detected Android/JDK configuration:".to_string(),
        format_path_or_missing("Android SDK root", sdk_root.as_deref()),
        format_path_or_missing("Android build-tools d8.jar", d8_jar.as_deref()),
        format_path_or_missing("Android NDK root", ndk_root.as_deref()),
        format_path_or_missing("Java executable", java_bin.as_deref()),
        format_path_or_missing("JAVA_HOME", java_home.as_deref()),
    ]
    .join("\n")
}

fn format_doctor_missing_item(
    name: &'static str,
    message: Option<String>,
    is_fixable: bool,
) -> String {
    let mode = if is_fixable { "fixable" } else { "manual" };
    message.map_or_else(
        || format!("- {name} [{mode}]"),
        |message| format!("- {name} [{mode}]: {message}"),
    )
}

async fn android_doctor_summary(host: &Host, scope: AndroidCheckScope) -> String {
    let mut lines = vec!["Relevant doctor diagnostics:".to_string()];

    for item in doctor(host).await {
        if item.status() != CheckStatus::Missing || !android_doctor_item_in_scope(item.id(), scope)
        {
            continue;
        }
        let is_fixable = item.is_fixable();
        let message = item.message().map(ToOwned::to_owned);
        lines.push(format_doctor_missing_item(item.name(), message, is_fixable));
    }

    if lines.len() == 1 {
        lines.push("- No additional Android diagnostics were reported by doctor.".to_string());
    }

    lines.join("\n")
}

async fn android_failure_message<I: Installation>(
    host: &Host,
    component: &str,
    error: &ToolchainError<I>,
    scope: AndroidCheckScope,
) -> String {
    [
        toolchain_check_message(component, error),
        android_detection_summary(host).await,
        android_doctor_summary(host, scope).await,
        "Next steps: run `water doctor` for full diagnostics, then `water doctor --fix` to auto-install fixable dependencies.".to_string(),
    ]
    .join("\n")
}

/// Verify Xcode and the requested Apple SDK are installed.
///
/// # Errors
/// Returns an error describing any missing toolchain component and the `water doctor --fix` remedy.
pub async fn check_apple(host: &Host, sdk: AppleSdk) -> Result<()> {
    let xcode = Xcode;
    if let Err(e) = xcode.check(host).await {
        bail!("{}", toolchain_check_message("Xcode", &e));
    }
    if let Err(e) = sdk.check(host).await {
        bail!("{}", toolchain_check_message(&sdk.to_string(), &e));
    }
    Ok(())
}

/// Verify the toolchain the in-process Apple preview binary for `platform`
/// needs on this Mac.
///
/// Xcode and the macOS SDK are always required (`water preview --platform ios`
/// compiles its macOS helper host alongside the simulator shims), and
/// `TargetPlatform::IOSSimulator` additionally requires the iOS Simulator SDK
/// and the `aarch64-apple-ios-sim` rustup target.
///
/// # Errors
/// Returns an error describing any missing toolchain component and the `water doctor --fix` remedy.
pub async fn check_apple_preview(host: &Host, platform: TargetPlatform) -> Result<()> {
    check_apple(host, AppleSdk::Macos).await?;
    if platform == TargetPlatform::IOSSimulator {
        check_apple(host, AppleSdk::IosSimulator).await?;
    }
    let triple = platform.triple();
    if triple == Triple::host() {
        return Ok(());
    }
    let component = format!("Rust target {triple}");
    if let Err(e) = SelectedToolchainTargets::new(vec![triple.to_string()])
        .check(host)
        .await
    {
        bail!("{}", toolchain_check_message(&component, &e));
    }
    Ok(())
}

/// Verify the Android toolchain covers building and packaging for all ABIs.
///
/// Returns the Kotlin toolchain the check resolved — the build consumes it
/// instead of probing `kotlinc` again for the same invocation.
///
/// # Errors
/// Returns an error describing any missing toolchain component and the `water doctor --fix` remedy.
pub async fn check_android_build_or_package(host: &Host) -> Result<KotlinToolchain> {
    check_android_build_or_package_for_abis(host, ALL_ABIS).await
}

/// Verify the Android toolchain covers building and packaging for `required_abis`.
///
/// Returns the Kotlin toolchain the check resolved — the build consumes it
/// instead of probing `kotlinc` again for the same invocation.
///
/// # Errors
/// Returns an error describing any missing toolchain component and the `water doctor --fix` remedy.
pub async fn check_android_build_or_package_for_abis(
    host: &Host,
    required_abis: &[AndroidAbi],
) -> Result<KotlinToolchain> {
    check_android_build_components(host, required_abis, AndroidCheckScope::BuildOrPackage).await
}

async fn check_android_build_components(
    host: &Host,
    required_abis: &[AndroidAbi],
    scope: AndroidCheckScope,
) -> Result<KotlinToolchain> {
    let sdk = AndroidSdk;
    if let Err(e) = sdk.check(host).await {
        bail!(
            "{}",
            android_failure_message(host, "Android SDK", &e, scope).await
        );
    }
    let platforms = AndroidSdkPlatforms;
    if let Err(e) = platforms.check(host).await {
        bail!(
            "{}",
            android_failure_message(host, "Android SDK Platforms", &e, scope).await
        );
    }
    let build_tools = AndroidBuildTools;
    if let Err(e) = build_tools.check(host).await {
        bail!(
            "{}",
            android_failure_message(host, "Android SDK Build-Tools (d8)", &e, scope).await
        );
    }
    let ndk = AndroidNdk;
    if let Err(e) = ndk.check(host).await {
        bail!(
            "{}",
            android_failure_message(host, "Android NDK", &e, scope).await
        );
    }
    let cmake = Cmake::default();
    if let Err(e) = cmake.check(host).await {
        bail!(
            "{}",
            android_failure_message(host, "Host CMake", &e, scope).await
        );
    }
    let java = Java;
    if let Err(e) = java.check(host).await {
        bail!("{}", android_failure_message(host, "Java", &e, scope).await);
    }
    let rust_targets = AndroidRustTargets::for_abis(required_abis);
    if let Err(e) = rust_targets.check(host).await {
        bail!(
            "{}",
            android_failure_message(host, "Android Rust Targets", &e, scope).await
        );
    }
    let kotlin = match Kotlin::verify(host).await {
        Ok(kotlin) => kotlin,
        Err(e) => bail!(
            "{}",
            android_failure_message(host, "Kotlin", &e, scope).await
        ),
    };
    Ok(kotlin)
}

/// Verify Android Platform-Tools (`adb`) are installed.
///
/// # Errors
/// Returns an error describing the missing platform-tools component and the `water doctor --fix` remedy.
pub async fn check_android_platform_tools(host: &Host) -> Result<()> {
    let platform_tools = AndroidPlatformTools;
    if let Err(e) = platform_tools.check(host).await {
        bail!(
            "{}",
            android_failure_message(host, "Android Platform-Tools", &e, AndroidCheckScope::Run)
                .await
        );
    }
    Ok(())
}

/// Verify the Android toolchain covers running an app for `required_abis`
/// (adds `adb` to the build requirements).
///
/// Returns the Kotlin toolchain the check resolved — the build consumes it
/// instead of probing `kotlinc` again for the same invocation.
///
/// # Errors
/// Returns an error describing any missing toolchain component and the `water doctor --fix` remedy.
pub async fn check_android_run_for_abis(
    host: &Host,
    required_abis: &[AndroidAbi],
) -> Result<KotlinToolchain> {
    let kotlin =
        check_android_build_components(host, required_abis, AndroidCheckScope::Run).await?;
    check_android_platform_tools(host).await?;
    Ok(kotlin)
}

/// Verify the Android toolchain covers running an app (adds `adb` to the build requirements).
///
/// Returns the Kotlin toolchain the check resolved — the build consumes it
/// instead of probing `kotlinc` again for the same invocation.
///
/// # Errors
/// Returns an error describing any missing toolchain component and the `water doctor --fix` remedy.
pub async fn check_android_run(host: &Host) -> Result<KotlinToolchain> {
    check_android_run_for_abis(host, ALL_ABIS).await
}

/// Verify the Linux system packages and native modules the project at
/// `project_root` builds against — the check `water doctor` runs. Always
/// passes off Linux.
///
/// The project's dependency graph selects the optional native bindings, so it
/// is resolved at `project_root`, never at the process's working directory.
///
/// # Errors
/// Returns an error naming the missing packages and the command that installs
/// them, or why the check could not run.
pub async fn check_linux_system_packages(host: &Host, project_root: &Path) -> Result<()> {
    let host = host.clone().with_cwd(project_root);
    match LinuxSystemToolchain.check(&host).await {
        Ok(()) => Ok(()),
        Err(ToolchainError::Fixable(installation)) => bail!(
            "Linux system packages toolchain check failed: missing packages for {}: {}. Install command: {}. `water doctor --fix` installs them.",
            installation.package_manager_name(),
            installation.missing_packages().join(", "),
            installation.install_command_hint(),
        ),
        Err(error @ ToolchainError::Unfixable(_)) => {
            bail!(
                "{}",
                toolchain_check_message("Linux system packages", &error)
            )
        }
    }
}

/// Verify the GTK4 toolchain is installed.
///
/// # Errors
/// Returns an error describing any missing toolchain component and the `water doctor --fix` remedy.
pub async fn check_gtk4(host: &Host, project_root: &Path) -> Result<()> {
    check_linux_system_packages(host, project_root).await?;
    let toolchain = Gtk4Toolchain;
    if let Err(e) = toolchain.check(host).await {
        bail!("{}", toolchain_check_message("GTK4", &e));
    }
    Ok(())
}

/// Verify the `WinUI` toolchain is installed.
///
/// # Errors
/// Returns an error describing any missing toolchain component and the `water doctor --fix` remedy.
pub async fn check_winui(host: &Host) -> Result<()> {
    if cfg!(target_os = "windows")
        && let Err(e) = MsvcBuildTools.check(host).await
    {
        bail!("{}", toolchain_check_message("MSVC C++ build tools", &e));
    }
    let toolchain = crate::winui::toolchain::WinUiToolchain;
    if let Err(e) = toolchain.check(host).await {
        bail!("{}", toolchain_check_message("WinUI", &e));
    }
    Ok(())
}

/// Verify the host toolchain components Hydrolysis builds need.
///
/// # Errors
/// Returns an error describing any missing toolchain component and the `water doctor --fix` remedy.
pub async fn check_hydrolysis(host: &Host, project_root: &Path) -> Result<()> {
    check_linux_system_packages(host, project_root).await?;
    let llvm = WindowsArm64LlvmToolchain;
    if let Err(e) = llvm.check(host).await {
        bail!(
            "{}",
            toolchain_check_message("Windows ARM64 LLVM toolchain", &e)
        );
    }
    if cfg!(target_os = "windows") {
        check_windows_hydrolysis(host, project_root, host_windows_msvc_target()).await?;
    }
    Ok(())
}

async fn check_windows_hydrolysis(
    host: &Host,
    project_root: &Path,
    msvc_target: Option<&str>,
) -> Result<()> {
    if let Err(e) = MsvcBuildTools.check(host).await {
        bail!("{}", toolchain_check_message("MSVC C++ build tools", &e));
    }
    if let Some(target) = msvc_target {
        let project_host = host.clone().with_cwd(project_root);
        let component = format!("Rust target {target}");
        if let Err(e) = RustToolchain::default()
            .with_required_target(target)
            .check(&project_host)
            .await
        {
            bail!("{}", toolchain_check_message(&component, &e));
        }
    }
    if let Err(e) = Dxc.check(host).await {
        bail!(
            "{}",
            toolchain_check_message("DirectX Shader Compiler (dxc)", &e)
        );
    }
    Ok(())
}

/// Verify the web toolchain is installed.
///
/// # Errors
/// Returns an error describing any missing toolchain component and the `water doctor --fix` remedy.
pub async fn check_web(host: &Host) -> Result<()> {
    if let Err(error) = web_toolchain().check(host).await {
        bail!(
            "Web toolchain check failed: {error}. Run `water doctor --fix` to install fixable components."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::check_apple_preview;
    use crate::platform::TargetPlatform;
    use crate::toolchain::testing::TestMachine;

    /// A Mac with Xcode, the macOS SDK and rustup — the Rust targets each
    /// test installs are its own.
    fn apple_machine(installed_targets: &[&str]) -> TestMachine {
        let machine = TestMachine::new();
        machine.install("xcodebuild");
        machine.install("xcode-select");
        machine.install("xcrun");
        machine.respond("XCRUN_SDK_PATH", "/fake/SDKs/MacOSX.sdk\n");
        machine.install("rustup");
        machine.respond(
            "RUSTUP_ACTIVE_TOOLCHAIN",
            "stable-aarch64-apple-darwin (default)",
        );
        machine.respond("RUSTUP_INSTALLED_TARGETS", &installed_targets.join("\n"));
        machine
    }

    /// An apt host with none of the Linux system packages installed.
    #[cfg(target_os = "linux")]
    fn bare_apt_machine() -> TestMachine {
        let machine = TestMachine::new();
        machine.install("apt-get");
        machine.install("dpkg-query");
        machine
    }

    /// The desktop Hydrolysis gate `build`, `run` and `package` share runs
    /// the Linux system package check `water doctor` runs, and fails before
    /// the build with the missing packages and the install command.
    #[cfg(target_os = "linux")]
    #[test]
    fn hydrolysis_gate_reports_missing_linux_system_packages() {
        let machine = bare_apt_machine();
        let host = machine.host(Vec::<(String, String)>::new());
        let error = smol::block_on(super::check_hydrolysis(&host, machine.root()))
            .expect_err("missing system packages must fail the Hydrolysis gate");
        let message = error.to_string();
        assert!(message.contains("apt-get"), "{message}");
        assert!(message.contains("libclang-dev"), "{message}");
        assert!(message.contains("Install command"), "{message}");
    }

    /// The GTK4 gate runs the same package check before its own probe.
    #[cfg(target_os = "linux")]
    #[test]
    fn gtk4_gate_reports_missing_linux_system_packages() {
        let machine = bare_apt_machine();
        let host = machine.host(Vec::<(String, String)>::new());
        let error = smol::block_on(super::check_gtk4(&host, machine.root()))
            .expect_err("missing system packages must fail the GTK4 gate");
        assert!(error.to_string().contains("libclang-dev"), "{error}");
    }

    /// The dependency graph resolves at the project root the command was
    /// given, not at the process's working directory: the host's directory
    /// holds no project, while `project/` holds a `Water.toml` whose graph
    /// cannot resolve on a host without `cargo`.
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_system_check_resolves_the_graph_at_the_project_root() {
        let machine = bare_apt_machine();
        machine.file("project/Water.toml", "");
        let host = machine.host(Vec::<(String, String)>::new());

        let outside = smol::block_on(super::check_linux_system_packages(&host, machine.root()))
            .expect_err("the bare host lacks packages")
            .to_string();
        assert!(outside.contains("Install command"), "{outside}");

        let project = smol::block_on(super::check_linux_system_packages(
            &host,
            &machine.root().join("project"),
        ))
        .expect_err("the project's graph cannot resolve without cargo")
        .to_string();
        assert!(project.contains("dependency graph"), "{project}");
    }

    /// `water preview --platform ios` builds for `aarch64-apple-ios-sim`: a
    /// missing simulator target fails before the build and names the
    /// `water doctor --fix` remedy.
    #[test]
    fn ios_sim_preview_requires_the_ios_sim_target() {
        use smol::block_on;

        let machine = apple_machine(&["aarch64-apple-darwin", "aarch64-apple-ios"]);
        let host = machine.host(Vec::<(String, String)>::new());
        let error = block_on(check_apple_preview(&host, TargetPlatform::IOSSimulator))
            .expect_err("a missing ios-sim target must fail the check");
        let message = error.to_string();
        assert!(message.contains("aarch64-apple-ios-sim"), "{message}");
        assert!(message.contains("water doctor --fix"), "{message}");

        let machine = apple_machine(&["aarch64-apple-darwin", "aarch64-apple-ios-sim"]);
        let host = machine.host(Vec::<(String, String)>::new());
        block_on(check_apple_preview(&host, TargetPlatform::IOSSimulator))
            .expect("an installed ios-sim target satisfies the check");
    }

    /// A scratch machine with the full Android run toolchain (SDK, platform,
    /// build-tools, NDK, `CMake`, Java, Kotlin, `adb`, and rustup) and the
    /// requested Rust targets installed.
    #[cfg(unix)]
    fn android_run_machine(
        installed_targets: &[&str],
        with_adb: bool,
    ) -> (TestMachine, crate::toolchain::Host) {
        use std::ffi::OsString;

        let machine = TestMachine::new();
        let sdk = machine.install_android_sdk();
        machine.install_android_platform("android-36");
        machine.install_android_build_tools("36.0.0");
        machine.install_android_ndk("29.0.14206865");
        if with_adb {
            machine.install_adb();
        }
        machine.install("cmake");
        machine.install("java");
        machine.install("kotlinc");
        machine.install("rustup");
        machine.respond(
            "RUSTUP_ACTIVE_TOOLCHAIN",
            "stable-x86_64-unknown-fake (default)",
        );
        machine.respond("RUSTUP_INSTALLED_TARGETS", &installed_targets.join("\n"));
        let host = machine.host([
            (OsString::from("ANDROID_SDK_ROOT"), sdk.into_os_string()),
            (
                OsString::from("WATERUI_FAKE_JAVA_VERSION"),
                OsString::from(crate::build_info::ANDROID_JDK_VERSION),
            ),
            (
                OsString::from("WATERUI_FAKE_KOTLINC_VERSION"),
                OsString::from(crate::build_info::ANDROID_KOTLIN_VERSION),
            ),
        ]);
        (machine, host)
    }

    #[cfg(unix)]
    #[test]
    fn android_run_for_single_abi_requires_only_that_target() {
        use crate::android::platform::AndroidAbi;

        let (_machine, host) = android_run_machine(&["x86_64-linux-android"], true);
        smol::block_on(super::check_android_run_for_abis(
            &host,
            &[AndroidAbi::X86_64],
        ))
        .expect("single-ABI run check must pass when only the target ABI is installed");

        let error = smol::block_on(super::check_android_run(&host))
            .expect_err("all-ABI run check must still reject missing targets");
        assert!(
            error.to_string().contains("Android Rust Targets"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn android_run_for_single_abi_fails_when_requested_target_is_missing() {
        use crate::android::platform::AndroidAbi;

        let (_machine, host) = android_run_machine(&["aarch64-linux-android"], true);
        let error = smol::block_on(super::check_android_run_for_abis(
            &host,
            &[AndroidAbi::X86_64],
        ))
        .expect_err("missing target ABI must fail the single-ABI run check");
        let message = error.to_string();
        assert!(message.contains("Android Rust Targets"), "{message}");
        assert!(message.contains("water doctor --fix"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn android_run_for_single_abi_still_requires_platform_tools() {
        use crate::android::platform::AndroidAbi;

        let (_machine, host) = android_run_machine(&["x86_64-linux-android"], false);
        let error = smol::block_on(super::check_android_run_for_abis(
            &host,
            &[AndroidAbi::X86_64],
        ))
        .expect_err("missing adb must fail the single-ABI run check");
        assert!(
            error.to_string().contains("Android Platform-Tools"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn android_platform_tools_check_verifies_adb_before_device_selection() {
        let (_machine_ok, host_ok) = android_run_machine(&[], true);
        smol::block_on(super::check_android_platform_tools(&host_ok))
            .expect("installed adb satisfies platform-tools check");

        let (_machine_missing, host_missing) = android_run_machine(&[], false);
        let error = smol::block_on(super::check_android_platform_tools(&host_missing))
            .expect_err("missing adb fails platform-tools check");
        assert!(
            error.to_string().contains("Android Platform-Tools"),
            "{error}"
        );
    }

    #[test]
    fn windows_hydrolysis_gate_rejects_gnu_link_and_missing_msvc_target() {
        use crate::toolchain::rust::CLI_MINIMUM_RUST_VERSION;

        // GNU coreutils link.exe on PATH with no vswhere must fail MSVC build tools check.
        let machine = TestMachine::new();
        machine.install("link");
        machine.respond("LINK_STDERR", "link: missing operand\n");
        let host = machine.host([("WATERUI_FAKE_LINK_EXIT", "1")]);
        let error = smol::block_on(super::check_windows_hydrolysis(
            &host,
            machine.root(),
            Some("x86_64-pc-windows-msvc"),
        ))
        .expect_err("GNU link without vswhere must fail the Windows Hydrolysis gate");
        assert!(
            error.to_string().contains("MSVC C++ build tools"),
            "{error}"
        );

        // With genuine MSVC link.exe but GNU-only Rust toolchain missing MSVC target,
        // the gate must fail naming the missing MSVC target and `water doctor --fix`.
        let machine = TestMachine::new();
        machine.install("link");
        machine.respond(
            "LINK_OUTPUT",
            "Microsoft (R) Incremental Linker Version 14.42.34435.0\n",
        );
        for tool in ["rustup", "cargo", "rustc", "dxc"] {
            machine.install(tool);
        }
        let vars = [
            (
                String::from("WATERUI_FAKE_RUSTC_VERSION"),
                format!("{CLI_MINIMUM_RUST_VERSION}.0"),
            ),
            (
                String::from("WATERUI_FAKE_RUSTC_HOST"),
                String::from("x86_64-pc-windows-gnu"),
            ),
            (
                String::from("WATERUI_FAKE_RUSTUP_ACTIVE_TOOLCHAIN"),
                String::from("stable-x86_64-pc-windows-gnu (default)"),
            ),
        ];
        machine.respond("RUSTUP_INSTALLED_TARGETS", "x86_64-pc-windows-gnu");
        let host = machine.host(vars.clone());
        let error = smol::block_on(super::check_windows_hydrolysis(
            &host,
            machine.root(),
            Some("x86_64-pc-windows-msvc"),
        ))
        .expect_err("missing x86_64-pc-windows-msvc target must fail the Windows Hydrolysis gate");
        let message = error.to_string();
        assert!(message.contains("x86_64-pc-windows-msvc"), "{message}");
        assert!(message.contains("water doctor --fix"), "{message}");

        // Once x86_64-pc-windows-msvc is installed, the Windows Hydrolysis gate passes.
        machine.respond(
            "RUSTUP_INSTALLED_TARGETS",
            "x86_64-pc-windows-gnu\nx86_64-pc-windows-msvc",
        );
        let host = machine.host(vars);
        smol::block_on(super::check_windows_hydrolysis(
            &host,
            machine.root(),
            Some("x86_64-pc-windows-msvc"),
        ))
        .expect("MSVC linker, MSVC Rust target, and dxc satisfy the Windows Hydrolysis gate");
    }
}
