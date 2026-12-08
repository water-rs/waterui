//! Background services crates declare, from
//! `[[package.metadata.waterui.service]]`.
//!
//! A service is a separate executable the package installs and the system
//! keeps running: a systemd unit on Linux, a packaged service on Windows. The generated backend crate
//! declares one `[[bin]]` per service, which links the project crate and
//! exits with the status the declared `entry` symbol returns. The
//! declarations are therefore read from the app's dependency graph before
//! the build, through `cargo metadata`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use askama::Template as _;
use eyre::Context as _;
use serde::{Deserialize, Serialize};
use smol::fs;

/// Markers bracketing the block of `[[bin]]` tables [`stage_services`]
/// maintains at the end of the generated backend's `Cargo.toml`. The
/// manifest is rendered with the pair empty; the stage fills it.
pub const SERVICES_BEGIN: &str = "# begin waterui services";
/// See [`SERVICES_BEGIN`].
pub const SERVICES_END: &str = "# end waterui services";

/// The directory, relative to the backend crate, the service entries are
/// staged into.
const SERVICE_SOURCES_DIR: &str = "src/bin/waterui-services";

/// One `[[package.metadata.waterui.service]]` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ServiceDeclaration {
    /// The service's name within the app: lowercase ASCII letters, digits
    /// and `-`, starting with a letter.
    name: String,
    /// The C symbol of the service's `extern "C" fn() -> i32` entry, whose
    /// return value is the process's exit status.
    entry: String,
    /// A one-line description for the system's service list.
    description: String,
    /// What the service needs on Linux.
    #[serde(default)]
    linux: LinuxService,
    /// What the service needs on Windows.
    #[serde(default)]
    windows: WindowsService,
}

/// The Windows part of a service declaration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct WindowsService {
    /// The service name Windows registers; `<bundle id>.<service>` when unset.
    name: Option<String>,
    /// Whether the service starts with the system, on demand, or never.
    #[serde(default)]
    startup_type: WindowsStartupType,
    /// The service account Windows runs it under.
    #[serde(default)]
    start_account: WindowsServiceAccount,
    /// Additional arguments Windows passes to the service executable.
    arguments: Option<String>,
}

/// The startup type of a Windows service.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowsStartupType {
    /// Start when the system starts.
    Auto,
    /// Start on demand.
    #[default]
    Manual,
    /// Never start.
    Disabled,
}

impl WindowsStartupType {
    /// The `desktop6:Service/@StartupType` value.
    #[must_use]
    pub const fn msix_value(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
            Self::Disabled => "disabled",
        }
    }
}

/// The account a Windows service runs under.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WindowsServiceAccount {
    /// The `LocalSystem` account, with administrator rights on the machine.
    LocalSystem,
    /// The least-privileged `LocalService` account.
    #[default]
    LocalService,
    /// The `NetworkService` account.
    NetworkService,
}

impl WindowsServiceAccount {
    /// The `desktop6:Service/@StartAccount` value.
    #[must_use]
    pub const fn msix_value(self) -> &'static str {
        match self {
            Self::LocalSystem => "localSystem",
            Self::LocalService => "localService",
            Self::NetworkService => "networkService",
        }
    }
}

/// The Linux part of a service declaration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct LinuxService {
    /// The `CAP_*` capabilities the service holds; everything else is
    /// dropped from its bounding set.
    #[serde(default)]
    capabilities: Vec<String>,
    /// The account the service runs as; a transient `DynamicUser` when
    /// unset.
    user: Option<String>,
    /// The prompt of the polkit action `<bundle id>.<service>` the package
    /// installs for the service to authorize its clients against; no action
    /// when unset. Users with an active local session are allowed, others
    /// authenticate as an administrator.
    polkit_message: Option<String>,
}

/// Linux capability names, from `capabilities(7)` (`linux/capability.h`,
/// `CAP_LAST_CAP` = `CAP_CHECKPOINT_RESTORE`).
const LINUX_CAPABILITIES: &[&str] = &[
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_DAC_READ_SEARCH",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_SETGID",
    "CAP_SETUID",
    "CAP_SETPCAP",
    "CAP_LINUX_IMMUTABLE",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_BROADCAST",
    "CAP_NET_ADMIN",
    "CAP_NET_RAW",
    "CAP_IPC_LOCK",
    "CAP_IPC_OWNER",
    "CAP_SYS_MODULE",
    "CAP_SYS_RAWIO",
    "CAP_SYS_CHROOT",
    "CAP_SYS_PTRACE",
    "CAP_SYS_PACCT",
    "CAP_SYS_ADMIN",
    "CAP_SYS_BOOT",
    "CAP_SYS_NICE",
    "CAP_SYS_RESOURCE",
    "CAP_SYS_TIME",
    "CAP_SYS_TTY_CONFIG",
    "CAP_MKNOD",
    "CAP_LEASE",
    "CAP_AUDIT_WRITE",
    "CAP_AUDIT_CONTROL",
    "CAP_SETFCAP",
    "CAP_MAC_OVERRIDE",
    "CAP_MAC_ADMIN",
    "CAP_SYSLOG",
    "CAP_WAKE_ALARM",
    "CAP_BLOCK_SUSPEND",
    "CAP_AUDIT_READ",
    "CAP_PERFMON",
    "CAP_BPF",
    "CAP_CHECKPOINT_RESTORE",
];

impl ServiceDeclaration {
    /// The service's name within the app.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The service's description.
    #[cfg(unix)]
    #[must_use]
    pub fn description(&self) -> &str {
        &self.description
    }

    /// The Linux capabilities the service holds.
    #[cfg(unix)]
    #[must_use]
    pub fn linux_capabilities(&self) -> &[String] {
        &self.linux.capabilities
    }

    /// The Linux account the service runs as, when not a dynamic one.
    #[cfg(unix)]
    #[must_use]
    pub fn linux_user(&self) -> Option<&str> {
        self.linux.user.as_deref()
    }

    /// The polkit action's prompt, when the service declares one.
    #[cfg(unix)]
    #[must_use]
    pub fn linux_polkit_message(&self) -> Option<&str> {
        self.linux.polkit_message.as_deref()
    }

    /// The service name Windows registers, when the declaration overrides
    /// `<bundle id>.<service>`.
    #[must_use]
    pub fn windows_name(&self) -> Option<&str> {
        self.windows.name.as_deref()
    }

    /// The service's Windows startup type.
    #[must_use]
    pub const fn windows_startup_type(&self) -> WindowsStartupType {
        self.windows.startup_type
    }

    /// The account Windows runs the service under.
    #[must_use]
    pub const fn windows_start_account(&self) -> WindowsServiceAccount {
        self.windows.start_account
    }

    /// Additional arguments Windows passes to the service executable.
    #[must_use]
    pub fn windows_arguments(&self) -> Option<&str> {
        self.windows.arguments.as_deref()
    }

    fn check(&self, crate_name: &str) -> eyre::Result<()> {
        let mut name = self.name.chars();
        eyre::ensure!(
            name.next().is_some_and(|first| first.is_ascii_lowercase())
                && name.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "{crate_name} declares service `{}`: a service name is lowercase ASCII letters, digits and `-`, starting with a letter",
            self.name
        );
        let mut entry = self.entry.chars();
        eyre::ensure!(
            entry
                .next()
                .is_some_and(|first| first == '_' || first.is_ascii_alphabetic())
                && entry.all(|c| c == '_' || c.is_ascii_alphanumeric()),
            "{crate_name} declares service `{}` with entry `{}`: the entry is a C symbol",
            self.name,
            self.entry
        );
        eyre::ensure!(
            !self.description.is_empty() && !self.description.contains('\n'),
            "{crate_name} declares service `{}`: the description is one non-empty line",
            self.name
        );
        for capability in &self.linux.capabilities {
            eyre::ensure!(
                LINUX_CAPABILITIES.contains(&capability.as_str()),
                "{crate_name} declares service `{}` with Linux capability `{capability}`, which capabilities(7) does not define",
                self.name
            );
        }
        if let Some(user) = &self.linux.user {
            eyre::ensure!(
                !user.is_empty() && !user.chars().any(char::is_whitespace),
                "{crate_name} declares service `{}` with Linux user `{user}`, which is not an account name",
                self.name
            );
        }
        if let Some(message) = &self.linux.polkit_message {
            eyre::ensure!(
                !message.is_empty() && !message.contains('\n'),
                "{crate_name} declares service `{}`: the polkit message is one non-empty line",
                self.name
            );
        }
        if let Some(name) = &self.windows.name {
            eyre::ensure!(
                !name.is_empty()
                    && name.chars().count() <= 256
                    && !name
                        .chars()
                        .any(|c| c.is_control() || c == '/' || c == '\\'),
                "{crate_name} declares service `{}` with Windows service name `{name}`, which is not a service name",
                self.name
            );
        }
        if let Some(arguments) = &self.windows.arguments {
            eyre::ensure!(
                !arguments.is_empty()
                    && arguments.chars().count() <= 32_767
                    && arguments.trim() == arguments,
                "{crate_name} declares service `{}` with Windows arguments that are empty or padded with whitespace",
                self.name
            );
        }
        Ok(())
    }
}

/// The services the dependency graph declares, keyed by name.
///
/// The same declaration arriving from two crates (two versions of one crate,
/// say) is kept once; two different declarations under one name fail.
#[derive(Debug, Default)]
pub struct Services {
    services: BTreeMap<String, (String, ServiceDeclaration)>,
}

impl Services {
    /// Merges `crate_name`'s declarations.
    ///
    /// # Errors
    ///
    /// Returns an error when a declaration is malformed or conflicts with
    /// one already merged.
    pub fn merge(
        &mut self,
        crate_name: &str,
        declared: Vec<ServiceDeclaration>,
    ) -> eyre::Result<()> {
        for service in declared {
            service.check(crate_name)?;
            match self.services.get(&service.name) {
                Some((other_crate, other)) => eyre::ensure!(
                    *other == service,
                    "crates `{other_crate}` and `{crate_name}` declare different services named `{}`",
                    service.name
                ),
                None => {
                    self.services
                        .insert(service.name.clone(), (crate_name.to_owned(), service));
                }
            }
        }
        Ok(())
    }

    /// The merged services, ordered by name.
    pub fn iter(&self) -> impl Iterator<Item = &ServiceDeclaration> {
        self.services.values().map(|(_, service)| service)
    }
}

/// The executable a service ships as: `<app binary>-<service>`.
#[must_use]
pub fn service_binary_name(app_binary: &str, service: &str) -> String {
    format!("{app_binary}-{service}")
}

#[derive(askama::Template)]
#[template(path = "src/templates/service/main.rs.tpl", escape = "none")]
struct ServiceMainTemplate<'a> {
    service: &'a str,
    app_crate: &'a str,
    entry: &'a str,
}

#[derive(Serialize)]
struct BinTables {
    bin: Vec<BinTable>,
}

#[derive(Serialize)]
struct BinTable {
    name: String,
    path: String,
}

/// Stages `services` into the generated backend crate at `backend_dir`: one
/// entry source per service under `src/bin/waterui-services/`, and one
/// `[[bin]]` per service in the manifest's managed block. `app_crate` is the
/// app crate's Rust identifier and `app_binary` the backend's own binary
/// name. A service whose crate left the graph loses its source and its
/// `[[bin]]`.
///
/// # Errors
///
/// Returns an error when the manifest has no managed block, or a file
/// cannot be rendered or written.
pub async fn stage_services(
    backend_dir: &Path,
    services: &Services,
    app_crate: &str,
    app_binary: &str,
) -> eyre::Result<()> {
    let sources = backend_dir.join(SERVICE_SOURCES_DIR);
    if sources.exists() {
        fs::remove_dir_all(&sources).await?;
    }
    let mut bins = Vec::new();
    for service in services.iter() {
        fs::create_dir_all(&sources).await?;
        let relative = format!("{SERVICE_SOURCES_DIR}/{}.rs", service.name);
        let source = ServiceMainTemplate {
            service: &service.name,
            app_crate,
            entry: &service.entry,
        }
        .render()
        .wrap_err_with(|| format!("rendering the `{}` service entry", service.name))?;
        fs::write(backend_dir.join(&relative), source).await?;
        bins.push(BinTable {
            name: service_binary_name(app_binary, &service.name),
            path: relative,
        });
    }
    let block = if bins.is_empty() {
        format!("{SERVICES_BEGIN}\n{SERVICES_END}")
    } else {
        let tables = toml::to_string(&BinTables { bin: bins })
            .wrap_err("serializing the service `[[bin]]` tables")?;
        format!("{SERVICES_BEGIN}\n{}\n{SERVICES_END}", tables.trim_end())
    };
    let manifest_path: PathBuf = backend_dir.join("Cargo.toml");
    let existing = fs::read_to_string(&manifest_path)
        .await
        .wrap_err_with(|| format!("reading {}", manifest_path.display()))?;
    let body = super::splice_managed_block(
        &existing,
        &manifest_path,
        SERVICES_BEGIN,
        SERVICES_END,
        &block,
    )?
    .ok_or_else(|| {
        eyre::eyre!(
            "{} has no managed services block ({SERVICES_BEGIN} / {SERVICES_END}); the backend manifest must end with the marker pair",
            manifest_path.display()
        )
    })?;
    crate::templates::write_file_if_changed(&manifest_path, body.as_bytes())
        .await
        .map_err(Into::into)
}

#[cfg(unix)]
#[derive(askama::Template)]
#[template(path = "linux/service.service.tpl", escape = "none")]
struct SystemdUnitTemplate<'a> {
    description: &'a str,
    exec_start: &'a str,
    user: Option<&'a str>,
    capabilities: String,
    runtime_directory: String,
}

/// The systemd unit name of `service` in the app `bundle_id`:
/// `<bundle id>.<service>.service`, unique per app.
#[cfg(unix)]
#[must_use]
pub fn systemd_unit_name(bundle_id: &str, service: &ServiceDeclaration) -> String {
    format!("{bundle_id}.{}.service", service.name())
}

/// The service name Windows registers for `service`: its declared override,
/// or `<bundle id>.<service>` so two apps' same-named services do not collide
/// in the machine-wide service namespace.
#[must_use]
pub fn windows_service_name(bundle_id: &str, service: &ServiceDeclaration) -> String {
    service.windows_name().map_or_else(
        || format!("{bundle_id}.{}", service.name()),
        ToOwned::to_owned,
    )
}

#[cfg(unix)]
#[derive(askama::Template)]
#[template(path = "linux/polkit.policy.tpl", escape = "html")]
struct PolkitPolicyTemplate<'a> {
    action: &'a str,
    description: &'a str,
    message: &'a str,
}

/// The polkit action `<bundle id>.<service>` and its policy file, when
/// `service` declares a polkit message.
///
/// # Errors
///
/// Returns an error when the bundle identifier is not a polkit action
/// identifier (lowercase ASCII letters, digits, `.` and `-`), or the
/// template does not render.
#[cfg(unix)]
pub fn polkit_policy(
    bundle_id: &str,
    service: &ServiceDeclaration,
) -> eyre::Result<Option<(String, String)>> {
    let Some(message) = service.linux_polkit_message() else {
        return Ok(None);
    };
    let action = format!("{bundle_id}.{}", service.name());
    eyre::ensure!(
        action
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-'),
        "the `{}` service's polkit action `{action}` must be lowercase ASCII letters, digits, `.` and `-`; the bundle identifier `{bundle_id}` is not",
        service.name()
    );
    let policy = PolkitPolicyTemplate {
        action: &action,
        description: service.description(),
        message,
    }
    .render()
    .wrap_err_with(|| format!("rendering the `{}` polkit action", service.name()))?;
    Ok(Some((action, policy)))
}

/// The systemd unit running `service` of the app `bundle_id` from
/// `executable`, with exactly the declared capabilities in its bounding and
/// ambient sets, and `/run/<bundle id>.<service>` as its runtime directory,
/// where the service and the app meet (a control socket).
///
/// # Errors
///
/// Returns an error when the template does not render.
#[cfg(unix)]
pub fn systemd_unit(
    bundle_id: &str,
    service: &ServiceDeclaration,
    executable: &str,
) -> eyre::Result<String> {
    SystemdUnitTemplate {
        description: service.description(),
        exec_start: executable,
        user: service.linux_user(),
        capabilities: service.linux_capabilities().join(" "),
        runtime_directory: format!("{bundle_id}.{}", service.name()),
    }
    .render()
    .wrap_err_with(|| format!("rendering the `{}` systemd unit", service.name()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Tables {
        service: Vec<ServiceDeclaration>,
    }

    fn declared(toml_text: &str) -> Vec<ServiceDeclaration> {
        toml::from_str::<Tables>(toml_text)
            .expect("service tables parse")
            .service
    }

    const TUNNEL: &str = r#"
[[service]]
name = "tunnel"
entry = "waterkit_vpn_service_main"
description = "VPN tunnel"
linux.capabilities = ["CAP_NET_ADMIN"]
linux.polkit-message = "Authentication is required to control the VPN"
"#;

    const WINDOWS_TUNNEL: &str = r#"
[[service]]
name = "tunnel"
entry = "waterkit_vpn_service_main"
description = "VPN tunnel"
windows.name = "AcmeVpnTunnel"
windows.startup-type = "auto"
windows.start-account = "local-system"
windows.arguments = "--config tunnel"
"#;

    #[test]
    fn windows_options_default_to_on_demand_least_privilege() {
        let service = &declared(TUNNEL)[0];
        assert_eq!(service.windows_name(), None);
        assert_eq!(service.windows_startup_type(), WindowsStartupType::Manual);
        assert_eq!(
            service.windows_start_account(),
            WindowsServiceAccount::LocalService
        );
        assert_eq!(service.windows_arguments(), None);
        assert_eq!(
            windows_service_name("dev.acme.app", service),
            "dev.acme.app.tunnel"
        );
    }

    #[test]
    fn windows_options_parse_and_override_the_service_name() {
        let service = &declared(WINDOWS_TUNNEL)[0];
        assert_eq!(service.windows_name(), Some("AcmeVpnTunnel"));
        assert_eq!(service.windows_startup_type(), WindowsStartupType::Auto);
        assert_eq!(
            service.windows_start_account(),
            WindowsServiceAccount::LocalSystem
        );
        assert_eq!(service.windows_arguments(), Some("--config tunnel"));
        assert_eq!(
            windows_service_name("dev.acme.app", service),
            "AcmeVpnTunnel"
        );
    }

    #[test]
    fn malformed_windows_options_name_their_crate() {
        for (from, to) in [
            ("windows.name = \"AcmeVpnTunnel\"", "windows.name = \"\""),
            (
                "windows.name = \"AcmeVpnTunnel\"",
                "windows.name = \"Acme/Vpn\"",
            ),
            (
                "windows.arguments = \"--config tunnel\"",
                "windows.arguments = \"\"",
            ),
            (
                "windows.arguments = \"--config tunnel\"",
                "windows.arguments = \" --config tunnel\"",
            ),
            (
                "windows.arguments = \"--config tunnel\"",
                "windows.arguments = \"--config tunnel \"",
            ),
        ] {
            let error = Services::default()
                .merge("waterkit-vpn", declared(&WINDOWS_TUNNEL.replace(from, to)))
                .expect_err(to);
            assert!(
                error
                    .to_string()
                    .starts_with("waterkit-vpn declares service"),
                "{error}"
            );
        }
        let long_name = WINDOWS_TUNNEL.replace("AcmeVpnTunnel", &"a".repeat(257));
        assert!(
            Services::default()
                .merge("waterkit-vpn", declared(&long_name))
                .is_err()
        );
        assert!(
            toml::from_str::<Tables>(&WINDOWS_TUNNEL.replace(
                "windows.startup-type = \"auto\"",
                "windows.startup-type = \"fast\""
            ))
            .is_err()
        );
        assert!(
            toml::from_str::<Tables>(
                &WINDOWS_TUNNEL.replace("windows.", "windows.unknown = 1\nwindows.")
            )
            .is_err()
        );
    }

    #[test]
    fn identical_declarations_merge_and_different_ones_conflict() {
        let mut services = Services::default();
        services
            .merge("waterkit-vpn", declared(TUNNEL))
            .expect("merge");
        services
            .merge("waterkit-vpn", declared(TUNNEL))
            .expect("the same declaration twice merges");
        assert_eq!(services.iter().count(), 1);
        let other = TUNNEL.replace("VPN tunnel", "Other tunnel");
        let error = services
            .merge("acme-vpn", declared(&other))
            .expect_err("a different service under one name conflicts");
        assert!(
            error.to_string().contains("`waterkit-vpn` and `acme-vpn`"),
            "{error}"
        );
    }

    #[test]
    fn malformed_declarations_name_their_crate() {
        for (from, to) in [
            ("name = \"tunnel\"", "name = \"Tunnel\""),
            ("entry = \"waterkit_vpn_service_main\"", "entry = \"9main\""),
            ("description = \"VPN tunnel\"", "description = \"\""),
            ("\"CAP_NET_ADMIN\"", "\"CAP_NET_ADMIM\""),
        ] {
            let error = Services::default()
                .merge("waterkit-vpn", declared(&TUNNEL.replace(from, to)))
                .expect_err(to);
            assert!(
                error
                    .to_string()
                    .starts_with("waterkit-vpn declares service"),
                "{error}"
            );
        }
        assert!(
            toml::from_str::<Tables>(&TUNNEL.replace("linux.", "linux.unknown = 1\nlinux."))
                .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_unit_holds_only_the_declared_capabilities() {
        let mut services = Services::default();
        services
            .merge("waterkit-vpn", declared(TUNNEL))
            .expect("merge");
        let service = services.iter().next().expect("one service");
        assert_eq!(
            systemd_unit_name("dev.acme.app", service),
            "dev.acme.app.tunnel.service"
        );
        let unit =
            systemd_unit("dev.acme.app", service, "/opt/dev.acme.app/acme-tunnel").expect("unit");
        assert_eq!(
            unit,
            include_str!("../../../tests/fixtures/services/tunnel.service")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_polkit_action_is_named_after_the_app_and_service() {
        let mut services = Services::default();
        services
            .merge("waterkit-vpn", declared(TUNNEL))
            .expect("merge");
        let service = services.iter().next().expect("one service");
        let (action, policy) = polkit_policy("dev.acme.app", service)
            .expect("policy")
            .expect("declared");
        assert_eq!(action, "dev.acme.app.tunnel");
        assert_eq!(
            policy,
            include_str!("../../../tests/fixtures/services/tunnel.policy")
        );
        assert!(polkit_policy("dev.Acme.app", service).is_err());
    }

    /// Staging writes one entry and one `[[bin]]` per service, and an empty
    /// set restores the scaffolded manifest.
    #[test]
    fn staging_writes_an_entry_and_a_bin_per_service() {
        let backend = tempfile::tempdir().expect("backend dir");
        let manifest = backend.path().join("Cargo.toml");
        let scaffolded = format!(
            "{}\n{SERVICES_BEGIN}\n{SERVICES_END}\n",
            include_str!("../../../tests/fixtures/services/scaffolded.toml")
        );
        std::fs::write(&manifest, &scaffolded).expect("manifest");
        let mut services = Services::default();
        services
            .merge("waterkit-vpn", declared(TUNNEL))
            .expect("merge");

        smol::block_on(stage_services(
            backend.path(),
            &services,
            "acme",
            "acme-hydrolysis",
        ))
        .expect("stage");
        let staged: toml::Table =
            toml::from_str(&std::fs::read_to_string(&manifest).expect("staged")).expect("TOML");
        let bins = staged["bin"].as_array().expect("bins");
        assert_eq!(bins.len(), 2, "{bins:?}");
        assert_eq!(bins[1]["name"].as_str(), Some("acme-hydrolysis-tunnel"));
        let entry =
            std::fs::read_to_string(backend.path().join("src/bin/waterui-services/tunnel.rs"))
                .expect("entry");
        assert!(entry.contains("use acme as _;"), "{entry}");
        assert!(
            entry.contains("fn waterkit_vpn_service_main() -> i32;"),
            "{entry}"
        );

        smol::block_on(stage_services(
            backend.path(),
            &Services::default(),
            "acme",
            "acme-hydrolysis",
        ))
        .expect("restage");
        assert_eq!(
            std::fs::read_to_string(&manifest).expect("restaged"),
            scaffolded
        );
        assert!(!backend.path().join("src/bin/waterui-services").exists());
    }
}
