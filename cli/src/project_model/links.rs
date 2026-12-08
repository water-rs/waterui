//! The `[links]` section of `Water.toml`: custom URL schemes, Universal Links /
//! App Links, and Passkey / Web Credentials associated domains.
//!
//! Lowers to:
//! - Apple: `com.apple.developer.associated-domains` (`webcredentials:<host>`,
//!   `applinks:<host>`, with `?mode=developer` on development signatures when
//!   `developer_mode = true`) and `CFBundleURLTypes` in `Info.plist`.
//! - Android: `<intent-filter android:autoVerify="true">` for `universal_links`,
//!   `<intent-filter>` for `schemes`, `<meta-data android:name="asset_statements">`
//!   in `AndroidManifest.xml`, and `res/values/waterui_asset_statements.xml`.

use std::collections::BTreeSet;
use std::fmt;
use std::net::{IpAddr, Ipv6Addr};

use askama::Template;
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The Android `res/values/` relative path under `app/src/main/` where the
/// generated Digital Asset Links statements resource lands when `[links]`
/// declares `webcredentials`.
pub const ANDROID_ASSET_STATEMENTS_PATH: &str =
    "app/src/main/res/values/waterui_asset_statements.xml";

/// The `@string/...` resource reference written to `<meta-data
/// android:name="asset_statements">` in `AndroidManifest.xml`.
pub const ANDROID_ASSET_STATEMENTS_RESOURCE: &str = "@string/asset_statements";

/// Maximum DNS hostname length per RFC 1035 §2.3.4 (excluding trailing dot).
const MAX_DNS_HOST_LEN: usize = 253;

/// Maximum DNS label length per RFC 1035 §2.3.4.
const MAX_DNS_LABEL_LEN: usize = 63;

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// A validated custom URL scheme (RFC 3986 §3.1: `ALPHA *( ALPHA / DIGIT / "+" / "-" / "." )`),
/// normalized to lowercase and rejecting reserved HTTP schemes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct UrlScheme(String);

impl UrlScheme {
    /// Parses and validates a custom URL scheme.
    ///
    /// # Errors
    /// Returns a descriptive error when `raw` is empty, contains whitespace,
    /// violates RFC 3986 scheme grammar, or is a reserved scheme (`http`,
    /// `https`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("URL scheme must not be empty".to_owned());
        }
        if raw != raw.trim() || raw.chars().any(char::is_whitespace) {
            return Err(format!("URL scheme `{raw}` must not contain whitespace"));
        }
        let mut bytes = raw.bytes();
        let Some(first) = bytes.next() else {
            return Err("URL scheme must not be empty".to_owned());
        };
        if !first.is_ascii_alphabetic()
            || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
        {
            return Err(format!(
                "URL scheme `{raw}` must start with an ASCII letter and contain only ASCII letters, digits, `+`, `-`, or `.`"
            ));
        }
        let normalized = raw.to_ascii_lowercase();
        if matches!(normalized.as_str(), "http" | "https") {
            return Err(format!(
                "URL scheme `{raw}` is reserved; declare HTTPS links under `universal_links` instead"
            ));
        }
        Ok(Self(normalized))
    }

    /// The normalized lowercase URL scheme string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for UrlScheme {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<UrlScheme> for String {
    fn from(scheme: UrlScheme) -> Self {
        scheme.0
    }
}

impl fmt::Display for UrlScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A validated bare DNS hostname for Apple Associated Domains and Android
/// Digital Asset Links — no scheme, port, path, query, fragment, wildcard,
/// whitespace, or bare IP address.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AssociatedDomainHost(String);

impl AssociatedDomainHost {
    /// Parses and validates a bare DNS hostname.
    ///
    /// # Errors
    /// Returns a descriptive error when `raw` is empty, contains whitespace,
    /// a scheme/path/query/fragment/wildcard/port, is an IP address, or has
    /// invalid DNS labels.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("associated domain host must not be empty".to_owned());
        }
        if raw != raw.trim() || raw.chars().any(char::is_whitespace) {
            return Err(format!(
                "associated domain host `{raw}` must not contain whitespace"
            ));
        }
        let is_bracketed_ipv6 = raw
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .is_some_and(|inner| inner.parse::<Ipv6Addr>().is_ok());
        if raw.parse::<IpAddr>().is_ok() || is_bracketed_ipv6 {
            return Err(format!(
                "associated domain host `{raw}` must be a hostname, not an IP address"
            ));
        }
        if raw.contains("://") || raw.contains('/') || raw.contains('?') || raw.contains('#') {
            return Err(format!(
                "associated domain host `{raw}` must be a bare host without scheme, path, query, or fragment"
            ));
        }
        if raw.contains('*') || raw.contains(':') {
            return Err(format!(
                "associated domain host `{raw}` must not contain wildcards or ports"
            ));
        }
        if raw.len() > MAX_DNS_HOST_LEN {
            return Err(format!(
                "associated domain host `{raw}` exceeds maximum DNS length of {MAX_DNS_HOST_LEN} characters"
            ));
        }
        for label in raw.split('.') {
            if label.is_empty()
                || label.len() > MAX_DNS_LABEL_LEN
                || label.starts_with('-')
                || label.ends_with('-')
                || !label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            {
                return Err(format!(
                    "associated domain host `{raw}` has invalid host label `{label}`"
                ));
            }
        }
        if raw
            .rsplit('.')
            .next()
            .is_some_and(|tld| tld.bytes().all(|byte| byte.is_ascii_digit()))
        {
            return Err(format!(
                "associated domain host `{raw}` must be a hostname, not an IP address"
            ));
        }
        Ok(Self(raw.to_ascii_lowercase()))
    }

    /// The normalized lowercase hostname string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for AssociatedDomainHost {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<AssociatedDomainHost> for String {
    fn from(host: AssociatedDomainHost) -> Self {
        host.0
    }
}

impl fmt::Display for AssociatedDomainHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A validated URL path prefix for Android App Links (`android:pathPrefix`),
/// starting with `/` and containing no whitespace or control characters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct LinkPathPrefix(String);

impl LinkPathPrefix {
    /// Parses and validates a path prefix.
    ///
    /// # Errors
    /// Returns a descriptive error when `raw` is empty, does not start with
    /// `/`, or contains whitespace or control characters.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("universal link path prefix must not be empty".to_owned());
        }
        if !raw.starts_with('/') {
            return Err(format!(
                "universal link path prefix `{raw}` must start with `/`"
            ));
        }
        if raw.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
            return Err(format!(
                "universal link path prefix `{raw}` must not contain whitespace or control characters"
            ));
        }
        Ok(Self(raw.to_owned()))
    }

    /// The path prefix string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for LinkPathPrefix {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<LinkPathPrefix> for String {
    fn from(prefix: LinkPathPrefix) -> Self {
        prefix.0
    }
}

impl fmt::Display for LinkPathPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One Universal Link / Android App Link entry in `[links].universal_links`.
///
/// Accepts either a bare hostname string (`"example.com"`) or an inline table
/// (`{ host = "example.com", path_prefixes = ["/invite"] }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniversalLink {
    host: AssociatedDomainHost,
    path_prefixes: Vec<LinkPathPrefix>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUniversalLinkTable {
    host: AssociatedDomainHost,
    #[serde(default)]
    path_prefixes: Vec<LinkPathPrefix>,
}

#[derive(Serialize)]
struct SerializedUniversalLinkTable<'a> {
    host: &'a AssociatedDomainHost,
    path_prefixes: &'a [LinkPathPrefix],
}

impl UniversalLink {
    /// Creates a Universal Link matching all paths on `host`.
    #[must_use]
    pub const fn host_only(host: AssociatedDomainHost) -> Self {
        Self {
            host,
            path_prefixes: Vec::new(),
        }
    }

    /// Creates a Universal Link matching `host` with optional Android
    /// `path_prefixes`.
    ///
    /// # Errors
    /// Returns an error if `path_prefixes` contains duplicates.
    pub fn new(
        host: AssociatedDomainHost,
        path_prefixes: Vec<LinkPathPrefix>,
    ) -> Result<Self, String> {
        let mut seen = BTreeSet::new();
        for prefix in &path_prefixes {
            if !seen.insert(prefix.as_str()) {
                return Err(format!(
                    "duplicate path prefix `{prefix}` for universal link host `{host}`"
                ));
            }
        }
        Ok(Self {
            host,
            path_prefixes,
        })
    }

    /// The associated domain host.
    #[must_use]
    pub const fn host(&self) -> &AssociatedDomainHost {
        &self.host
    }

    /// Optional Android `android:pathPrefix` filters for this host.
    #[must_use]
    pub fn path_prefixes(&self) -> &[LinkPathPrefix] {
        &self.path_prefixes
    }
}

impl Serialize for UniversalLink {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if self.path_prefixes.is_empty() {
            self.host.serialize(serializer)
        } else {
            SerializedUniversalLinkTable {
                host: &self.host,
                path_prefixes: &self.path_prefixes,
            }
            .serialize(serializer)
        }
    }
}

impl<'de> Deserialize<'de> for UniversalLink {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct UniversalLinkVisitor;

        impl<'de> Visitor<'de> for UniversalLinkVisitor {
            type Value = UniversalLink;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "a hostname string or an inline table `{ host = \"...\", path_prefixes = [...] }`",
                )
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                let host = AssociatedDomainHost::parse(value).map_err(E::custom)?;
                Ok(UniversalLink::host_only(host))
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let raw =
                    RawUniversalLinkTable::deserialize(de::value::MapAccessDeserializer::new(map))?;
                UniversalLink::new(raw.host, raw.path_prefixes).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_any(UniversalLinkVisitor)
    }
}

/// The `[links]` section of `Water.toml`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawLinksConfig")]
pub struct LinksConfig {
    /// Custom URL schemes (e.g. `["myapp"]`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    schemes: Vec<UrlScheme>,
    /// HTTPS Universal Links (Apple) / App Links (Android).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    universal_links: Vec<UniversalLink>,
    /// Domains shared for Passkeys / Web Credentials (`webcredentials:` on
    /// Apple, Digital Asset Links `asset_statements` on Android).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    webcredentials: Vec<AssociatedDomainHost>,
    /// Append `?mode=developer` to Apple Associated Domains entries on
    /// development signatures (never on production signatures).
    #[serde(default, skip_serializing_if = "is_false")]
    developer_mode: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLinksConfig {
    #[serde(default)]
    schemes: Vec<UrlScheme>,
    #[serde(default)]
    universal_links: Vec<UniversalLink>,
    #[serde(default)]
    webcredentials: Vec<AssociatedDomainHost>,
    #[serde(default)]
    developer_mode: bool,
}

impl TryFrom<RawLinksConfig> for LinksConfig {
    type Error = String;

    fn try_from(raw: RawLinksConfig) -> Result<Self, Self::Error> {
        let mut seen_schemes = BTreeSet::new();
        for scheme in &raw.schemes {
            if !seen_schemes.insert(scheme.as_str()) {
                return Err(format!(
                    "duplicate URL scheme `{scheme}` in `[links].schemes`"
                ));
            }
        }

        let mut seen_universal = BTreeSet::new();
        for link in &raw.universal_links {
            if !seen_universal.insert(link.host().as_str()) {
                return Err(format!(
                    "duplicate universal link host `{}` in `[links].universal_links`; combine `path_prefixes` under one entry",
                    link.host()
                ));
            }
        }

        let mut seen_webcredentials = BTreeSet::new();
        for host in &raw.webcredentials {
            if !seen_webcredentials.insert(host.as_str()) {
                return Err(format!(
                    "duplicate webcredentials host `{host}` in `[links].webcredentials`"
                ));
            }
        }

        Ok(Self {
            schemes: raw.schemes,
            universal_links: raw.universal_links,
            webcredentials: raw.webcredentials,
            developer_mode: raw.developer_mode,
        })
    }
}

#[derive(Serialize)]
struct AssetStatementInclude {
    include: String,
}

#[derive(Template)]
#[template(path = "android/waterui_asset_statements.xml.tpl", escape = "xml")]
struct AndroidAssetStatementsTemplate<'a> {
    asset_statements_json: &'a str,
}

/// Escapes a string value for an Android `res/values/*.xml` `<string>` body.
///
/// Android's `aapt2` parses unescaped `"` inside `<string>` as quoting
/// delimiters (stripping them even when XML-encoded as `&#34;` / `&quot;`),
/// so JSON quotes and backslashes must be backslash-escaped before XML
/// encoding.
fn escape_android_string_resource(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\'' => escaped.push_str("\\'"),
            other => escaped.push(other),
        }
    }
    escaped
}

impl LinksConfig {
    /// Whether the `[links]` section declares no configuration at all.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.schemes.is_empty()
            && self.universal_links.is_empty()
            && self.webcredentials.is_empty()
            && !self.developer_mode
    }

    /// Configured custom URL schemes.
    #[must_use]
    pub fn schemes(&self) -> &[UrlScheme] {
        &self.schemes
    }

    /// Configured Universal Links / Android App Links.
    #[must_use]
    pub fn universal_links(&self) -> &[UniversalLink] {
        &self.universal_links
    }

    /// Configured Passkey / Web Credentials hosts.
    #[must_use]
    pub fn webcredentials(&self) -> &[AssociatedDomainHost] {
        &self.webcredentials
    }

    /// Whether Apple development signatures append `?mode=developer` to
    /// associated-domain entries.
    #[must_use]
    pub const fn developer_mode(&self) -> bool {
        self.developer_mode
    }

    /// Whether Android needs a generated `waterui_asset_statements.xml`
    /// resource and `<meta-data android:name="asset_statements">` entry.
    #[must_use]
    pub const fn has_android_asset_statements(&self) -> bool {
        !self.webcredentials.is_empty()
    }

    /// Renders Android's `res/values/waterui_asset_statements.xml` when
    /// `webcredentials` is non-empty, or `None` otherwise.
    ///
    /// # Errors
    /// Returns an error if JSON serialization or Askama template rendering
    /// fails.
    pub fn render_android_asset_statements(&self) -> std::io::Result<Option<String>> {
        if self.webcredentials.is_empty() {
            return Ok(None);
        }
        let entries: Vec<AssetStatementInclude> = self
            .webcredentials
            .iter()
            .map(|host| AssetStatementInclude {
                include: format!("https://{host}/.well-known/assetlinks.json"),
            })
            .collect();
        let json = serde_json::to_string(&entries).map_err(|error| {
            std::io::Error::other(format!(
                "failed to serialize Android asset_statements JSON: {error}"
            ))
        })?;
        let escaped_json = escape_android_string_resource(&json);
        let rendered = AndroidAssetStatementsTemplate {
            asset_statements_json: &escaped_json,
        }
        .render()
        .map_err(|error| {
            std::io::Error::other(format!(
                "failed to render Android asset_statements XML: {error}"
            ))
        })?;
        Ok(Some(rendered))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_links_config_is_empty_and_emits_no_android_asset_statements() {
        let config = LinksConfig::default();
        assert!(config.is_empty());
        assert!(!config.has_android_asset_statements());
        assert!(
            config
                .render_android_asset_statements()
                .expect("render")
                .is_none()
        );
    }

    #[test]
    fn url_scheme_validates_rfc3986_and_rejects_reserved_schemes() {
        assert_eq!(
            UrlScheme::parse("MyApp+v1.0-beta")
                .expect("valid scheme")
                .as_str(),
            "myapp+v1.0-beta"
        );
        for invalid in [
            "", " myapp", "my app", "1myapp", "+myapp", "-myapp", "my_app", "myapp://", "http",
            "HTTPS", "Http",
        ] {
            assert!(
                UrlScheme::parse(invalid).is_err(),
                "`{invalid}` must be rejected"
            );
        }
    }

    #[test]
    fn associated_domain_host_validates_dns_and_rejects_ips_schemes_and_wildcards() {
        assert_eq!(
            AssociatedDomainHost::parse("Example.COM")
                .expect("valid host")
                .as_str(),
            "example.com"
        );
        assert_eq!(
            AssociatedDomainHost::parse("auth-1.sub.example.test")
                .expect("valid host")
                .as_str(),
            "auth-1.sub.example.test"
        );
        for invalid in [
            "",
            " example.com",
            "example .com",
            "https://example.com",
            "example.com/path",
            "example.com?a=1",
            "example.com#frag",
            "*.example.com",
            "example.com:443",
            "127.0.0.1",
            "192.168.1.10",
            "::1",
            "[::1]",
            "127.1",
            "-bad.example.com",
            "bad-.example.com",
            "bad..example.com",
        ] {
            assert!(
                AssociatedDomainHost::parse(invalid).is_err(),
                "`{invalid}` must be rejected"
            );
        }
    }

    #[test]
    fn path_prefix_requires_leading_slash_and_no_whitespace_or_control_chars() {
        assert_eq!(
            LinkPathPrefix::parse("/invite")
                .expect("valid prefix")
                .as_str(),
            "/invite"
        );
        assert_eq!(
            LinkPathPrefix::parse("/").expect("root prefix").as_str(),
            "/"
        );
        for invalid in ["", "invite", "/bad path", "/bad\tpath", "/bad\npath", "/\0"] {
            assert!(
                LinkPathPrefix::parse(invalid).is_err(),
                "`{invalid}` must be rejected"
            );
        }
    }

    #[test]
    fn universal_links_accept_bare_string_and_inline_table_with_path_prefixes() {
        let config: LinksConfig = toml::from_str(
            r#"
            schemes = ["MyApp", "myapp-dev"]
            universal_links = [
                "Example.com",
                { host = "links.example.com", path_prefixes = ["/invite", "/open"] },
            ]
            webcredentials = ["Auth.Example.com"]
            developer_mode = true
            "#,
        )
        .expect("parse links config");

        assert!(!config.is_empty());
        assert_eq!(
            config.schemes(),
            &[
                UrlScheme::parse("myapp").unwrap(),
                UrlScheme::parse("myapp-dev").unwrap(),
            ]
        );
        assert_eq!(config.universal_links().len(), 2);
        assert_eq!(config.universal_links()[0].host().as_str(), "example.com");
        assert_eq!(config.universal_links()[0].path_prefixes(), []);
        assert_eq!(
            config.universal_links()[1].host().as_str(),
            "links.example.com"
        );
        assert_eq!(
            config.universal_links()[1].path_prefixes(),
            &[
                LinkPathPrefix::parse("/invite").unwrap(),
                LinkPathPrefix::parse("/open").unwrap(),
            ]
        );
        assert_eq!(
            config.webcredentials(),
            &[AssociatedDomainHost::parse("auth.example.com").unwrap()]
        );
        assert!(config.developer_mode());

        // Round-trip serialization preserves bare-string and table forms.
        let serialized = toml::to_string_pretty(&config).expect("serialize links config");
        let reparsed: LinksConfig = toml::from_str(&serialized).expect("reparse links config");
        assert_eq!(reparsed, config);
    }

    #[test]
    fn unknown_fields_and_duplicates_are_rejected() {
        assert!(toml::from_str::<LinksConfig>("unknown_key = true\n").is_err());
        assert!(
            toml::from_str::<LinksConfig>(
                r#"universal_links = [{ host = "example.com", unknown = 1 }]"#
            )
            .is_err()
        );
        assert!(toml::from_str::<LinksConfig>(r#"schemes = ["myapp", "MYAPP"]"#).is_err());
        assert!(
            toml::from_str::<LinksConfig>(r#"webcredentials = ["example.com", "EXAMPLE.COM"]"#)
                .is_err()
        );
        assert!(
            toml::from_str::<LinksConfig>(
                r#"universal_links = ["example.com", { host = "EXAMPLE.COM", path_prefixes = ["/a"] }]"#
            )
            .is_err()
        );
        assert!(
            toml::from_str::<LinksConfig>(
                r#"universal_links = [{ host = "example.com", path_prefixes = ["/a", "/a"] }]"#
            )
            .is_err()
        );
    }

    #[test]
    fn android_asset_statements_renders_valid_aapt2_escaped_json_in_xml() {
        let config: LinksConfig = toml::from_str(
            r#"
            webcredentials = ["example.com", "auth.example.com"]
            "#,
        )
        .expect("parse links config");

        let xml = config
            .render_android_asset_statements()
            .expect("render xml")
            .expect("xml present");
        assert!(xml.contains(r#"<string name="asset_statements" translatable="false">"#));
        assert!(
            xml.contains(
                r"[{\&#34;include\&#34;:\&#34;https://example.com/.well-known/assetlinks.json\&#34;},{\&#34;include\&#34;:\&#34;https://auth.example.com/.well-known/assetlinks.json\&#34;}]"
            ),
            "unexpected XML:\n{xml}"
        );

        // Decode XML entity + Android `aapt2` string-resource backslash escaping and verify JSON.
        let inner = xml
            .split(r#"<string name="asset_statements" translatable="false">"#)
            .nth(1)
            .and_then(|rest| rest.split("</string>").next())
            .expect("string body");
        let xml_decoded = inner.replace("&#34;", "\"");
        let aapt2_decoded = xml_decoded.replace("\\\"", "\"");
        let parsed: serde_json::Value =
            serde_json::from_str(&aapt2_decoded).expect("decoded string must be valid JSON");
        assert_eq!(
            parsed,
            serde_json::json!([
                { "include": "https://example.com/.well-known/assetlinks.json" },
                { "include": "https://auth.example.com/.well-known/assetlinks.json" },
            ])
        );
    }

    #[test]
    fn manifest_omits_empty_links_and_round_trips_configured_links() {
        let minimal = r#"
[package]
name = "Demo"
bundle_identifier = "dev.waterui.demo"
"#;
        let default_manifest = crate::project::Manifest::parse(minimal).expect("parse manifest");
        assert!(default_manifest.links().is_empty());
        let serialized_default =
            toml::to_string_pretty(&default_manifest).expect("serialize default manifest");
        assert!(
            !serialized_default.contains("[links]"),
            "empty [links] must be omitted from Water.toml:\n{serialized_default}"
        );

        let with_links = format!(
            "{minimal}\n[links]\nschemes = [\"myapp\"]\nuniversal_links = [\"example.com\", {{ host = \"links.example.com\", path_prefixes = [\"/invite\"] }}]\nwebcredentials = [\"example.com\"]\ndeveloper_mode = true\n"
        );
        let parsed = crate::project::Manifest::parse(&with_links).expect("parse manifest");
        assert_eq!(parsed.links().schemes().len(), 1);
        assert_eq!(parsed.links().universal_links().len(), 2);
        assert_eq!(parsed.links().webcredentials().len(), 1);
        assert!(parsed.links().developer_mode());

        let serialized = toml::to_string_pretty(&parsed).expect("serialize manifest with links");
        let reparsed = crate::project::Manifest::parse(&serialized).expect("reparse manifest");
        assert_eq!(reparsed.links(), parsed.links());
    }
}
