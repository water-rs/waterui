//! GTK4 toolchain checking.

use futures_util::{StreamExt as _, join};

use crate::toolchain::{
    Host, Toolchain, ToolchainError, UnfixableToolchain,
    linux::{
        LinuxSystemPackagesInstallation, LinuxSystemToolchain, gtk4_pkg_config_repair_installation,
        version_at_least,
    },
};

/// GTK4 toolchain checker.
///
/// Verifies that GTK4 development libraries are installed on Linux.
#[derive(Debug, Clone, Copy, Default)]
pub struct Gtk4Toolchain;

#[derive(Debug, Clone, Copy)]
struct PkgConfigProbe {
    module: &'static str,
    min_version: Option<&'static str>,
}

impl PkgConfigProbe {
    fn display(self) -> String {
        self.min_version.map_or_else(
            || self.module.to_owned(),
            |min| format!("{}>={min}", self.module),
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OutdatedProbe {
    module: &'static str,
    installed: Option<String>,
    min_version: &'static str,
}

impl OutdatedProbe {
    fn format_detail(&self) -> String {
        self.installed.as_deref().map_or_else(
            || {
                format!(
                    "`{}` is installed but older than {}",
                    self.module, self.min_version
                )
            },
            |installed| {
                format!(
                    "`{}` {installed} is installed, requires >= {}",
                    self.module, self.min_version
                )
            },
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeOutcome {
    Satisfied,
    Missing,
    TooOld(OutdatedProbe),
}

const REQUIRED_PROBES: &[PkgConfigProbe] = &[
    // The same floor as the `v4_14` feature in `backends/gtk/Cargo.toml`:
    // clipping to an arbitrary path is `gtk_snapshot_push_fill`, which is 4.14.
    PkgConfigProbe {
        module: "gtk4",
        min_version: Some("4.14"),
    },
    PkgConfigProbe {
        module: "pango",
        min_version: Some("1.50"),
    },
];

impl Toolchain for Gtk4Toolchain {
    type Installation = LinuxSystemPackagesInstallation;

    async fn check(&self, host: &Host) -> Result<(), ToolchainError<Self::Installation>> {
        if !cfg!(target_os = "linux") {
            return Err(ToolchainError::Unfixable(UnfixableToolchain::new(
                "GTK4 backend is only supported on Linux",
                "Run GTK4 targets on Linux with `--platform linux --backend gtk4`.",
            )));
        }

        check_linux_gtk4(host).await
    }
}

async fn check_linux_gtk4(
    host: &Host,
) -> Result<(), ToolchainError<LinuxSystemPackagesInstallation>> {
    if !check_pkg_config_exists(host).await {
        let linux_toolchain = LinuxSystemToolchain;
        return match linux_toolchain.check(host).await {
            Ok(()) => Err(ToolchainError::Unfixable(UnfixableToolchain::new(
                "pkg-config not found",
                "Install pkg-config and ensure it is in PATH, then re-run `water doctor`.",
            ))),
            Err(ToolchainError::Fixable(installation)) => {
                Err(ToolchainError::Fixable(installation))
            }
            Err(ToolchainError::Unfixable(e)) => Err(ToolchainError::Unfixable(e)),
        };
    }

    let (missing, outdated) = probe_pkg_config_requirements(host).await;
    if missing.is_empty() && outdated.is_empty() {
        return Ok(());
    }

    // A missing module is fixable via the package manager and outranks an
    // outdated module so fixable gaps still surface first.
    if !missing.is_empty() {
        let linux_toolchain = LinuxSystemToolchain;
        return match linux_toolchain.check(host).await {
            Err(ToolchainError::Fixable(installation)) => {
                Err(ToolchainError::Fixable(installation))
            }
            Err(ToolchainError::Unfixable(e)) => Err(ToolchainError::Unfixable(e)),
            Ok(()) => match gtk4_pkg_config_repair_installation(host, &missing).await {
                Ok(installation) => Err(ToolchainError::Fixable(installation)),
                Err(error) => {
                    let missing = missing.join(", ");
                    let base_hint = install_gtk4_suggestion();
                    Err(ToolchainError::Unfixable(UnfixableToolchain::new(
                        format!("GTK4 pkg-config probe failed: missing {missing}"),
                        format!(
                            "{base_hint} Also ensure these probes pass: `pkg-config --exists gtk4 && pkg-config --atleast-version=4.14 gtk4` and `pkg-config --exists pango && pkg-config --atleast-version=1.50 pango`. Repair planner error: {}",
                            error.message()
                        ),
                    )))
                }
            },
        };
    }

    Err(ToolchainError::Unfixable(outdated_gtk4_error(&outdated)))
}

fn outdated_gtk4_error(outdated: &[OutdatedProbe]) -> UnfixableToolchain {
    let details: Vec<String> = outdated.iter().map(OutdatedProbe::format_detail).collect();
    UnfixableToolchain::new(
        format!("GTK4 dependencies are too old: {}", details.join("; ")),
        "The GTK4 development package is already installed, so re-running the package manager will not upgrade it. Upgrade to a distribution shipping GTK4 >= 4.14 and Pango >= 1.50 (or build them and put their prefix on PKG_CONFIG_PATH) if you need the experimental GTK4 backend. Hydrolysis is the default Linux backend (`water build --platform linux`) and does not require GTK4.",
    )
}

/// Check if pkg-config is available.
async fn check_pkg_config_exists(host: &Host) -> bool {
    host.output("pkg-config", ["--version"])
        .await
        .is_ok_and(|o| o.status.success())
}

async fn check_module_exists(host: &Host, module: &str) -> bool {
    host.output("pkg-config", ["--exists", module])
        .await
        .is_ok_and(|o| o.status.success())
}

async fn check_module_min_version(host: &Host, module: &str, min_version: &str) -> bool {
    host.output(
        "pkg-config",
        [
            format!("--atleast-version={min_version}"),
            module.to_owned(),
        ],
    )
    .await
    .is_ok_and(|o| o.status.success())
}

async fn module_version(host: &Host, module: &str) -> Option<String> {
    let output = host
        .output("pkg-config", ["--modversion", module])
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (!version.is_empty()).then_some(version)
}

async fn probe_pkg_config_module(host: &Host, probe: PkgConfigProbe) -> ProbeOutcome {
    if !check_module_exists(host, probe.module).await {
        return ProbeOutcome::Missing;
    }
    let Some(min_version) = probe.min_version else {
        return ProbeOutcome::Satisfied;
    };
    let (atleast_ok, installed) = join!(
        check_module_min_version(host, probe.module, min_version),
        module_version(host, probe.module),
    );
    let too_old = !atleast_ok
        || installed
            .as_deref()
            .is_some_and(|version| matches!(version_at_least(version, min_version), Ok(false)));
    if too_old {
        ProbeOutcome::TooOld(OutdatedProbe {
            module: probe.module,
            installed,
            min_version,
        })
    } else {
        ProbeOutcome::Satisfied
    }
}

async fn probe_pkg_config_requirements(host: &Host) -> (Vec<String>, Vec<OutdatedProbe>) {
    let mut probes = Vec::with_capacity(REQUIRED_PROBES.len());
    for &probe in REQUIRED_PROBES {
        probes.push(probe_pkg_config_module(host, probe));
    }
    let outcomes = futures_util::stream::iter(probes)
        .buffered(8)
        .collect::<Vec<_>>()
        .await;

    let mut missing = Vec::new();
    let mut outdated = Vec::new();
    for (probe, outcome) in REQUIRED_PROBES.iter().zip(outcomes) {
        match outcome {
            ProbeOutcome::Satisfied => {}
            ProbeOutcome::Missing => missing.push(probe.display()),
            ProbeOutcome::TooOld(detail) => outdated.push(detail),
        }
    }

    (missing, outdated)
}

/// Get platform-specific suggestion for installing GTK4.
const fn install_gtk4_suggestion() -> &'static str {
    "GTK4 was not discoverable via pkg-config. Ensure GTK4 development packages are installed for your distribution and `pkg-config --exists gtk4` succeeds."
}

#[cfg(test)]
mod tests {
    use super::{PkgConfigProbe, install_gtk4_suggestion};

    #[test]
    fn gtk4_suggestion_mentions_pkg_config_probe() {
        let gtk4 = install_gtk4_suggestion();
        assert!(gtk4.contains("pkg-config"));
        assert!(gtk4.contains("gtk4"));
    }

    #[test]
    fn pkg_config_probe_display_formats_min_version() {
        let probe = PkgConfigProbe {
            module: "pango",
            min_version: Some("1.50"),
        };
        assert_eq!(probe.display(), "pango>=1.50");
    }

    #[test]
    fn pkg_config_probe_display_without_version() {
        let probe = PkgConfigProbe {
            module: "gtk4",
            min_version: None,
        };
        assert_eq!(probe.display(), "gtk4");
    }
}

#[cfg(test)]
mod host_tests {
    use super::Gtk4Toolchain;
    use crate::toolchain::testing::TestMachine;
    use crate::toolchain::{Toolchain, ToolchainError};

    #[test]
    #[cfg(not(target_os = "linux"))]
    fn off_linux_is_unfixable() {
        let machine = TestMachine::new();
        let host = machine.host(Vec::<(String, String)>::new());
        let result = smol::block_on(Gtk4Toolchain.check(&host));
        assert!(
            matches!(result, Err(ToolchainError::Unfixable(_))),
            "GTK4 outside Linux must be unfixable: {result:?}"
        );
    }

    #[cfg(unix)]
    mod probe_tests {
        use super::super::check_linux_gtk4;
        use crate::toolchain::ToolchainError;
        use crate::toolchain::testing::TestMachine;

        const APT_PACKAGES: &str = "build-essential pkg-config libgtk-4-dev libpango1.0-dev libwayland-dev \
             wayland-protocols libasound2-dev libgbm-dev libxcb1-dev \
             libclang-dev libfontconfig-dev ca-certificates";

        fn base_apt_machine() -> TestMachine {
            let machine = TestMachine::new();
            for tool in ["apt-get", "dpkg-query", "pkg-config"] {
                machine.install(tool);
            }
            machine.respond_pkg_config_module("egl", "1.5.0");
            machine
        }

        #[test]
        fn outdated_gtk4_returns_unfixable_with_versions() {
            let machine = base_apt_machine();
            // Ubuntu 22.04 ships libgtk-4-dev 4.6.9 and pango 1.50.6.
            machine.respond_pkg_config_module("gtk4", "4.6.9");
            machine.respond_pkg_config_module("pango", "1.50.6");
            let host = machine.host([
                (
                    String::from("WATERUI_FAKE_DPKG_INSTALLED"),
                    APT_PACKAGES.to_string(),
                ),
                (
                    String::from("WATERUI_FAKE_PKG_CONFIG_TOO_OLD"),
                    String::from("gtk4"),
                ),
            ]);
            let Err(ToolchainError::Unfixable(error)) = smol::block_on(check_linux_gtk4(&host))
            else {
                panic!("outdated installed gtk4 must be unfixable, not fixable");
            };
            assert!(
                error.message().contains("4.6.9") && error.message().contains("4.14"),
                "unexpected message: {}",
                error.message()
            );
            assert!(
                error.suggestion().contains("Hydrolysis"),
                "suggestion should note Hydrolysis default: {}",
                error.suggestion()
            );
        }

        #[test]
        fn outdated_gtk4_detected_from_modversion_even_without_too_old_flag() {
            let machine = base_apt_machine();
            machine.respond_pkg_config_module("gtk4", "4.6.9");
            machine.respond_pkg_config_module("pango", "1.50.6");
            let host = machine.host([(
                String::from("WATERUI_FAKE_DPKG_INSTALLED"),
                APT_PACKAGES.to_string(),
            )]);
            let Err(ToolchainError::Unfixable(error)) = smol::block_on(check_linux_gtk4(&host))
            else {
                panic!("outdated installed gtk4 must be unfixable");
            };
            assert!(
                error.message().contains("4.6.9") && error.message().contains("4.14"),
                "unexpected message: {}",
                error.message()
            );
        }

        #[test]
        fn missing_gtk4_returns_fixable_under_apt() {
            let machine = base_apt_machine();
            machine.respond_pkg_config_module("pango", "1.50.6");
            let host = machine.host([(
                String::from("WATERUI_FAKE_DPKG_INSTALLED"),
                APT_PACKAGES.to_string(),
            )]);
            let Err(ToolchainError::Fixable(install)) = smol::block_on(check_linux_gtk4(&host))
            else {
                panic!("absent gtk4 module under apt must be fixable");
            };
            assert!(
                install
                    .missing_packages()
                    .iter()
                    .any(|pkg| pkg == "libgtk-4-dev"),
                "expected libgtk-4-dev repair package, got {:?}",
                install.missing_packages()
            );
        }

        #[test]
        fn missing_probe_outranks_outdated_probe() {
            let machine = base_apt_machine();
            machine.respond_pkg_config_module("gtk4", "4.6.9");
            let host = machine.host([(
                String::from("WATERUI_FAKE_DPKG_INSTALLED"),
                APT_PACKAGES.to_string(),
            )]);
            let Err(ToolchainError::Fixable(install)) = smol::block_on(check_linux_gtk4(&host))
            else {
                panic!("missing pango must still be fixable even when gtk4 is outdated");
            };
            assert!(
                install
                    .missing_packages()
                    .iter()
                    .any(|pkg| pkg == "libpango1.0-dev"),
                "expected libpango1.0-dev repair package, got {:?}",
                install.missing_packages()
            );
        }

        #[test]
        fn satisfied_probes_return_ok() {
            let machine = base_apt_machine();
            machine.respond_pkg_config_module("gtk4", "4.14.2");
            machine.respond_pkg_config_module("pango", "1.50.6");
            let host = machine.host([(
                String::from("WATERUI_FAKE_DPKG_INSTALLED"),
                APT_PACKAGES.to_string(),
            )]);
            smol::block_on(check_linux_gtk4(&host))
                .expect("gtk4 4.14.2 and pango 1.50.6 must satisfy probes");
        }
    }

    #[cfg(target_os = "linux")]
    mod linux {
        use super::*;

        const APT_PACKAGES: &str = "build-essential pkg-config libgtk-4-dev libpango1.0-dev libwayland-dev \
             wayland-protocols libasound2-dev libva-dev libgbm-dev libxcb1-dev \
             libclang-dev libfontconfig-dev ca-certificates";

        /// Machine with pkg-config and both GTK probes satisfied, and an apt
        /// package set that leaves `LinuxSystemToolchain` satisfied as well.
        fn complete_machine() -> TestMachine {
            let machine = TestMachine::new();
            for tool in ["apt-get", "dpkg-query", "pkg-config"] {
                machine.install(tool);
            }
            machine.respond_pkg_config_module("gtk4", "4.18.0");
            machine.respond_pkg_config_module("pango", "1.56.0");
            machine.respond_pkg_config_module("libva", "1.20.0");
            machine.respond_pkg_config_var("libva_version", "2.20.0");
            machine.respond_pkg_config_module("libpipewire-0.3", "0.3.65");
            machine
        }

        #[test]
        fn ok_when_probes_and_packages_satisfied() {
            let machine = complete_machine();
            let host = machine.host([(
                String::from("WATERUI_FAKE_DPKG_INSTALLED"),
                APT_PACKAGES.to_string(),
            )]);
            smol::block_on(Gtk4Toolchain.check(&host))
                .expect("satisfied gtk4/pango probes plus complete apt set must be ok");
        }

        #[test]
        fn missing_probe_with_apt_is_fixable() {
            let machine = TestMachine::new();
            for tool in ["apt-get", "dpkg-query", "pkg-config"] {
                machine.install(tool);
            }
            let host = machine.host([(
                String::from("WATERUI_FAKE_DPKG_INSTALLED"),
                String::from("pkg-config"),
            )]);
            let result = smol::block_on(Gtk4Toolchain.check(&host));
            assert!(
                matches!(result, Err(ToolchainError::Fixable(_))),
                "missing gtk4 probes under apt must produce a fixable install: {result:?}"
            );
        }

        #[test]
        fn missing_probes_fixable_via_repair_when_packages_complete() {
            let machine = complete_machine();
            // Drop the gtk4 module response: `--exists gtk4` now fails while
            // every apt package still reports installed, so the fix must come
            // from the repair-installation path. `PKG_CONFIG_GTK4` is the
            // response key the dispatcher derives for `gtk4` — the raw name.
            std::fs::remove_file(machine.responses().join("PKG_CONFIG_gtk4"))
                .expect("remove staged gtk4 module response");
            let host = machine.host([(
                String::from("WATERUI_FAKE_DPKG_INSTALLED"),
                APT_PACKAGES.to_string(),
            )]);
            let result = smol::block_on(Gtk4Toolchain.check(&host));
            assert!(
                matches!(result, Err(ToolchainError::Fixable(_))),
                "complete packages + missing gtk4 probe must repair via package mapping: {result:?}"
            );
        }

        #[test]
        fn outdated_gtk4_is_unfixable_even_when_packages_installed() {
            let machine = complete_machine();
            machine.respond_pkg_config_module("gtk4", "4.6.9");
            machine.respond_pkg_config_module("pango", "1.50.6");
            let host = machine.host([
                (
                    String::from("WATERUI_FAKE_DPKG_INSTALLED"),
                    APT_PACKAGES.to_string(),
                ),
                (
                    String::from("WATERUI_FAKE_PKG_CONFIG_TOO_OLD"),
                    String::from("gtk4"),
                ),
            ]);
            let Err(ToolchainError::Unfixable(error)) = smol::block_on(Gtk4Toolchain.check(&host))
            else {
                panic!("outdated installed gtk4 must be unfixable, not fixable");
            };
            assert!(
                error.message().contains("4.6.9") && error.message().contains("4.14"),
                "unexpected message: {}",
                error.message()
            );
            assert!(
                error.suggestion().contains("Hydrolysis"),
                "suggestion should note Hydrolysis default: {}",
                error.suggestion()
            );
        }

        #[test]
        fn unfixable_without_package_manager() {
            let machine = TestMachine::new();
            machine.install("pkg-config");
            let host = machine.host(Vec::<(String, String)>::new());
            let result = smol::block_on(Gtk4Toolchain.check(&host));
            assert!(
                matches!(result, Err(ToolchainError::Unfixable(_))),
                "no package manager must be unfixable: {result:?}"
            );
        }

        #[test]
        fn unfixable_when_pkg_config_missing_but_packages_installed() {
            let machine = TestMachine::new();
            machine.install("apt-get");
            machine.install("dpkg-query");
            let host = machine.host([(
                String::from("WATERUI_FAKE_DPKG_INSTALLED"),
                APT_PACKAGES.to_string(),
            )]);
            let result = smol::block_on(Gtk4Toolchain.check(&host));
            assert!(
                matches!(result, Err(ToolchainError::Unfixable(_))),
                "installed packages without pkg-config must be unfixable: {result:?}"
            );
        }
    }
}
