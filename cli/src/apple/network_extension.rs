//! Network Extension packet tunnel provider assembly.
//!
//! A crate whose provider class is defined in Rust emits a
//! [`PACKET_TUNNEL_RECORD`] declaration into the project crate's artifact,
//! naming the Objective-C class and the C symbol that registers it.
//! Packaging generates the entry that calls the symbol before the runtime
//! looks the class up, links it against the same `libwaterui_app` the app
//! links, and writes the bundle the audience requires: an app extension for
//! iOS and App Store macOS, a system extension for Developer ID macOS, where
//! Apple does not accept a packet tunnel app extension (TN3134).

use eyre::Context as _;
use waterui_meta::network_extension::{PACKET_TUNNEL_RECORD, PacketTunnelProvider};

use crate::artifact_symbols::ArtifactSymbols;

/// The extension point a packet tunnel provider serves.
pub const PACKET_TUNNEL_EXTENSION_POINT: &str = "com.apple.networkextension.packet-tunnel";

/// The `Info.plist` key naming the App Group a packet tunnel app and its
/// provider share, read at run time: a system extension's group carries the
/// signing team, which only the CLI knows.
pub const APP_GROUP_INFO_PLIST_KEY: &str = "WaterUINetworkExtensionAppGroup";

/// The Network Extension entitlement key.
pub const NETWORK_EXTENSION_ENTITLEMENT: &str = "com.apple.developer.networking.networkextension";

/// The entitlement letting the host app activate a system extension.
pub const SYSTEM_EXTENSION_INSTALL_ENTITLEMENT: &str =
    "com.apple.developer.system-extension.install";

/// A provider the app artifact declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredProvider {
    /// The Objective-C class `NEProvider` instantiates.
    pub class: String,
    /// The C symbol registering the class with the Objective-C runtime.
    pub register: String,
}

/// The provider the app artifact declares, if any.
///
/// # Errors
///
/// Returns an error when the declaration record does not decode.
pub fn declared_packet_tunnel(symbols: &ArtifactSymbols) -> eyre::Result<Option<DeclaredProvider>> {
    if symbols.leaves_with_prefix(PACKET_TUNNEL_RECORD).is_empty() {
        return Ok(None);
    }
    let payload = symbols.meta_record(PACKET_TUNNEL_RECORD)?;
    let provider = PacketTunnelProvider::decode(&payload)
        .map_err(|error| eyre::eyre!("`{PACKET_TUNNEL_RECORD}` does not decode: {error}"))
        .wrap_err("the app's packet tunnel provider declaration is malformed")?;
    Ok(Some(DeclaredProvider {
        class: provider.class().to_owned(),
        register: provider.register().to_owned(),
    }))
}

/// The bundle a provider ships as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProviderBundle {
    /// A `.appex` in `PlugIns`: iOS, and macOS outside Developer ID
    /// distribution.
    AppExtension,
    /// A `.systemextension` in `Contents/Library/SystemExtensions`: Developer
    /// ID macOS distribution.
    SystemExtension,
}

impl ProviderBundle {
    /// The bundle for a macOS or iOS package; `developer_id` is whether the
    /// package is signed for Developer ID distribution.
    #[must_use]
    pub const fn for_package(macos: bool, developer_id: bool) -> Self {
        if macos && developer_id {
            Self::SystemExtension
        } else {
            Self::AppExtension
        }
    }

    /// The Network Extension entitlement value the provider carries.
    #[must_use]
    pub const fn provider_entitlement(self) -> &'static str {
        match self {
            Self::AppExtension => "packet-tunnel-provider",
            Self::SystemExtension => "packet-tunnel-provider-systemextension",
        }
    }

    /// The bundle's file extension.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::AppExtension => "appex",
            Self::SystemExtension => "systemextension",
        }
    }

    /// `CFBundlePackageType`.
    #[must_use]
    pub const fn package_type(self) -> &'static str {
        match self {
            Self::AppExtension => "XPC!",
            Self::SystemExtension => "SYSX",
        }
    }
}

/// The provider's bundle identifier: `<app>.tunnel`.
#[must_use]
pub fn provider_bundle_id(app_bundle_id: &str) -> String {
    format!("{app_bundle_id}.tunnel")
}

/// Entitlements shared by the host app and the provider: the Network
/// Extension entitlement for `bundle` and the App Group both open.
#[must_use]
pub fn provider_entitlements(bundle: ProviderBundle, app_group: &str) -> plist::Dictionary {
    let mut entitlements = plist::Dictionary::new();
    entitlements.insert(
        NETWORK_EXTENSION_ENTITLEMENT.to_owned(),
        plist::Value::Array(vec![plist::Value::String(
            bundle.provider_entitlement().to_owned(),
        )]),
    );
    entitlements.insert(
        crate::apple::widgets::APPLICATION_GROUPS_ENTITLEMENT.to_owned(),
        plist::Value::Array(vec![plist::Value::String(app_group.to_owned())]),
    );
    entitlements
}

/// The host app's entitlements for a provider shipped as `bundle`: the
/// provider's, plus permission to activate a system extension.
#[must_use]
pub fn host_entitlements(bundle: ProviderBundle, app_group: &str) -> plist::Dictionary {
    let mut entitlements = provider_entitlements(bundle, app_group);
    if bundle == ProviderBundle::SystemExtension {
        entitlements.insert(
            SYSTEM_EXTENSION_INSTALL_ENTITLEMENT.to_owned(),
            plist::Value::Boolean(true),
        );
    }
    entitlements
}

/// The `Info.plist` keys that declare the provider.
///
/// An app extension carries `NSExtension`; a system extension carries
/// `NetworkExtension`, whose Mach service is named under the team-prefixed
/// App Group as Network Extension requires. Both carry the App Group under
/// [`APP_GROUP_INFO_PLIST_KEY`].
#[must_use]
pub fn provider_info_plist_keys(
    bundle: ProviderBundle,
    provider: &DeclaredProvider,
    app_group: &str,
    provider_bundle_id: &str,
) -> plist::Dictionary {
    let mut keys = plist::Dictionary::new();
    keys.insert(
        APP_GROUP_INFO_PLIST_KEY.to_owned(),
        plist::Value::String(app_group.to_owned()),
    );
    match bundle {
        ProviderBundle::AppExtension => {
            let mut extension = plist::Dictionary::new();
            extension.insert(
                "NSExtensionPointIdentifier".to_owned(),
                plist::Value::String(PACKET_TUNNEL_EXTENSION_POINT.to_owned()),
            );
            extension.insert(
                "NSExtensionPrincipalClass".to_owned(),
                plist::Value::String(provider.class.clone()),
            );
            keys.insert(
                "NSExtension".to_owned(),
                plist::Value::Dictionary(extension),
            );
        }
        ProviderBundle::SystemExtension => {
            let mut classes = plist::Dictionary::new();
            classes.insert(
                PACKET_TUNNEL_EXTENSION_POINT.to_owned(),
                plist::Value::String(provider.class.clone()),
            );
            let mut network_extension = plist::Dictionary::new();
            network_extension.insert(
                "NEMachServiceName".to_owned(),
                plist::Value::String(format!("{app_group}.{provider_bundle_id}")),
            );
            network_extension.insert(
                "NEProviderClasses".to_owned(),
                plist::Value::Dictionary(classes),
            );
            keys.insert(
                "NetworkExtension".to_owned(),
                plist::Value::Dictionary(network_extension),
            );
        }
    }
    keys
}

#[derive(askama::Template)]
#[template(
    path = "src/templates/apple_network_extension/AppExtensionEntry.m.tpl",
    escape = "none"
)]
struct AppExtensionEntry<'a> {
    class: &'a str,
    register: &'a str,
}

#[derive(askama::Template)]
#[template(
    path = "src/templates/apple_network_extension/SystemExtensionMain.m.tpl",
    escape = "none"
)]
struct SystemExtensionMain<'a> {
    class: &'a str,
    register: &'a str,
}

/// The Objective-C entry of a provider shipped as `bundle`.
///
/// For an app extension, whose executable enters at `NSExtensionMain`, it is
/// a constructor registering the class; for a system extension, a `main`
/// that registers it and starts system extension mode.
///
/// # Errors
///
/// Returns an error when the template does not render.
pub fn render_entry(bundle: ProviderBundle, provider: &DeclaredProvider) -> eyre::Result<String> {
    use askama::Template as _;
    let class = provider.class.as_str();
    let register = provider.register.as_str();
    match bundle {
        ProviderBundle::AppExtension => AppExtensionEntry { class, register }.render(),
        ProviderBundle::SystemExtension => SystemExtensionMain { class, register }.render(),
    }
    .wrap_err("rendering the packet tunnel provider entry")
}

/// Everything [`assemble_packet_tunnel`] needs from the app being packaged.
#[cfg(target_os = "macos")]
#[derive(Debug)]
pub struct HostApp<'a> {
    /// The project being packaged.
    pub project: &'a crate::project::Project,
    /// The platform it is packaged for.
    pub platform: crate::platform::TargetPlatform,
    /// The Rust target triple.
    pub triple: &'a target_lexicon::Triple,
    /// The app bundle's layout.
    pub layout: &'a crate::apple::app_bundle::AppleAppLayout,
    /// The app's Rust build.
    pub built: &'a crate::build::BuiltTarget,
    /// The package options.
    pub options: &'a crate::platform::PackageOptions,
    /// The generated backend project root, which holds the staging.
    pub backend_root: &'a std::path::Path,
    /// The deployment floor.
    pub deployment_target: &'a str,
    /// The app's bundle identifier.
    pub bundle_id: &'a crate::project_model::project_types::AppleBundleIdentifier,
    /// The app's product name.
    pub product_name: &'a str,
}

/// Generates, links, bundles and signs the declared packet tunnel provider
/// as `bundle`, after the shared-runtime libraries are staged and before the
/// app's own signature seals the bundle.
///
/// # Errors
///
/// Returns an error when the entry does not compile or link, or the bundle
/// cannot be written or signed.
#[cfg(target_os = "macos")]
pub async fn assemble_packet_tunnel(
    app: &HostApp<'_>,
    provider: &DeclaredProvider,
    bundle: ProviderBundle,
    app_group: &str,
) -> eyre::Result<std::path::PathBuf> {
    use smol::fs;

    let sdk_name = app
        .platform
        .sdk_name()
        .ok_or_else(|| eyre::eyre!("{:?} is not an Apple platform", app.platform))?;
    let staging = app
        .backend_root
        .join("DerivedData")
        .join("PacketTunnelProvider");
    fs::create_dir_all(&staging).await?;
    let entry_source = staging.join("Entry.m");
    let entry = render_entry(bundle, provider)?;
    crate::templates::write_file_if_changed(&entry_source, entry.as_bytes()).await?;

    let provider_id = provider_bundle_id(app.bundle_id.as_str());
    let name = format!("{}Tunnel", app.product_name);
    let bundle_path = match bundle {
        ProviderBundle::AppExtension => {
            crate::apple::widgets::plugins_dir(app.layout.app_path(), sdk_name)
                .join(format!("{name}.appex"))
        }
        ProviderBundle::SystemExtension => app
            .layout
            .app_path()
            .join("Contents/Library/SystemExtensions")
            .join(format!("{provider_id}.systemextension")),
    };
    let provider_layout = crate::apple::app_bundle::AppleAppLayout::for_app(&bundle_path, sdk_name);
    fs::create_dir_all(provider_layout.executable_dir()).await?;

    compile_and_link(
        app,
        bundle,
        sdk_name,
        &staging,
        &entry_source,
        &provider_layout.executable_file(&name),
    )
    .await?;

    write_info_plist(
        app,
        &provider_layout,
        &name,
        &provider_id,
        bundle,
        provider,
        app_group,
        sdk_name,
    )
    .await?;
    sign(
        app,
        &provider_layout,
        &name,
        &provider_id,
        bundle,
        app_group,
    )
    .await?;
    tracing::info!("Built packet tunnel provider {}", bundle_path.display());
    Ok(bundle_path)
}

/// Compiles the generated entry and links it with the app's Rust library
/// into `executable`.
#[cfg(target_os = "macos")]
async fn compile_and_link(
    app: &HostApp<'_>,
    bundle: ProviderBundle,
    sdk_name: &str,
    staging: &std::path::Path,
    entry_source: &std::path::Path,
    executable: &std::path::Path,
) -> eyre::Result<()> {
    let host = app.project.host();
    let sdk_path = host
        .run("xcrun", ["--sdk", sdk_name, "--show-sdk-path"])
        .await
        .wrap_err_with(|| format!("xcrun reports no {sdk_name} SDK path"))?;
    let sdk_path = sdk_path.trim();
    let target = crate::apple::widgets::widget_swift_target(
        app.platform,
        app.triple,
        app.deployment_target,
    )?;
    let object = staging.join("Entry.o");
    let mut compile: Vec<std::ffi::OsString> = vec![
        "--sdk".into(),
        sdk_name.into(),
        "clang".into(),
        "-c".into(),
        "-fobjc-arc".into(),
        "-target".into(),
        target.clone().into(),
        "-isysroot".into(),
        sdk_path.into(),
    ];
    if bundle == ProviderBundle::AppExtension {
        compile.push("-fapplication-extension".into());
    }
    compile.extend([
        entry_source.as_os_str().to_owned(),
        "-o".into(),
        object.clone().into_os_string(),
    ]);
    host.run("xcrun", &compile)
        .await
        .wrap_err("failed to compile the packet tunnel provider entry")?;

    let toolchain_dir = crate::apple::widgets::swift_toolchain_dir(host).await?;
    let mut link: Vec<std::ffi::OsString> = vec![
        "-emit-executable".into(),
        "-sdk".into(),
        sdk_path.into(),
        "-target".into(),
        target.into(),
        "-o".into(),
        executable.as_os_str().into(),
        object.into_os_string(),
        "-framework".into(),
        "NetworkExtension".into(),
    ];
    if bundle == ProviderBundle::AppExtension {
        link.extend(
            [
                "-application-extension",
                "-Xlinker",
                "-e",
                "-Xlinker",
                "_NSExtensionMain",
            ]
            .map(std::ffi::OsString::from),
        );
    }
    link.extend(
        crate::apple::widgets::rust_extension_link_arguments(
            app.project,
            app.built,
            app.options,
            app.platform,
            app.triple,
            app.layout,
            // From the provider's executable directory back to the app's
            // `Frameworks`.
            match (bundle, sdk_name == "macosx") {
                (ProviderBundle::SystemExtension, _) => {
                    "@executable_path/../../../../../Frameworks"
                }
                (ProviderBundle::AppExtension, true) => "@executable_path/../../../../Frameworks",
                (ProviderBundle::AppExtension, false) => "@executable_path/../../Frameworks",
            },
        )
        .await?,
    );
    host.run(&toolchain_dir.join("usr/bin/swiftc"), &link)
        .await
        .wrap_err("failed to link the packet tunnel provider")?;

    Ok(())
}

#[cfg(target_os = "macos")]
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is one distinct fact of the bundle"
)]
async fn write_info_plist(
    app: &HostApp<'_>,
    layout: &crate::apple::app_bundle::AppleAppLayout,
    name: &str,
    provider_id: &str,
    bundle: ProviderBundle,
    provider: &DeclaredProvider,
    app_group: &str,
    sdk_name: &str,
) -> eyre::Result<()> {
    let host_plist: plist::Value = plist::from_bytes(
        &smol::fs::read(app.layout.info_plist_path())
            .await
            .wrap_err("the host app's Info.plist does not read")?,
    )
    .wrap_err("the host app's Info.plist does not decode")?;
    let host_dict = host_plist
        .as_dictionary()
        .ok_or_else(|| eyre::eyre!("the host app's Info.plist is not a dictionary"))?;
    let mut dict = plist::Dictionary::new();
    let string = |value: &str| plist::Value::String(value.to_owned());
    dict.insert("CFBundleDevelopmentRegion".to_owned(), string("en"));
    dict.insert("CFBundleExecutable".to_owned(), string(name));
    dict.insert("CFBundleIdentifier".to_owned(), string(provider_id));
    dict.insert("CFBundleInfoDictionaryVersion".to_owned(), string("6.0"));
    dict.insert("CFBundleName".to_owned(), string(name));
    dict.insert(
        "CFBundlePackageType".to_owned(),
        string(bundle.package_type()),
    );
    // The provider reports the host app's versions verbatim.
    for key in ["CFBundleShortVersionString", "CFBundleVersion"] {
        let value = host_dict
            .get(key)
            .cloned()
            .ok_or_else(|| eyre::eyre!("the host app's Info.plist has no {key}"))?;
        dict.insert(key.to_owned(), value);
    }
    if sdk_name == "macosx" {
        dict.insert(
            "LSMinimumSystemVersion".to_owned(),
            string(app.deployment_target),
        );
    } else {
        dict.insert("MinimumOSVersion".to_owned(), string(app.deployment_target));
    }
    dict.extend(provider_info_plist_keys(
        bundle,
        provider,
        app_group,
        provider_id,
    ));
    plist::to_file_xml(layout.info_plist_path(), &plist::Value::Dictionary(dict))
        .wrap_err("writing the packet tunnel provider's Info.plist")
}

#[cfg(target_os = "macos")]
async fn sign(
    app: &HostApp<'_>,
    layout: &crate::apple::app_bundle::AppleAppLayout,
    name: &str,
    provider_id: &str,
    bundle: ProviderBundle,
    app_group: &str,
) -> eyre::Result<()> {
    use crate::apple::app_bundle::{codesign_path, write_entitlements};
    use crate::macos_bundle::{DistributionSigning, MacOsSigning, sign_macos_app};
    use crate::platform::{DeviceSigning, PackageAudience, TargetPlatform};
    let host = app.project.host();
    let entitlements = provider_entitlements(bundle, app_group);
    let entitlements_path = app
        .backend_root
        .join("DerivedData/Signing")
        .join(format!("{name}.entitlements"));
    if app.platform == TargetPlatform::MacOS {
        write_entitlements(&entitlements_path, entitlements).await?;
        let signing = match app.options.audience() {
            PackageAudience::Development => MacOsSigning::Development {
                requires_stable_identity: true,
                entitlements: Some(entitlements_path),
            },
            PackageAudience::Distribution => {
                MacOsSigning::Distribution(DistributionSigning::from_manifest(
                    app.project.manifest().signing().macos(),
                    Some(entitlements_path),
                )?)
            }
        };
        let id = crate::project_model::project_types::AppleBundleIdentifier::try_from(
            provider_id.to_owned(),
        )
        .map_err(eyre::Report::msg)?;
        return sign_macos_app(host, layout.app_path(), &id, &signing).await;
    }
    if app.platform.is_simulator() {
        write_entitlements(&entitlements_path, entitlements).await?;
        return codesign_path(host, layout.app_path(), "-", Some(&entitlements_path), None).await;
    }
    if app.options.device_signing() == DeviceSigning::Unsigned {
        return Ok(());
    }
    let team = crate::apple::toolchain::development_team_id(host).await?;
    let request = crate::apple::provisioning::SigningRequest::new(
        &team,
        provider_id,
        app.options.device_udid(),
        &entitlements,
        app.platform,
    );
    crate::apple::app_bundle::sign_development_bundle(
        host,
        layout,
        &request,
        &app.backend_root.join("DerivedData/Provisioning"),
        app.deployment_target,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> DeclaredProvider {
        DeclaredProvider {
            class: "AcmeTunnelProvider".to_owned(),
            register: "acme_register_tunnel_provider".to_owned(),
        }
    }

    #[test]
    fn only_developer_id_macos_ships_a_system_extension() {
        assert_eq!(
            ProviderBundle::for_package(true, true),
            ProviderBundle::SystemExtension
        );
        assert_eq!(
            ProviderBundle::for_package(true, false),
            ProviderBundle::AppExtension
        );
        assert_eq!(
            ProviderBundle::for_package(false, true),
            ProviderBundle::AppExtension
        );
    }

    #[test]
    fn the_host_of_a_system_extension_may_install_it() {
        let host = host_entitlements(ProviderBundle::SystemExtension, "TEAM.group.acme");
        assert_eq!(
            host.get(NETWORK_EXTENSION_ENTITLEMENT),
            Some(&plist::Value::Array(vec![plist::Value::String(
                "packet-tunnel-provider-systemextension".to_owned()
            )]))
        );
        assert_eq!(
            host.get(SYSTEM_EXTENSION_INSTALL_ENTITLEMENT),
            Some(&plist::Value::Boolean(true))
        );
        let host = host_entitlements(ProviderBundle::AppExtension, "group.acme");
        assert!(host.get(SYSTEM_EXTENSION_INSTALL_ENTITLEMENT).is_none());
    }

    #[test]
    fn each_bundle_declares_the_provider_with_its_own_keys() {
        let appex = provider_info_plist_keys(
            ProviderBundle::AppExtension,
            &provider(),
            "group.acme",
            "dev.acme.tunnel",
        );
        let extension = appex["NSExtension"].as_dictionary().expect("NSExtension");
        assert_eq!(
            extension["NSExtensionPointIdentifier"].as_string(),
            Some(PACKET_TUNNEL_EXTENSION_POINT)
        );
        assert_eq!(
            extension["NSExtensionPrincipalClass"].as_string(),
            Some("AcmeTunnelProvider")
        );

        let sysext = provider_info_plist_keys(
            ProviderBundle::SystemExtension,
            &provider(),
            "TEAM.group.acme",
            "dev.acme.tunnel",
        );
        let network = sysext["NetworkExtension"]
            .as_dictionary()
            .expect("NetworkExtension");
        assert_eq!(
            network["NEMachServiceName"].as_string(),
            Some("TEAM.group.acme.dev.acme.tunnel")
        );
        assert_eq!(
            appex[APP_GROUP_INFO_PLIST_KEY].as_string(),
            Some("group.acme")
        );
        assert_eq!(
            sysext[APP_GROUP_INFO_PLIST_KEY].as_string(),
            Some("TEAM.group.acme")
        );
        assert_eq!(
            network["NEProviderClasses"]
                .as_dictionary()
                .expect("classes")[PACKET_TUNNEL_EXTENSION_POINT]
                .as_string(),
            Some("AcmeTunnelProvider")
        );
    }
}
