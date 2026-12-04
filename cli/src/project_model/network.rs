//! The `[network]` section of `Water.toml`: transport-security and cleartext HTTP settings.
//!
//! Lowers to Apple's `NSAppTransportSecurity` in `Info.plist` and Android's
//! `network_security_config.xml` / `android:usesCleartextTraffic`. By default
//! every platform keeps its strict HTTPS-only transport policy and emits
//! neither `NSAppTransportSecurity` nor a custom Android network security
//! config. Applications that embed a `WebView` or fetch cleartext local/custom
//! HTTP endpoints opt in explicitly here.

use std::fmt;

use askama::Template;
use serde::{Deserialize, Serialize};

/// The Android `res/xml/` relative path under `app/src/main/` where the
/// generated network security config XML lands when `[network]` enables any
/// Android cleartext policy.
pub const ANDROID_NETWORK_SECURITY_CONFIG_PATH: &str =
    "app/src/main/res/xml/waterui_network_security_config.xml";

/// The `@xml/...` resource reference written to
/// `android:networkSecurityConfig` in `AndroidManifest.xml`.
pub const ANDROID_NETWORK_SECURITY_CONFIG_RESOURCE: &str = "@xml/waterui_network_security_config";

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// A validated hostname or IPv4 address permitted to load cleartext HTTP
/// traffic — lowered to Apple `NSExceptionDomains` and Android
/// `<domain includeSubdomains="true">`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct CleartextDomain(String);

impl CleartextDomain {
    /// Parses and validates a bare hostname or IPv4 literal (no scheme, port,
    /// path, wildcard, or whitespace).
    ///
    /// # Errors
    /// Returns a descriptive error when `raw` is empty, contains a URL scheme
    /// or path, or has invalid hostname labels.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("cleartext domain must not be empty".to_owned());
        }
        if raw != raw.trim() || raw.chars().any(char::is_whitespace) {
            return Err(format!(
                "cleartext domain `{raw}` must not contain whitespace"
            ));
        }
        if raw.contains("://") || raw.contains('/') || raw.contains('?') || raw.contains('#') {
            return Err(format!(
                "cleartext domain `{raw}` must be a bare host without scheme or path"
            ));
        }
        if raw.contains('*') || raw.contains(':') {
            return Err(format!(
                "cleartext domain `{raw}` must not contain wildcards or ports"
            ));
        }
        for label in raw.split('.') {
            if label.is_empty()
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return Err(format!(
                    "cleartext domain `{raw}` has invalid host label `{label}`"
                ));
            }
        }
        Ok(Self(raw.to_ascii_lowercase()))
    }

    /// The normalized lowercase domain string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for CleartextDomain {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<CleartextDomain> for String {
    fn from(domain: CleartextDomain) -> Self {
        domain.0
    }
}

impl fmt::Display for CleartextDomain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The `[network]` section of `Water.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkConfig {
    /// Permit arbitrary cleartext HTTP connections.
    ///
    /// Lowers to `NSAllowsArbitraryLoads = true` on Apple and
    /// `android:usesCleartextTraffic="true"` plus
    /// `<base-config cleartextTrafficPermitted="true" />` on Android.
    #[serde(default, skip_serializing_if = "is_false")]
    allow_arbitrary_loads: bool,
    /// Permit cleartext HTTP connections to local-network / loopback hosts.
    ///
    /// Lowers to `NSAllowsLocalNetworking = true` on Apple and cleartext
    /// exceptions for `localhost`, `127.0.0.1`, and `10.0.2.2` on Android.
    #[serde(default, skip_serializing_if = "is_false")]
    allow_local_networking: bool,
    /// Permit arbitrary cleartext HTTP loads inside Apple `WKWebView` web
    /// content (`NSAllowsArbitraryLoadsInWebContent = true`).
    #[serde(default, skip_serializing_if = "is_false")]
    allow_arbitrary_loads_in_web_content: bool,
    /// Specific hostnames permitted to load over cleartext HTTP (including
    /// subdomains).
    ///
    /// Lowers to `NSExceptionDomains` on Apple and `<domain-config
    /// cleartextTrafficPermitted="true">` on Android.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    cleartext_domains: Vec<CleartextDomain>,
}

#[derive(Template)]
#[template(path = "android/waterui_network_security_config.xml.tpl")]
struct AndroidNetworkSecurityConfigTemplate<'a> {
    allow_arbitrary_loads: bool,
    allow_local_networking: bool,
    cleartext_domains: &'a [CleartextDomain],
}

impl NetworkConfig {
    /// Whether the section declares no transport-security overrides at all.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.allow_arbitrary_loads
            && !self.allow_local_networking
            && !self.allow_arbitrary_loads_in_web_content
            && self.cleartext_domains.is_empty()
    }

    /// Whether arbitrary cleartext HTTP loads are enabled.
    #[must_use]
    pub const fn allow_arbitrary_loads(&self) -> bool {
        self.allow_arbitrary_loads
    }

    /// Whether local/loopback cleartext HTTP loads are enabled.
    #[must_use]
    pub const fn allow_local_networking(&self) -> bool {
        self.allow_local_networking
    }

    /// Whether Apple `NSAllowsArbitraryLoadsInWebContent` is enabled.
    #[must_use]
    pub const fn allow_arbitrary_loads_in_web_content(&self) -> bool {
        self.allow_arbitrary_loads_in_web_content
    }

    /// Specific domains permitted to use cleartext HTTP.
    #[must_use]
    pub fn cleartext_domains(&self) -> &[CleartextDomain] {
        &self.cleartext_domains
    }

    /// Whether Android needs a generated `network_security_config.xml`.
    #[must_use]
    pub const fn has_android_cleartext_policy(&self) -> bool {
        self.allow_arbitrary_loads
            || self.allow_local_networking
            || !self.cleartext_domains.is_empty()
    }

    /// Builds the Apple `NSAppTransportSecurity` `Info.plist` dictionary when
    /// any ATS override is configured, or `None` to keep Apple's default
    /// strict HTTPS policy.
    #[must_use]
    pub fn apple_ats_dictionary(&self) -> Option<plist::Dictionary> {
        if self.is_empty() {
            return None;
        }
        let mut ats = plist::Dictionary::new();
        if self.allow_arbitrary_loads {
            ats.insert(
                "NSAllowsArbitraryLoads".to_owned(),
                plist::Value::Boolean(true),
            );
        }
        if self.allow_local_networking {
            ats.insert(
                "NSAllowsLocalNetworking".to_owned(),
                plist::Value::Boolean(true),
            );
        }
        if self.allow_arbitrary_loads_in_web_content {
            ats.insert(
                "NSAllowsArbitraryLoadsInWebContent".to_owned(),
                plist::Value::Boolean(true),
            );
        }
        if !self.cleartext_domains.is_empty() {
            let mut domains = plist::Dictionary::new();
            for domain in &self.cleartext_domains {
                let mut entry = plist::Dictionary::new();
                entry.insert(
                    "NSExceptionAllowsInsecureHTTPLoads".to_owned(),
                    plist::Value::Boolean(true),
                );
                entry.insert(
                    "NSIncludesSubdomains".to_owned(),
                    plist::Value::Boolean(true),
                );
                domains.insert(domain.as_str().to_owned(), plist::Value::Dictionary(entry));
            }
            ats.insert(
                "NSExceptionDomains".to_owned(),
                plist::Value::Dictionary(domains),
            );
        }
        Some(ats)
    }

    /// Renders Android's `res/xml/waterui_network_security_config.xml` when
    /// any Android cleartext policy is configured, or `None` to keep Android's
    /// default strict HTTPS policy.
    ///
    /// # Errors
    /// Returns an error if Askama template rendering fails.
    pub fn render_android_network_security_config(&self) -> std::io::Result<Option<String>> {
        if !self.has_android_cleartext_policy() {
            return Ok(None);
        }
        let rendered = AndroidNetworkSecurityConfigTemplate {
            allow_arbitrary_loads: self.allow_arbitrary_loads,
            allow_local_networking: self.allow_local_networking,
            cleartext_domains: &self.cleartext_domains,
        }
        .render()
        .map_err(|error| {
            std::io::Error::other(format!(
                "failed to render Android network security config: {error}"
            ))
        })?;
        Ok(Some(rendered))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_network_config_emits_no_ats_or_android_policy() {
        let config = NetworkConfig::default();
        assert!(config.is_empty());
        assert!(config.apple_ats_dictionary().is_none());
        assert!(!config.has_android_cleartext_policy());
        assert!(
            config
                .render_android_network_security_config()
                .expect("render")
                .is_none()
        );
    }

    #[test]
    fn cleartext_domain_validation_rejects_schemes_paths_wildcards_and_whitespace() {
        assert_eq!(
            CleartextDomain::parse("Example.Local")
                .expect("valid host")
                .as_str(),
            "example.local"
        );
        assert_eq!(
            CleartextDomain::parse("192.168.1.10")
                .expect("valid ipv4")
                .as_str(),
            "192.168.1.10"
        );
        for invalid in [
            "",
            " example.com",
            "http://example.com",
            "example.com/path",
            "*.example.com",
            "example.com:8080",
            "-bad.example.com",
            "bad-.example.com",
            "bad..example.com",
        ] {
            assert!(
                CleartextDomain::parse(invalid).is_err(),
                "`{invalid}` must be rejected"
            );
        }
    }

    #[test]
    fn apple_ats_dictionary_reflects_every_configured_option() {
        let config: NetworkConfig = toml::from_str(
            r#"
            allow_arbitrary_loads = true
            allow_local_networking = true
            allow_arbitrary_loads_in_web_content = true
            cleartext_domains = ["Internal.Test"]
            "#,
        )
        .expect("parse network config");

        let ats = config
            .apple_ats_dictionary()
            .expect("ATS dict must be emitted");
        assert_eq!(
            ats.get("NSAllowsArbitraryLoads"),
            Some(&plist::Value::Boolean(true))
        );
        assert_eq!(
            ats.get("NSAllowsLocalNetworking"),
            Some(&plist::Value::Boolean(true))
        );
        assert_eq!(
            ats.get("NSAllowsArbitraryLoadsInWebContent"),
            Some(&plist::Value::Boolean(true))
        );
        let domains = ats
            .get("NSExceptionDomains")
            .and_then(plist::Value::as_dictionary)
            .expect("NSExceptionDomains dict");
        let entry = domains
            .get("internal.test")
            .and_then(plist::Value::as_dictionary)
            .expect("domain exception entry");
        assert_eq!(
            entry.get("NSExceptionAllowsInsecureHTTPLoads"),
            Some(&plist::Value::Boolean(true))
        );
        assert_eq!(
            entry.get("NSIncludesSubdomains"),
            Some(&plist::Value::Boolean(true))
        );
    }

    #[test]
    fn android_network_security_config_lowers_local_and_domain_policies() {
        let config: NetworkConfig = toml::from_str(
            r#"
            allow_local_networking = true
            cleartext_domains = ["staging.example.test"]
            "#,
        )
        .expect("parse network config");
        let xml = config
            .render_android_network_security_config()
            .expect("render xml")
            .expect("xml present");
        assert!(xml.contains(r#"<base-config cleartextTrafficPermitted="false" />"#));
        assert!(xml.contains(r#"<domain includeSubdomains="false">localhost</domain>"#));
        assert!(xml.contains(r#"<domain includeSubdomains="false">127.0.0.1</domain>"#));
        assert!(xml.contains(r#"<domain includeSubdomains="false">10.0.2.2</domain>"#));
        assert!(xml.contains(r#"<domain includeSubdomains="true">staging.example.test</domain>"#));
    }

    #[test]
    fn android_network_security_config_lowers_arbitrary_loads() {
        let config: NetworkConfig =
            toml::from_str("allow_arbitrary_loads = true\n").expect("parse network config");
        let xml = config
            .render_android_network_security_config()
            .expect("render xml")
            .expect("xml present");
        assert!(xml.contains(r#"<base-config cleartextTrafficPermitted="true" />"#));
    }

    #[test]
    fn unknown_network_keys_are_rejected() {
        assert!(toml::from_str::<NetworkConfig>("unknown_flag = true\n").is_err());
    }
}
