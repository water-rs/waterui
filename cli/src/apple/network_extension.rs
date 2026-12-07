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
/// App Group as Network Extension requires.
#[must_use]
pub fn provider_info_plist_keys(
    bundle: ProviderBundle,
    provider: &DeclaredProvider,
    app_group: &str,
    provider_bundle_id: &str,
) -> plist::Dictionary {
    let mut keys = plist::Dictionary::new();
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
            network["NEProviderClasses"]
                .as_dictionary()
                .expect("classes")[PACKET_TUNNEL_EXTENSION_POINT]
                .as_string(),
            Some("AcmeTunnelProvider")
        );
    }
}
