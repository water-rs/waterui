//! Entitlements and `Info.plist` keys a crate declares under
//! `[package.metadata.waterui.apple]`, merged into the packaged Apple app.
//!
//! A crate whose Apple side needs a capability the signature must claim, or
//! an `Info.plist` key the system reads, declares it beside its permissions:
//!
//! ```toml
//! [package.metadata.waterui.apple]
//! environment-entitlements = ["aps-environment"]
//!
//! [package.metadata.waterui.apple.entitlements]
//! "com.apple.developer.applesignin" = ["Default"]
//!
//! [package.metadata.waterui.apple.info-plist]
//! UIBackgroundModes = ["remote-notification"]
//! ```
//!
//! Declarations meant only while a cargo feature is enabled on the crate go
//! in a `feature.<cargo-feature>` subtable carrying the same keys:
//!
//! ```toml
//! [package.metadata.waterui.apple.feature.remote.info-plist]
//! UIBackgroundModes = ["processing"]
//! ```
//!
//! Entitlements whose value is the APNs or App Attest environment are not
//! literals: the crate names them in `environment-entitlements` and the CLI
//! writes `development` or `production` from the signing kind, under the key
//! the platform reads. Array values merge as a union — every crate's
//! background modes reach the app — while scalars must agree, and a
//! disagreement names both declarations.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use super::FeatureTables;
use super::app_values::{AppValueKey, AppValuesConfig, RequiredAppValues};
use crate::platform::TargetPlatform;

/// Entitlements the signing path derives from the provisioning profile; a
/// crate cannot declare them.
const PROFILE_ENTITLEMENTS: &[&str] = &[
    "application-identifier",
    "com.apple.application-identifier",
    "com.apple.developer.team-identifier",
    "get-task-allow",
];

/// The Apple Pay entitlement, whose merchant IDs only the app knows: a crate
/// requests the `apple_pay_merchant_ids` app value instead of declaring it.
const IN_APP_PAYMENTS: &str = "com.apple.developer.in-app-payments";

/// The Associated Domains entitlement (`webcredentials:` and `applinks:`).
const ASSOCIATED_DOMAINS: &str = "com.apple.developer.associated-domains";

/// The `Info.plist` key declaring custom URL schemes.
const CF_BUNDLE_URL_TYPES: &str = "CFBundleURLTypes";

/// The declaration source label for app-level entitlements in `Water.toml`.
const MANIFEST_ENTITLEMENTS_ORIGIN: &str = "Water.toml [apple.entitlements]";

/// How the app is signed, which decides the APNs and App Attest environment
/// the signature claims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigningEnvironment {
    /// A development signature: a development provisioning profile, which
    /// grants the sandbox environments.
    Development,
    /// A distribution signature, which claims the production environments.
    Production,
}

impl SigningEnvironment {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Production => "production",
        }
    }
}

/// An entitlement whose value is the signing environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum EnvironmentEntitlement {
    /// The APNs environment remote notifications are delivered through.
    ApsEnvironment,
    /// The App Attest environment attestations are issued in.
    AppAttestEnvironment,
}

impl EnvironmentEntitlement {
    /// The entitlement key `platform` reads: macOS namespaces the APNs
    /// environment under `com.apple.developer.`.
    const fn key(self, platform: TargetPlatform) -> &'static str {
        match (self, platform) {
            (Self::ApsEnvironment, TargetPlatform::MacOS) => "com.apple.developer.aps-environment",
            (Self::ApsEnvironment, _) => "aps-environment",
            (Self::AppAttestEnvironment, _) => {
                "com.apple.developer.devicecheck.appattest-environment"
            }
        }
    }

    const ALL: [Self; 2] = [Self::ApsEnvironment, Self::AppAttestEnvironment];
}

/// A literal entitlement key: neither one the provisioning profile supplies
/// nor one whose value is the signing environment.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EntitlementKey(String);

impl EntitlementKey {
    /// The entitlement key string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<EntitlementKey> for String {
    fn from(key: EntitlementKey) -> Self {
        key.0
    }
}

impl fmt::Display for EntitlementKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for EntitlementKey {
    type Error = String;

    fn try_from(key: String) -> Result<Self, Self::Error> {
        if key.is_empty() {
            return Err("an entitlement key must not be empty".to_owned());
        }
        if PROFILE_ENTITLEMENTS.contains(&key.as_str()) {
            return Err(format!(
                "entitlement `{key}` comes from the provisioning profile and cannot be declared"
            ));
        }
        if key == IN_APP_PAYMENTS {
            return Err(format!(
                "entitlement `{key}` carries the app's merchant IDs; configure `apple_pay_merchant_ids` under `[app_values]` in Water.toml (and request it from a crate via `[[package.metadata.waterui.app-value]]`) instead"
            ));
        }
        if let Some(environment) = EnvironmentEntitlement::ALL.into_iter().find(|environment| {
            [TargetPlatform::IOS, TargetPlatform::MacOS]
                .into_iter()
                .any(|platform| environment.key(platform) == key)
        }) {
            return Err(format!(
                "entitlement `{key}` follows the signing kind; list `{}` in `environment-entitlements` instead",
                environment.name()
            ));
        }
        Ok(Self(key))
    }
}

impl EnvironmentEntitlement {
    const fn name(self) -> &'static str {
        match self {
            Self::ApsEnvironment => "aps-environment",
            Self::AppAttestEnvironment => "app-attest-environment",
        }
    }
}

/// An `Info.plist` key. Usage descriptions belong to the permission channel —
/// `[package.metadata.waterui.permissions]` and the app's `Water.toml` text —
/// so a crate cannot set one here.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(try_from = "String")]
pub(super) struct InfoPlistKey(String);

impl TryFrom<String> for InfoPlistKey {
    type Error = String;

    fn try_from(key: String) -> Result<Self, Self::Error> {
        if key.is_empty() {
            return Err("an Info.plist key must not be empty".to_owned());
        }
        if key.ends_with("UsageDescription") {
            return Err(format!(
                "Info.plist key `{key}` is a usage description; declare the permission under `[package.metadata.waterui.permissions]` and the app supplies its text in Water.toml"
            ));
        }
        Ok(Self(key))
    }
}

/// A declared plist value: the shapes entitlements and the keys crates need
/// take.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum DeclaredValue {
    /// `<true/>` / `<false/>`.
    Boolean(bool),
    /// `<integer>`.
    Integer(i64),
    /// `<string>`.
    String(String),
    /// An `<array>` of strings, merged as a union across declarations.
    Strings(Vec<String>),
}

impl DeclaredValue {
    fn to_plist(&self) -> plist::Value {
        match self {
            Self::Boolean(value) => plist::Value::Boolean(*value),
            Self::Integer(value) => plist::Value::Integer((*value).into()),
            Self::String(value) => plist::Value::String(value.clone()),
            Self::Strings(values) => plist::Value::Array(
                values
                    .iter()
                    .map(|value| plist::Value::String(value.clone()))
                    .collect(),
            ),
        }
    }
}

/// One crate's `[package.metadata.waterui.apple]` table: an unconditional
/// base plus `feature.<cargo-feature>` subtables carrying the same keys.
pub(super) type AppleMetadata = FeatureTables<AppleTable>;

/// The keys of one crate's `[package.metadata.waterui.apple]` table and of
/// each `[package.metadata.waterui.apple.feature.<cargo-feature>]` subtable.
///
/// Every key is the CLI's, so an unknown one is an error rather than a
/// declaration silently dropped from the app.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(super) struct AppleTable {
    /// Literal entitlements the signature claims.
    #[serde(default)]
    entitlements: BTreeMap<EntitlementKey, DeclaredValue>,
    /// Entitlements whose value is the signing environment.
    #[serde(default)]
    environment_entitlements: BTreeSet<EnvironmentEntitlement>,
    /// Keys merged into the generated `Info.plist`.
    #[serde(default)]
    info_plist: BTreeMap<InfoPlistKey, DeclaredValue>,
}

impl AppleTable {
    /// Whether the table declares nothing.
    pub(super) fn is_empty(&self) -> bool {
        self.entitlements.is_empty()
            && self.environment_entitlements.is_empty()
            && self.info_plist.is_empty()
    }
}

/// A merged value and the sources that declared it.
#[derive(Debug, Clone)]
struct Declared {
    sources: Vec<String>,
    value: plist::Value,
}

/// Associated-domain entries derived from `Water.toml` `[links]`, whose
/// `?mode=developer` suffix depends on the signing environment.
#[derive(Debug, Default)]
struct LinksDeclarations {
    associated_domains: Vec<String>,
    developer_mode: bool,
}

/// The entitlements and `Info.plist` keys the dependency graph and `Water.toml`
/// declare, after `feature.<cargo-feature>` gating.
#[derive(Debug, Default)]
pub struct AppleDeclarations {
    entitlements: BTreeMap<String, Declared>,
    environment: BTreeMap<EnvironmentEntitlement, Vec<String>>,
    info_plist: BTreeMap<String, Declared>,
    links: LinksDeclarations,
    /// Values the graph requests from the app's `Water.toml`.
    pub(super) app_values: RequiredAppValues,
}

impl AppleDeclarations {
    /// Places the Apple values the graph requests from the app's `config`:
    /// the Apple Pay merchant IDs become the `in-app-payments` entitlement.
    ///
    /// # Errors
    ///
    /// Returns an error naming the key and the requesting crates when a
    /// requested value is missing from `Water.toml`.
    pub fn supply_app_values(&mut self, config: &AppValuesConfig) -> eyre::Result<()> {
        if let Some(ids) = self.app_values.resolve(
            AppValueKey::ApplePayMerchantIds,
            config.apple_pay_merchant_ids.as_ref(),
        )? {
            let sources = self
                .app_values
                .requesters(AppValueKey::ApplePayMerchantIds)
                .unwrap_or_default()
                .to_vec();
            self.entitlements.insert(
                IN_APP_PAYMENTS.to_owned(),
                Declared {
                    sources,
                    value: ids.to_plist(),
                },
            );
        }
        Ok(())
    }

    /// Merges the app-level entitlements declared under `[apple.entitlements]`
    /// in `Water.toml`.
    ///
    /// # Errors
    ///
    /// Returns an error naming both sources when an entitlement disagrees with
    /// another declaration in scalar value or shape.
    pub fn merge_manifest_entitlements(
        &mut self,
        entitlements: &BTreeMap<EntitlementKey, DeclaredValue>,
    ) -> eyre::Result<()> {
        for (key, value) in entitlements {
            merge_declared(
                &mut self.entitlements,
                "entitlement",
                MANIFEST_ENTITLEMENTS_ORIGIN,
                key.0.clone(),
                value.to_plist(),
            )?;
        }
        Ok(())
    }

    /// Merges `crate_name`'s table.
    ///
    /// # Errors
    ///
    /// Returns an error naming both crates when two crates give one key
    /// different scalar values, or values of different shapes.
    pub(super) fn merge(&mut self, crate_name: &str, table: AppleTable) -> eyre::Result<()> {
        for (key, value) in table.entitlements {
            merge_declared(
                &mut self.entitlements,
                "entitlement",
                crate_name,
                key.0,
                value.to_plist(),
            )?;
        }
        for environment in table.environment_entitlements {
            self.environment
                .entry(environment)
                .or_default()
                .push(crate_name.to_owned());
        }
        for (key, value) in table.info_plist {
            merge_declared(
                &mut self.info_plist,
                "Info.plist key",
                crate_name,
                key.0,
                value.to_plist(),
            )?;
        }
        Ok(())
    }

    /// Adds the host app's entitlements for a packet tunnel provider:
    /// `entitlements` from `network_extension::host_entitlements`, merged
    /// with what the graph and the project already declare, and names the
    /// shared `app_group` in the app's `Info.plist`.
    ///
    /// # Errors
    ///
    /// Returns an error if a crate or project already declared a conflicting
    /// value for one of the entitlements.
    pub fn add_packet_tunnel_provider(
        &mut self,
        entitlements: plist::Dictionary,
        app_group: &str,
    ) -> eyre::Result<()> {
        merge_declared(
            &mut self.info_plist,
            "Info.plist key",
            "waterkit-vpn",
            crate::apple::network_extension::APP_GROUP_INFO_PLIST_KEY.to_owned(),
            plist::Value::String(app_group.to_owned()),
        )?;
        for (key, value) in entitlements {
            merge_declared(
                &mut self.entitlements,
                "entitlement",
                "waterkit-vpn",
                key,
                value,
            )?;
        }
        Ok(())
    }

    /// Records the shared App Group provisioned for an application that
    /// declares one or more `#[waterui::widget]` extensions.
    ///
    /// Adds `app_group` to `com.apple.security.application-groups` (unioning
    /// with any App Groups already declared by the project) and writes
    /// `WaterUIWidgetAppGroup` to the application's `Info.plist` so both the
    /// app and its `.appex` extension resolve the same shared container.
    ///
    /// # Errors
    ///
    /// Returns an error if a crate or project already declared a conflicting
    /// `WaterUIWidgetAppGroup` scalar value or non-array
    /// `com.apple.security.application-groups` entitlement.
    pub fn add_widget_app_group(&mut self, app_group: &str) -> eyre::Result<()> {
        merge_declared(
            &mut self.entitlements,
            "entitlement",
            "waterui-widgets",
            "com.apple.security.application-groups".to_owned(),
            plist::Value::Array(vec![plist::Value::String(app_group.to_owned())]),
        )?;
        merge_declared(
            &mut self.info_plist,
            "Info.plist key",
            "waterui-widgets",
            "WaterUIWidgetAppGroup".to_owned(),
            plist::Value::String(app_group.to_owned()),
        )?;
        Ok(())
    }

    /// Lowers `Water.toml`'s `[links]` configuration into Apple's
    /// `com.apple.developer.associated-domains` entitlement entries and
    /// `CFBundleURLTypes` `Info.plist` entry.
    ///
    /// # Errors
    ///
    /// Returns an error if a crate already declared a non-array
    /// `CFBundleURLTypes` `Info.plist` entry that cannot merge with `[links]`.
    pub fn apply_links(
        &mut self,
        links: &crate::links::LinksConfig,
        bundle_id: &str,
    ) -> eyre::Result<()> {
        for host in links.webcredentials() {
            let entry = format!("webcredentials:{host}");
            if !self.links.associated_domains.contains(&entry) {
                self.links.associated_domains.push(entry);
            }
        }
        for link in links.universal_links() {
            let entry = format!("applinks:{}", link.host());
            if !self.links.associated_domains.contains(&entry) {
                self.links.associated_domains.push(entry);
            }
        }
        if links.developer_mode() {
            self.links.developer_mode = true;
        }
        if !links.schemes().is_empty() {
            let mut url_type = plist::Dictionary::new();
            url_type.insert(
                "CFBundleTypeRole".to_owned(),
                plist::Value::String("Editor".to_owned()),
            );
            url_type.insert(
                "CFBundleURLName".to_owned(),
                plist::Value::String(bundle_id.to_owned()),
            );
            url_type.insert(
                "CFBundleURLSchemes".to_owned(),
                plist::Value::Array(
                    links
                        .schemes()
                        .iter()
                        .map(|scheme| plist::Value::String(scheme.as_str().to_owned()))
                        .collect(),
                ),
            );
            merge_declared(
                &mut self.info_plist,
                "Info.plist key",
                "Water.toml [links]",
                CF_BUNDLE_URL_TYPES.to_owned(),
                plist::Value::Array(vec![plist::Value::Dictionary(url_type)]),
            )?;
        }
        Ok(())
    }

    /// Merges the declared `Info.plist` keys into the generated `plist`.
    ///
    /// # Errors
    ///
    /// Returns an error naming the declaring crate when a declared scalar
    /// disagrees with the value the CLI generates for that key.
    pub fn merge_into_info_plist(&self, plist: &mut plist::Dictionary) -> eyre::Result<()> {
        merge_into(
            plist,
            &self.info_plist,
            "Info.plist key",
            "the generated Info.plist",
        )
    }

    /// Merges the declared entitlements into `entitlements` — the project's
    /// `.entitlements` dictionary — for an app signed for `platform` with a
    /// signature of kind `environment`.
    ///
    /// # Errors
    ///
    /// Returns an error naming the declaring crate when a declared scalar
    /// disagrees with the project's entitlements file.
    pub fn merge_into_entitlements(
        &self,
        entitlements: &mut plist::Dictionary,
        platform: TargetPlatform,
        environment: SigningEnvironment,
    ) -> eyre::Result<()> {
        let mut declared = self.entitlements.clone();
        for (entitlement, sources) in &self.environment {
            declared.insert(
                entitlement.key(platform).to_owned(),
                Declared {
                    sources: sources.clone(),
                    value: plist::Value::String(environment.as_str().to_owned()),
                },
            );
        }
        if !self.links.associated_domains.is_empty() {
            let suffix =
                if self.links.developer_mode && environment == SigningEnvironment::Development {
                    "?mode=developer"
                } else {
                    ""
                };
            let values = self
                .links
                .associated_domains
                .iter()
                .map(|entry| plist::Value::String(format!("{entry}{suffix}")))
                .collect();
            merge_declared(
                &mut declared,
                "entitlement",
                "Water.toml [links]",
                ASSOCIATED_DOMAINS.to_owned(),
                plist::Value::Array(values),
            )?;
        }
        merge_into(
            entitlements,
            &declared,
            "entitlement",
            "the project's entitlements",
        )
    }
}

/// Folds `value` from `source` into `merged`: arrays take the union in
/// declaration order, equal scalars merge, anything else is a conflict.
fn merge_declared(
    merged: &mut BTreeMap<String, Declared>,
    what: &str,
    source: &str,
    key: String,
    value: plist::Value,
) -> eyre::Result<()> {
    match merged.entry(key) {
        Entry::Vacant(entry) => {
            entry.insert(Declared {
                sources: vec![source.to_owned()],
                value,
            });
        }
        Entry::Occupied(mut entry) => {
            let key = entry.key().clone();
            let existing = entry.get_mut();
            if !union_into(&mut existing.value, &value) {
                eyre::bail!(
                    "`{}` and `{source}` declare {what} `{key}` as {} and {}; the app can carry only one",
                    existing.sources.join("`, `"),
                    DisplayValue(&existing.value),
                    DisplayValue(&value),
                );
            }
            existing.sources.push(source.to_owned());
        }
    }
    Ok(())
}

/// Merges the `declared` keys into a generated dictionary.
fn merge_into(
    target: &mut plist::Dictionary,
    declared: &BTreeMap<String, Declared>,
    what: &str,
    origin: &str,
) -> eyre::Result<()> {
    for (key, declared) in declared {
        match target.get_mut(key) {
            None => {
                target.insert(key.clone(), declared.value.clone());
            }
            Some(existing) => {
                if !union_into(existing, &declared.value) {
                    eyre::bail!(
                        "`{}` declares {what} `{key}` as {}, but {origin} sets it to {}",
                        declared.sources.join("`, `"),
                        DisplayValue(&declared.value),
                        DisplayValue(existing),
                    );
                }
            }
        }
    }
    Ok(())
}

/// Unions array `incoming` into array `existing`, or checks two scalars are
/// equal; `false` when the two cannot merge.
fn union_into(existing: &mut plist::Value, incoming: &plist::Value) -> bool {
    match (existing, incoming) {
        (plist::Value::Array(items), plist::Value::Array(more)) => {
            for item in more {
                if !items.contains(item) {
                    items.push(item.clone());
                }
            }
            true
        }
        (existing, incoming) => existing == incoming,
    }
}

/// A plist value as an error message quotes it.
struct DisplayValue<'a>(&'a plist::Value);

impl fmt::Display for DisplayValue<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            plist::Value::String(value) => write!(f, "`{value}`"),
            plist::Value::Boolean(value) => write!(f, "`{value}`"),
            plist::Value::Integer(value) => write!(f, "`{value}`"),
            plist::Value::Array(items) => {
                f.write_str("[")?;
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}", DisplayValue(item))?;
                }
                f.write_str("]")
            }
            other => write!(f, "{other:?}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(toml_text: &str) -> AppleTable {
        toml::from_str(toml_text).expect("apple table parses")
    }

    fn merged(crates: &[(&str, &str)]) -> eyre::Result<AppleDeclarations> {
        let mut declarations = AppleDeclarations::default();
        for (name, text) in crates {
            declarations.merge(name, table(text))?;
        }
        Ok(declarations)
    }

    fn strings(values: &[&str]) -> plist::Value {
        plist::Value::Array(
            values
                .iter()
                .map(|value| plist::Value::String((*value).to_owned()))
                .collect(),
        )
    }

    const PUSH: &str = r#"
        environment-entitlements = ["aps-environment"]

        [info-plist]
        UIBackgroundModes = ["remote-notification"]
    "#;

    #[test]
    fn aps_environment_follows_the_signing_kind_and_platform() {
        let declarations = merged(&[("waterkit-push", PUSH)]).expect("merge");
        let mut ios = plist::Dictionary::new();
        declarations
            .merge_into_entitlements(
                &mut ios,
                TargetPlatform::IOS,
                SigningEnvironment::Development,
            )
            .expect("merge entitlements");
        assert_eq!(
            ios.get("aps-environment"),
            Some(&plist::Value::String("development".to_owned()))
        );

        let mut macos = plist::Dictionary::new();
        declarations
            .merge_into_entitlements(
                &mut macos,
                TargetPlatform::MacOS,
                SigningEnvironment::Production,
            )
            .expect("merge entitlements");
        assert_eq!(
            macos.get("com.apple.developer.aps-environment"),
            Some(&plist::Value::String("production".to_owned()))
        );
        assert!(!macos.contains_key("aps-environment"), "{macos:?}");
    }

    #[test]
    fn literal_entitlements_reach_the_signature() {
        let declarations = merged(&[(
            "waterkit-auth",
            "[entitlements]\n\"com.apple.developer.applesignin\" = [\"Default\"]\n",
        )])
        .expect("merge");
        let mut entitlements = plist::Dictionary::new();
        declarations
            .merge_into_entitlements(
                &mut entitlements,
                TargetPlatform::IOS,
                SigningEnvironment::Development,
            )
            .expect("merge entitlements");
        assert_eq!(
            entitlements.get("com.apple.developer.applesignin"),
            Some(&strings(&["Default"]))
        );
    }

    #[test]
    fn arrays_union_with_the_generated_info_plist() {
        let declarations = merged(&[
            ("waterkit-push", PUSH),
            (
                "waterkit-peers",
                "[info-plist]\nUIBackgroundModes = [\"remote-notification\", \"fetch\"]\nNSBonjourServices = [\"_waterui._tcp\"]\n",
            ),
        ])
        .expect("merge");
        let mut plist = plist::Dictionary::new();
        plist.insert("UIBackgroundModes".to_owned(), strings(&["audio"]));
        declarations
            .merge_into_info_plist(&mut plist)
            .expect("merge Info.plist");
        assert_eq!(
            plist.get("UIBackgroundModes"),
            Some(&strings(&["audio", "remote-notification", "fetch"]))
        );
        assert_eq!(
            plist.get("NSBonjourServices"),
            Some(&strings(&["_waterui._tcp"]))
        );
    }

    #[test]
    fn conflicting_scalars_name_both_crates() {
        let error = merged(&[
            (
                "waterkit-a",
                "[entitlements]\n\"com.apple.developer.icloud-container-environment\" = \"Development\"\n",
            ),
            (
                "waterkit-b",
                "[entitlements]\n\"com.apple.developer.icloud-container-environment\" = \"Production\"\n",
            ),
        ])
        .expect_err("two values of one entitlement must fail");
        let message = error.to_string();
        assert!(message.contains("`waterkit-a`"), "{message}");
        assert!(message.contains("`waterkit-b`"), "{message}");
        assert!(
            message.contains("`Development`") && message.contains("`Production`"),
            "{message}"
        );
    }

    #[test]
    fn mismatched_shapes_conflict() {
        let error = merged(&[
            (
                "waterkit-a",
                "[info-plist]\nUIBackgroundModes = [\"fetch\"]\n",
            ),
            (
                "waterkit-b",
                "[info-plist]\nUIBackgroundModes = \"fetch\"\n",
            ),
        ])
        .expect_err("an array and a scalar cannot merge");
        assert!(error.to_string().contains("`waterkit-b`"), "{error}");
    }

    #[test]
    fn a_scalar_the_cli_generates_differently_fails() {
        let declarations = merged(&[(
            "rogue",
            "[info-plist]\nCFBundleIdentifier = \"com.example.other\"\n",
        )])
        .expect("merge");
        let mut plist = plist::Dictionary::new();
        plist.insert(
            "CFBundleIdentifier".to_owned(),
            plist::Value::String("dev.waterui.app".to_owned()),
        );
        let message = declarations
            .merge_into_info_plist(&mut plist)
            .expect_err("a crate cannot override the bundle id")
            .to_string();
        assert!(message.contains("`rogue`"), "{message}");
        assert!(message.contains("dev.waterui.app"), "{message}");
    }

    #[test]
    fn identical_declarations_merge() {
        let declarations =
            merged(&[("a", PUSH), ("b", PUSH)]).expect("identical tables merge cleanly");
        let mut plist = plist::Dictionary::new();
        declarations
            .merge_into_info_plist(&mut plist)
            .expect("merge Info.plist");
        assert_eq!(
            plist.get("UIBackgroundModes"),
            Some(&strings(&["remote-notification"]))
        );
    }

    #[test]
    fn requested_merchant_ids_come_from_water_toml() {
        let mut declarations = AppleDeclarations::default();
        declarations
            .app_values
            .request("waterkit-pay", AppValueKey::ApplePayMerchantIds);
        let message = declarations
            .supply_app_values(&AppValuesConfig::default())
            .expect_err("a requested value the app omits must fail")
            .to_string();
        assert!(message.contains("apple_pay_merchant_ids"), "{message}");
        assert!(message.contains("`waterkit-pay`"), "{message}");

        let config: AppValuesConfig =
            toml::from_str("apple_pay_merchant_ids = [\"merchant.com.example\"]\n")
                .expect("[app_values] parses");
        declarations
            .supply_app_values(&config)
            .expect("supplied merchant IDs");
        let mut entitlements = plist::Dictionary::new();
        declarations
            .merge_into_entitlements(
                &mut entitlements,
                TargetPlatform::IOS,
                SigningEnvironment::Development,
            )
            .expect("merge entitlements");
        assert_eq!(
            entitlements.get(IN_APP_PAYMENTS),
            Some(&strings(&["merchant.com.example"]))
        );
    }

    #[test]
    fn unrequested_merchant_ids_stay_out_of_the_signature() {
        let mut declarations = AppleDeclarations::default();
        let config: AppValuesConfig =
            toml::from_str("apple_pay_merchant_ids = [\"merchant.com.example\"]\n")
                .expect("[app_values] parses");
        declarations
            .supply_app_values(&config)
            .expect("nothing is requested");
        let mut entitlements = plist::Dictionary::new();
        declarations
            .merge_into_entitlements(
                &mut entitlements,
                TargetPlatform::IOS,
                SigningEnvironment::Development,
            )
            .expect("merge entitlements");
        assert!(entitlements.is_empty(), "{entitlements:?}");
    }

    #[test]
    fn malformed_tables_fail_to_parse() {
        for text in [
            // An unknown key.
            "entitlement = {}\n",
            // A profile-derived entitlement.
            "[entitlements]\n\"get-task-allow\" = true\n",
            "[entitlements]\n\"application-identifier\" = \"X.dev.app\"\n",
            // The merchant IDs only the app knows.
            "[entitlements]\n\"com.apple.developer.in-app-payments\" = [\"merchant.com.example\"]\n",
            // An environment entitlement as a literal.
            "[entitlements]\n\"aps-environment\" = \"development\"\n",
            "[entitlements]\n\"com.apple.developer.aps-environment\" = \"production\"\n",
            // An unknown environment entitlement.
            "environment-entitlements = [\"icloud-environment\"]\n",
            // A usage description outside the permission channel.
            "[info-plist]\nNSCameraUsageDescription = \"scan\"\n",
            // A value shape no declaration takes.
            "[info-plist]\nUIScene = { a = 1 }\n",
        ] {
            assert!(
                toml::from_str::<AppleTable>(text).is_err(),
                "must reject: {text}"
            );
        }
    }

    #[test]
    fn add_widget_app_group_unions_entitlements_and_sets_info_plist() {
        let mut declarations = AppleDeclarations::default();
        declarations
            .add_widget_app_group("group.dev.waterui.steps")
            .expect("widget app group adds cleanly");

        let mut entitlements = plist::Dictionary::new();
        entitlements.insert(
            "com.apple.security.application-groups".to_owned(),
            strings(&["group.dev.waterui.existing"]),
        );
        declarations
            .merge_into_entitlements(
                &mut entitlements,
                TargetPlatform::IOS,
                SigningEnvironment::Development,
            )
            .expect("entitlements merge");
        assert_eq!(
            entitlements.get("com.apple.security.application-groups"),
            Some(&strings(&[
                "group.dev.waterui.existing",
                "group.dev.waterui.steps",
            ]))
        );

        let mut info_plist = plist::Dictionary::new();
        declarations
            .merge_into_info_plist(&mut info_plist)
            .expect("info plist merges");
        assert_eq!(
            info_plist.get("WaterUIWidgetAppGroup"),
            Some(&plist::Value::String("group.dev.waterui.steps".to_owned()))
        );
    }

    #[test]
    fn add_packet_tunnel_provider_names_the_app_group_in_info_plist() {
        let mut declarations = AppleDeclarations::default();
        declarations
            .add_packet_tunnel_provider(
                crate::apple::network_extension::host_entitlements(
                    crate::apple::network_extension::ProviderBundle::AppExtension,
                    "group.dev.waterui.tunnel",
                ),
                "group.dev.waterui.tunnel",
            )
            .expect("packet tunnel provider adds cleanly");

        let mut info_plist = plist::Dictionary::new();
        declarations
            .merge_into_info_plist(&mut info_plist)
            .expect("info plist merges");
        assert_eq!(
            info_plist.get(crate::apple::network_extension::APP_GROUP_INFO_PLIST_KEY),
            Some(&plist::Value::String("group.dev.waterui.tunnel".to_owned()))
        );
    }

    #[test]
    fn apply_links_lowers_associated_domains_for_development_and_production() {
        let links: crate::links::LinksConfig = toml::from_str(
            r#"
            universal_links = [
                "example.com",
                { host = "links.example.com", path_prefixes = ["/invite"] },
            ]
            webcredentials = ["auth.example.com"]
            developer_mode = true
            "#,
        )
        .expect("[links] parses");

        let mut declarations = merged(&[(
            "waterkit-auth",
            "[entitlements]\n\"com.apple.developer.associated-domains\" = [\"applinks:crate.example\"]\n",
        )])
        .expect("merge crate declarations");
        declarations
            .apply_links(&links, "dev.waterui.demo")
            .expect("apply_links");

        let mut dev_entitlements = plist::Dictionary::new();
        declarations
            .merge_into_entitlements(
                &mut dev_entitlements,
                TargetPlatform::IOS,
                SigningEnvironment::Development,
            )
            .expect("merge development entitlements");
        assert_eq!(
            dev_entitlements.get(ASSOCIATED_DOMAINS),
            Some(&strings(&[
                "applinks:crate.example",
                "webcredentials:auth.example.com?mode=developer",
                "applinks:example.com?mode=developer",
                "applinks:links.example.com?mode=developer",
            ]))
        );

        let mut prod_entitlements = plist::Dictionary::new();
        declarations
            .merge_into_entitlements(
                &mut prod_entitlements,
                TargetPlatform::MacOS,
                SigningEnvironment::Production,
            )
            .expect("merge production entitlements");
        assert_eq!(
            prod_entitlements.get(ASSOCIATED_DOMAINS),
            Some(&strings(&[
                "applinks:crate.example",
                "webcredentials:auth.example.com",
                "applinks:example.com",
                "applinks:links.example.com",
            ]))
        );
    }

    #[test]
    fn apply_links_without_developer_mode_omits_suffix_and_deduplicates_crate_entries() {
        let links: crate::links::LinksConfig = toml::from_str(
            r#"
            universal_links = ["example.com"]
            webcredentials = ["example.com"]
            developer_mode = false
            "#,
        )
        .expect("[links] parses");

        let mut declarations = merged(&[(
            "waterkit-links",
            "[entitlements]\n\"com.apple.developer.associated-domains\" = [\"applinks:example.com\", \"webcredentials:other.example\"]\n",
        )])
        .expect("merge crate declarations");
        declarations
            .apply_links(&links, "dev.waterui.demo")
            .expect("apply_links");

        let mut entitlements = plist::Dictionary::new();
        declarations
            .merge_into_entitlements(
                &mut entitlements,
                TargetPlatform::IOS,
                SigningEnvironment::Development,
            )
            .expect("merge entitlements");
        assert_eq!(
            entitlements.get(ASSOCIATED_DOMAINS),
            Some(&strings(&[
                "applinks:example.com",
                "webcredentials:other.example",
                "webcredentials:example.com",
            ]))
        );
    }

    #[test]
    fn apply_links_lowers_schemes_and_merges_with_existing_cf_bundle_url_types() {
        let links: crate::links::LinksConfig = toml::from_str(
            r#"
            schemes = ["MyApp", "myapp-auth"]
            "#,
        )
        .expect("[links] parses");

        let mut declarations = AppleDeclarations::default();
        declarations
            .apply_links(&links, "dev.waterui.demo")
            .expect("apply_links");

        let mut existing_url_type = plist::Dictionary::new();
        existing_url_type.insert(
            "CFBundleTypeRole".to_owned(),
            plist::Value::String("Viewer".to_owned()),
        );
        existing_url_type.insert(
            "CFBundleURLName".to_owned(),
            plist::Value::String("com.existing.oauth".to_owned()),
        );
        existing_url_type.insert(
            "CFBundleURLSchemes".to_owned(),
            strings(&["existing-oauth"]),
        );

        let mut info_plist = plist::Dictionary::new();
        info_plist.insert(
            CF_BUNDLE_URL_TYPES.to_owned(),
            plist::Value::Array(vec![plist::Value::Dictionary(existing_url_type.clone())]),
        );
        declarations
            .merge_into_info_plist(&mut info_plist)
            .expect("merge Info.plist");

        let url_types = info_plist
            .get(CF_BUNDLE_URL_TYPES)
            .and_then(plist::Value::as_array)
            .expect("CFBundleURLTypes array");
        assert_eq!(url_types.len(), 2);
        assert_eq!(url_types[0], plist::Value::Dictionary(existing_url_type));
        let emitted = url_types[1]
            .as_dictionary()
            .expect("emitted URL type dictionary");
        assert_eq!(
            emitted.get("CFBundleTypeRole"),
            Some(&plist::Value::String("Editor".to_owned()))
        );
        assert_eq!(
            emitted.get("CFBundleURLName"),
            Some(&plist::Value::String("dev.waterui.demo".to_owned()))
        );
        assert_eq!(
            emitted.get("CFBundleURLSchemes"),
            Some(&strings(&["myapp", "myapp-auth"]))
        );

        // No associated domains were configured, so entitlements remain empty.
        let mut entitlements = plist::Dictionary::new();
        declarations
            .merge_into_entitlements(
                &mut entitlements,
                TargetPlatform::IOS,
                SigningEnvironment::Development,
            )
            .expect("merge entitlements");
        assert!(entitlements.is_empty(), "{entitlements:?}");
    }

    fn manifest_entitlements(toml_text: &str) -> BTreeMap<EntitlementKey, DeclaredValue> {
        toml::from_str(toml_text).expect("manifest entitlements parse")
    }

    #[test]
    fn manifest_entitlements_reach_ios_and_macos_signatures() {
        let mut declarations = AppleDeclarations::default();
        declarations
            .merge_manifest_entitlements(&manifest_entitlements(
                r#"
                "com.apple.security.application-groups" = ["group.com.example.app"]
                "com.apple.developer.icloud-container-environment" = "Production"
                "com.apple.developer.usernotifications.time-sensitive" = true
                "com.apple.security.custom-limit" = 4
                "#,
            ))
            .expect("manifest entitlements merge");

        for platform in [TargetPlatform::IOS, TargetPlatform::MacOS] {
            let mut entitlements = plist::Dictionary::new();
            declarations
                .merge_into_entitlements(
                    &mut entitlements,
                    platform,
                    SigningEnvironment::Development,
                )
                .expect("merge into entitlements");
            assert_eq!(
                entitlements.get("com.apple.security.application-groups"),
                Some(&strings(&["group.com.example.app"]))
            );
            assert_eq!(
                entitlements.get("com.apple.developer.icloud-container-environment"),
                Some(&plist::Value::String("Production".to_owned()))
            );
            assert_eq!(
                entitlements.get("com.apple.developer.usernotifications.time-sensitive"),
                Some(&plist::Value::Boolean(true))
            );
            assert_eq!(
                entitlements.get("com.apple.security.custom-limit"),
                Some(&plist::Value::Integer(4.into()))
            );
        }
    }

    #[test]
    fn manifest_entitlements_union_arrays_with_crates_and_widgets() {
        let mut declarations = merged(&[(
            "waterkit-storage",
            "[entitlements]\n\"com.apple.security.application-groups\" = [\"group.com.example.crate\", \"group.com.example.shared\"]\n",
        )])
        .expect("crate merge");
        declarations
            .merge_manifest_entitlements(&manifest_entitlements(
                "\"com.apple.security.application-groups\" = [\"group.com.example.shared\", \"group.com.example.app\"]\n",
            ))
            .expect("manifest array unions cleanly");
        declarations
            .add_widget_app_group("group.com.example.widget")
            .expect("widget app group unions cleanly");

        let mut entitlements = plist::Dictionary::new();
        declarations
            .merge_into_entitlements(
                &mut entitlements,
                TargetPlatform::IOS,
                SigningEnvironment::Development,
            )
            .expect("merge into entitlements");
        assert_eq!(
            entitlements.get("com.apple.security.application-groups"),
            Some(&strings(&[
                "group.com.example.crate",
                "group.com.example.shared",
                "group.com.example.app",
                "group.com.example.widget",
            ]))
        );
    }

    #[test]
    fn manifest_entitlements_agree_on_equal_scalars() {
        let mut declarations = merged(&[(
            "waterkit-cloud",
            "[entitlements]\n\"com.apple.developer.icloud-container-environment\" = \"Production\"\n",
        )])
        .expect("crate merge");
        declarations
            .merge_manifest_entitlements(&manifest_entitlements(
                "\"com.apple.developer.icloud-container-environment\" = \"Production\"\n",
            ))
            .expect("equal scalar merges cleanly");

        let mut entitlements = plist::Dictionary::new();
        declarations
            .merge_into_entitlements(
                &mut entitlements,
                TargetPlatform::MacOS,
                SigningEnvironment::Production,
            )
            .expect("merge into entitlements");
        assert_eq!(
            entitlements.get("com.apple.developer.icloud-container-environment"),
            Some(&plist::Value::String("Production".to_owned()))
        );
    }

    #[test]
    fn manifest_entitlements_conflict_names_crate_and_water_toml() {
        let mut scalar_declarations = merged(&[(
            "waterkit-cloud",
            "[entitlements]\n\"com.apple.developer.icloud-container-environment\" = \"Development\"\n",
        )])
        .expect("crate merge");
        let scalar_error = scalar_declarations
            .merge_manifest_entitlements(&manifest_entitlements(
                "\"com.apple.developer.icloud-container-environment\" = \"Production\"\n",
            ))
            .expect_err("conflicting scalar must fail")
            .to_string();
        assert!(scalar_error.contains("`waterkit-cloud`"), "{scalar_error}");
        assert!(
            scalar_error.contains("`Water.toml [apple.entitlements]`"),
            "{scalar_error}"
        );
        assert!(
            scalar_error.contains("`Development`") && scalar_error.contains("`Production`"),
            "{scalar_error}"
        );

        let mut shape_declarations = merged(&[(
            "waterkit-storage",
            "[entitlements]\n\"com.apple.security.application-groups\" = [\"group.com.example.crate\"]\n",
        )])
        .expect("crate merge");
        let shape_error = shape_declarations
            .merge_manifest_entitlements(&manifest_entitlements(
                "\"com.apple.security.application-groups\" = \"group.com.example.app\"\n",
            ))
            .expect_err("conflicting shape must fail")
            .to_string();
        assert!(shape_error.contains("`waterkit-storage`"), "{shape_error}");
        assert!(
            shape_error.contains("`Water.toml [apple.entitlements]`"),
            "{shape_error}"
        );
    }
}
