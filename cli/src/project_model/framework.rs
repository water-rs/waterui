//! Framework channel resolution and persisted dependency selection.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
};

use crate::project::Project;
use crate::project_model::apple_targets::{APPLE_PLATFORMS, AppleDeploymentTargets, AppleVersion};
use crate::project_model::facts::{Disk, Fact, Facts, InputFiles, Scope};
use crate::self_update::cli_update_command;
use crate::toolchain::{Host, git};
use cargo_lock::{Dependency as LockedDependency, Lockfile, package::GitReference};
use cargo_toml::{Dependency, DependencyDetail, PatchSet};
use eyre::{Result, WrapErr, bail, eyre};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zenwave::StatusCode;

pub(in crate::project_model) mod git_tree;
use git_tree::FrameworkTree;

/// A framework distribution channel, independent of the Rust toolchain.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum FrameworkChannel {
    /// The `main` branch (`dev` channel), resolved to an exact compilation-checked
    /// commit.
    Dev,
    /// An immutable revision certified by the complete nightly suite,
    /// including the backend pin the suite's certification records.
    Nightly,
    /// Published packages and the compatible native backends bundled with the CLI.
    #[default]
    Stable,
}

/// The branch intra-ecosystem repositories consume each other through.
const ECOSYSTEM_BRANCH: &str = "main";

impl fmt::Display for FrameworkChannel {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Dev => "dev",
            Self::Nightly => "nightly",
            Self::Stable => "stable",
        })
    }
}

impl FromStr for FrameworkChannel {
    type Err = String;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "dev" => Ok(Self::Dev),
            "nightly" => Ok(Self::Nightly),
            "stable" => Ok(Self::Stable),
            _ => Err("framework channel must be dev, nightly or stable".into()),
        }
    }
}

/// The GitHub release a certified channel resolved from — the provenance the
/// persisted selection keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct FrameworkRelease {
    /// The repository the release lives in.
    repository: String,
    /// The commit the release certifies.
    revision: String,
    /// The release tag the manifest rode in on.
    tag: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "channel", rename_all = "lowercase")]
enum Source {
    /// A published framework release whose `framework.json` resolved every
    /// scaffold pin.
    Stable {
        /// The release the selection resolved from — absent in manifests
        /// written before the stable channel carried a manifest.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        release: Option<FrameworkRelease>,
        /// The checksum of the `Water.lock` the selection certified — the
        /// release's own `Cargo.lock` merged with the lock entries the
        /// withheld scaffold packages' pins resolve to. Absent in
        /// selections written before the stable channel carried a
        /// canonical lock (#1240); those seed nothing, the behavior they
        /// were created under.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lock_sha256: Option<String>,
    },
    Dev {
        repository: String,
        revision: String,
        lock_sha256: String,
    },
    Nightly {
        repository: String,
        revision: String,
        tag: String,
        lock_sha256: String,
    },
    /// A local checkout reached through `waterui_path`: a filesystem source,
    /// not a channel. Never persisted — `waterui_path` itself is the record.
    #[serde(skip)]
    Local { root: PathBuf },
}

/// Coordinates of a preview backend declared under
/// `[package.metadata.waterui.preview-backends.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewBackendCoordinates {
    /// Backend identifier (the TOML table key, e.g. `"apple"`, `"hydrolysis"`, `"gtk4"`).
    pub name: String,
    /// Cargo package name supplying the preview entry (e.g. `"waterui-apple"`).
    pub crate_name: String,
    /// Cargo feature on `crate_name` enabling its preview entry (e.g. `"preview"`).
    pub feature: String,
    /// Fully qualified path to the backend's preview run entry (e.g. `"waterui_apple::preview::run"`).
    pub entry: String,
    /// Fully qualified path to the backend's session-driving entry for `water preview test`.
    pub session_entry: Option<String>,
    /// Optional item-level macro emitted into the generated preview binary (e.g. `Info.plist`).
    pub preamble: Option<String>,
    /// Lowercase preview platform names this backend supports (e.g. `["macos", "ios"]`).
    pub platforms: Vec<String>,
}

/// Built-in preview backend coordinates used when resolving against a framework
/// revision or unit-test manifest that predates `[package.metadata.waterui.preview-backends]`.
#[must_use]
pub fn default_preview_backends() -> BTreeMap<String, PreviewBackendCoordinates> {
    BTreeMap::from([
        (
            "apple".to_string(),
            PreviewBackendCoordinates {
                name: "apple".to_string(),
                crate_name: "waterui-apple".to_string(),
                feature: "preview".to_string(),
                entry: "waterui_apple::preview::run".to_string(),
                session_entry: Some("waterui_apple::preview::run_session".to_string()),
                preamble: Some("waterui_apple::preview_info_plist!();".to_string()),
                platforms: vec!["macos".to_string(), "ios".to_string()],
            },
        ),
        (
            "hydrolysis".to_string(),
            PreviewBackendCoordinates {
                name: "hydrolysis".to_string(),
                crate_name: "hydrolysis".to_string(),
                feature: "preview".to_string(),
                entry: "hydrolysis::preview::run".to_string(),
                session_entry: Some("hydrolysis::preview::run_session".to_string()),
                preamble: None,
                platforms: vec![
                    "macos".to_string(),
                    "linux".to_string(),
                    "windows".to_string(),
                    "android".to_string(),
                ],
            },
        ),
    ])
}

/// The persisted framework and backend selection used without channel re-resolution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedFramework {
    #[serde(flatten)]
    source: Source,
    #[serde(
        default,
        rename = "minimum-cli-version",
        skip_serializing_if = "Option::is_none"
    )]
    minimum_cli_version: Option<cargo_toml::SemVer>,
    /// The framework's own `rust-version` — `[workspace.package].rust-version`
    /// of the manifest at the selected revision — persisted with the
    /// selection so the project's Rust floor is known without a checkout.
    #[serde(
        default,
        rename = "rust-version",
        skip_serializing_if = "Option::is_none"
    )]
    rust_version: Option<cargo_toml::SemVer>,
    /// The framework's `[package.metadata.waterui]` table at the selected
    /// revision, carried verbatim from its manifest.
    #[serde(default, skip_serializing_if = "toml::Table::is_empty")]
    metadata: toml::Table,
    scaffold: BTreeMap<String, String>,
    /// The scaffold packages the selected channel withholds: a git-pinned
    /// requirement is not one `stable` distributes, whatever the registry
    /// holds for that name, so a stable manifest omits its `scaffold`
    /// entries and records the pin under `experimental-packages` instead.
    /// Empty on `dev`/`nightly` and on a local checkout — they distribute
    /// every scaffold package.
    #[serde(
        default,
        rename = "experimental-packages",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    experimental_packages: BTreeMap<String, ExperimentalPackage>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    packages: BTreeMap<String, DependencyDetail>,
    #[serde(default, skip_serializing_if = "PatchSet::is_empty")]
    patches: PatchSet,
    /// Every version the framework's own lock records for a package name —
    /// the versions a patched name resolves to through the channel's
    /// `[patch]` tables. Derived at resolution time and never persisted.
    #[serde(skip)]
    locked_versions: BTreeMap<String, Vec<String>>,
}

/// The selection in one line, as `water create` reports it: the channel and
/// what it resolved to — the release tag for stable and nightly, the commit
/// for dev — with the short revision after it.
impl fmt::Display for ResolvedFramework {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let short = |revision: &str| revision.get(..8).unwrap_or(revision).to_owned();
        match &self.source {
            Source::Stable {
                release: Some(release),
                ..
            } => write!(
                formatter,
                "stable {} ({})",
                release.tag,
                short(&release.revision)
            ),
            Source::Stable { release: None, .. } => formatter.write_str("stable"),
            Source::Nightly { tag, revision, .. } => {
                write!(formatter, "nightly {tag} ({})", short(revision))
            }
            Source::Dev { revision, .. } => write!(formatter, "dev {}", short(revision)),
            Source::Local { root } => write!(formatter, "local checkout {}", root.display()),
        }
    }
}

/// A scaffold package a channel withholds.
///
/// Its workspace requirement pins a git revision because the package has no
/// registry release, so the manifest records the pin — git URL, commit and
/// declared version — by name instead of emitting `scaffold` entries for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentalPackage {
    /// The repository the framework pins the package to.
    git: String,
    /// The pinned commit.
    rev: String,
    /// The declared version requirement.
    version: String,
}
impl ExperimentalPackage {
    /// A `ExperimentalPackage` carrying each of its fields.
    #[must_use]
    pub const fn new(git: String, rev: String, version: String) -> Self {
        Self { git, rev, version }
    }

    /// The repository the framework pins the package to.
    #[must_use]
    pub fn git(&self) -> &str {
        &self.git
    }

    /// The pinned commit.
    #[must_use]
    pub fn rev(&self) -> &str {
        &self.rev
    }

    /// The declared version requirement.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct LockedPackage {
    name: String,
    version: String,
    source: Option<String>,
}

/// Whether a resolved package took the place of one the lock pins.
///
/// The managed crate's graph is a superset of the project's: `waterui-apple`
/// and its feature-gated platform dependencies add packages the project
/// never locked, and among them a second major of a name the project already
/// carries (`annotate-snippets` 0.11 beside the locked 0.12, through
/// bindgen). Cargo keeps both, so that is an addition, not a change. A change
/// is a resolved version that Cargo could only have reached by moving a
/// locked one — a version in the locked entry's caret family, from the same
/// source. Cargo keeps at most one version per family, so the direction is
/// immaterial: a downgrade moved the locked entry just as an upgrade did.
fn replaces_locked_package(
    allowed: &BTreeSet<LockedPackage>,
    name: &str,
    version: &semver::Version,
    source: Option<&str>,
) -> bool {
    let identity = LockedPackage {
        name: name.to_owned(),
        version: version.to_string(),
        source: source.map(str::to_owned),
    };
    if allowed.contains(&identity) {
        return false;
    }
    allowed
        .iter()
        .filter(|locked| locked.name == identity.name && locked.source == identity.source)
        .any(|locked| {
            same_caret_family(
                &locked
                    .version
                    .parse()
                    .expect("a lockfile version is valid semver"),
                version,
            )
        })
}

impl From<&cargo_lock::Package> for LockedPackage {
    fn from(package: &cargo_lock::Package) -> Self {
        Self {
            name: package.name.to_string(),
            version: package.version.to_string(),
            source: package.source.as_ref().map(ToString::to_string),
        }
    }
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    published_at: Option<String>,
    assets: Vec<ReleaseAsset>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Deserialize)]
struct Certification {
    schema_version: u32,
    channel: FrameworkChannel,
    repository: String,
    revision: String,
    tag: String,
    lockfiles: BTreeMap<String, String>,
    /// Submodule path -> commit the certification recorded for the revision.
    #[serde(default)]
    submodules: BTreeMap<String, String>,
    scaffold: BTreeMap<String, String>,
    /// The scaffold packages the certification withholds from `scaffold` —
    /// `stable` records every git-pinned package here; `nightly` carries
    /// them in `scaffold`, so this is empty. The manifest's record must equal
    /// the set the framework manifest's own dependency shapes derive.
    #[serde(default, rename = "experimental-packages")]
    experimental_packages: BTreeMap<String, ExperimentalPackage>,
    /// The framework's `[package.metadata.waterui]` table, verbatim — the CLI
    /// floor and every future framework-owned fact ride inside it.
    metadata: toml::Table,
}

/// Make `document`'s `[patch]` tables carry `patches` in place of `previous`:
/// the entries of `previous` are removed, those of `patches` written, and
/// sources left empty are dropped, so a manifest moving between a channel, a
/// local checkout and the registry never keeps a stale override.
pub(crate) fn rewrite_patch_tables(
    document: &mut toml_edit::DocumentMut,
    previous: &PatchSet,
    patches: &PatchSet,
) -> Result<()> {
    for (source, dependencies) in previous {
        if let Some(table) = document
            .get_mut("patch")
            .and_then(|patch| patch.get_mut(source))
            .and_then(toml_edit::Item::as_table_like_mut)
        {
            for name in dependencies.keys() {
                table.remove(name);
            }
        }
    }
    let patches = toml_edit::ser::to_document(patches)?;
    for (source, dependencies) in patches.iter() {
        // `[patch]` and `[patch.<source>]` are written as explicit tables:
        // indexing into a missing key would vivify an inline value and
        // hoist `patch = { … }` above `[package]`.
        let patch = document
            .entry("patch")
            .or_insert_with(toml_edit::table)
            .as_table_mut()
            .ok_or_else(|| eyre!("[patch] is not a table"))?;
        patch.set_implicit(true);
        let table = patch
            .entry(source)
            .or_insert_with(toml_edit::table)
            .as_table_like_mut()
            .ok_or_else(|| eyre!("[patch.{source}] is not a table"))?;
        for (name, dependency) in dependencies
            .as_table_like()
            .expect("serialized patch dependencies are tables")
            .iter()
        {
            table.insert(name, dependency.clone());
        }
    }
    if let Some(patch) = document
        .get_mut("patch")
        .and_then(toml_edit::Item::as_table_mut)
    {
        let empty: Vec<String> = patch
            .iter()
            .filter(|(_, sources)| {
                sources
                    .as_table_like()
                    .is_some_and(toml_edit::TableLike::is_empty)
            })
            .map(|(source, _)| source.to_owned())
            .collect();
        for source in empty {
            patch.remove(&source);
        }
        if patch.is_empty() {
            document.remove("patch");
        }
    }
    Ok(())
}

/// The seeded-lock inputs a resolved build is validated against.
struct SeededLock<'a> {
    /// Locked packages the seed is allowed to resolve.
    allowed: &'a BTreeSet<LockedPackage>,
    /// Canonical lock bytes the channel certifies.
    canonical: Option<&'a [u8]>,
    /// The project lockfile the seed replaces.
    lock_path: &'a Path,
}

impl ResolvedFramework {
    /// The checkout root a local `waterui_path` framework resolves to —
    /// `None` for a channel selection, whose packages all have non-path
    /// sources. The path is the manifest's `waterui_path` joined to the
    /// project root, so it needs canonicalizing before comparison.
    #[must_use]
    pub fn local_checkout_root(&self) -> Option<&Path> {
        match &self.source {
            Source::Local { root } => Some(root.as_path()),
            Source::Stable { .. } | Source::Dev { .. } | Source::Nightly { .. } => None,
        }
    }

    /// The selected distribution channel — `None` for a local checkout, which
    /// is a filesystem source rather than a channel.
    #[must_use]
    pub const fn channel(&self) -> Option<FrameworkChannel> {
        match self.source {
            Source::Stable { .. } => Some(FrameworkChannel::Stable),
            Source::Dev { .. } => Some(FrameworkChannel::Dev),
            Source::Nightly { .. } => Some(FrameworkChannel::Nightly),
            Source::Local { .. } => None,
        }
    }

    /// The framework a manifest resolves its generated code against: the
    /// channel selection `framework` records, or the checkout `waterui_path`
    /// names. A manifest carrying neither has no framework to resolve — an
    /// explicit channel selection creates the record.
    ///
    /// # Errors
    /// Returns an error when the manifest records no framework source, its
    /// saved selection is incompatible with this CLI, or the local checkout's
    /// framework facts cannot be read.
    pub(crate) async fn for_manifest(
        facts: &Facts,
        manifest: &crate::project::Manifest,
        project_root: &Path,
    ) -> Result<Self> {
        if let Some(framework) = manifest.framework() {
            let framework = framework.clone().validated().map_err(|error| {
                eyre!(
                    "Water.toml records a framework selection waterui-cli {} cannot scaffold: {error:#}",
                    env!("CARGO_PKG_VERSION")
                )
            })?;
            framework.validate_cli(facts.host())?;
            return Ok(framework);
        }
        let Some(waterui_path) = &manifest.waterui_path() else {
            bail!(
                "the project records no framework selection; run `water channel` \
                 to select one or point `waterui_path` at a checkout"
            );
        };
        let root = project_root.join(waterui_path);
        let checkout = facts
            .answer(&LocalCheckout {
                root: root.clone(),
                cli: CliFloor::of(facts.host()),
            })
            .await?;
        Self::from_local_checkout(&root, checkout.as_ref().clone())
    }

    /// The framework facts a local checkout supplies: its own
    /// `[package.metadata.waterui]` table, the scaffold requirements its
    /// `[workspace.dependencies]` declares, and the backend/workspace pins its
    /// gitlinks and lockfile record.
    pub(crate) async fn for_local_checkout(
        host: &crate::toolchain::Host,
        root: &Path,
    ) -> Result<Self> {
        let checkout = {
            let (root, cli) = (root.to_path_buf(), CliFloor::of(host));
            smol::unblock(move || CheckoutFacts::derive(&mut Disk, &root, &cli)).await?
        };
        Self::from_local_checkout(root, checkout)
    }

    /// The selection a checkout at `root` makes from the facts its
    /// manifest and lock supply.
    fn from_local_checkout(root: &Path, checkout: CheckoutFacts) -> Result<Self> {
        Self {
            source: Source::Local {
                root: root.to_path_buf(),
            },
            minimum_cli_version: checkout.minimum_cli_version,
            rust_version: checkout.rust_version,
            metadata: checkout.metadata,
            scaffold: checkout.scaffold,
            // A local checkout is a filesystem source, not a channel: it
            // withholds nothing.
            experimental_packages: BTreeMap::new(),
            packages: BTreeMap::new(),
            patches: PatchSet::default(),
            locked_versions: checkout.locked_versions,
        }
        .validated()
    }

    /// Hold the framework to the metadata keys the CLI reads later without a
    /// `Result` in hand — the scaffold's `minSdk` above all. A framework that
    /// reaches a template context has passed here, so a template accessor
    /// failing on it is an internal invariant, not an input error.
    pub(crate) fn validated(mut self) -> Result<Self> {
        require_framework_members(&self.metadata, &self.origin())?;
        self.android_min_api_level()?;
        self.android_gradle_version()?;
        for platform in ["macos", "ios", "tvos", "watchos", "visionos"] {
            self.apple_deployment_target(platform)?;
        }
        let _ = self.preview_backends()?;
        // The stable split is an invariant of the source, not of the writer:
        // a selection persisted before `experimental-packages` existed keeps
        // the withheld set inside `scaffold`, so re-derive it on load —
        // `dependency` honoring a stale `-git` entry would resurrect a
        // package the channel no longer distributes.
        if matches!(self.source, Source::Stable { .. }) {
            let withheld = split_experimental_packages(&mut self.scaffold);
            self.experimental_packages.extend(withheld);
        }
        Ok(self)
    }

    /// Resolve a certified framework manifest (`framework.json`) from disk —
    /// the `--framework-manifest` source that pins a project to the channel
    /// and revision it declares. The file is verified exactly as a manifest
    /// downloaded from its release is.
    ///
    /// # Errors
    /// Returns an error when the file cannot be read or parsed, fails
    /// verification, or the revision it certifies cannot be fetched.
    pub(crate) async fn resolve_manifest(
        host: &Host,
        path: &Path,
    ) -> Result<(Self, Option<Vec<u8>>)> {
        let repository = framework_repository();
        let certification = load_manifest(host, path, repository).await?;
        let tree = FrameworkTree::fetch(host, repository, &certification.revision).await?;
        Self::construct(host, repository, &tree, Some(certification)).await
    }

    pub(crate) fn validate_cli(&self, host: &crate::toolchain::Host) -> Result<()> {
        if let Some(minimum) = &self.minimum_cli_version {
            let update = match &self.source {
                Source::Stable { .. } => registry_cli_update(minimum),
                Source::Dev { .. } | Source::Nightly { .. } | Source::Local { .. } => {
                    checkout_cli_update()
                }
            };
            validate_installed_cli(host, minimum, &update)?;
        }
        let contract = backend_contract(&self.metadata)?;
        let cli_update = match &self.source {
            Source::Stable { .. } => latest_registry_cli_update(),
            Source::Dev { .. } | Source::Nightly { .. } | Source::Local { .. } => {
                checkout_cli_update()
            }
        };
        validate_backend_contract_version(
            host,
            contract,
            &cli_update,
            &self.framework_update_hint(),
        )
    }

    /// The user-facing remedy to update the pinned framework for this selection's channel.
    fn framework_update_hint(&self) -> String {
        match &self.source {
            Source::Stable { .. } => framework_update_hint_for_channel(FrameworkChannel::Stable),
            Source::Dev { .. } => framework_update_hint_for_channel(FrameworkChannel::Dev),
            Source::Nightly { .. } => framework_update_hint_for_channel(FrameworkChannel::Nightly),
            Source::Local { root } => local_checkout_update_hint(root),
        }
    }

    pub(crate) fn has_scaffold(&self, name: &str) -> bool {
        self.scaffold.contains_key(&format!("{name}-version"))
            || self.experimental_packages.contains_key(name)
    }

    pub(crate) fn scaffold_value(&self, key: &str) -> &str {
        self.scaffold
            .get(key)
            .unwrap_or_else(|| panic!("resolved framework carries no `{key}` scaffold metadata"))
    }

    /// Assert the selected channel distributes `name` — a scaffold package a
    /// generated crate links. The stable channel withholds every git-pinned
    /// scaffold package, so scaffolding one must fail before anything is
    /// written, naming the package, the channel and the fix.
    ///
    /// # Errors
    /// Returns an error when the channel records `name` under
    /// `experimental-packages`.
    pub(crate) fn require_distributable(&self, name: &str) -> Result<()> {
        let Some(package) = self.experimental_packages.get(name) else {
            return Ok(());
        };
        let channel = self
            .channel()
            .map_or_else(|| "local".to_owned(), |channel| channel.to_string());
        bail!(
            "`{name}` is an experimental package the {channel} framework channel does not \
             distribute: this framework revision pins it to {} at {}, and the {channel} \
             channel distributes only registry requirements. Scaffold it on \
             `--channel dev` or `--channel nightly`.",
            package.git,
            package.rev,
        );
    }

    /// The Rust floor the selected framework declares — its
    /// `[workspace.package].rust-version` at the resolved revision. A record
    /// written before this key existed carries `None`; the caller falls back
    /// to the CLI's own `rust-version`.
    #[must_use]
    pub const fn rust_version(&self) -> Option<&cargo_toml::SemVer> {
        self.rust_version.as_ref()
    }

    /// Features the selected framework requires for the native demo scaffold.
    /// Revisions predating feature-gated controls declare no additional features.
    pub(crate) fn scaffold_features(&self) -> Result<Vec<&str>> {
        let Some(value) = self.metadata.get("scaffold-features") else {
            return Ok(Vec::new());
        };
        value
            .as_array()
            .ok_or_else(|| eyre!("package.metadata.waterui.scaffold-features must be an array"))?
            .iter()
            .map(|feature| {
                feature.as_str().ok_or_else(|| {
                    eyre!(
                        "package.metadata.waterui.scaffold-features entries must be feature names"
                    )
                })
            })
            .collect()
    }

    /// Preview backends declared under `[package.metadata.waterui.preview-backends]`.
    ///
    /// Revisions predating `preview-backends` return [`default_preview_backends`].
    ///
    /// # Errors
    /// Returns an error when `package.metadata.waterui.preview-backends` is
    /// present but malformed.
    pub fn preview_backends(&self) -> Result<BTreeMap<String, PreviewBackendCoordinates>> {
        let Some(value) = self.metadata.get("preview-backends") else {
            return Ok(default_preview_backends());
        };
        let table = value
            .as_table()
            .ok_or_else(|| eyre!("package.metadata.waterui.preview-backends must be a table"))?;
        let mut backends = BTreeMap::new();
        for (name, raw) in table {
            let entry_table = raw.as_table().ok_or_else(|| {
                eyre!("package.metadata.waterui.preview-backends.{name} must be a table")
            })?;
            let required_string = |key: &str| -> Result<String> {
                let text = entry_table
                    .get(key)
                    .and_then(toml::Value::as_str)
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| {
                        eyre!(
                            "package.metadata.waterui.preview-backends.{name}.{key} must be a non-empty string"
                        )
                    })?;
                Ok(text.to_owned())
            };
            let optional_string = |key: &str| -> Result<Option<String>> {
                let Some(val) = entry_table.get(key) else {
                    return Ok(None);
                };
                let text = val
                    .as_str()
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(|| {
                        eyre!(
                            "package.metadata.waterui.preview-backends.{name}.{key} must be a non-empty string"
                        )
                    })?;
                Ok(Some(text.to_owned()))
            };
            let platforms = entry_table
                .get("platforms")
                .and_then(toml::Value::as_array)
                .ok_or_else(|| {
                    eyre!(
                        "package.metadata.waterui.preview-backends.{name}.platforms must be an array"
                    )
                })?
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| {
                            eyre!(
                                "package.metadata.waterui.preview-backends.{name}.platforms entries must be non-empty strings"
                            )
                        })
                })
                .collect::<Result<Vec<_>>>()?;
            if platforms.is_empty() {
                bail!(
                    "package.metadata.waterui.preview-backends.{name}.platforms must not be empty"
                );
            }
            let normalized = name.to_ascii_lowercase();
            backends.insert(
                normalized.clone(),
                PreviewBackendCoordinates {
                    name: normalized,
                    crate_name: required_string("crate")?,
                    feature: required_string("feature")?,
                    entry: required_string("entry")?,
                    session_entry: optional_string("session-entry")?,
                    preamble: optional_string("preamble")?,
                    platforms,
                },
            );
        }
        Ok(backends)
    }

    /// The canonical path `member` occupies inside the framework tree —
    /// the `member.subdirectory` workspace member — as the selected
    /// revision's `[package.metadata.waterui]` declares it under
    /// `member.path_key`. `None` names a revision from before the
    /// declaration: it carries no such crate to resolve.
    fn member_path(&self, member: FrameworkMember) -> Option<&str> {
        self.metadata
            .get(member.path_key)
            .and_then(toml::Value::as_str)
    }

    /// Assert the selected framework's layout carries `member` in-tree —
    /// its `[package.metadata.waterui]` declares `member.path_key`.
    ///
    /// This is the converse of `minimum-cli-version`: the framework records
    /// the CLI floor it needs, and the CLI generates against the framework
    /// layout it requires. The judgment reads the selected manifest's
    /// declared metadata — never a version number — so a stable release
    /// resolved before the member moved in-tree fails here, ahead of any
    /// scaffold output, instead of surfacing inside `member_source` as an
    /// unexplained missing-member error mid-render.
    ///
    /// A local `waterui_path` checkout is judged by the filesystem, not by
    /// this table — `member_dependency`'s checkout probe owns that failure.
    ///
    /// # Errors
    /// Returns an error naming the installed CLI, the selected framework's
    /// coordinates, the layout the CLI requires, and the channels that
    /// supply it, when the selected framework declares no `member.path_key`.
    pub(crate) fn require_in_tree_member(&self, member: FrameworkMember) -> Result<()> {
        if self.member_path(member).is_some() {
            return Ok(());
        }
        let Some((repository, revision)) = self.git_coordinates()? else {
            return Ok(());
        };
        bail!(
            "water {} generates against the in-tree `{}` member \
             (`{}` under `[package.metadata.waterui]`); \
             the selected framework ({repository}@{revision}) predates that \
             layout — it ships the backend as the external package it was \
             before the move. Select a channel whose framework carries it \
             (`water channel dev` or `water channel nightly`), or install \
             the CLI matching the stable release.",
            env!("CARGO_PKG_VERSION"),
            member.package,
            member.path_key,
        );
    }

    /// The `(repository, revision)` the framework tree itself resolves from
    /// on a channel selection — `dev` and `nightly` the selected revision,
    /// `stable` the certified release's provenance. `None` names a local
    /// checkout: its members resolve by path instead.
    ///
    /// # Errors
    /// Returns an error when a `stable` selection predates release
    /// provenance.
    pub(in crate::project_model) fn git_coordinates(&self) -> Result<Option<(&str, &str)>> {
        match &self.source {
            Source::Stable { release, .. } => {
                let Some(release) = release else {
                    bail!(
                        "the recorded stable framework selection predates release provenance; \
                         re-run `water channel` to resolve it again"
                    );
                };
                Ok(Some((&release.repository, &release.revision)))
            }
            Source::Dev {
                repository,
                revision,
                ..
            }
            | Source::Nightly {
                repository,
                revision,
                ..
            } => Ok(Some((repository, revision))),
            Source::Local { .. } => Ok(None),
        }
    }

    /// The dependency a generated crate declares for `member` — an in-tree
    /// framework workspace crate resolved through `member.path_key` —
    /// on a channel selection: `dev` and `nightly` name the framework
    /// repository at the selected revision, and `stable` names the
    /// certified release's repository and revision — the crate stays a Git
    /// member on every channel while the framework packages it inherits
    /// resolve from the registry through the source's `[patch]` table. A
    /// local checkout resolves the member by path instead.
    ///
    /// One source serves every consumer: for `waterui-apple` the Rust
    /// dependency, the root `Package.swift` Swift package and the embedded
    /// source, and for `hydrolysis` the generated backend's dependency and
    /// the requirement an independent crate like `hydrolysis-m3` carries.
    ///
    /// # Errors
    /// Returns an error when the selected revision declares no
    /// `member.path_key` — it carries no such member crate — or a `stable`
    /// selection predates release provenance.
    pub(crate) fn member_source(&self, member: FrameworkMember) -> Result<DependencyDetail> {
        let Some((repository, revision)) = self.git_coordinates()? else {
            unreachable!("a local checkout resolves {} by path", member.package)
        };
        self.member_path(member).ok_or_else(|| {
            eyre!(
                "the framework at {repository}@{revision} declares no `{}`; \
                 it carries no `{}` crate",
                member.path_key,
                member.package
            )
        })?;
        Ok(self.generated_git_dependency(repository, revision))
    }

    /// The Gradle root inside the Hydrolysis host checkout the generated
    /// project `includeBuild`s — the `hydrolysis-android-host-subdirectory`
    /// scaffold metadata (#1428).
    ///
    /// # Errors
    /// Returns an error naming the missing key when the resolved framework
    /// predates the host coordinates.
    pub(crate) fn hydrolysis_android_host_subdirectory(&self) -> Result<&str> {
        self.scaffold
            .get("hydrolysis-android-host-subdirectory")
            .map(String::as_str)
            .ok_or_else(|| {
                eyre!(
                    "resolved framework carries no `hydrolysis-android-host-subdirectory` \
                     scaffold metadata: it predates the in-tree host (#1428); re-run \
                     `water channel` to resolve it again"
                )
            })
    }

    /// The checkout the Hydrolysis Android host lives inside — the
    /// framework tree itself: a channel framework's repository at the
    /// selected revision (materialized into a managed checkout), or the
    /// `waterui_path` checkout itself.
    ///
    /// # Errors
    /// Returns an error when a `stable` selection predates release
    /// provenance.
    pub(crate) fn hydrolysis_android_host(&self) -> Result<HydrolysisAndroidHost<'_>> {
        if let Some((url, revision)) = self.git_coordinates()? {
            Ok(HydrolysisAndroidHost::Git { url, revision })
        } else {
            let Source::Local { root } = &self.source else {
                unreachable!("`None` coordinates name only a local checkout")
            };
            Ok(HydrolysisAndroidHost::Local { root })
        }
    }

    /// The Android API floor the selected framework's native runtime
    /// supports — the `android-min-api-level` its
    /// `[package.metadata.waterui]` table declares. The backend's Gradle
    /// `minSdk` declares the same floor independently; CI holds the two to
    /// agreement.
    ///
    /// # Errors
    /// Returns an error when the resolved framework's metadata does not
    /// declare a valid `android-min-api-level` integer.
    pub(crate) fn android_min_api_level(&self) -> Result<u32> {
        const KEY: &str = "package.metadata.waterui.android-min-api-level";
        let value = self
            .metadata
            .get("android-min-api-level")
            .ok_or_else(|| eyre!("{} does not declare {KEY}", self.origin()))?;
        value
            .as_integer()
            .and_then(|level| u32::try_from(level).ok())
            .ok_or_else(|| eyre!("{} declares an invalid {KEY}: {value}", self.origin()))
    }

    /// The Gradle release every project this framework assembles runs — the
    /// `android-gradle-version` its `[package.metadata.waterui]` table
    /// declares. The scaffolded `gradle-wrapper.properties` renders it and
    /// the in-tree Hydrolysis host pins the same release, so the version CI
    /// exercises is the one a generated project's `./gradlew` downloads.
    ///
    /// # Errors
    /// Returns an error when the resolved framework's metadata does not
    /// declare a non-empty `android-gradle-version` string.
    pub(crate) fn android_gradle_version(&self) -> Result<&str> {
        const KEY: &str = "package.metadata.waterui.android-gradle-version";
        let value = self
            .metadata
            .get("android-gradle-version")
            .ok_or_else(|| eyre!("{} does not declare {KEY}", self.origin()))?;
        value
            .as_str()
            .filter(|version| !version.trim().is_empty())
            .ok_or_else(|| eyre!("{} declares an invalid {KEY}: {value}", self.origin()))
    }

    /// The native deployment target declared by the selected framework.
    pub(crate) fn apple_deployment_target(&self, platform: &str) -> Result<&str> {
        let key = format!("package.metadata.waterui.apple-deployment-targets.{platform}");
        let value = self
            .metadata
            .get("apple-deployment-targets")
            .and_then(|targets| targets.get(platform))
            .ok_or_else(|| eyre!("{} does not declare {key}", self.origin()))?;
        value
            .as_str()
            .filter(|version| {
                !version.is_empty()
                    && version.split('.').all(|part| {
                        !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
                    })
            })
            .ok_or_else(|| eyre!("{} declares an invalid {key}: {value}", self.origin()))
    }

    /// The deployment targets a project that bundles a web frontend declares:
    /// the `web-frontend-apple-deployment-targets` the framework's
    /// `[package.metadata.waterui]` names, for every Apple platform. The gate
    /// on the navigation policy `include_web!` installs needs them.
    ///
    /// # Errors
    /// Returns an error when the framework does not declare the key (a
    /// revision from before the gate), or declares an invalid version.
    pub(crate) fn web_frontend_apple_deployment_targets(&self) -> Result<AppleDeploymentTargets> {
        const KEY: &str = "package.metadata.waterui.web-frontend-apple-deployment-targets";
        let table = self
            .metadata
            .get("web-frontend-apple-deployment-targets")
            .and_then(toml::Value::as_table)
            .ok_or_else(|| eyre!("{} does not declare {KEY}", self.origin()))?;
        let mut targets = AppleDeploymentTargets::default();
        for platform in APPLE_PLATFORMS {
            let version = table
                .get(platform)
                .and_then(toml::Value::as_str)
                .ok_or_else(|| eyre!("{} does not declare {KEY}.{platform}", self.origin()))?;
            targets.declare(
                platform,
                AppleVersion::parse(version).wrap_err_with(|| {
                    format!("{} declares an invalid {KEY}.{platform}", self.origin())
                })?,
            );
        }
        Ok(targets)
    }

    /// Update only the CLI-owned deployment entries, preserving user config.
    ///
    /// The entries carry the *effective* targets: what `declared` raises
    /// above the framework's floor, so the project's own `cargo` commands
    /// build against what the CLI builds against.
    pub(crate) async fn cargo_config(
        &self,
        root: &Path,
        declared: &AppleDeploymentTargets,
    ) -> Result<toml_edit::DocumentMut> {
        let path = root.join(".cargo/config.toml");
        let mut config = match smol::fs::read_to_string(&path).await {
            Ok(contents) => contents.parse::<toml_edit::DocumentMut>()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                toml_edit::DocumentMut::new()
            }
            Err(error) => return Err(error.into()),
        };
        if !config.contains_key("env") {
            config["env"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        let env = config["env"]
            .as_table_like_mut()
            .ok_or_else(|| eyre!("{}: env must be a table", path.display()))?;
        for (platform, variable) in [
            ("macos", "MACOSX_DEPLOYMENT_TARGET"),
            ("ios", "IPHONEOS_DEPLOYMENT_TARGET"),
        ] {
            env.insert(
                variable,
                toml_edit::value(declared.effective(self, platform)?),
            );
        }
        Ok(config)
    }

    /// Brings the project's `.cargo/config.toml` deployment entries in line
    /// with the effective targets, rewriting the file only when they differ.
    ///
    /// The CLI's own cargo processes carry the targets in their environment,
    /// which wins over the file; this keeps the `cargo` commands a user runs
    /// by hand building against what the CLI builds against after
    /// `Water.toml` changes.
    pub(crate) async fn sync_cargo_config(
        &self,
        root: &Path,
        declared: &AppleDeploymentTargets,
    ) -> Result<()> {
        let path = root.join(".cargo/config.toml");
        let wanted = self.cargo_config(root, declared).await?.to_string();
        let current = match smol::fs::read_to_string(&path).await {
            Ok(contents) => Some(contents),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if current.as_deref() != Some(wanted.as_str()) {
            smol::fs::create_dir_all(root.join(".cargo")).await?;
            smol::fs::write(&path, wanted).await?;
        }
        Ok(())
    }

    /// The framework manifest the selection's metadata was read from, as a
    /// diagnostic names it.
    pub(crate) fn origin(&self) -> String {
        match &self.source {
            Source::Stable { release, .. } => release.as_ref().map_or_else(
                || "the stable framework manifest".to_owned(),
                |release| format!("the framework manifest certified by {}", release.tag),
            ),
            Source::Dev {
                repository,
                revision,
                ..
            }
            | Source::Nightly {
                repository,
                revision,
                ..
            } => format!("the framework manifest at {repository}@{revision}"),
            Source::Local { root } => format!("{}", root.join("Cargo.toml").display()),
        }
    }

    /// The dependency detail a generated manifest receives for `dependency`.
    ///
    /// The selection itself keeps exact revisions: they are what the channel
    /// resolved, what foreign locks are fetched through, and what the
    /// certified lock proves. Dev-channel manifests instead name the
    /// ecosystem's shared `main` branch for repositories owned by the
    /// framework's own GitHub organization, because the split repositories
    /// consume the framework through that branch and
    /// Cargo cannot unify it with an exact-`rev` source. Exactness in the
    /// consuming project comes from its committed lockfile. Nightly and
    /// stable keep the exact revision in the manifest itself.
    fn generated_dependency_detail(&self, dependency: &DependencyDetail) -> DependencyDetail {
        let mut generated = dependency.clone();
        let Source::Dev {
            repository: framework_repository,
            ..
        } = &self.source
        else {
            return generated;
        };
        let Some(git) = generated.git.as_deref() else {
            return generated;
        };
        if generated.rev.is_none() || !same_github_owner(git, framework_repository) {
            return generated;
        }
        generated.rev = None;
        generated.branch = Some(ECOSYSTEM_BRANCH.to_owned());
        generated
    }

    /// The patch dependency a generated manifest receives for `dependency`.
    fn generated_patch_dependency(&self, dependency: &Dependency) -> Dependency {
        match dependency {
            Dependency::Detailed(detail) => {
                Dependency::Detailed(Box::new(self.generated_dependency_detail(detail)))
            }
            Dependency::Simple(_) | Dependency::Inherited(_) => dependency.clone(),
        }
    }

    /// The `[patch]` tables generated manifests receive.
    fn generated_patches(&self) -> PatchSet {
        self.patches
            .iter()
            .map(|(source, dependencies)| {
                (
                    source.clone(),
                    dependencies
                        .iter()
                        .map(|(name, dependency)| {
                            (name.clone(), self.generated_patch_dependency(dependency))
                        })
                        .collect(),
                )
            })
            .collect()
    }

    /// The dependency generated crates receive for a framework git source.
    pub(crate) fn generated_git_dependency(
        &self,
        repository: &str,
        revision: &str,
    ) -> DependencyDetail {
        self.generated_dependency_detail(&DependencyDetail {
            git: Some(repository.to_owned()),
            rev: Some(revision.to_owned()),
            ..DependencyDetail::default()
        })
    }

    pub(crate) fn patches(&self) -> PatchSet {
        self.generated_patches()
    }

    /// Rewrite a standalone project manifest's dependencies and `[patch]` tables
    /// for this framework, clearing `previous_patches` first: the entries the
    /// manifest carried for whatever it was built against before, a channel's or
    /// a local checkout's.
    pub(crate) fn update_manifest(
        &self,
        document: &mut toml_edit::DocumentMut,
        previous_patches: &PatchSet,
    ) -> Result<()> {
        self.update_package_dependencies(document, false)?;
        let patches = self.patches();
        rewrite_patch_tables(document, previous_patches, &patches)
    }

    /// Rewrite a Cargo workspace root manifest for this framework: update
    /// framework-managed entries in `[workspace.dependencies]`, update any
    /// direct package dependencies declared on the root manifest itself while
    /// preserving `{ workspace = true }` inheritance, and rewrite the root
    /// `[patch]` tables.
    pub(crate) fn update_workspace_root_manifest(
        &self,
        document: &mut toml_edit::DocumentMut,
        previous_patches: &PatchSet,
    ) -> Result<()> {
        if let Some(dependencies) = document
            .get_mut("workspace")
            .and_then(|workspace| workspace.get_mut("dependencies"))
            .and_then(toml_edit::Item::as_table_like_mut)
        {
            self.update_dependencies("workspace.dependencies", dependencies, false)?;
        }
        self.update_package_dependencies(document, true)?;
        let patches = self.patches();
        rewrite_patch_tables(document, previous_patches, &patches)
    }

    /// Rewrite a Cargo workspace member manifest for this framework: keep
    /// `{ workspace = true }` dependencies intact, update any direct
    /// framework-managed dependencies, and strip stale framework `[patch]`
    /// entries because Cargo honours `[patch]` only at the workspace root.
    pub(crate) fn update_workspace_member_manifest(
        &self,
        document: &mut toml_edit::DocumentMut,
        previous_patches: &PatchSet,
    ) -> Result<()> {
        self.update_package_dependencies(document, true)?;
        rewrite_patch_tables(document, previous_patches, &PatchSet::default())
    }

    fn update_package_dependencies(
        &self,
        document: &mut toml_edit::DocumentMut,
        allow_workspace_inheritance: bool,
    ) -> Result<()> {
        for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
            if let Some(dependencies) = document
                .get_mut(section)
                .and_then(toml_edit::Item::as_table_like_mut)
            {
                self.update_dependencies(section, dependencies, allow_workspace_inheritance)?;
            }
        }
        if let Some(targets) = document
            .get_mut("target")
            .and_then(toml_edit::Item::as_table_like_mut)
        {
            for (cfg, target) in targets.iter_mut() {
                for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
                    if let Some(dependencies) = target
                        .get_mut(section)
                        .and_then(toml_edit::Item::as_table_like_mut)
                    {
                        self.update_dependencies(
                            &format!("target.\"{cfg}\".{section}"),
                            dependencies,
                            allow_workspace_inheritance,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    fn update_dependencies(
        &self,
        table: &str,
        dependencies: &mut dyn toml_edit::TableLike,
        allow_workspace_inheritance: bool,
    ) -> Result<()> {
        for (name, dependency) in dependencies.iter_mut() {
            let inherits_workspace = dependency
                .as_table_like()
                .and_then(|table| table.get("workspace"))
                .and_then(toml_edit::Item::as_bool)
                == Some(true);
            if allow_workspace_inheritance && inherits_workspace {
                continue;
            }
            let package = dependency
                .get("package")
                .and_then(toml_edit::Item::as_str)
                .unwrap_or(&name)
                .to_owned();
            // The version requirement the entry itself declares — the string
            // form (`wgpu = "30"`) or a `version` key — selects one of the
            // versions the lock records for a patch-provided name.
            let requirement = dependency
                .as_str()
                .or_else(|| dependency.get("version").and_then(toml_edit::Item::as_str))
                .map(str::to_owned);
            let scaffolded = self.scaffold.contains_key(&format!("{package}-version"));
            // A package the selection provides through its patch table —
            // every `*-path` member and each name the channel pins there —
            // is written as the registry requirement the patch redirects:
            // whatever source the entry declared, a `version` requirement is
            // the one source form `[patch.crates-io]` can take over.
            let patched = if scaffolded {
                None
            } else {
                self.patched_version(&package, requirement.as_deref(), &format!("{table}.{name}"))?
            };
            if !(scaffolded || patched.is_some()) {
                continue;
            }
            if dependency.is_str() {
                let decor = dependency
                    .as_value()
                    .expect("string dependency")
                    .decor()
                    .clone();
                let mut value = toml_edit::Value::InlineTable(toml_edit::InlineTable::new());
                *value.decor_mut() = decor;
                *dependency = toml_edit::Item::Value(value);
            }
            let table = dependency
                .as_table_like_mut()
                .ok_or_else(|| eyre!("invalid dependency {name}"))?;
            if table.contains_key("workspace") {
                bail!(
                    "{name} inherits its source; select the framework at its Cargo workspace root"
                );
            }
            for key in [
                "version",
                "git",
                "rev",
                "branch",
                "tag",
                "path",
                "registry",
                "registry-index",
            ] {
                table.remove(key);
            }
            if scaffolded {
                let source = toml_edit::ser::to_document(&self.dependency(&package))?;
                for key in ["version", "git", "rev", "branch", "tag"] {
                    if let Some(value) = source.get(key) {
                        table.insert(key, value.clone());
                    }
                }
            } else {
                table.insert(
                    "version",
                    toml_edit::value(patched.expect("a provided name passed the check")),
                );
            }
        }
        Ok(())
    }

    /// The registry requirement the selection's `[patch]` tables redirect a
    /// provided name to: the version the framework's own lock records for
    /// the package — the patch table pins the framework's own packages —
    /// or, only for a name the framework lock does not record at all, the
    /// requirement the patch entry itself declares. `Ok(None)` names a
    /// package the selection does not provide; `Err` names one the lock
    /// records ambiguously, or one nothing records a version for.
    ///
    /// A member whose crates.io name the table patches, or a third-party
    /// crate the channel pins there, resolves identically through the
    /// requirement: the patch substitutes the package the version names.
    /// When the lock records several versions of the package — several
    /// semver-incompatible entries of one crate are a normal lock — the
    /// dependency's own `requirement` (its string form or `version` key)
    /// selects the highest recorded version it matches; a requirement the
    /// lock cannot satisfy, and a missing requirement on several recorded
    /// versions, are both errors naming the entry.
    fn patched_version(
        &self,
        package: &str,
        requirement: Option<&str>,
        entry: &str,
    ) -> Result<Option<String>> {
        let Some(patch_entry) = self
            .patches
            .values()
            .find_map(|dependencies| dependencies.get(package))
        else {
            return Ok(None);
        };
        let channel = self
            .channel()
            .map_or_else(|| "local".to_owned(), |channel| channel.to_string());
        let recorded = self
            .locked_versions
            .get(package)
            .map_or(&[][..], Vec::as_slice);
        if recorded.is_empty() {
            // A patched name the framework lock does not record at all falls
            // back to the patch entry's own declared version, resolved below.
        } else if let Some(requirement) = requirement {
            let req = semver::VersionReq::parse(requirement).wrap_err_with(|| {
                format!(
                    "`{entry}` requires `{package} = \"{requirement}\"`, which is not a \
                     version requirement; the {channel} channel's lock records \
                     {} for it",
                    recorded.join(", ")
                )
            })?;
            let Some(version) = recorded
                .iter()
                .filter_map(|version| version.parse::<semver::Version>().ok())
                .filter(|version| req.matches(version))
                .max()
            else {
                bail!(
                    "`{entry}` requires `{package} = \"{requirement}\"`; the {channel} \
                     channel's lock records {} for it — no recorded version \
                     satisfies the requirement",
                    recorded.join(", ")
                )
            };
            return Ok(Some(version.to_string()));
        } else {
            match recorded {
                [version] => return Ok(Some(version.clone())),
                versions => {
                    let highest = versions
                        .iter()
                        .map(|version| {
                            version
                                .parse::<semver::Version>()
                                .expect("the framework lock records parseable versions")
                        })
                        .max()
                        .expect("a non-empty list has a maximum");
                    bail!(
                        "the {channel} channel's lock records {} versions of \
                         `{package}` ({}); `{entry}` declares no version \
                         requirement — declare `version = \"{highest}\"` (or \
                         another recorded version's requirement) so the \
                         channel's patch can redirect it",
                        versions.len(),
                        versions.join(", ")
                    )
                }
            }
        }
        let version = match patch_entry {
            cargo_toml::Dependency::Simple(version) => Some(version.to_string()),
            cargo_toml::Dependency::Detailed(detail) => {
                detail.version.as_ref().map(ToString::to_string)
            }
            cargo_toml::Dependency::Inherited(_) => None,
        };
        version.map(Some).ok_or_else(|| {
            eyre!(
                "the {channel} channel pins `{package}` through its patch table but \
                 records no version for it"
            )
        })
    }

    pub(crate) fn validate_dependencies(
        &self,
        metadata: &cargo_metadata::Metadata,
        contents: &[u8],
    ) -> Result<()> {
        let (repository, revision) = match &self.source {
            Source::Stable { .. } | Source::Local { .. } => return Ok(()),
            Source::Dev {
                repository,
                revision,
                ..
            }
            | Source::Nightly {
                repository,
                revision,
                ..
            } => (repository, revision),
        };
        let channel = self
            .channel()
            .expect("stable and local selections return early");
        let source = generated_git_source(channel, repository, revision, repository);
        let locked = self.cargo_lock(contents)?;
        let allowed = self.allowed_packages(&locked.packages);
        let packages: BTreeMap<_, _> = metadata
            .packages
            .iter()
            .map(|package| (package.id.clone(), package))
            .collect();
        let resolve = metadata
            .resolve
            .as_ref()
            .ok_or_else(|| eyre!("framework verification requires a resolved Cargo graph"))?;
        let nodes: BTreeMap<_, _> = resolve
            .nodes
            .iter()
            .map(|node| (node.id.clone(), node))
            .collect();
        let is_framework_source = |package: &cargo_metadata::Package| {
            package
                .source
                .as_ref()
                .is_some_and(|candidate| candidate.repr == source)
        };
        if !metadata.packages.iter().any(is_framework_source) {
            return Err(self.unresolved_revision_error(metadata, repository, revision));
        }
        let mut pending: Vec<_> = metadata
            .packages
            .iter()
            .filter(|package| {
                is_framework_source(package) || self.packages.contains_key(package.name.as_str())
            })
            .map(|package| package.id.clone())
            .collect();
        let mut visited = BTreeSet::new();
        let mut conflicts = Vec::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id.clone()) {
                continue;
            }
            let package = packages[&id];
            let identity = LockedPackage {
                name: package.name.to_string(),
                version: package.version.to_string(),
                source: package.source.as_ref().map(|source| source.repr.clone()),
            };
            // A conflict is a resolved package that took a locked package's
            // place — the same predicate the generated build applies below —
            // not a package the resolution merely added beside it (#203). An
            // extracted crate carries no `Water.lock` entry the predicate
            // could see, so it stays held to its declared pin directly.
            if package.source.is_some()
                && (replaces_locked_package(
                    &allowed,
                    &package.name,
                    &package.version,
                    package.source.as_ref().map(|source| source.repr.as_str()),
                ) || self.unsanctioned_extracted(&identity))
            {
                conflicts.push(identity);
            }
            pending.extend(nodes[&id].dependencies.iter().cloned());
        }
        // Report the whole divergent set at once: a resolution that moved
        // several pinned packages is one conflict, not a sequence of
        // one-package-at-a-time errors (#177).
        if !conflicts.is_empty() {
            conflicts.sort();
            bail!(
                "framework dependencies conflict with Water.lock: {}; select a compatible channel explicitly",
                conflicts
                    .iter()
                    .map(|package| format!("{} {}", package.name, package.version))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        Ok(())
    }

    /// Fail when a crate the framework re-exports in its public API resolves
    /// beside the framework's own copy: the project declares it directly at
    /// a requirement — or a source — cargo could not unify, so the graph
    /// keeps two packages of one name and every type they share stops
    /// matching at the framework boundary. Cargo reports that split as
    /// hundreds of type errors that never name a version; it is reported
    /// here instead, while the resolved graph is still the CLI's to read
    /// (#1933).
    ///
    /// The re-exported set is the framework's own fact:
    /// `[package.metadata.waterui].reexported-dependencies` maps each crate
    /// name to the facade path its re-export answers at. A selection
    /// resolved before the key existed carries no table and declares
    /// nothing.
    ///
    /// # Errors
    /// Returns an error naming each split crate's project dependency entry,
    /// the version the framework resolves, and the facade re-export to
    /// depend on instead.
    pub(crate) fn validate_public_api_dependencies(
        &self,
        metadata: &cargo_metadata::Metadata,
    ) -> Result<()> {
        /// The `[package.metadata.waterui]` key mapping each crate the
        /// facade re-exports to the facade path the re-export answers at.
        const KEY: &str = "reexported-dependencies";
        let Some(resolve) = &metadata.resolve else {
            // `cargo metadata --no-deps` answers no resolve to walk —
            // there is no graph to check.
            return Ok(());
        };
        let reexported: BTreeMap<&str, &str> = self
            .metadata
            .get(KEY)
            .and_then(toml::Value::as_table)
            .map_or_default(|table| {
                table
                    .iter()
                    .filter_map(|(name, path)| path.as_str().map(|path| (name.as_str(), path)))
                    .collect()
            });
        if reexported.is_empty() {
            return Ok(());
        }
        let packages: BTreeMap<_, _> = metadata
            .packages
            .iter()
            .map(|package| (package.id.clone(), package))
            .collect();
        let nodes: BTreeMap<_, _> = resolve
            .nodes
            .iter()
            .map(|node| (node.id.clone(), node))
            .collect();
        // The `waterui` facade's dependency closure is the framework side
        // of the boundary: every package it reaches resolves at the
        // version the framework carries, on every channel — path, git and
        // registry sources alike.
        let mut closure = BTreeSet::new();
        let mut pending: Vec<_> = resolve
            .nodes
            .iter()
            .filter(|node| packages[&node.id].name.as_str() == "waterui")
            .map(|node| node.id.clone())
            .collect();
        while let Some(id) = pending.pop() {
            if !closure.insert(id.clone()) {
                continue;
            }
            pending.extend(nodes[&id].dependencies.iter().cloned());
        }
        let mut conflicts = BTreeSet::new();
        for node in &resolve.nodes {
            let package = packages[&node.id];
            // A split the project can hit is an edge from one of its own
            // crates — workspace members and path dependencies carry no
            // source — to a copy outside the facade's closure. A registry
            // or git package carrying an older copy inside its own build
            // never meets the framework's types.
            if closure.contains(&node.id) || package.source.is_some() {
                continue;
            }
            for dep in &node.deps {
                let target = packages[&dep.pkg];
                let Some(facade_path) = reexported.get(target.name.as_str()) else {
                    continue;
                };
                if closure.contains(&dep.pkg) {
                    continue;
                }
                // A build-dependency edge feeds a build script's own
                // graph; its types never meet the framework's.
                if !dep.dep_kinds.is_empty()
                    && dep
                        .dep_kinds
                        .iter()
                        .all(|kind| kind.kind == cargo_metadata::DependencyKind::Build)
                {
                    continue;
                }
                // The facade's closure carrying none of the crate means
                // the selected features leave the re-export out — the
                // project's copy is the only one.
                let carried: BTreeSet<String> = closure
                    .iter()
                    .map(|id| packages[id])
                    .filter(|candidate| candidate.name == target.name)
                    .map(|candidate| candidate.version.to_string())
                    .collect();
                if carried.is_empty() {
                    continue;
                }
                conflicts.insert(reexported_conflict(package, target, facade_path, &carried));
            }
        }
        if !conflicts.is_empty() {
            bail!(
                "the project splits crates the framework re-exports in its public API: {}",
                conflicts.into_iter().collect::<Vec<_>>().join("; ")
            );
        }
        Ok(())
    }

    /// The error a project resolving none of its selected framework source
    /// hits: the resolution carried the framework repository at another
    /// revision, or at no git revision at all. Name the selected revision,
    /// what the resolved lock carries and the `water channel` command that
    /// re-pins the project — the shape the lock-divergence errors above
    /// take.
    fn unresolved_revision_error(
        &self,
        metadata: &cargo_metadata::Metadata,
        repository: &str,
        revision: &str,
    ) -> eyre::Report {
        let revisions: Vec<String> = metadata
            .packages
            .iter()
            .filter_map(|package| package.source.as_ref())
            .filter_map(|source| source.repr.parse::<cargo_lock::SourceId>().ok())
            .filter(|source| {
                source.is_git()
                    && canonical_git_url(source.url().as_str()) == canonical_git_url(repository)
            })
            .filter_map(|source| source.precise().map(str::to_owned))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let resolved = match revisions.as_slice() {
            [] => "no framework revision".to_owned(),
            [revision] => format!("framework revision {revision}"),
            revisions => format!("framework revisions {}", revisions.join(", ")),
        };
        let channel = self
            .channel()
            .expect("stable and local selections return early");
        eyre!(
            "the project does not resolve its selected framework revision {revision}; \
             the resolved lock carries {resolved} for the framework repository; \
             run `water channel {channel}` to reconcile the project"
        )
    }

    /// The error a `Water.lock` whose contents no longer hash to the
    /// checksum the selection records hits — a hand edit, or a merge that
    /// took `Water.toml` from one side and `Water.lock` from the other.
    /// Name the channel and the selected revision, the recorded and the
    /// found checksums, and the `water channel` command that writes the
    /// pair again — the same shape `unresolved_revision_error` takes.
    fn lock_mismatch_error(&self, revision: &str, expected: &str, found: &str) -> eyre::Report {
        let channel = self
            .channel()
            .expect("stable and local selections return early");
        // `--rev` pins a commit of the dev channel only; the certified
        // channels re-resolve their own exact revision.
        let reconcile = match channel {
            FrameworkChannel::Dev => format!("water channel {channel} --rev {revision}"),
            FrameworkChannel::Nightly | FrameworkChannel::Stable => {
                format!("water channel {channel}")
            }
        };
        eyre!(
            "Water.lock does not match the selected framework revision {revision} \
             on the {channel} channel; Water.toml records the lock checksum \
             {expected} and the file on disk hashes to {found}; run `{reconcile}` \
             to rewrite Water.lock for the selected revision"
        )
    }

    pub(crate) async fn prepare_build(
        &self,
        project: &Project,
        directory: &std::path::Path,
        features: &[String],
    ) -> Result<()> {
        self.validate_cli(project.host())?;
        let deployment_targets = project.manifest().apple().deployment_targets();
        self.sync_cargo_config(project.root(), deployment_targets)
            .await?;
        let project_lockfile = project.lockfile_path().await?;
        let project_lock: Lockfile = smol::fs::read_to_string(&project_lockfile).await?.parse()?;
        // Cargo resolves a member's lockfile at the workspace root, so the
        // seed has to land there — a `Cargo.lock` written into a member
        // directory (a preview module under `managed_backends/apple-companion/modules`)
        // is never read (#197).
        let workspace_root = {
            let mut command = cargo_metadata::MetadataCommand::new();
            command.current_dir(directory).no_deps();
            project
                .facts()
                .cargo_metadata(&command)
                .await?
                .workspace_root
                .into_std_path_buf()
        };
        let lock_path = workspace_root.join("Cargo.lock");
        let previous_lock = match smol::fs::read_to_string(&lock_path).await {
            Ok(contents) => Some(contents),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let previous: Option<Lockfile> = previous_lock.as_deref().map(str::parse).transpose()?;
        let allow_new = previous.as_ref().is_none_or(|previous| {
            let previous: BTreeSet<_> = previous
                .packages
                .iter()
                .map(LockedDependency::from)
                .collect();
            project_lock
                .packages
                .iter()
                .filter(|package| package.name.as_str() == "waterui")
                .any(|package| !previous.contains(&LockedDependency::from(package)))
        });
        // A stable selection written before the channel carried a canonical
        // lock records no checksum to verify `Water.lock` against — its
        // managed crates resolve unseeded, the behavior the selection was
        // created under (#1240). Newer stable selections seed the
        // certified resolution like the other channels.
        let canonical = self.certified_lock_bytes(project.root()).await?;
        let canonical_lock = canonical
            .clone()
            .map(|contents| self.canonical_lock_of(contents))
            .transpose()?;
        let canonical_packages = canonical_lock
            .as_ref()
            .map(CanonicalLock::lock)
            .transpose()?;
        // Every identity an input lock records is an acceptable resolution
        // outcome — a second version beside a locked one is an addition, not
        // a change — so `allowed` still sees all three locks.
        let allowed = self.allowed_packages(
            previous
                .iter()
                .flat_map(|lock| lock.packages.iter())
                .chain(
                    canonical_packages
                        .iter()
                        .flat_map(|lock| lock.packages.iter()),
                )
                .chain(project_lock.packages.iter()),
        );
        // The stamp is part of the state the error path below restores —
        // read what `seed_lockfile` is about to rewrite before it does.
        let previous_stamp =
            match smol::fs::read(workspace_root.join(crate::templates::LOCKFILE_SEED)).await {
                Ok(contents) => Some(contents),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            };
        // The seed merge itself lives in `templates::seed_lockfile`; its
        // `Cargo.lock.seed` stamp gates the write on the inputs — the
        // project lock and the canonical checksum — because the pruned lock
        // Cargo leaves behind can never say whether the inputs moved
        // (#2073). The seed runs inside the scope a failure restores: a
        // seed that failed mid-write still owes the lock and stamp it
        // found their restore.
        let seeded = crate::templates::seed_lockfile_for_features(
            &workspace_root,
            &project_lockfile,
            canonical_lock.as_ref(),
            features,
        )
        .await
        .map_err(eyre::Report::from);
        let result = match seeded {
            Ok(()) => {
                self.validate_seeded_build(
                    project.facts(),
                    directory,
                    features,
                    allow_new,
                    &SeededLock {
                        allowed: &allowed,
                        canonical: canonical.as_deref(),
                        lock_path: &lock_path,
                    },
                )
                .await
            }
            Err(error) => Err(error),
        };
        if let Err(error) = &result {
            // Restore the lock's recorded bytes — not a re-serialisation,
            // which would drop its `[[patch.unused]]` layout and any
            // comments the file carried. The stamp rolls back with it: a
            // stamp naming the failed run's inputs would gate off the
            // re-seed the restored lock needs.
            crate::templates::restore_seeded_lockfile(
                &workspace_root,
                previous_lock.as_ref().map(String::as_bytes),
                previous_stamp.as_deref(),
            )
            .await
            .wrap_err_with(|| {
                format!("failed to preserve the previous lock after resolution failed: {error}")
            })?;
        }
        result
    }

    /// The post-seed half of [`Self::prepare_build`]: resolve the managed
    /// crate's metadata against the seeded lock and gate it on the
    /// channel's lock rules. The caller keeps it a separate step so a
    /// failure rolls the seeded lock and its stamp back together.
    async fn validate_seeded_build(
        &self,
        facts: &crate::project_model::facts::Facts,
        root: &Path,
        features: &[String],
        allow_new: bool,
        seeded: &SeededLock<'_>,
    ) -> Result<()> {
        let host = facts.host();
        // A previous lock resolved without the canonical pins can carry a
        // generation the seeded locks contradict — an `accesskit_winit`
        // wanting an `accesskit` newer than the pin the channel certifies
        // (#203). That is the project's state, not something to resolve
        // past: name it and say how the seed is regenerated.
        let metadata = managed_crate_metadata(facts, root, features)
            .await
            .map_err(|error| {
                eyre!(
                    "the managed crate's lock at {} conflicts with the channel's pins and does not resolve ({error}); remove it and `Cargo.lock.seed` and build again to regenerate them from the channel's resolution",
                    seeded.lock_path.display()
                )
            })?;
        validate_resolved_cli(host, &metadata, Some(self))?;
        self.validate_public_api_dependencies(&metadata)?;
        if !allow_new {
            for package in &metadata.packages {
                if package.source.is_some()
                    && replaces_locked_package(
                        seeded.allowed,
                        &package.name,
                        &package.version,
                        package.source.as_ref().map(|source| source.repr.as_str()),
                    )
                {
                    bail!(
                        "generated build would change locked dependency {}; update the framework channel explicitly",
                        package.name
                    );
                }
            }
        }
        if let Some(canonical) = seeded.canonical {
            self.validate_dependencies(&metadata, canonical)?;
        }
        Ok(())
    }

    /// The channel's certified lock — `Water.lock` at the pinned revision,
    /// parsed with the framework's own source pin — where the channel carries
    /// one. `stable` carries one too since #1240: the certified release's
    /// `Cargo.lock` merged with the locks its withheld scaffold pins record,
    /// so the application and its managed crates resolve the identities the
    /// release was built and published against — including registry versions
    /// the index no longer offers. A selection written before then records
    /// no checksum to verify `Water.lock` against and returns `None`. A
    /// local checkout certifies nothing either, but its own `Cargo.lock` is
    /// still the pin the checkout resolved its transitive dependencies to:
    /// without it a generated workspace resolves the packages only it
    /// reaches — the video stack's `hyper-util`, `rustls-platform-verifier`,
    /// `xcb` — at whatever the registry holds newest, and the lock guard
    /// then rejects the drift. Only the sourced entries apply: a source-less
    /// workspace member resolves by path inside the generated workspace,
    /// where a seed entry would name nothing.
    ///
    /// # Errors
    ///
    /// Returns an error when `Water.lock` (or a local checkout's `Cargo.lock`)
    /// cannot be read or no longer matches the pinned revision's checksum.
    pub(crate) async fn canonical_lock(
        &self,
        project_root: &Path,
    ) -> Result<Option<CanonicalLock<'_>>> {
        if let Source::Local { root } = &self.source {
            let contents = smol::fs::read(root.join("Cargo.lock")).await?;
            return Ok(Some(CanonicalLock {
                framework: self,
                contents,
            }));
        }
        let Some(contents) = self.certified_lock_bytes(project_root).await? else {
            return Ok(None);
        };
        Ok(Some(self.canonical_lock_of(contents)?))
    }

    /// The project's `Water.lock` bytes when the selection certifies a
    /// canonical lock for them to check against — `None` for a stable
    /// selection written before the channel carried one, whose
    /// checksum-less record verifies nothing; its managed crates resolve
    /// unseeded, the behavior the selection was created under (#1240).
    ///
    /// # Errors
    ///
    /// Returns an error when `Water.lock` cannot be read.
    async fn certified_lock_bytes(&self, project_root: &Path) -> Result<Option<Vec<u8>>> {
        if matches!(
            &self.source,
            Source::Stable {
                lock_sha256: None,
                ..
            }
        ) {
            return Ok(None);
        }
        Ok(Some(smol::fs::read(project_root.join("Water.lock")).await?))
    }

    /// The canonical lock a channel's `Water.lock` `contents` carry, its
    /// checksum verified against the selection now and its parse deferred
    /// to the seed that needs it.
    ///
    /// # Errors
    ///
    /// Returns an error when the selection records no lock checksum or
    /// `contents` no longer match it.
    pub(crate) fn canonical_lock_of(&self, contents: Vec<u8>) -> Result<CanonicalLock<'_>> {
        let (revision, expected) = match &self.source {
            Source::Dev {
                revision,
                lock_sha256,
                ..
            }
            | Source::Nightly {
                revision,
                lock_sha256,
                ..
            } => (revision.as_str(), lock_sha256.as_str()),
            Source::Stable {
                release,
                lock_sha256: Some(expected),
            } => (
                release
                    .as_ref()
                    .map_or("stable", |release| release.revision.as_str()),
                expected.as_str(),
            ),
            Source::Stable { .. } => {
                bail!(
                    "a stable selection written before the channel carried a canonical lock has none"
                )
            }
            Source::Local { .. } => bail!("a local framework checkout has no canonical lock"),
        };
        let found = hex::encode(Sha256::digest(&contents));
        if found != expected {
            return Err(self.lock_mismatch_error(revision, expected, &found));
        }
        Ok(CanonicalLock {
            framework: self,
            contents,
        })
    }

    pub(crate) fn cargo_lock(&self, contents: &[u8]) -> Result<Lockfile> {
        // `stable` resolves members from the registry — and its `*-path`
        // members from the release's Git source — so its canonical lock
        // annotates member identities accordingly instead of the
        // git-source rewrite the certified channels apply.
        if let Source::Stable {
            release: Some(release),
            lock_sha256: Some(expected),
        } = &self.source
        {
            let found = hex::encode(Sha256::digest(contents));
            if found != *expected {
                return Err(self.lock_mismatch_error(&release.revision, expected, &found));
            }
            let mut lock: Lockfile = std::str::from_utf8(contents)?.parse()?;
            annotate_stable_lock(&mut lock, release, &self.metadata)?;
            return Ok(lock);
        }
        let (repository, revision, expected) = match &self.source {
            Source::Stable { .. } => {
                bail!(
                    "a stable selection written before the channel carried a canonical lock has none"
                )
            }
            Source::Local { .. } => {
                bail!("a local framework checkout has no canonical lock")
            }
            Source::Dev {
                repository,
                revision,
                lock_sha256,
            }
            | Source::Nightly {
                repository,
                revision,
                lock_sha256,
                ..
            } => (repository, revision, lock_sha256),
        };
        let found = hex::encode(Sha256::digest(contents));
        if found != *expected {
            return Err(self.lock_mismatch_error(revision, expected, &found));
        }
        let mut lock: Lockfile = std::str::from_utf8(contents)?.parse()?;
        let channel = self
            .channel()
            .expect("stable and local selections return before workspace annotation");
        let reference = generated_git_reference(channel, repository, revision, repository);
        annotate_workspace_lock(&mut lock, repository, revision, &reference)?;
        Ok(lock)
    }

    /// The `(repository, revision)` a channel framework resolves its packages
    /// from — `None` on the stable channel, which resolves from the registry,
    /// and on a local checkout, which resolves by path.
    ///
    /// Generated crates use this to point `[patch]` entries the framework's own
    /// table does not carry at the same source the framework resolves to.
    pub(crate) const fn git_source(&self) -> Option<(&str, &str)> {
        match &self.source {
            Source::Stable { .. } | Source::Local { .. } => None,
            Source::Dev {
                repository,
                revision,
                ..
            }
            | Source::Nightly {
                repository,
                revision,
                ..
            } => Some((repository.as_str(), revision.as_str())),
        }
    }

    /// The locked identities a generated project's resolution may produce
    /// for each recorded package: the recorded one, plus — for a crate the
    /// patch tables pin to a repository of its own — the same package at the
    /// pin and at the framework's own source. Cargo vendors a git
    /// dependency's submodules, so a submodule crate's path edges resolve
    /// inside the framework's source while its `[patch]` edge resolves at
    /// the submodule repository — the same commit either way (#807).
    fn allowed_packages<'p>(
        &self,
        packages: impl IntoIterator<Item = &'p cargo_lock::Package>,
    ) -> BTreeSet<LockedPackage> {
        let mut allowed = BTreeSet::new();
        let Some((repository, revision)) = self.git_source() else {
            return packages.into_iter().map(LockedPackage::from).collect();
        };
        let channel = self
            .channel()
            .expect("`git_source` names only dev and nightly selections");
        let framework_source = generated_git_source(channel, repository, revision, repository);
        // Crate name → the source its patch resolves to in a generated manifest.
        let pinned: BTreeMap<&str, String> = self
            .patches
            .values()
            .flatten()
            .filter_map(|(name, dependency)| {
                let Dependency::Detailed(detail) = dependency else {
                    return None;
                };
                let (git, rev) = detail.git.as_deref().zip(detail.rev.as_deref())?;
                Some((
                    name.as_str(),
                    generated_git_source(channel, git, rev, repository),
                ))
            })
            .collect();
        for package in packages {
            let identity = LockedPackage::from(package);
            if let Some(source) = &identity.source
                && let Some(pin) = pinned.get(identity.name.as_str())
            {
                if source == &framework_source {
                    allowed.insert(LockedPackage {
                        source: Some(pin.clone()),
                        ..identity.clone()
                    });
                } else if source == pin {
                    allowed.insert(LockedPackage {
                        source: Some(framework_source.clone()),
                        ..identity.clone()
                    });
                }
            }
            allowed.insert(identity);
        }
        allowed
    }

    /// Whether `identity` names a scaffold's extracted crate resolving at
    /// anything but its declared source. An extracted crate carries no
    /// `Water.lock` entry, so `replaces_locked_package` cannot see the drift.
    fn unsanctioned_extracted(&self, identity: &LockedPackage) -> bool {
        self.packages.contains_key(identity.name.as_str()) && !self.sanctioned_source(identity)
    }

    /// Whether `identity` resolves a scaffold package at the source its
    /// declared requirement sanctions — the declared `git + rev`, or the
    /// registry at the pinned `=version`. An extracted crate never enters
    /// `Water.lock`; the declared pin is the certification of what it must
    /// resolve to.
    fn sanctioned_source(&self, identity: &LockedPackage) -> bool {
        let Some(detail) = self.packages.get(identity.name.as_str()) else {
            return false;
        };
        let Some(source) = &identity.source else {
            return false;
        };
        if let (Some(git), Some(rev)) = (&detail.git, &detail.rev) {
            let Ok(source) = source.parse::<cargo_lock::SourceId>() else {
                return false;
            };
            let framework_repository = match &self.source {
                Source::Dev { repository, .. } | Source::Nightly { repository, .. } => {
                    repository.as_str()
                }
                Source::Stable { release, .. } => release
                    .as_ref()
                    .map_or(git.as_str(), |release| release.repository.as_str()),
                Source::Local { .. } => git.as_str(),
            };
            let channel = self.channel().unwrap_or(FrameworkChannel::Stable);
            let declared = generated_git_reference(channel, git, rev, framework_repository);
            return source.is_git()
                && source.git_reference() == Some(&declared)
                && source.precise() == Some(rev.as_str())
                && canonical_git_url(source.url().as_str()) == canonical_git_url(git);
        }
        source.as_str() == "registry+https://github.com/rust-lang/crates.io-index"
            && detail.version.as_ref().is_some_and(|requirement| {
                identity
                    .version
                    .parse::<cargo_toml::SemVer>()
                    .is_ok_and(|version| requirement.matches(&version))
            })
    }

    pub(crate) fn dependency(&self, name: &str) -> DependencyDetail {
        match &self.source {
            Source::Stable { .. } => {
                let requirement = self.scaffold_value(&format!("{name}-version"));
                // The registry substitutes for a declared git pin only once
                // the workspace names the crate by version alone.
                let git = self.scaffold.get(&format!("{name}-git"));
                DependencyDetail {
                    version: Some(
                        git.map_or_else(|| format!("={requirement}"), |_| requirement.to_owned())
                            .parse()
                            .expect("resolved package version is valid"),
                    ),
                    git: git.cloned(),
                    rev: git.map(|_| self.scaffold_value(&format!("{name}-rev")).to_owned()),
                    ..Default::default()
                }
            }
            Source::Dev { .. } | Source::Nightly { .. } => {
                self.generated_dependency_detail(&self.packages[name])
            }
            Source::Local { .. } => {
                unreachable!("a local checkout resolves framework crates by path")
            }
        }
    }

    /// Resolve a channel's exact framework selection.
    ///
    /// `dev` resolves the integration branch head once it has passed its
    /// compilation gate; `nightly` and `stable` resolve the newest eligible
    /// GitHub release carrying a `framework.json` — a published `nightly-*`
    /// prerelease, a published `v<semver>` release — and pin what it
    /// certifies. `rev` pins `dev` to an exact commit of the branch's own
    /// history instead of its head; a certified channel is already exact and
    /// rejects the pin.
    ///
    /// # Errors
    /// Returns an error when the channel has no eligible release, the manifest
    /// fails verification, or the certified revision cannot be fetched.
    pub(crate) async fn resolve(
        host: &Host,
        channel: FrameworkChannel,
        rev: Option<&str>,
    ) -> Result<(Self, Option<Vec<u8>>)> {
        let repository = framework_repository();
        let slug = repository_slug(repository)?;
        match channel {
            FrameworkChannel::Stable | FrameworkChannel::Nightly => {
                if rev.is_some() {
                    bail!(
                        "--rev pins a commit of the dev channel; a {channel} release is already an exact revision"
                    );
                }
                let certification = latest_certification(host, repository, channel).await?;
                let tree = FrameworkTree::fetch(host, repository, &certification.revision).await?;
                Self::construct(host, repository, &tree, Some(certification)).await
            }
            FrameworkChannel::Dev => {
                let tree = if let Some(rev) = rev {
                    resolve_dev_at(host, repository, slug, rev).await?
                } else {
                    let revision = resolve_dev(host, repository, slug).await?;
                    FrameworkTree::fetch(host, repository, &revision).await?
                };
                Self::construct(host, repository, &tree, None).await
            }
        }
    }

    /// Build the resolved selection for the framework tree at `revision`, plus
    /// the certification a certified channel carries.
    ///
    /// Every channel shares this path: the fetched root manifest supplies the
    /// scaffold requirements and framework metadata, the fetched lock the
    /// workspace versions, and the submodule pins — the certification's record
    /// for a certified channel, the repository's gitlinks for `dev` — the
    /// backend revisions. The certification is then held to the tree it names:
    /// its scaffold table must agree with the manifest's, its lock hash with
    /// the fetched lock.
    async fn construct(
        host: &Host,
        repository: &str,
        tree: &FrameworkTree,
        certification: Option<Certification>,
    ) -> Result<(Self, Option<Vec<u8>>)> {
        let revision = tree.revision.as_str();
        let manifest_bytes = tree.file(host, "Cargo.toml").await?;
        let root: toml::Value = toml::from_str(std::str::from_utf8(&manifest_bytes)?)?;
        let metadata = framework_metadata(&root)?;
        let minimum_cli_version = minimum_cli_version(&metadata)?;
        let rust_version = manifest_rust_version(&root)?;
        let mut scaffold = framework_scaffold(&root)?;
        let lock_bytes = tree.file(host, "Cargo.lock").await?;
        let lock_sha256 = hex::encode(Sha256::digest(&lock_bytes));
        let lock: Lockfile = std::str::from_utf8(&lock_bytes)?.parse()?;

        let channel = certification
            .as_ref()
            .map_or(FrameworkChannel::Dev, |certification| certification.channel);
        // A scaffold package the framework pins to a git revision is not
        // one the stable channel distributes: its scaffold entries are
        // withheld and the pin recorded under `experimental-packages`, the
        // same split `channel_scaffold` in `framework_manifest.py` makes for
        // the manifest. `dev`/`nightly` distribute it through `scaffold`.
        let experimental_packages = if channel == FrameworkChannel::Stable {
            split_experimental_packages(&mut scaffold)
        } else {
            BTreeMap::new()
        };
        let origin = certification.as_ref().map_or_else(
            || format!("the {channel} framework {repository}@{revision}"),
            |certification| format!("the {channel} framework {}", certification.tag),
        );
        validate_channel_metadata(host, channel, &origin, &metadata)?;

        let submodule_repositories = channel_submodule_repositories(host, tree, channel).await?;

        let (mut source, submodules) = if let Some(certification) = &certification {
            (
                certified_source(
                    certification,
                    repository,
                    revision,
                    &metadata,
                    &scaffold,
                    &experimental_packages,
                    &lock_sha256,
                )?,
                certification.submodules.clone(),
            )
        } else {
            (
                Source::Dev {
                    repository: repository.to_owned(),
                    revision: revision.to_owned(),
                    lock_sha256,
                },
                dev_submodules(host, tree, &submodule_repositories).await?,
            )
        };
        complete_scaffold(&mut scaffold, &lock)?;

        let locked_versions = locked_package_versions(&lock);
        let (packages, patches, lockfile) = match channel {
            // A stable project resolves its graph from the registry, so no
            // package detail the certified channels carry applies — but
            // the release's own `Cargo.lock` is still the certified
            // resolution the project and its managed crates seed from:
            // without it a package the release locked but the index no
            // longer offers — a yanked `waterkit-audio` `waterui-ffi`
            // requires (#1240) — cannot resolve at all.
            FrameworkChannel::Stable => (
                BTreeMap::new(),
                load_stable_member_substitutions(host, tree, &root, &lock, repository, &metadata)
                    .await?,
                Some(
                    stable_canonical_lock(
                        host,
                        &lock,
                        lock_bytes,
                        &experimental_packages,
                        repository,
                        &mut source,
                    )
                    .await?,
                ),
            ),
            FrameworkChannel::Dev | FrameworkChannel::Nightly => {
                let patches: PatchSet = root
                    .get("patch")
                    .cloned()
                    .map(toml::Value::try_into)
                    .transpose()?
                    .unwrap_or_default();
                // A path under a submodule belongs to the submodule's
                // repository at the pinned commit, not the superproject's —
                // whose tree holds a gitlink there, not the crate.
                let pins = submodule_pins(submodule_repositories, &submodules);
                let mut patches = rebase_patches_onto_source(patches, repository, revision, &pins);
                patch_framework_members(&mut patches, &lock, repository, revision);
                let packages = resolve_packages(&scaffold, &lock, repository, revision)?;

                let foreign =
                    foreign_locked_packages(host, &lock, &packages, repository, channel).await?;
                let lockfile = merge_foreign_lock(&lock, lock_bytes, foreign, &mut source);
                (packages, patches, Some(lockfile))
            }
        };
        let resolved = Self {
            source,
            minimum_cli_version,
            rust_version,
            metadata,
            scaffold,
            experimental_packages,
            packages,
            patches,
            locked_versions,
        }
        .validated()?;
        super::skill::warm_cache_from_tree_best_effort(host, tree, repository).await;
        Ok((resolved, lockfile))
    }
}

/// `.gitmodules` names each submodule path's repository at the revision; the
/// pin's commit half comes from the tree's gitlinks (`dev`) or the
/// certification (a certified channel). `stable` resolves from the registry
/// and carries neither.
async fn channel_submodule_repositories(
    host: &Host,
    tree: &FrameworkTree,
    channel: FrameworkChannel,
) -> Result<BTreeMap<String, String>> {
    match channel {
        FrameworkChannel::Stable => Ok(BTreeMap::new()),
        FrameworkChannel::Dev | FrameworkChannel::Nightly => {
            match tree.optional_file(host, ".gitmodules").await? {
                Some(bytes) => Ok(parse_gitmodules(std::str::from_utf8(&bytes)?)),
                // Every submodule was extracted; the revision records none.
                None => Ok(BTreeMap::new()),
            }
        }
    }
}

/// Resolve a managed crate's dependency metadata for the feature selection
/// the build was invoked with.
async fn managed_crate_metadata(
    facts: &crate::project_model::facts::Facts,
    root: &std::path::Path,
    features: &[String],
) -> Result<cargo_metadata::Metadata> {
    let mut command = cargo_metadata::MetadataCommand::new();
    command
        .current_dir(root)
        .features(cargo_metadata::CargoOpt::SomeFeatures(features.to_vec()));
    facts.cargo_metadata(&command).await
}

/// Every version the framework's own lock records for a package name —
/// the only record that pins a `[patch]` name, kept as a list so several
/// entries stay a reported ambiguity instead of an arbitrary pick.
fn locked_package_versions(lock: &Lockfile) -> BTreeMap<String, Vec<String>> {
    let mut versions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for package in &lock.packages {
        versions
            .entry(package.name.to_string())
            .or_default()
            .push(package.version.to_string());
    }
    versions
}

/// The framework lock only covers its own workspace; an extracted backend
/// pins its own repository revision whose graph (`winit`, `accesskit_winit`,
/// `redox_syscall`, …) no framework entry names. Fold each pinned
/// repository's own lock packages into the channel's — after the
/// certification checked the framework's bytes — so `Water.lock` seeds and
/// gates the backend graphs a generated project actually resolves
/// (water-rs/cli#197). The `Source`'s recorded lock hash follows the merged
/// bytes.
///
/// The channel lock is one resolution, not a union of locks — the same rule
/// `seed_packages` applies to the project lock. A foreign package drops out
/// only when the framework lock records its name in the same caret family:
/// the framework's entry then wins, and a reference inside a kept package
/// that named the dropped version resolves to the framework's highest
/// entry in that family. A family the framework does not record stays as
/// its own entry beside the framework's others — Cargo holds two majors of
/// one name — and an edge onto it keeps resolving there, so no edge points
/// at a package the merged lock does not carry (#1865).
fn merge_foreign_lock(
    lock: &Lockfile,
    lock_bytes: Vec<u8>,
    foreign: Vec<cargo_lock::Package>,
    source: &mut Source,
) -> Vec<u8> {
    if foreign.is_empty() {
        return lock_bytes;
    }
    let mut framework: BTreeMap<&str, Vec<&cargo_lock::Package>> = BTreeMap::new();
    for package in &lock.packages {
        framework
            .entry(package.name.as_str())
            .or_default()
            .push(package);
    }
    let mut merged = lock.clone();
    for mut package in foreign {
        let dropped = framework.get(package.name.as_str()).is_some_and(|entries| {
            entries
                .iter()
                .any(|entry| same_caret_family(&entry.version, &package.version))
        });
        if dropped {
            continue;
        }
        for dependency in package
            .dependencies
            .iter_mut()
            .chain(package.replace.iter_mut())
        {
            if let Some(entry) = framework
                .get(dependency.name.as_str())
                .and_then(|entries| framework_entry(dependency, entries))
            {
                *dependency = LockedDependency::from(entry);
            }
        }
        merged.packages.push(package);
    }
    merged.packages.sort_by(|left, right| {
        left.name
            .as_str()
            .cmp(right.name.as_str())
            .then(left.version.cmp(&right.version))
    });
    let merged_bytes = merged.to_string().into_bytes();
    if let Source::Dev { lock_sha256, .. } | Source::Nightly { lock_sha256, .. } = source {
        *lock_sha256 = hex::encode(Sha256::digest(&merged_bytes));
    }
    merged_bytes
}

/// The framework entry a foreign dependency edge resolves to once the
/// channel owns the name's caret family: the entry the edge already names
/// when it resolves to the framework's identity, otherwise the highest
/// entry in the edge's caret family — the only entries the foreign
/// manifest's requirement can still satisfy. `None` when the framework
/// records no entry of the family: the edge's target is a foreign package
/// the merge keeps, not a version the channel displaced.
fn framework_entry<'a>(
    dependency: &LockedDependency,
    entries: &'a [&'a cargo_lock::Package],
) -> Option<&'a cargo_lock::Package> {
    entries
        .iter()
        .copied()
        .find(|entry| LockedDependency::from(*entry) == *dependency)
        .or_else(|| {
            entries
                .iter()
                .copied()
                .filter(|entry| same_caret_family(&dependency.version, &entry.version))
                .max_by(|left, right| left.version.cmp(&right.version))
        })
}

/// Whether `candidate` sits in the caret family `base` resolved into — the
/// versions a `^base` requirement ranges over: the same major when nonzero,
/// the same minor for `0.x`, and the exact version for `0.0.x`.
const fn same_caret_family(base: &semver::Version, candidate: &semver::Version) -> bool {
    if base.major != candidate.major {
        return false;
    }
    if base.major > 0 {
        return true;
    }
    base.minor == candidate.minor && (base.minor > 0 || base.patch == candidate.patch)
}

/// The conflict line a split re-exported crate reports: the project's
/// dependency entry as its manifest declares it, the copy it resolved
/// beside the framework's `carried` versions, and the facade re-export
/// the crate answers at.
fn reexported_conflict(
    package: &cargo_metadata::Package,
    target: &cargo_metadata::Package,
    facade_path: &str,
    carried: &BTreeSet<String>,
) -> String {
    let entry = package
        .dependencies
        .iter()
        .find(|dependency| dependency.name == target.name.as_str())
        .map_or_else(
            || target.name.to_string(),
            |dependency| {
                dependency.rename.as_ref().map_or_else(
                    || format!("{} = \"{}\"", dependency.name, dependency.req),
                    |rename| {
                        format!(
                            "{rename} = {{ package = \"{}\", version = \"{}\" }}",
                            dependency.name, dependency.req
                        )
                    },
                )
            },
        );
    format!(
        "`{entry}` in `{}` resolves `{}` {} beside the framework's {} — \
         use the facade's re-export `{facade_path}` or match the framework's \
         `{}` version",
        package.name,
        target.name,
        target.version,
        carried
            .iter()
            .map(|version| format!("`{}` {version}", target.name))
            .collect::<Vec<_>>()
            .join(", "),
        target.name,
    )
}

/// A framework's canonical lock as its source holds it — a local checkout's
/// `Cargo.lock` or a channel's verified `Water.lock` — parsed only by the
/// seed that needs the packages, while its [`Self::digest`] identifies it
/// from the bytes alone.
pub(crate) struct CanonicalLock<'a> {
    framework: &'a ResolvedFramework,
    contents: Vec<u8>,
}

impl CanonicalLock<'_> {
    /// An identity of the lock this canonical lock parses to: the source
    /// it is derived under and the digest of its bytes.
    pub(crate) fn digest(&self) -> String {
        let source = match &self.framework.source {
            Source::Local { .. } => "local".to_owned(),
            Source::Dev {
                repository,
                revision,
                ..
            }
            | Source::Nightly {
                repository,
                revision,
                ..
            } => format!("{repository}@{revision}"),
            Source::Stable { .. } => "stable".to_owned(),
        };
        format!("{source}:{}", hex::encode(Sha256::digest(&self.contents)))
    }

    /// The lock itself. A local checkout contributes only its sourced
    /// entries: a source-less workspace member resolves by path inside the
    /// generated workspace, where a seed entry would name nothing.
    ///
    /// # Errors
    ///
    /// Returns an error when the bytes do not parse as a lock.
    pub(crate) fn lock(&self) -> Result<Lockfile> {
        if matches!(self.framework.source, Source::Local { .. }) {
            let mut lock: Lockfile = std::str::from_utf8(&self.contents)?.parse()?;
            lock.packages.retain(|package| package.source.is_some());
            return Ok(lock);
        }
        self.framework.cargo_lock(&self.contents)
    }
}

/// The running CLI a checkout's `minimum-cli-version` is checked against.
///
/// A checkout fact checks the floor while it resolves, in the order the
/// checkout's files are read, so a checkout that needs a newer CLI says so
/// before anything else about it fails. Every record is the running CLI
/// build's own, so a recorded answer has passed this CLI's check.
struct CliFloor {
    host: Host,
}

impl CliFloor {
    fn of(host: &Host) -> Self {
        Self { host: host.clone() }
    }

    /// The checkout's root manifest at `root`, parsed, once its declared
    /// floor and backend contract admit the running CLI.
    fn checked_manifest(&self, files: &mut dyn InputFiles, root: &Path) -> Result<toml::Value> {
        let manifest: toml::Value = toml::from_slice(&checkout_file(files, root, "Cargo.toml")?)?;
        let metadata = framework_metadata(&manifest)?;
        let checkout_cli = checkout_cli_update();
        validate_framework_metadata(
            &self.host,
            &metadata,
            &format!("the WaterUI checkout at {}", root.display()),
            |_| checkout_cli.clone(),
            &checkout_cli,
            &local_checkout_update_hint(root),
        )?;
        Ok(manifest)
    }
}

/// The bytes of the checkout file `name`, which must exist.
fn checkout_file(files: &mut dyn InputFiles, root: &Path, name: &str) -> Result<Vec<u8>> {
    files
        .read(&root.join(name))?
        .ok_or_else(|| eyre!("the WaterUI checkout at {} has no {name}", root.display()))
}

/// What a local framework checkout's root `Cargo.toml` and `Cargo.lock`
/// say about the framework — the part of a checkout selection derived
/// from those two files alone, recorded so a build replays it instead of
/// parsing the checkout's lock again.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CheckoutFacts {
    minimum_cli_version: Option<cargo_toml::SemVer>,
    rust_version: Option<cargo_toml::SemVer>,
    metadata: toml::Table,
    scaffold: BTreeMap<String, String>,
    locked_versions: BTreeMap<String, Vec<String>>,
}

impl CheckoutFacts {
    /// The facts of the checkout at `root`, read through `files`.
    fn derive(files: &mut dyn InputFiles, root: &Path, cli: &CliFloor) -> Result<Self> {
        let manifest = cli.checked_manifest(files, root)?;
        let metadata = framework_metadata(&manifest)?;
        let minimum_cli_version = minimum_cli_version(&metadata)?;
        let rust_version = manifest_rust_version(&manifest)?;
        let mut scaffold = framework_scaffold(&manifest)?;
        let lock: Lockfile =
            std::str::from_utf8(&checkout_file(files, root, "Cargo.lock")?)?.parse()?;
        complete_scaffold(&mut scaffold, &lock)?;
        Ok(Self {
            minimum_cli_version,
            rust_version,
            metadata,
            scaffold,
            locked_versions: locked_package_versions(&lock),
        })
    }
}

/// A package the workspace of a local checkout declares as a member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CheckoutMember {
    /// The package name its manifest declares.
    pub(crate) name: String,
    /// Its directory relative to the checkout root, or absolute when the
    /// member lies outside it.
    pub(crate) dir: PathBuf,
}

/// The member packages of the checkout at `root`, read from disk; none
/// when nothing is there.
///
/// # Errors
/// Returns an error when the checkout's root manifest cannot be read or
/// parsed, or declares no `[workspace]`.
pub(crate) fn checkout_member_packages(root: &Path) -> Result<Vec<CheckoutMember>> {
    let Some(manifest) = Disk.read(&root.join("Cargo.toml"))? else {
        return Ok(Vec::new());
    };
    workspace_members(&mut Disk, root, &toml::from_slice(&manifest)?)
}

/// The `[patch]` tables that resolve the checkout's own dependency graph.
///
/// A crate rooted outside the checkout at `checkout` declares them: the
/// checkout's root tables plus a path entry for every framework member, each
/// path absolute. Cargo honours `[patch]` only at the root of the workspace it builds, so
/// such a crate otherwise takes every split component the checkout pins to
/// git — `waterkit-*`, `suiteki` — from crates.io instead, a graph the
/// checkout's source was never compiled against.
///
/// # Errors
/// Returns an error when the checkout's root manifest cannot be read or
/// parsed, or declares no `[workspace]`.
pub fn checkout_patch_tables(checkout: &Path) -> Result<PatchSet> {
    let members = checkout_member_packages(checkout)?;
    Ok(crate::templates::local_framework_patches(
        checkout, checkout, &members,
    )?)
}

/// Every package the `[workspace]` of `manifest`, the root manifest at
/// `root`, declares a member: each `members` pattern names the directories
/// whose `Cargo.toml` declares a package, less those an `exclude` pattern
/// names. The patterns are matched as globs — a `components/*` member
/// pattern carries crates no `[patch]` table names.
fn workspace_members(
    files: &mut dyn InputFiles,
    root: &Path,
    manifest: &toml::Value,
) -> Result<Vec<CheckoutMember>> {
    let workspace = manifest
        .get("workspace")
        .and_then(toml::Value::as_table)
        .ok_or_else(|| {
            eyre!(
                "{} declares no [workspace]",
                root.join("Cargo.toml").display()
            )
        })?;
    let base = PathBuf::from(glob::Pattern::escape(&root.to_string_lossy()));
    let manifests = |files: &mut dyn InputFiles, key: &str| {
        workspace
            .get(key)
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
            .flat_map(|pattern| files.glob(&base.join(pattern).join("Cargo.toml")))
            .collect::<Vec<_>>()
    };
    let excluded: BTreeSet<PathBuf> = manifests(files, "exclude").into_iter().collect();
    let mut members = Vec::new();
    for manifest in manifests(files, "members") {
        if excluded.contains(&manifest) {
            continue;
        }
        let Some(bytes) = files.read(&manifest)? else {
            continue;
        };
        let Some(name) = toml::from_slice::<toml::Table>(&bytes)
            .ok()
            .and_then(|table| {
                table
                    .get("package")?
                    .get("name")?
                    .as_str()
                    .map(str::to_owned)
            })
        else {
            continue;
        };
        let dir = manifest.parent().unwrap_or(root);
        members.push(CheckoutMember {
            name,
            dir: dir.strip_prefix(root).unwrap_or(dir).to_path_buf(),
        });
    }
    Ok(members)
}

/// The [`CheckoutFacts`] of the checkout at `root`, as a [`Fact`] whose
/// inputs are the checkout's root `Cargo.toml` and `Cargo.lock`.
struct LocalCheckout {
    root: PathBuf,
    cli: CliFloor,
}

impl Fact for LocalCheckout {
    const KIND: &'static str = "local-checkout";
    type Question = PathBuf;
    type Value = CheckoutFacts;

    fn question(&self) -> PathBuf {
        self.root.clone()
    }

    async fn resolve(&self, scope: &Scope<'_>) -> Result<CheckoutFacts> {
        let (root, cli) = (self.root.clone(), CliFloor::of(&self.cli.host));
        scope
            .derive(move |files| CheckoutFacts::derive(files, &root, &cli))
            .await
    }
}

/// The workspace member packages of the checkout at `root`, as a [`Fact`]
/// whose inputs are the checkout's root `Cargo.toml`, the member patterns'
/// matches and each member's manifest.
struct CheckoutMembers {
    root: PathBuf,
    cli: CliFloor,
}

impl Fact for CheckoutMembers {
    const KIND: &'static str = "checkout-members";
    type Question = PathBuf;
    type Value = Vec<CheckoutMember>;

    fn question(&self) -> PathBuf {
        self.root.clone()
    }

    async fn resolve(&self, scope: &Scope<'_>) -> Result<Vec<CheckoutMember>> {
        let (root, cli) = (self.root.clone(), CliFloor::of(&self.cli.host));
        scope
            .derive(move |files| {
                let manifest = cli.checked_manifest(files, &root)?;
                workspace_members(files, &root, &manifest)
            })
            .await
    }
}

/// The packages the generated crate's `Cargo.lock` seed carries.
///
/// The seed is one resolution, not a union of locks, and precedence is by
/// resolution slot — the `(name, source, compatible range)` Cargo keeps at
/// most one version of, where the range is [`same_caret_family`]'s `^`
/// rule. The pinned framework lock owns every slot it records, the project
/// lock fills the slots the framework does not occupy, and the previous
/// generated lock fills what neither occupies — so a second compatible
/// range of a locked name the managed crate still needs, `syn` 1 beside
/// the project's `syn` 2, keeps its previous pin. Unioning the three keyed
/// on the locked identity let a canonical name enter twice at divergent
/// resolutions — the `wasm-bindgen`/`js-sys` lockstep split of #177 — and
/// no resolution of the generated crate could then satisfy `Water.lock`:
/// the divergent candidate either moved a shared edge off its pin or
/// contradicted the pair a fresh version requires. Slots the canonical
/// lock does not occupy are exempt — the project may carry any version of
/// a package the framework never names.
pub(crate) fn seed_packages(
    canonical: Option<&Lockfile>,
    project: &Lockfile,
    previous: Option<&Lockfile>,
) -> Vec<cargo_lock::Package> {
    let mut packages: Vec<cargo_lock::Package> = canonical
        .into_iter()
        .flat_map(|lock| lock.packages.iter().cloned())
        .collect();
    merge_seed_layer(&mut packages, project, &[]);
    if let Some(previous) = previous {
        merge_seed_layer(&mut packages, previous, &project.patch.unused);
    }
    packages
}

/// Folds `layer` into `packages` without displacing any resolution slot
/// already claimed by an earlier layer.
///
/// When an earlier layer claims a slot at a lower semver-compatible version
/// than `layer` resolved (for example `Water.lock` pins a transitive crate at
/// `1.0.10` while the project resolved `1.0.12` to satisfy a `^1.0.11`
/// requirement), every package in `layer` that transitively depended on that
/// downgraded entry is dropped from the seed. Keeping it locked beside the
/// downgraded pin produces an inconsistent lockfile where Cargo refuses to
/// upgrade the shared dependency; dropping it lets Cargo re-resolve cleanly —
/// preserving the lower canonical pin when compatible and selecting the newer
/// semver-compatible patch when required.
fn merge_seed_layer(
    packages: &mut Vec<cargo_lock::Package>,
    layer: &Lockfile,
    unused_patches: &[LockedDependency],
) {
    let mut invalidated: BTreeSet<LockedDependency> = layer
        .packages
        .iter()
        .filter(|candidate| {
            // Cargo prefers a locked package over an unused patch. A patch
            // used only by the managed crate must follow the project's Git
            // revision even when the package version did not change.
            let stale_patch = unused_patches.iter().any(|patch| {
                matches_seed_dependency(candidate, patch)
                    && patch.source != candidate.source
                    && patch
                        .source
                        .as_ref()
                        .is_some_and(|source| source.is_git() && source.precise().is_some())
            });
            stale_patch
                || packages.iter().any(|taken| {
                    same_seed_slot(taken, candidate) && taken.version < candidate.version
                })
        })
        .map(LockedDependency::from)
        .collect();
    if !invalidated.is_empty() {
        loop {
            let before = invalidated.len();
            for candidate in &layer.packages {
                let id = LockedDependency::from(candidate);
                if invalidated.contains(&id) {
                    continue;
                }
                if candidate
                    .dependencies
                    .iter()
                    .chain(candidate.replace.iter())
                    .any(|dependency| invalidated.contains(dependency))
                {
                    invalidated.insert(id);
                }
            }
            if invalidated.len() == before {
                break;
            }
        }
    }

    for package in &layer.packages {
        if invalidated.contains(&LockedDependency::from(package)) {
            continue;
        }
        if !packages.iter().any(|taken| same_seed_slot(taken, package)) {
            let mut package = package.clone();
            for dependency in package
                .dependencies
                .iter_mut()
                .chain(package.replace.iter_mut())
            {
                if let Some(taken) = packages
                    .iter()
                    .find(|taken| matches_seed_dependency(taken, dependency))
                {
                    *dependency = LockedDependency::from(taken);
                }
            }
            packages.push(package);
        }
    }
}

fn matches_seed_dependency(package: &cargo_lock::Package, dependency: &LockedDependency) -> bool {
    package.name == dependency.name
        && same_source(package.source.as_ref(), dependency.source.as_ref())
        && same_caret_family(&package.version, &dependency.version)
}

/// Whether `taken` fills `candidate`'s resolution slot — the `(name,
/// source, compatible range)` [`seed_packages`] keys precedence on: the
/// same `^` rule [`replaces_locked_package`] applies, so two entries of
/// one slot could never both satisfy a resolution.
fn same_seed_slot(taken: &cargo_lock::Package, candidate: &cargo_lock::Package) -> bool {
    taken.name == candidate.name
        && same_source(taken.source.as_ref(), candidate.source.as_ref())
        && same_caret_family(&taken.version, &candidate.version)
}

/// Whether two `source` fields name the same source the way Cargo's own
/// `SourceId` equality does — URL, kind and registry name — without the
/// `#<commit>` fragment: a `?branch=` dependency's locked commit moves with
/// every push, and treating two commits of the same tracked branch as
/// different slots would seed the stale commit beside the new one.
fn same_source(
    taken: Option<&cargo_lock::SourceId>,
    candidate: Option<&cargo_lock::SourceId>,
) -> bool {
    taken.map(|source| source.with_precise(None))
        == candidate.map(|source| source.with_precise(None))
}

/// `dev` has no certification; the repository tree's own gitlinks record which
/// submodule revisions the revision was built against — every submodule
/// `.gitmodules` names.
async fn dev_submodules(
    host: &Host,
    tree: &FrameworkTree,
    submodule_repositories: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut submodules = BTreeMap::new();
    // The `.gitmodules` entries (`kit`, `utils/nami`, …) pin no scaffold
    // fact, but a `[patch]` path under one rebases onto the submodule's
    // repository at the gitlink's commit — the same record the
    // certification supplies for `nightly`.
    for path in submodule_repositories.keys() {
        if let Some(commit) = tree.submodule_pin(host, path).await? {
            submodules.insert(path.clone(), commit);
        }
    }
    Ok(submodules)
}

/// Marry each `.gitmodules` path's repository URL to its recorded commit, the
/// pin a `[patch]` path under it rebases onto.
fn submodule_pins(
    repositories: BTreeMap<String, String>,
    submodules: &BTreeMap<String, String>,
) -> BTreeMap<String, SubmodulePin> {
    repositories
        .into_iter()
        .filter_map(|(path, url)| {
            submodules.get(&path).map(|commit| {
                (
                    path,
                    SubmodulePin {
                        repository: canonical_git_url(&url).to_owned(),
                        commit: commit.clone(),
                    },
                )
            })
        })
        .collect()
}

/// The persisted source a certification proves, checked against the tree it
/// names: the certified scaffold table, metadata, CLI floor and lock hash must
/// all agree with the fetched framework manifest before the release pin is
/// trusted.
fn certified_source(
    certification: &Certification,
    repository: &str,
    revision: &str,
    metadata: &toml::Table,
    scaffold: &BTreeMap<String, String>,
    experimental_packages: &BTreeMap<String, ExperimentalPackage>,
    lock_sha256: &str,
) -> Result<Source> {
    let channel = certification.channel;
    if certification.metadata != *metadata {
        bail!("{channel} framework metadata does not match its certification");
    }
    for (key, value) in scaffold {
        if certification.scaffold.get(key) != Some(value) {
            bail!("{channel} certification scaffold `{key}` does not match the framework manifest");
        }
    }
    // The withheld set must agree too: a stable manifest may neither drop a
    // git-pinned package silently nor leave it in `scaffold` while also
    // recording it as experimental.
    if certification.experimental_packages != *experimental_packages {
        bail!("{channel} certification experimental packages do not match the framework manifest");
    }
    for name in experimental_packages.keys() {
        if certification
            .scaffold
            .contains_key(&format!("{name}-version"))
        {
            bail!("{channel} certification scaffold `{name}-version` names a withheld package");
        }
    }
    let expected = certification
        .lockfiles
        .get("Cargo.lock")
        .ok_or_else(|| eyre!("{channel} certification has no dependency lock"))?;
    if lock_sha256 != *expected {
        bail!("{channel} dependency lock does not match its certification");
    }
    let release = FrameworkRelease {
        repository: repository.to_owned(),
        revision: revision.to_owned(),
        tag: certification.tag.clone(),
    };
    Ok(match certification.channel {
        FrameworkChannel::Stable => Source::Stable {
            release: Some(release),
            // The canonical lock's checksum is recorded once the foreign
            // locks merge below — the certification proves the release's
            // own `Cargo.lock` bytes, and `lock_sha256` names what the
            // merge emits.
            lock_sha256: None,
        },
        FrameworkChannel::Nightly => Source::Nightly {
            repository: repository.to_owned(),
            revision: revision.to_owned(),
            tag: certification.tag.clone(),
            lock_sha256: lock_sha256.to_owned(),
        },
        FrameworkChannel::Dev => unreachable!("verify_certification rejects a dev manifest"),
    })
}

/// The workspace crates a scaffolded project pins; each `{name}-version`
/// scaffold entry comes from the framework's own lockfile at the selected
/// revision.
/// A crate the framework workspace carries in-tree — never a scaffold
/// package with a requirement of its own. The manifest declares it through a
/// `{path_key}` `[package.metadata.waterui]` entry naming its directory, and
/// every channel resolves it as a member of the selected framework source:
/// `dev`/`nightly`/`stable` pin the framework repository at the selected
/// revision, a `waterui_path` checkout supplies it by path at the canonical
/// `subdirectory` slot.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameworkMember {
    /// The `[package.metadata.waterui]` key declaring the member's directory
    /// inside the framework tree.
    pub(crate) path_key: &'static str,
    /// The crate the member carries.
    pub(crate) package: &'static str,
    /// The member's canonical directory inside the checkout — the slot a
    /// `waterui_path` checkout supplies.
    pub(crate) subdirectory: &'static str,
}

/// The objc2 Rust backend, `waterui-apple` at `backends/apple`.
pub(crate) const APPLE_BACKEND: FrameworkMember = FrameworkMember {
    path_key: "apple-backend-path",
    package: "waterui-apple",
    subdirectory: "backends/apple",
};

/// The self-drawn Hydrolysis backend, `hydrolysis` at `backends/hydrolysis`
/// (#1635).
pub(crate) const HYDROLYSIS: FrameworkMember = FrameworkMember {
    path_key: "hydrolysis-path",
    package: "hydrolysis",
    subdirectory: "backends/hydrolysis",
};

/// Every crate resolved through a `{name}-path` member declaration.
pub(crate) const FRAMEWORK_MEMBERS: &[FrameworkMember] = &[APPLE_BACKEND, HYDROLYSIS];

const FRAMEWORK_PACKAGES: &[&str] = &[
    "waterui",
    "waterui-core",
    "waterui-dylib",
    "waterui-testing",
    "waterui-locale",
    "waterui-browser-cef",
    "waterui-preview-protocol",
    "waterui-mcp",
];

/// The repository the CLI's pinned `waterui-*` dependencies resolve from —
/// where certified manifests, releases, and `dev` revisions live. `build.rs`
/// bakes it in from the git source in `Cargo.toml` so the pin is declared
/// exactly once.
pub(crate) fn framework_repository() -> &'static str {
    env!("WATERUI_FRAMEWORK_REPOSITORY").trim_end_matches(".git")
}

/// A repository's `owner/name` slug, from its GitHub URL.
fn repository_slug(repository: &str) -> Result<&str> {
    repository
        .strip_prefix("https://github.com/")
        .ok_or_else(|| eyre!("{repository} must identify its GitHub source"))
}

/// The framework's own metadata table — `[package.metadata.waterui]` of the
/// manifest at the selected revision — carried verbatim into every published
/// `framework.json` and every persisted selection.
fn framework_metadata(manifest: &toml::Value) -> Result<toml::Table> {
    manifest
        .get("package")
        .and_then(|package| package.get("metadata"))
        .and_then(|metadata| metadata.get("waterui"))
        .map_or_else(
            || Ok(toml::Table::new()),
            |metadata| {
                metadata
                    .clone()
                    .try_into()
                    .wrap_err("invalid package.metadata.waterui metadata")
            },
        )
}

/// The scaffold facts the framework manifest itself declares: each
/// `scaffold-packages` entry's requirement — its `scaffold-pins` entry, else
/// its `[workspace.dependencies]` one —
/// `{name}-version`, plus `{name}-git` and `{name}-rev` when the requirement
/// pins a repository — and every backend coordinate — `{name}-backend-url`,
/// plus the `{name}-backend-version` of a backend pinned by release or the
/// `{name}-backend-revision` of one pinned by commit, rather than by
/// gitlink — and every in-tree member declaration — `{name}-path`, the
/// crate directory a `{name}-backend-path` names for the native backends —
/// and the `{name}-host-subdirectory` of the Android host the framework
/// tree itself carries — from `[package.metadata.waterui]`.
///
/// `framework_manifest.py` emits exactly this table into every `framework.json`
/// it publishes; both must produce the same table for the same tree.
fn framework_scaffold(manifest: &toml::Value) -> Result<BTreeMap<String, String>> {
    let metadata = framework_metadata(manifest)?;
    let workspace = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(toml::Value::as_table)
        .ok_or_else(|| eyre!("framework manifest has no [workspace.dependencies]"))?;
    let pins = metadata
        .get("scaffold-pins")
        .and_then(toml::Value::as_table);
    let packages = metadata
        .get("scaffold-packages")
        .and_then(toml::Value::as_array)
        .ok_or_else(|| {
            eyre!("framework manifest has no package.metadata.waterui.scaffold-packages")
        })?;
    let mut scaffold = BTreeMap::new();
    for package in packages {
        let name = package.as_str().ok_or_else(|| {
            eyre!("package.metadata.waterui.scaffold-packages entries must be crate names")
        })?;
        // A package no member links is declared only as a pin.
        let dependency = pins
            .and_then(|pins| pins.get(name))
            .or_else(|| workspace.get(name))
            .ok_or_else(|| {
                eyre!(
                    "scaffold package {name} has no scaffold-pins or [workspace.dependencies] \
                     requirement"
                )
            })?;
        let requirement = dependency
            .as_str()
            .or_else(|| dependency.get("version").and_then(toml::Value::as_str))
            .ok_or_else(|| {
                eyre!("the requirement of scaffold package {name} declares no version")
            })?;
        scaffold.insert(format!("{name}-version"), requirement.to_owned());
        // A scaffold package pinned from git keeps that source: a bare
        // `{name}-version` cannot express the commit the framework builds
        // against, and the registry may not carry it at all.
        if let Some(git) = dependency.get("git").and_then(toml::Value::as_str) {
            let revision = dependency
                .get("rev")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| eyre!("{name} must pin an immutable Git revision"))?;
            validate_revision(revision).wrap_err_with(|| format!("{name} rev"))?;
            scaffold.insert(format!("{name}-git"), git.to_owned());
            scaffold.insert(format!("{name}-rev"), revision.to_owned());
        }
    }
    for (key, value) in &metadata {
        if !(key.ends_with("-backend-url")
            || key.ends_with("-backend-version")
            || key.ends_with("-backend-revision")
            || key.ends_with("-path")
            || key.ends_with("-host-subdirectory"))
        {
            continue;
        }
        let value = value
            .as_str()
            .ok_or_else(|| eyre!("package.metadata.waterui.{key} must be a string"))?;
        if key.ends_with("-backend-revision") {
            validate_revision(value).wrap_err_with(|| format!("package.metadata.waterui.{key}"))?;
        }
        if key.ends_with("-host-subdirectory") || key.ends_with("-path") {
            validate_host_subdirectory(value)
                .wrap_err_with(|| format!("package.metadata.waterui.{key}"))?;
        }
        scaffold.insert(key.clone(), value.to_owned());
    }
    Ok(scaffold)
}

/// Move every git-pinned scaffold package out of `scaffold` — the split
/// `channel_scaffold` in `framework_manifest.py` makes for `stable`: a
/// package the framework pins to a git revision is not one the channel
/// distributes, so its `{name}-*` entries leave the scaffold table and the pin
/// is recorded by name instead.
fn split_experimental_packages(
    scaffold: &mut BTreeMap<String, String>,
) -> BTreeMap<String, ExperimentalPackage> {
    let mut experimental = BTreeMap::new();
    // `-git` is the marker: a `{name}-git` scaffold entry is a git pin the
    // stable channel withholds; its `-rev`/`-version` siblings are lifted out in
    // the second pass.
    for (key, value) in std::mem::take(scaffold) {
        if let Some(name) = key.strip_suffix("-git") {
            experimental.insert(
                name.to_owned(),
                ExperimentalPackage {
                    version: String::new(),
                    git: value,
                    rev: String::new(),
                },
            );
        } else {
            scaffold.insert(key, value);
        }
    }
    for (name, package) in &mut experimental {
        package.rev = scaffold
            .remove(&format!("{name}-rev"))
            .expect("a `-git` scaffold entry carries `-rev`");
        package.version = scaffold
            .remove(&format!("{name}-version"))
            .expect("a `-git` scaffold entry carries `-version`");
    }
    experimental
}

/// The Rust floor a root manifest declares — `[workspace.package].rust-version`,
/// or `[package].rust-version` when the manifest is a plain package. Shared by
/// framework resolution (the framework's own manifest at the selected
/// revision) and the doctor (the project's and a local checkout's manifests).
pub(crate) fn manifest_rust_version(manifest: &toml::Value) -> Result<Option<cargo_toml::SemVer>> {
    let declared = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("package"))
        .and_then(|package| package.get("rust-version"))
        .or_else(|| {
            manifest
                .get("package")
                .and_then(|package| package.get("rust-version"))
        });
    declared
        .map(|value| {
            let text = value
                .as_str()
                .ok_or_else(|| eyre!("rust-version must be a string"))?;
            crate::utils::parse_semver_version(text).wrap_err("invalid rust-version")
        })
        .transpose()
}

/// The backend-crate contract generated by this CLI's templates.
///
/// `[package.metadata.waterui].backend-contract` declares the integer contract
/// a framework revision builds against. Raise both in the same commit when a
/// change to generated backend crates breaks older framework revisions.
pub(crate) const BACKEND_CONTRACT: u64 = 2;

/// The backend contract a `package.metadata.waterui` metadata table declares.
///
/// A framework without `backend-contract` predates the declaration and is
/// older than every contract (`0`).
fn backend_contract(metadata: &toml::Table) -> Result<u64> {
    let Some(value) = metadata.get("backend-contract") else {
        return Ok(0);
    };
    value
        .as_integer()
        .and_then(|contract| u64::try_from(contract).ok())
        .ok_or_else(|| eyre!("invalid package.metadata.waterui.backend-contract"))
}

/// The CLI floor a `package.metadata.waterui` metadata table declares —
/// read the same way from a checked-out root manifest and from a
/// certification's `metadata` table.
fn minimum_cli_version(metadata: &toml::Table) -> Result<Option<cargo_toml::SemVer>> {
    metadata
        .get("minimum-cli-version")
        .cloned()
        .map(toml::Value::try_into)
        .transpose()
        .wrap_err("invalid package.metadata.waterui.minimum-cli-version")
}

/// The CLI update hint for a framework that is not a registry release — a
/// local checkout or a git-pinned `dev`/`nightly` source pairs with the
/// development line of this repository.
fn checkout_cli_update() -> String {
    format!(
        "cargo install {} --git {} --locked",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_REPOSITORY")
    )
}

fn registry_cli_update(minimum: &cargo_toml::SemVer) -> String {
    format!(
        "cargo install {} --version '>={minimum}' --locked",
        env!("CARGO_PKG_NAME")
    )
}

fn latest_registry_cli_update() -> String {
    format!("cargo install {} --locked", env!("CARGO_PKG_NAME"))
}

fn framework_update_hint_for_channel(channel: FrameworkChannel) -> String {
    match channel {
        FrameworkChannel::Dev => "Update the framework: `water channel dev`.".to_owned(),
        FrameworkChannel::Nightly => "Update the framework: `water channel nightly`.".to_owned(),
        FrameworkChannel::Stable => {
            "Update the framework: `water channel stable` (or switch with `water channel dev`)."
                .to_owned()
        }
    }
}

fn local_checkout_update_hint(root: &Path) -> String {
    format!(
        "Update the local framework checkout at {} (or switch with `water channel dev`).",
        root.display()
    )
}

fn validate_backend_contract_version(
    host: &Host,
    contract: u64,
    cli_update: &str,
    framework_update: &str,
) -> Result<()> {
    match contract.cmp(&BACKEND_CONTRACT) {
        Ordering::Equal => Ok(()),
        Ordering::Less => {
            let declared = if contract == 0 {
                "none (older than contract 1)".to_owned()
            } else {
                contract.to_string()
            };
            bail!(
                "This WaterUI framework declares backend-contract {declared}, which is older than the backend templates waterui-cli {} generates (backend-contract {BACKEND_CONTRACT}).\n{framework_update}",
                env!("CARGO_PKG_VERSION"),
            );
        }
        Ordering::Greater => {
            let update = cli_update_command(host, cli_update);
            bail!(
                "This WaterUI framework declares backend-contract {contract}, which is newer than the backend templates waterui-cli {} generates (backend-contract {BACKEND_CONTRACT}).\nUpdate the CLI: {update}\nThen verify the installed version with `water --version`.",
                env!("CARGO_PKG_VERSION"),
            );
        }
    }
}

fn validate_framework_metadata(
    host: &Host,
    metadata: &toml::Table,
    origin: &str,
    cli_update_for_minimum: impl FnOnce(&cargo_toml::SemVer) -> String,
    cli_update_for_contract: &str,
    framework_update: &str,
) -> Result<()> {
    if let Some(minimum) = minimum_cli_version(metadata)? {
        validate_installed_cli(host, &minimum, &cli_update_for_minimum(&minimum))?;
    }
    require_framework_members(metadata, origin)?;
    let contract = backend_contract(metadata)?;
    validate_backend_contract_version(host, contract, cli_update_for_contract, framework_update)
}

fn validate_channel_metadata(
    host: &Host,
    channel: FrameworkChannel,
    origin: &str,
    metadata: &toml::Table,
) -> Result<()> {
    let cli_update_for_contract = match channel {
        FrameworkChannel::Stable => latest_registry_cli_update(),
        FrameworkChannel::Dev | FrameworkChannel::Nightly => checkout_cli_update(),
    };
    validate_framework_metadata(
        host,
        metadata,
        origin,
        |minimum| match channel {
            FrameworkChannel::Stable => registry_cli_update(minimum),
            FrameworkChannel::Dev | FrameworkChannel::Nightly => checkout_cli_update(),
        },
        &cli_update_for_contract,
        &framework_update_hint_for_channel(channel),
    )
}

fn validate_installed_cli(
    host: &crate::toolchain::Host,
    minimum: &cargo_toml::SemVer,
    update: &str,
) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION")
        .parse()
        .expect("CLI package version is valid");
    validate_cli_version(host, minimum, &current, update)
}

fn validate_cli_version(
    host: &crate::toolchain::Host,
    minimum: &cargo_toml::SemVer,
    current: &cargo_toml::SemVer,
    update: &str,
) -> Result<()> {
    if current.cmp_precedence(minimum).is_lt() {
        // The fallback command is what a registry or git source already
        // selected; the detected install source may replace it with `water
        // update` or `brew upgrade water`.
        let update = crate::self_update::cli_update_command(host, update);
        bail!(
            "This WaterUI framework requires waterui-cli >= {minimum}, but the running CLI is {current}.\nUpdate the CLI: {update}\nThen verify the installed version with `water --version`."
        );
    }
    Ok(())
}

/// The first `waterui-cli` version that scaffolds the Apple and Hydrolysis
/// backends as members of the framework tree ([`FRAMEWORK_MEMBERS`]). It is
/// the CLI half of the contract whose framework half is a `{name}-path`
/// declaration for each member: a framework published before the members
/// moved in declares none, pins its backends as separate repositories —
/// the Swift `apple-backend` package, a registry `hydrolysis` — and is
/// scaffolded by the CLI line before this version.
const FRAMEWORK_MEMBERS_CLI_VERSION: &str = "0.4.4";

/// Hold a framework to the tree layout this CLI scaffolds: every
/// [`FRAMEWORK_MEMBERS`] crate declared under its `path_key`. The templates
/// generate code against those members, so a framework without them cannot
/// produce a project on any backend; it is rejected before anything resolves
/// or is written, naming the framework, the keys it lacks and the two ways
/// forward — a framework revision that carries the members, or the CLI line
/// that scaffolds this one.
fn require_framework_members(metadata: &toml::Table, origin: &str) -> Result<()> {
    let missing: Vec<String> = FRAMEWORK_MEMBERS
        .iter()
        .filter(|member| {
            metadata
                .get(member.path_key)
                .and_then(toml::Value::as_str)
                .is_none()
        })
        .map(|member| format!("`{}`", member.path_key))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    // The CLI line that scaffolds the framework starts at the floor the
    // framework itself declares and ends where the members became required.
    let floor =
        minimum_cli_version(metadata)?.map_or_else(String::new, |minimum| format!(">={minimum}, "));
    let install = format!(
        "cargo install {} --version '{floor}<{FRAMEWORK_MEMBERS_CLI_VERSION}' --locked",
        env!("CARGO_PKG_NAME")
    );
    bail!(
        "{origin} declares no {}: its backends are not members of the framework tree, and \
         waterui-cli {} scaffolds only a framework that carries them.\n\
         Select a framework revision that does — `water create <name> --channel dev` for a new \
         project, `water channel dev` in an existing one — or scaffold this framework with the \
         CLI line it was published for: {install}",
        missing.join(", "),
        env!("CARGO_PKG_VERSION"),
    );
}

/// The workspace member packages of the local checkout at `root`, once
/// the running CLI is held to the checkout's floor.
///
/// # Errors
/// Returns an error when the checkout cannot be read, declares no
/// `[workspace]` or requires a newer CLI.
pub(crate) async fn local_checkout_members(
    facts: &Facts,
    root: &Path,
) -> Result<Vec<CheckoutMember>> {
    let members = facts
        .answer(&CheckoutMembers {
            root: root.to_path_buf(),
            cli: CliFloor::of(facts.host()),
        })
        .await?;
    Ok(members.as_ref().clone())
}

pub(crate) fn validate_resolved_cli(
    host: &crate::toolchain::Host,
    metadata: &cargo_metadata::Metadata,
    framework: Option<&ResolvedFramework>,
) -> Result<()> {
    use serde_json::Value;

    for package in metadata
        .packages
        .iter()
        .filter(|package| package.name.as_str() == "waterui")
    {
        let source = package
            .source
            .as_ref()
            .map(|source| source.repr.parse::<cargo_lock::SourceId>())
            .transpose()?;
        let waterui_metadata = package.metadata.get("waterui");
        if let Some(value) = waterui_metadata.and_then(|meta| meta.get("minimum-cli-version")) {
            let minimum: cargo_toml::SemVer = serde_json::from_value(value.clone())
                .wrap_err("invalid package.metadata.waterui.minimum-cli-version")?;
            let update = match &source {
                Some(source) if !source.is_git() => registry_cli_update(&minimum),
                Some(_) | None => checkout_cli_update(),
            };
            validate_installed_cli(host, &minimum, &update)?;
        }
        let contract = match waterui_metadata.and_then(|meta| meta.get("backend-contract")) {
            None | Some(Value::Null) => 0,
            Some(value) => value
                .as_u64()
                .ok_or_else(|| eyre!("invalid package.metadata.waterui.backend-contract"))?,
        };
        let cli_update = match &source {
            Some(source) if !source.is_git() => latest_registry_cli_update(),
            Some(_) | None => checkout_cli_update(),
        };
        let framework_update = framework.map_or_else(
            || match &source {
                Some(source) if !source.is_git() => {
                    framework_update_hint_for_channel(FrameworkChannel::Stable)
                }
                Some(_) => framework_update_hint_for_channel(FrameworkChannel::Dev),
                None => "Update the local framework checkout (or switch with `water channel dev`)."
                    .to_owned(),
            },
            ResolvedFramework::framework_update_hint,
        );
        validate_backend_contract_version(host, contract, &cli_update, &framework_update)?;
    }
    Ok(())
}

fn resolve_packages(
    scaffold: &BTreeMap<String, String>,
    lock: &Lockfile,
    repository: &str,
    revision: &str,
) -> Result<BTreeMap<String, DependencyDetail>> {
    let mut packages = BTreeMap::new();
    for (key, version) in scaffold {
        let Some(name) = key.strip_suffix("-version") else {
            continue;
        };
        // A `{name}-backend-version` entry pins a backend repository's release
        // tag, not a crate — there is no package to resolve for it.
        if name.ends_with("-backend") {
            continue;
        }
        // The scaffold value is a requirement, not the resolved version: a
        // declaration that names an older but still-satisfied version
        // (`"0.2.0"` where the lock carries 0.2.1) must still find the lock
        // candidate and inherit its source. String equality would take the
        // lock-absent arm and pin `=<requirement>` — a release the framework
        // never certified. `sanctioned_source` matches the same way.
        let requirement: cargo_toml::VersionReq = version.parse().wrap_err_with(|| {
            eyre!(
                "framework scaffold requirement {name} = {version:?} is not a version requirement"
            )
        })?;
        let candidates: Vec<_> = lock
            .packages
            .iter()
            .filter(|package| {
                package.name.as_str() == name && requirement.matches(&package.version)
            })
            .collect();
        // A scaffold package the workspace pins from git resolves from that
        // pin on every channel: an extracted crate never enters the framework
        // lock, and for one built in-tree the lock only witnesses that the
        // framework resolves the same commit.
        if let Some(git) = scaffold.get(&format!("{name}-git")) {
            let pinned = scaffold.get(&format!("{name}-rev")).ok_or_else(|| {
                eyre!("framework scaffold declares {name}-git without {name}-rev")
            })?;
            match candidates.as_slice() {
                [] => {}
                [package] => assert_declared_git_source(name, package, git, pinned)?,
                _ => bail!("framework lock has multiple sources for {name} {version}"),
            }
            packages.insert(
                name.to_owned(),
                DependencyDetail {
                    version: Some(version.parse()?),
                    git: Some(git.clone()),
                    rev: Some(pinned.clone()),
                    ..Default::default()
                },
            );
            continue;
        }
        let package = match candidates.as_slice() {
            [package] => *package,
            // An extracted crate the framework does not build never enters
            // its lock, so the scaffold's declared registry version is the
            // resolution — the same `=<version>` the registry-source arm
            // below produces for a crate the framework still carries. (A
            // declared git pin took the branch above.)
            [] => {
                packages.insert(
                    name.to_owned(),
                    DependencyDetail {
                        version: Some(format!("={version}").parse()?),
                        ..Default::default()
                    },
                );
                continue;
            }
            _ => bail!("framework lock has multiple sources for {name} {version}"),
        };
        let mut dependency = DependencyDetail::default();
        match &package.source {
            None => {
                dependency.git = Some(repository.to_owned());
                dependency.rev = Some(revision.to_owned());
            }
            Some(source) if source.is_default_registry() => {
                dependency.version = Some(format!("={version}").parse()?);
            }
            Some(source) if source.is_git() => {
                // Whatever form the framework's pin takes — a `rev`, a
                // `branch` a `[patch]` follows upstream, a `tag`, or the
                // repository's head — the lock records the commit it
                // resolved to, and that precise commit is the resolution the
                // channel certifies. Dev later emits the ecosystem branch in
                // generated manifests; nightly emits this exact `rev`.
                let Some(revision) = source.precise() else {
                    bail!("framework package {name}'s git source records no resolved commit");
                };
                validate_revision(revision)?;
                dependency.git = Some(source.url().to_string());
                dependency.rev = Some(revision.to_owned());
            }
            Some(source) => bail!("unsupported framework package source for {name}: {source}"),
        }
        packages.insert(name.to_owned(), dependency);
    }
    Ok(packages)
}

/// Assert `package`'s lock source is the git repository a declared
/// `{name}-git`/`{name}-rev` scaffold pair names — the witness that the
/// framework builds the same commit a scaffolded project receives.
fn assert_declared_git_source(
    name: &str,
    package: &cargo_lock::Package,
    git: &str,
    revision: &str,
) -> Result<()> {
    let Some(source) = &package.source else {
        bail!("framework package {name} is a workspace member, not the declared {git}");
    };
    let declared = cargo_lock::package::GitReference::Rev(revision.to_owned());
    if !(source.is_git()
        && source.git_reference() == Some(&declared)
        && source.precise() == Some(revision)
        && canonical_git_url(source.url().as_str()) == canonical_git_url(git))
    {
        bail!("framework package {name} resolves {source}, not the declared {git}@{revision}");
    }
    Ok(())
}

/// Fill in what the framework manifest cannot carry itself: every framework
/// package's version from the framework's own lock.
fn complete_scaffold(scaffold: &mut BTreeMap<String, String>, lock: &Lockfile) -> Result<()> {
    for &name in FRAMEWORK_PACKAGES {
        let candidates: Vec<_> = lock
            .packages
            .iter()
            .filter(|package| package.name.as_str() == name)
            .collect();
        let version = match candidates.as_slice() {
            [package] => package.version.to_string(),
            [] => bail!("framework lock has no package named {name}"),
            _ => bail!("framework lock has multiple packages named {name}"),
        };
        scaffold.insert(format!("{name}-version"), version);
    }
    Ok(())
}

/// The `path → url` pairs `.gitmodules` records — git-config syntax rather
/// than TOML (values go unquoted), so a line scan keyed on `[submodule]`
/// sections.
fn parse_gitmodules(contents: &str) -> BTreeMap<String, String> {
    let mut submodules = BTreeMap::new();
    let mut submodule = false;
    let mut path = None::<String>;
    let mut url = None::<String>;
    for line in contents.lines().map(str::trim) {
        if line.starts_with('[') {
            if submodule && let (Some(path), Some(url)) = (path.take(), url.take()) {
                submodules.insert(path, url);
            }
            submodule = line.starts_with("[submodule");
            continue;
        }
        if !submodule {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            match key.trim() {
                "path" => path = Some(value.trim().trim_matches('"').to_owned()),
                "url" => url = Some(value.trim().trim_matches('"').to_owned()),
                _ => {}
            }
        }
    }
    if submodule && let (Some(path), Some(url)) = (path, url) {
        submodules.insert(path, url);
    }
    submodules
}

fn validate_revision(revision: &str) -> Result<()> {
    if revision.len() != 40 || !revision.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("framework revision must be a full Git commit hash");
    }
    Ok(())
}

/// Where the Hydrolysis Android host resolves from for a resolved
/// framework: the framework tree itself. The host lives in the framework
/// repository — `hydrolysis-android-host-subdirectory` names the Gradle
/// composite root inside it — so a generated project builds the host from
/// the exact revision it builds the `hydrolysis` crate from (#1428, #1635):
/// there is no second repository to pin.
#[derive(Debug, Clone, Copy)]
pub(crate) enum HydrolysisAndroidHost<'a> {
    /// A channel framework: the framework repository at the selected
    /// revision — `stable` answers the certified release's provenance.
    Git {
        /// Git URL the framework checkout is fetched from.
        url: &'a str,
        /// Full commit hash the checkout pins.
        revision: &'a str,
    },
    /// A `waterui_path` checkout: the local framework tree the host lives
    /// inside — no clone exists for a filesystem source.
    Local {
        /// Root of the framework checkout.
        root: &'a Path,
    },
}

/// A `{name}-host-subdirectory` names the Gradle root inside the host
/// checkout the generated project `includeBuild`s — a plain relative path,
/// never absolute and never escaping the checkout.
fn validate_host_subdirectory(subdirectory: &str) -> Result<()> {
    let path = Path::new(subdirectory);
    if subdirectory.is_empty()
        || path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        bail!("host subdirectory must be a relative path inside the checkout");
    }
    Ok(())
}

async fn fetch(host: &Host, url: &str) -> Result<Vec<u8>> {
    fetch_optional(host, url)
        .await?
        .ok_or_else(|| eyre!("framework resolution returned HTTP 404 from {url}"))
}

/// [`fetch`] that answers `None` when the resource does not exist.
async fn fetch_optional(host: &Host, url: &str) -> Result<Option<Vec<u8>>> {
    let token = github_api_token(host, url).map(|token| format!("Bearer {token}"));
    let mut headers = vec![("User-Agent", env!("CARGO_PKG_NAME"))];
    if let Some(token) = &token {
        headers.push(("Authorization", token));
    }
    let response = match host.http_get(url, &headers).await {
        Ok(response) => response,
        Err(zenwave::Error::Http { response, .. }) => response.response,
        Err(error) => return Err(error.into()),
    };
    let status = response.status();
    if matches!(
        status,
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) && response
        .headers()
        .get("x-ratelimit-remaining")
        .is_some_and(|value| value == "0")
    {
        let header = |name| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
        };
        let limit = header("x-ratelimit-limit").unwrap_or("unknown");
        let resource = header("x-ratelimit-resource").unwrap_or("core");
        let reset = header("x-ratelimit-reset")
            .and_then(|value| value.parse().ok())
            .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
            .map_or_else(
                || "unknown (missing or invalid x-ratelimit-reset)".to_owned(),
                |time| time.to_string(),
            );
        bail!(
            "GitHub REST API {resource} rate limit exhausted (0/{limit} requests remaining); \
             resets at {reset}; set WATERUI_GITHUB_TOKEN to a GitHub token and retry ({url})"
        );
    }
    if status == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        bail!("framework resolution returned HTTP {status} from {url}");
    }
    Ok(Some(response.into_body().into_bytes().await?.to_vec()))
}

/// The token a GitHub REST request carries: `WATERUI_GITHUB_TOKEN`, else the
/// `GITHUB_TOKEN` every Actions job holds. Unauthenticated requests share
/// sixty an hour across every machine behind one address — CI runners and
/// cloud VMs first of all — and the same token `water update` sends. Only
/// `api.github.com` sees it; release downloads and raw file reads are not
/// metered and must not receive a credential.
fn github_api_token(host: &Host, url: &str) -> Option<String> {
    if !url.starts_with("https://api.github.com/") {
        return None;
    }
    ["WATERUI_GITHUB_TOKEN", "GITHUB_TOKEN"]
        .into_iter()
        .filter_map(|name| {
            host.env(name)
                .map(|value| value.to_string_lossy().into_owned())
        })
        .find(|token| !token.trim().is_empty())
}

#[cfg(test)]
pub(crate) mod test_fixtures {
    use super::*;

    /// A stable-channel resolution carrying every scaffold fact the templates
    /// may read — the shape `resolve` produces, built in place because the
    /// real resolution lives on the network. `stable` withholds the git-pinned
    /// scaffold packages under `experimental-packages`, the split a published
    /// `framework.json` makes for the channel.
    pub fn stable_framework() -> ResolvedFramework {
        let revision = |seed: char| seed.to_string().repeat(40);
        let scaffold = FRAMEWORK_PACKAGES
            .iter()
            .map(|name| (format!("{name}-version"), "0.4.1".to_owned()))
            .chain([
                ("hydrolysis-m3-version".to_owned(), "0.2.0".to_owned()),
                ("apple-backend-path".to_owned(), "backends/apple".to_owned()),
                (
                    "hydrolysis-path".to_owned(),
                    "backends/hydrolysis".to_owned(),
                ),
                (
                    "hydrolysis-android-host-subdirectory".to_owned(),
                    "backends/hydrolysis/android".to_owned(),
                ),
            ])
            .collect();
        ResolvedFramework {
            source: Source::Stable {
                release: Some(FrameworkRelease {
                    repository: framework_repository().to_owned(),
                    revision: revision('a'),
                    tag: "v0.4.1".to_owned(),
                }),
                lock_sha256: None,
            },
            minimum_cli_version: None,
            rust_version: None,
            metadata: toml::toml! {
                backend-contract = 2
                apple-deployment-targets = { macos = "26.0", ios = "26.0", tvos = "26.0", watchos = "26.0", visionos = "2.5" }
                web-frontend-apple-deployment-targets = { macos = "27.0", ios = "27.0", tvos = "27.0", watchos = "27.0", visionos = "27.0" }
                android-min-api-level = 33
                android-gradle-version = "9.7.1"
                apple-backend-path = "backends/apple"
                hydrolysis-path = "backends/hydrolysis"
            },
            scaffold,
            experimental_packages: experimental_scaffold_packages(),
            packages: BTreeMap::new(),
            patches: PatchSet::default(),
            locked_versions: fixture_locked_versions(),
        }
    }

    /// The version map a resolution derives from the fixture lock —
    /// `test_lock`'s packages plus the `*-path` members the checkout fixture
    /// carries in-tree.
    fn fixture_locked_versions() -> BTreeMap<String, Vec<String>> {
        FRAMEWORK_PACKAGES
            .iter()
            .map(|name| ((*name).to_owned(), vec!["0.4.1".to_owned()]))
            .chain([
                ("hydrolysis".to_owned(), vec!["0.2.1".to_owned()]),
                ("waterui-apple".to_owned(), vec!["0.4.1".to_owned()]),
            ])
            .collect()
    }

    /// The git-pinned scaffold packages the checkout fixture's
    /// `[workspace.dependencies]` declares — `waterui-gtk` and
    /// `waterui-winui` are git pins, so `stable` withholds them
    /// under `experimental-packages` while `dev`/`nightly` distribute the
    /// pins through `scaffold`.
    fn experimental_scaffold_packages() -> BTreeMap<String, ExperimentalPackage> {
        let experimental = |version: &str, git: &str, seed: char| ExperimentalPackage {
            version: version.to_owned(),
            git: git.to_owned(),
            rev: seed.to_string().repeat(40),
        };
        BTreeMap::from([
            (
                "waterui-gtk".to_owned(),
                experimental("0.2.0", "https://github.com/water-rs/gtk-backend", 'g'),
            ),
            (
                "waterui-winui".to_owned(),
                experimental("0.1.0", "https://github.com/water-rs/winui-backend", 'e'),
            ),
        ])
    }

    /// A stable-channel resolution whose `scaffold` comes from running the
    /// real `framework_scaffold` emission over the checkout fixture manifest
    /// — the path the published `framework.json` takes — rather than a
    /// hand-assembled map. Tests that exercise the scaffold contract
    /// end-to-end resolve this, so a dropped or renamed
    /// `[package.metadata.waterui]` key fails them instead of only the
    /// emitter's unit test. `stable` still withholds the git-pinned scaffold
    /// packages under `experimental-packages`; the emitted `-git`/`-rev`
    /// facts move there.
    pub fn stable_checkout_framework() -> ResolvedFramework {
        let revision = |seed: char| seed.to_string().repeat(40);
        let manifest = toml::Value::Table(
            local_checkout_manifest()
                .parse::<toml::Table>()
                .expect("the checkout fixture manifest parses"),
        );
        let mut emitted =
            framework_scaffold(&manifest).expect("the checkout fixture emits its scaffold");
        let mut experimental_packages = BTreeMap::new();
        for name in ["waterui-gtk", "waterui-winui"] {
            experimental_packages.insert(
                name.to_owned(),
                ExperimentalPackage {
                    version: emitted
                        .remove(&format!("{name}-version"))
                        .expect("the fixture pins the package version"),
                    git: emitted
                        .remove(&format!("{name}-git"))
                        .expect("the fixture pins the package git source"),
                    rev: emitted
                        .remove(&format!("{name}-rev"))
                        .expect("the fixture pins the package revision"),
                },
            );
        }
        let scaffold = FRAMEWORK_PACKAGES
            .iter()
            .map(|name| (format!("{name}-version"), "0.4.1".to_owned()))
            .chain(emitted)
            .collect();
        ResolvedFramework {
            source: Source::Stable {
                release: Some(FrameworkRelease {
                    repository: framework_repository().to_owned(),
                    revision: revision('a'),
                    tag: "v0.4.1".to_owned(),
                }),
                lock_sha256: None,
            },
            minimum_cli_version: None,
            rust_version: None,
            metadata: toml::toml! {
                backend-contract = 2
                apple-deployment-targets = { macos = "26.0", ios = "26.0", tvos = "26.0", watchos = "26.0", visionos = "2.5" }
                web-frontend-apple-deployment-targets = { macos = "27.0", ios = "27.0", tvos = "27.0", watchos = "27.0", visionos = "27.0" }
                android-min-api-level = 33
                android-gradle-version = "9.7.1"
                apple-backend-path = "backends/apple"
                hydrolysis-path = "backends/hydrolysis"
            },
            scaffold,
            experimental_packages,
            packages: BTreeMap::new(),
            patches: PatchSet::default(),
            locked_versions: fixture_locked_versions(),
        }
    }

    /// The stable resolution [`stable_checkout_framework`] emits, except the
    /// certified release names `repository` at `revision` — a fixture mirror
    /// a render that resolves framework members fetches `waterui-apple`'s
    /// `git` pin from. A `rev`-pinned dependency is a precise source Cargo's
    /// `[patch]` cannot redirect, so only a real repository and commit make
    /// the generated manifest resolvable offline.
    pub fn stable_checkout_framework_at(repository: &str, revision: &str) -> ResolvedFramework {
        let mut framework = stable_checkout_framework();
        framework.source = Source::Stable {
            release: Some(FrameworkRelease {
                repository: repository.to_owned(),
                revision: revision.to_owned(),
                tag: "v0.4.1".to_owned(),
            }),
            lock_sha256: None,
        };
        framework
    }

    /// The stable resolution [`stable_framework`] emits, except the
    /// selection records `contents`' checksum as the canonical lock it
    /// certified — the shape a post-#1240 `Water.toml` takes, so
    /// `canonical_lock_of` admits exactly those bytes.
    pub fn stable_framework_certifying(contents: &[u8]) -> ResolvedFramework {
        let mut framework = stable_framework();
        let Source::Stable { lock_sha256, .. } = &mut framework.source else {
            unreachable!()
        };
        *lock_sha256 = Some(hex::encode(Sha256::digest(contents)));
        framework
    }

    /// A `dev`-channel resolution: the manifest's scaffold facts — including
    /// the git-pinned packages `stable` withholds, which `dev` distributes
    /// through `scaffold`.
    pub fn dev_framework() -> ResolvedFramework {
        let mut framework = stable_framework();
        let revision = 'a'.to_string().repeat(40);
        framework.source = Source::Dev {
            repository: framework_repository().to_owned(),
            revision: revision.clone(),
            lock_sha256: 'f'.to_string().repeat(64),
        };
        for (name, package) in std::mem::take(&mut framework.experimental_packages) {
            framework
                .scaffold
                .insert(format!("{name}-version"), package.version);
            framework
                .scaffold
                .insert(format!("{name}-git"), package.git);
            framework
                .scaffold
                .insert(format!("{name}-rev"), package.rev);
        }
        framework.packages = resolve_packages(
            &framework.scaffold,
            &test_lock(),
            framework_repository(),
            &revision,
        )
        .expect("the fixture lock resolves every scaffold requirement");
        framework
    }

    /// A `nightly`-channel resolution.
    pub fn nightly_framework() -> ResolvedFramework {
        let mut framework = dev_framework();
        framework.source = Source::Nightly {
            repository: framework_repository().to_owned(),
            revision: 'a'.to_string().repeat(40),
            tag: "nightly-2026.09.15".to_owned(),
            lock_sha256: 'f'.to_string().repeat(64),
        };
        framework
    }

    /// Initialize `root` as an empty git worktree for a fixture.
    pub fn init_git_repo(root: &Path) -> std::io::Result<()> {
        let status = git::std_command(&Host::current())?
            .arg("-C")
            .arg(root)
            .args(["init", "-q"])
            .status()
            .expect("git must run");
        assert!(status.success(), "git init failed");
        Ok(())
    }

    /// Commit all of `root`'s content under the fixture identity and return
    /// the `HEAD` revision — the git bookkeeping every repository fixture
    /// shares. `root` must already be a worktree.
    pub fn git_commit_all(root: &Path, message: &str) -> std::io::Result<String> {
        let host = Host::current();
        // Keep the fixture's signing identity outside the checkout and its index.
        let signing = tempfile::tempdir()?;
        let key = signing.path().join("signing-key");
        let generated = host
            .std_command("ssh-keygen")?
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key)
            .output()?;
        assert!(
            generated.status.success(),
            "fixture key generation failed: {}",
            String::from_utf8_lossy(&generated.stderr)
        );
        let mut signing_key = std::ffi::OsString::from("user.signingkey=");
        signing_key.push(&key);
        let run_git = |args: &[&str]| -> std::io::Result<String> {
            let output = git::std_command(&host)?
                .arg("-C")
                .arg(root)
                .args([
                    "-c",
                    "gpg.format=ssh",
                    "-c",
                    "gpg.ssh.program=ssh-keygen",
                    "-c",
                ])
                .arg(&signing_key)
                .args(args)
                .output()
                .expect("git must run");
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(String::from_utf8(output.stdout)
                .expect("git output is utf-8")
                .trim()
                .to_string())
        };
        run_git(&["add", "-A"])?;
        run_git(&[
            "-c",
            "user.name=waterui-test",
            "-c",
            "user.email=waterui-test@waterui.dev",
            "commit",
            "-S",
            "-qm",
            message,
        ])?;
        run_git(&["rev-parse", "HEAD"])
    }

    /// A local framework checkout fixture: the repository's own root manifest
    /// and a lock naming the workspace crates, inside a git worktree. Like the
    /// repository today it carries no backend gitlink: both backend pins are
    /// literals in the manifest.
    pub fn write_local_checkout(root: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(root).expect("checkout dir");
        std::fs::write(root.join("Cargo.toml"), local_checkout_manifest()).expect("manifest");
        let lock = test_lock();
        std::fs::write(root.join("Cargo.lock"), lock.to_string()).expect("lockfile");
        let skill_root = root.join(".claude/skills/waterui");
        std::fs::create_dir_all(skill_root.join("references")).expect("skill references dir");
        std::fs::create_dir_all(skill_root.join("skill_snippets")).expect("skill snippets dir");
        std::fs::write(
            skill_root.join("SKILL.md"),
            "# Building apps with WaterUI\n",
        )
        .expect("skill doc");
        std::fs::write(
            skill_root.join("references/project.md"),
            "# Project CLI reference\n",
        )
        .expect("skill reference");
        std::fs::write(
            skill_root.join("skill_snippets/Cargo.toml"),
            "[package]\nname = \"skill_snippets\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("skill snippets manifest");
        init_git_repo(root)?;
        git_commit_all(root, "init")?;
        Ok(())
    }

    /// A complete local framework checkout workspace carrying `waterui` at the
    /// root plus minimal `backends/apple` and `backends/hydrolysis` members so
    /// `Project::create` and `Project::open` resolve entirely offline.
    pub fn write_local_checkout_workspace(root: &Path) -> std::io::Result<()> {
        write_local_checkout(root)?;
        let manifest_path = root.join("Cargo.toml");
        let mut manifest: toml_edit::DocumentMut = std::fs::read_to_string(&manifest_path)?
            .parse()
            .expect("checkout manifest parses");
        for feature in ["image", "video"] {
            if manifest
                .get("features")
                .and_then(toml_edit::Item::as_table)
                .and_then(|table| table.get(feature))
                .is_none()
            {
                manifest["features"][feature] = toml_edit::value(toml_edit::Array::new());
            }
        }
        std::fs::write(&manifest_path, manifest.to_string())?;
        std::fs::create_dir_all(root.join("src"))?;
        std::fs::write(root.join("src/lib.rs"), "")?;
        write_vendor_stub(
            &root.join("utils/dylib"),
            "waterui-dylib",
            &["image", "video"],
        );
        write_vendor_stub(
            &root.join("backends/apple"),
            "waterui-apple",
            &["map", "video", "webview"],
        );
        write_vendor_stub(&root.join("backends/hydrolysis"), "hydrolysis", &[]);
        git_commit_all(root, "stage member crates")?;
        Ok(())
    }

    /// A checkout whose manifest declares no `apple-backend-path` — a
    /// revision from before the backend's return, carrying no native Apple
    /// crate.
    pub fn write_apple_pathless_checkout(root: &Path) -> std::io::Result<()> {
        write_local_checkout(root)?;
        let manifest_path = root.join("Cargo.toml");
        let mut manifest: toml::Value =
            toml::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        manifest["package"]["metadata"]["waterui"]
            .as_table_mut()
            .unwrap()
            .remove("apple-backend-path");
        std::fs::write(manifest_path, toml::to_string(&manifest).unwrap()).unwrap();
        Ok(())
    }

    /// The manifest a local checkout fixture carries: the framework's own
    /// metadata and the workspace requirements `scaffold-packages` names.
    fn local_checkout_manifest() -> &'static str {
        include_str!("../../tests/fixtures/framework_checkout_manifest.toml")
    }

    /// A framework lock naming every workspace crate a scaffolded project pins.
    pub fn test_lock() -> Lockfile {
        Lockfile {
            packages: FRAMEWORK_PACKAGES
                .iter()
                .map(|name| package(name, "0.4.1", None))
                .collect(),
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        }
    }

    pub fn package(name: &str, version: &str, source: Option<&str>) -> cargo_lock::Package {
        cargo_lock::Package {
            name: name.parse().unwrap(),
            version: version.parse().unwrap(),
            source: source.map(|source| source.parse().unwrap()),
            checksum: None,
            dependencies: Vec::new(),
            replace: None,
        }
    }

    /// Write a stub crate at `dir` whose manifest declares `features` — cargo
    /// validates every `dep/feature` a manifest forwards, so the stubs cover
    /// the feature sets the generated manifests name. A `[patch.crates-io]`
    /// path entry is the only source that redirects a fixture's registry pins
    /// without a crates.io index, so generated manifests resolve the same
    /// version the channel pins against the stub on disk.
    pub fn write_vendor_stub(dir: &Path, name: &str, features: &[&str]) {
        std::fs::create_dir_all(dir.join("src")).expect("stub crate dir");
        let mut stub_manifest = toml_edit::DocumentMut::new();
        stub_manifest["package"]["name"] = toml_edit::value(name);
        stub_manifest["package"]["version"] = toml_edit::value("0.4.1");
        stub_manifest["package"]["edition"] = toml_edit::value("2021");
        for feature in features {
            stub_manifest["features"][feature] = toml_edit::value(toml_edit::Array::new());
        }
        std::fs::write(dir.join("Cargo.toml"), stub_manifest.to_string()).expect("stub manifest");
        std::fs::write(dir.join("src/lib.rs"), "").expect("stub lib");
    }
}

async fn resolve_dev(host: &Host, repository: &str, slug: &str) -> Result<String> {
    gated_dev_head(host, repository, slug, "ci.yml", "framework").await
}

/// A `dev` selection pinned to an exact commit: `rev` names a commit of the
/// `main` trunk history, verified against `main`'s head through the fetched git
/// history. Anything else — a fork commit, another branch's tip, a commit
/// `main` never merged — is not trunk history and cannot stand in for the
/// channel.
async fn resolve_dev_at(
    host: &Host,
    repository: &str,
    slug: &str,
    rev: &str,
) -> Result<FrameworkTree> {
    validate_rev(rev)?;
    let tree = FrameworkTree::fetch(host, repository, rev).await?;
    tree.ensure_dev_ancestor(host).await?;
    let revision = &tree.revision;
    if !gate_passed(host, slug, "ci.yml", revision).await? {
        bail!("no successful dev gate run exists for --rev {revision}");
    }
    Ok(tree)
}

/// The spelling `--rev` accepts: a commit hash — hex only, at least the four
/// characters a unique abbreviation needs and at most the full forty.
/// Anything else is a ref, which ancestry cannot pin.
fn validate_rev(rev: &str) -> Result<()> {
    if !(4..=40).contains(&rev.len()) || !rev.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("--rev must be a commit hash of 4-40 hex characters, got `{rev}`");
    }
    Ok(())
}

/// The `main` branch head of `repository` — the tip `git ls-remote` reports.
async fn remote_dev_head(host: &Host, repository: &str, what: &str) -> Result<String> {
    let output = git::command(host)?
        .args(["ls-remote", repository, "refs/heads/main"])
        .output()
        .await?;
    if !output.status.success() {
        bail!(
            "could not resolve {what} dev: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let revision = std::str::from_utf8(&output.stdout)?
        .split_whitespace()
        .next()
        .ok_or_else(|| eyre!("{what} repository has no main branch"))?
        .to_owned();
    validate_revision(&revision)?;
    Ok(revision)
}

/// Whether `revision` carries a successful `gate` run on `main` — the query
/// behind the `dev` channel's promise that a resolved commit passed its
/// compilation gate. `event=push` scopes the run to the branch itself: a
/// pull-request run on the same commit is not the gate.
async fn gate_passed(host: &Host, slug: &str, gate: &str, revision: &str) -> Result<bool> {
    let response = fetch(
        host,
        &format!("https://api.github.com/repos/{slug}/actions/workflows/{gate}/runs?branch=main&head_sha={revision}&status=success&event=push&per_page=1"),
    )
    .await?;
    let runs: serde_json::Value = serde_json::from_slice(&response)?;
    Ok(gate_run_succeeded(&runs, revision))
}

/// The successful-run decision over a workflow-runs response: some listed
/// run names the revision and concluded `success`.
fn gate_run_succeeded(runs: &serde_json::Value, revision: &str) -> bool {
    runs["workflow_runs"].as_array().is_some_and(|runs| {
        runs.iter()
            .any(|run| run["head_sha"].as_str() == Some(revision) && run["conclusion"] == "success")
    })
}

/// The `main` HEAD of `repository`, held to the `dev` channel's promise that
/// the resolved commit passed `gate` (`ci.yml`).
async fn gated_dev_head(
    host: &Host,
    repository: &str,
    slug: &str,
    gate: &str,
    what: &str,
) -> Result<String> {
    let revision = remote_dev_head(host, repository, what).await?;
    if !gate_passed(host, slug, gate, &revision).await? {
        bail!("{what} dev revision {revision} has not passed its compilation gate");
    }
    Ok(revision)
}

/// The newest distribution `channel` accepts, with its certification
/// manifest loaded and verified against the release it rode in on.
///
/// Stable is the registry: the highest published `waterui` version names the
/// framework release tag (`v<version>`, the version group release-plz tags),
/// so the version comes from the crates.io sparse index and the manifest from
/// the release's download URL — neither is a GitHub API request, so a
/// resolution costs nothing against the sixty-an-hour unauthenticated limit
/// that paging through every crate release used to exhaust (#110). Nightly
/// prereleases exist only on GitHub and are still listed there.
async fn latest_certification(
    host: &Host,
    repository: &str,
    channel: FrameworkChannel,
) -> Result<Certification> {
    let slug = repository_slug(repository)?;
    let (tag, manifest_url, release) = match channel {
        FrameworkChannel::Stable => {
            let version =
                newest_registry_version(&fetch(host, &sparse_index_url("waterui")).await?)?;
            let tag = format!("v{version}");
            let manifest_url =
                format!("https://github.com/{slug}/releases/download/{tag}/framework.json");
            (tag, manifest_url, None)
        }
        FrameworkChannel::Nightly => {
            let release = newest_nightly_release(host, slug).await?;
            let asset = certification_asset(&release)?;
            (
                release.tag_name.clone(),
                asset.browser_download_url.clone(),
                Some(release),
            )
        }
        FrameworkChannel::Dev => unreachable!("dev is not a certified channel"),
    };
    let Some(bytes) = fetch_optional(host, &manifest_url).await? else {
        return Err(match channel {
            FrameworkChannel::Stable => StableReleaseWithoutManifest { tag }.into(),
            FrameworkChannel::Nightly => eyre!("nightly {tag} has no certification manifest"),
            FrameworkChannel::Dev => unreachable!("dev is not a certified channel"),
        });
    };
    let certification = parse_certification(&bytes)?;
    if certification.tag != tag {
        bail!("{channel} certification does not match its release");
    }
    verify_certification(host, &certification, release.as_ref(), repository)?;
    certifies_channel(&certification, channel)?;
    Ok(certification)
}

/// The crates.io sparse index entry for `name`: one JSON line per published
/// version, served from a CDN with no request metering.
fn sparse_index_url(name: &str) -> String {
    let prefix = match name.len() {
        1 => "1".to_owned(),
        2 => "2".to_owned(),
        3 => format!("3/{}", &name[..1]),
        _ => format!("{}/{}", &name[..2], &name[2..4]),
    };
    format!("https://index.crates.io/{prefix}/{name}")
}

/// One version line of a sparse index entry, reduced to what selection reads.
#[derive(Deserialize)]
struct IndexVersion {
    vers: cargo_toml::SemVer,
    yanked: bool,
}

/// The highest published, unyanked, bare-semver version in a sparse index
/// entry: prereleases are not stable distributions, and a yanked version has
/// no release a user should scaffold against.
fn newest_registry_version(index: &[u8]) -> Result<cargo_toml::SemVer> {
    std::str::from_utf8(index)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<IndexVersion>(line).map_err(eyre::Report::from))
        .filter_map(|entry| match entry {
            Ok(entry) if entry.yanked || !entry.vers.pre.is_empty() => None,
            Ok(entry) => Some(Ok(entry.vers)),
            Err(error) => Some(Err(error)),
        })
        .try_fold(None, |newest: Option<cargo_toml::SemVer>, version| {
            let version = version?;
            Ok::<_, eyre::Report>(Some(match newest {
                Some(newest) if newest.cmp_precedence(&version).is_ge() => newest,
                _ => version,
            }))
        })?
        .ok_or_else(|| {
            eyre!(
                "no stable framework release carries a manifest yet; \
                 select dev or nightly explicitly"
            )
        })
}

/// The newest published `nightly-*` prerelease of the framework repository.
async fn newest_nightly_release(host: &Host, slug: &str) -> Result<Release> {
    let mut releases = Vec::new();
    let mut page = 1;
    loop {
        let bytes = fetch(
            host,
            &format!("https://api.github.com/repos/{slug}/releases?per_page=100&page={page}"),
        )
        .await?;
        let batch: Vec<Release> = serde_json::from_slice(&bytes)?;
        let complete = batch.len() < 100;
        releases.extend(batch.into_iter().filter(is_nightly_release));
        if complete {
            break;
        }
        page += 1;
    }
    releases
        .into_iter()
        .max_by(|left, right| left.published_at.cmp(&right.published_at))
        .ok_or_else(|| eyre!("no certified nightly exists; select dev or stable explicitly"))
}

/// A release selected for `channel` must carry that channel's manifest: the
/// tag alone does not bind the contents to the distribution it names.
fn certifies_channel(certification: &Certification, channel: FrameworkChannel) -> Result<()> {
    if certification.channel != channel {
        bail!(
            "{} certifies the {} channel, not {channel}",
            certification.tag,
            certification.channel
        );
    }
    Ok(())
}

/// The schema a manifest declares, read before the rest of it so an
/// unsupported schema is reported as such rather than as whichever field it
/// happens to lack.
#[derive(Deserialize)]
struct CertificationSchema {
    schema_version: u32,
}

const CERTIFICATION_SCHEMA_VERSION: u32 = 2;

fn parse_certification(bytes: &[u8]) -> Result<Certification> {
    let schema: CertificationSchema = serde_json::from_slice(bytes)?;
    if schema.schema_version != CERTIFICATION_SCHEMA_VERSION {
        bail!(
            "framework manifest schema version {} is not supported; this CLI requires schema version {CERTIFICATION_SCHEMA_VERSION}",
            schema.schema_version
        );
    }
    Ok(serde_json::from_slice(bytes)?)
}

/// A published `nightly-*` prerelease: the only release shape the nightly
/// channel certifies.
fn is_nightly_release(release: &Release) -> bool {
    release.prerelease && !release.draft && release.tag_name.starts_with("nightly-")
}

/// The first stable framework release whose GitHub release publishes a
/// `framework.json`. Manifest publishing began here; every earlier tag
/// resolves nothing on the stable channel.
const FIRST_STABLE_MANIFEST_RELEASE: &str = "0.5.0";

/// The stable channel selected a release that predates manifest publishing:
/// it has no `framework.json` to resolve. The diagnostic names the first
/// manifest-carrying release and the channels that resolve today.
#[derive(Debug, thiserror::Error)]
#[error(
    "stable release {tag} carries no framework.json — it predates manifest publishing. \
     The first stable release carrying a manifest is {FIRST_STABLE_MANIFEST_RELEASE}; \
     until it is published, use `water create <name> --channel dev` or, once a certified \
     nightly exists, `--channel nightly`."
)]
struct StableReleaseWithoutManifest {
    /// The tag of the release the stable channel resolved to.
    tag: String,
}

/// The `framework.json` asset of a nightly release.
fn certification_asset(release: &Release) -> Result<&ReleaseAsset> {
    release
        .assets
        .iter()
        .find(|asset| asset.name == "framework.json")
        .ok_or_else(|| eyre!("nightly {} has no certification manifest", release.tag_name))
}

/// Read and verify a `framework.json` from disk: the same schema, channel,
/// repository, revision and CLI checks a downloaded manifest passes, with no
/// release for the tag to be checked against.
async fn load_manifest(
    host: &crate::toolchain::Host,
    path: &Path,
    repository: &str,
) -> Result<Certification> {
    let contents = smol::fs::read(path)
        .await
        .wrap_err_with(|| format!("failed to read framework manifest {}", path.display()))?;
    let certification = parse_certification(&contents)
        .wrap_err_with(|| format!("invalid framework manifest {}", path.display()))?;
    verify_certification(host, &certification, None, repository)?;
    Ok(certification)
}

/// The checks a `framework.json` must pass before it resolves anything —
/// identical whether the manifest was downloaded from `release` or read from
/// disk via `--framework-manifest`, where there is no release to check the
/// tag against.
fn verify_certification(
    host: &crate::toolchain::Host,
    certification: &Certification,
    release: Option<&Release>,
    repository: &str,
) -> Result<()> {
    let channel = certification.channel;
    if certification.schema_version != CERTIFICATION_SCHEMA_VERSION {
        bail!(
            "framework manifest schema version {} is not supported; this CLI requires schema version {CERTIFICATION_SCHEMA_VERSION}",
            certification.schema_version
        );
    }
    if channel == FrameworkChannel::Dev {
        bail!("framework manifest channel `dev` is not a certified distribution");
    }
    if certification.repository != repository_slug(repository)? {
        bail!(
            "{channel} manifest names a different repository ({})",
            certification.repository
        );
    }
    if let Some(release) = release
        && certification.tag != release.tag_name
    {
        bail!("{channel} certification does not match its release");
    }
    validate_revision(&certification.revision)?;
    validate_channel_metadata(
        host,
        channel,
        &format!("the {channel} framework {}", certification.tag),
        &certification.metadata,
    )?;
    Ok(())
}

/// A submodule the resolved revision pins: the repository `.gitmodules`
/// names for the path and the commit the revision's gitlink — or a certified
/// channel's certification — records.
struct SubmodulePin {
    /// The submodule's repository, canonicalized like [`framework_repository`].
    repository: String,
    /// The pinned commit.
    commit: String,
}

/// The `*-path` members `metadata` declares — the crates a stable project
/// links from the framework's own Git source rather than the registry:
/// [`stable_member_substitutions`] substitutes their dependents' edges and
/// [`annotate_stable_lock`] annotates their lock entries to the same set. A
/// revision that declares none resolves nothing from the repository.
fn git_sourced_members(metadata: &toml::Table) -> BTreeSet<&'static str> {
    FRAMEWORK_MEMBERS
        .iter()
        .filter(|member| metadata.get(member.path_key).is_some())
        .map(|member| member.package)
        .collect()
}

/// Load `release-plz.toml` (when present) and build the `[patch]` tables for a
/// `stable` framework revision.
async fn load_stable_member_substitutions(
    host: &Host,
    tree: &FrameworkTree,
    root: &toml::Value,
    lock: &Lockfile,
    repository: &str,
    metadata: &toml::Table,
) -> Result<PatchSet> {
    let release_plz = load_optional_release_plz(host, tree).await?;
    stable_member_substitutions(
        root,
        release_plz.as_ref(),
        lock,
        repository,
        &tree.revision,
        metadata,
    )
}

/// Read and parse a framework revision's optional `release-plz.toml`.
async fn load_optional_release_plz(
    host: &Host,
    tree: &FrameworkTree,
) -> Result<Option<toml::Value>> {
    tree.optional_file(host, "release-plz.toml")
        .await?
        .map(|bytes| -> Result<toml::Value> { Ok(toml::from_str(std::str::from_utf8(&bytes)?)?) })
        .transpose()
        .wrap_err("invalid release-plz.toml in framework revision")
}

/// Publishable workspace package names declared in a revision's
/// `release-plz.toml`.
///
/// Packages inherit `[workspace].publish` and `[workspace].release` (both
/// default to `true` in release-plz); a `[[package]]` entry with either set
/// to `false` is skipped because it has no registry release to substitute.
fn release_plz_published_packages(release_plz: &toml::Value) -> impl Iterator<Item = &str> {
    let workspace = release_plz.get("workspace").and_then(toml::Value::as_table);
    let default_publish = workspace
        .and_then(|table| table.get("publish"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    let default_release = workspace
        .and_then(|table| table.get("release"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(true);
    release_plz
        .get("package")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(move |package| {
            let publish = package
                .get("publish")
                .and_then(toml::Value::as_bool)
                .unwrap_or(default_publish);
            let release = package
                .get("release")
                .and_then(toml::Value::as_bool)
                .unwrap_or(default_release);
            (publish && release)
                .then(|| package.get("name").and_then(toml::Value::as_str))
                .flatten()
        })
}

/// Workspace-local packages transitively reachable from `roots` through
/// source-less dependency edges in `lock`.
///
/// Only source-less (`source.is_none()`) packages and edges stay inside the
/// framework repository when Cargo resolves a Git-sourced `*-path` member
/// (`waterui-apple`, `hydrolysis`). Standalone workspace crates such as
/// `waterui-cli` or `waterui-mcp` are unreachable from those roots and stay
/// outside the closure; a source-less edge whose target is absent from
/// `lock.packages` is still recorded so the caller reports the missing lock
/// identity instead of silently dropping it.
fn reachable_workspace_dependencies<'a>(
    lock: &'a Lockfile,
    roots: &BTreeSet<&'static str>,
) -> Result<BTreeSet<&'a str>> {
    let local_packages: BTreeMap<&str, &cargo_lock::Package> = lock
        .packages
        .iter()
        .filter(|package| package.source.is_none())
        .map(|package| (package.name.as_str(), package))
        .collect();
    let mut visited: BTreeSet<&str> = BTreeSet::new();
    let mut pending: Vec<&str> = Vec::with_capacity(roots.len());
    for root in roots {
        let Some((name, _)) = local_packages.get_key_value(*root) else {
            bail!(
                "framework lock records no workspace member `{root}`; a stable \
                 selection cannot compute workspace substitutions for its dependencies"
            );
        };
        pending.push(*name);
    }
    while let Some(name) = pending.pop() {
        if !visited.insert(name) {
            continue;
        }
        let Some(package) = local_packages.get(name) else {
            continue;
        };
        for dependency in &package.dependencies {
            if dependency.source.is_none() {
                let dep_name = dependency.name.as_str();
                if !visited.contains(dep_name) {
                    pending.push(dep_name);
                }
            }
        }
    }
    Ok(visited)
}

/// Collect workspace members that are published to crates.io from
/// `[workspace.dependencies]` (`path` + `version`), publishable
/// `release-plz.toml` packages, and the `waterui` facade itself.
fn collect_published_workspace_members(
    root: &toml::Value,
    release_plz: Option<&toml::Value>,
    members: &mut BTreeSet<String>,
) {
    // Workspace members depended on through `[workspace.dependencies]` (such
    // as `waterui-frame-rate` or `waterui-apple-menu`) may not appear in the
    // root `[patch.crates-io]` table when no external split crate requires
    // them; any entry carrying both `path` and `version` is a published
    // workspace crate that must resolve to crates.io instead of a second git
    // copy when reachable from a Git-sourced backend.
    if let Some(workspace_dependencies) = root
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(toml::Value::as_table)
    {
        for (name, dependency) in workspace_dependencies {
            if dependency.get("path").is_some() && dependency.get("version").is_some() {
                let package = dependency
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(name);
                members.insert(package.to_owned());
            }
        }
    }
    // Publishable workspace members depended on by direct relative `path`
    // rather than `[workspace.dependencies]` (such as `cocoa-ui`) are still
    // declared in `release-plz.toml`; include them so a published crate's
    // registry edge (`waterui-apple-menu` -> `cocoa-ui`) cannot split across
    // git and crates.io.
    if let Some(release_plz) = release_plz {
        for name in release_plz_published_packages(release_plz) {
            members.insert(name.to_owned());
        }
    }
    // The facade's own `[patch.crates-io]` entry is a member like the rest —
    // name it anyway so a revision that drops its row still substitutes the
    // root package a Git member's `waterui` edge resolves to.
    members.insert("waterui".to_owned());
}

/// The `[patch]` rows a `stable` project's Git-sourced members need.
///
/// `[patch.crates-io]` carries the framework's own Git pins verbatim — the
/// member's registry requirements (`cherenkov`, `nami`, `waterkit-*`, the
/// `wgpu` fork) resolve nowhere else — plus a member-source entry for every
/// `*-path` member the workspace's own table path-pins, so a crates.io
/// requirement for the member (`hydrolysis-m3`'s `hydrolysis` edge) joins
/// the member the generated crate links. A `path` entry that is not a
/// declared member is left off the table: its crates.io requirements keep
/// resolving the published release.
///
/// `[patch.<framework repository>]` substitutes every published workspace
/// member transitively reachable from the Git-sourced `*-path` members in the
/// certified lock — collected from `[patch.crates-io]` `path` entries,
/// `[workspace.dependencies]` `path` + `version` entries, publishable
/// `release-plz.toml` packages, and the `waterui` facade — with the exact
/// version the certified lock records, so a Git-sourced member's
/// workspace-internal path dependencies resolve to the published packages
/// rather than a second copy inside the Git source. Path-only
/// `[workspace.dependencies]` entries (lacking `version`) are unpublished
/// internal crates and are not substituted. Unreachable workspace crates
/// (such as `waterui-cli`, `waterui-mcp`, or `waterui-inspector-app`) are
/// excluded so independent releases or yanks of standalone tools cannot break
/// framework resolution. The `*-path` member crates themselves —
/// `waterui-apple`, `hydrolysis` — are never substituted: they are Git members
/// on every channel.
///
/// A declared `*-path` member absent from the lock, or a reachable member
/// selected for substitution that the lock does not record uniquely, has no
/// registry identity to substitute — the revision is not one `stable` can
/// carry the native backend for.
fn stable_member_substitutions(
    root: &toml::Value,
    release_plz: Option<&toml::Value>,
    lock: &Lockfile,
    repository: &str,
    revision: &str,
    metadata: &toml::Table,
) -> Result<PatchSet> {
    let mut patches = PatchSet::default();
    // A revision that declares no `*-path` member resolves nothing from
    // the repository, so nothing needs substituting.
    let member_packages = git_sourced_members(metadata);
    if member_packages.is_empty() {
        return Ok(patches);
    }
    let crates_io_source = root
        .get("patch")
        .and_then(|patch| patch.get("crates-io"))
        .and_then(toml::Value::as_table);
    let mut crates_io = BTreeMap::new();
    let mut members: BTreeSet<String> = BTreeSet::new();
    if let Some(table) = crates_io_source {
        for (name, dependency) in table {
            if dependency.get("path").is_some() {
                let package = dependency
                    .get("package")
                    .and_then(toml::Value::as_str)
                    .unwrap_or(name);
                members.insert(package.to_owned());
                // The member whose crates.io name the workspace redirects —
                // the independent dependent's edge — resolves to the
                // framework source instead of the registry.
                if member_packages.contains(package) {
                    crates_io.insert(
                        name.clone(),
                        Dependency::Detailed(Box::new(DependencyDetail {
                            git: Some(repository.to_owned()),
                            rev: Some(revision.to_owned()),
                            package: dependency
                                .get("package")
                                .and_then(toml::Value::as_str)
                                .map(str::to_owned),
                            ..DependencyDetail::default()
                        })),
                    );
                }
                continue;
            }
            crates_io.insert(
                name.clone(),
                dependency
                    .clone()
                    .try_into()
                    .wrap_err_with(|| format!("invalid patch.crates-io.{name}"))?,
            );
        }
    }
    if !crates_io.is_empty() {
        patches.insert("crates-io".to_owned(), crates_io);
    }
    collect_published_workspace_members(root, release_plz, &mut members);
    let reachable = reachable_workspace_dependencies(lock, &member_packages)?;
    members.retain(|name| {
        reachable.contains(name.as_str()) && !member_packages.contains(name.as_str())
    });
    let mut dependencies = BTreeMap::new();
    for name in members {
        let candidates: Vec<_> = lock
            .packages
            .iter()
            .filter(|package| package.name.as_str() == name)
            .collect();
        let [package] = candidates.as_slice() else {
            bail!(
                "framework lock records no unique `{name}` package identity; a stable \
                 selection cannot substitute the git-sourced member with its registry version"
            );
        };
        dependencies.insert(
            name,
            Dependency::Detailed(Box::new(DependencyDetail {
                version: Some(
                    format!("={}", package.version)
                        .parse()
                        .expect("a lockfile version is a valid version requirement"),
                ),
                ..DependencyDetail::default()
            })),
        );
    }
    if !dependencies.is_empty() {
        patches.insert(repository.to_owned(), dependencies);
    }
    Ok(patches)
}

/// The canonical lock a `stable` resolution certifies — and records the
/// checksum of — in `source`.
///
/// `stable` resolves the project and its managed crates from the registry,
/// but the release's own `Cargo.lock` is still the resolution the release
/// was built and published against: merged with the lock entries the
/// withheld scaffold packages' foreign pins resolve to — the pins
/// `experimental-packages` records in place of the package map the
/// certified channels carry — it is the seed that keeps Cargo on the
/// certified identities, including registry versions the index no longer
/// offers (#1240).
async fn stable_canonical_lock(
    host: &Host,
    lock: &Lockfile,
    lock_bytes: Vec<u8>,
    experimental_packages: &BTreeMap<String, ExperimentalPackage>,
    repository: &str,
    source: &mut Source,
) -> Result<Vec<u8>> {
    let pins: BTreeMap<String, DependencyDetail> = experimental_packages
        .iter()
        .map(|(name, package)| {
            (
                name.clone(),
                DependencyDetail {
                    git: Some(package.git.clone()),
                    rev: Some(package.rev.clone()),
                    ..DependencyDetail::default()
                },
            )
        })
        .collect();
    let foreign =
        foreign_locked_packages(host, lock, &pins, repository, FrameworkChannel::Stable).await?;
    let lockfile = merge_foreign_lock(lock, lock_bytes, foreign, source);
    if let Source::Stable { lock_sha256, .. } = source {
        *lock_sha256 = Some(hex::encode(Sha256::digest(&lockfile)));
    }
    Ok(lockfile)
}

/// Rebase a fetched root manifest's `[patch]` tables onto the channel's own
/// sources: a path entry under one of the revision's submodules becomes
/// `git + rev` on the submodule's repository at the recorded commit, and any
/// other path entry becomes `git + rev` on the framework repository at the
/// resolved revision.
///
/// A fetched table keyed on the framework repository itself is dropped in
/// any spelling — Cargo canonicalizes a source's query, fragment, `.git`
/// suffix and trailing slash away, so every one names the patched source
/// itself, and a patch may not point at the source it patches. No
/// repository-source mirror is synthesized for the path entries either:
/// mirroring them at the channel's revision was the same-source patch Cargo
/// rejects (#807), and the extracted crates that once named framework
/// crates by `git` (#758) are consumed from the registry, where
/// `[patch.crates-io]` already applies.
fn rebase_patches_onto_source(
    mut patches: PatchSet,
    repository: &str,
    revision: &str,
    submodules: &BTreeMap<String, SubmodulePin>,
) -> PatchSet {
    patches.retain(|source, _| !same_git_source(source, repository));
    for dependencies in patches.values_mut() {
        for dependency in dependencies.values_mut() {
            let Dependency::Detailed(detail) = dependency else {
                continue;
            };
            let Some(path) = detail.path.take() else {
                continue;
            };
            let path = path.trim_start_matches("./");
            let pin = submodules.iter().find_map(|(root, pin)| {
                (path == root.as_str() || path.starts_with(&format!("{root}/"))).then_some(pin)
            });
            let (git, rev) = pin.map_or((repository, revision), |pin| {
                (pin.repository.as_str(), pin.commit.as_str())
            });
            detail.git = Some(git.to_owned());
            detail.rev = Some(rev.to_owned());
        }
    }
    patches
}

/// Patch the channel's `[patch.crates-io]` table with every framework member
/// crate the workspace's own table does not name.
///
/// The checkout's patch table only lists the members its own crates depend on
/// through `path`; a member resolved through `[workspace.dependencies]` —
/// `waterui-internal`, `waterui-media`, `waterui-mcp`,
/// `waterui-preview-protocol`, `waterui-testing`, … — can
/// still be requested by bare version from a generated or transitive manifest,
/// and without an entry that request resolves a published release built from a
/// different revision (water-rs/cli#197). The lock's source-less packages are
/// the workspace member set — the same record `resolve_packages` resolves
/// scaffold requirements against — so they are the names the table must pin at
/// the revision the channel selected.
fn patch_framework_members(
    patches: &mut PatchSet,
    lock: &Lockfile,
    repository: &str,
    revision: &str,
) {
    let crates_io = patches.entry("crates-io".to_owned()).or_default();
    for package in &lock.packages {
        let name = package.name.as_str();
        if package.source.is_some()
            || !(name.starts_with("waterui")
                || FRAMEWORK_MEMBERS
                    .iter()
                    .any(|member| member.package == name))
        {
            continue;
        }
        crates_io.entry(name.to_owned()).or_insert_with(|| {
            Dependency::Detailed(Box::new(DependencyDetail {
                git: Some(repository.to_owned()),
                rev: Some(revision.to_owned()),
                ..DependencyDetail::default()
            }))
        });
    }
}

/// Rewrite a workspace lockfile's member identities to the git source the
/// workspace resolves from: every source-less package is a member built from
/// `repository` at `revision`, and a dependency edge naming one points at that
/// same source.
fn annotate_workspace_lock(
    lock: &mut Lockfile,
    repository: &str,
    revision: &str,
    reference: &GitReference,
) -> Result<()> {
    let source = git_source_with_reference(repository, reference, revision)
        .parse::<cargo_lock::SourceId>()?;
    annotate_member_sources(lock, |_| source.clone());
    Ok(())
}

/// The stable-channel half of [`annotate_workspace_lock`]: a stable project
/// resolves the `*-path` members (`waterui-apple`, `hydrolysis`) from the
/// release's Git source — the substitution [`stable_member_substitutions`]
/// writes — and every other member from the registry, where the release
/// published it. Without the annotation a member package's source-less lock
/// entry pins nothing outside the framework workspace.
fn annotate_stable_lock(
    lock: &mut Lockfile,
    release: &FrameworkRelease,
    metadata: &toml::Table,
) -> Result<()> {
    let git = format!(
        "git+{}?rev={}#{}",
        release.repository, release.revision, release.revision
    )
    .parse::<cargo_lock::SourceId>()?;
    let registry = "registry+https://github.com/rust-lang/crates.io-index"
        .parse::<cargo_lock::SourceId>()
        .expect("the crates.io index source is valid");
    let git_members = git_sourced_members(metadata);
    annotate_member_sources(lock, |name| {
        if git_members.contains(name) {
            git.clone()
        } else {
            registry.clone()
        }
    });
    Ok(())
}

/// Give every source-less lock package the source `member_source` names for
/// it, and rewrite the source-less dependency edges that name one to point
/// at the same identity — the rewrite [`annotate_workspace_lock`] and
/// [`annotate_stable_lock`] share.
fn annotate_member_sources(
    lock: &mut Lockfile,
    member_source: impl Fn(&str) -> cargo_lock::SourceId,
) {
    let mut local = BTreeMap::new();
    for package in &mut lock.packages {
        if package.source.is_none() {
            package.source = Some(member_source(package.name.as_str()));
            local.insert(
                (package.name.clone(), package.version.clone()),
                LockedDependency::from(&*package),
            );
        }
    }
    for package in &mut lock.packages {
        for dependency in &mut package.dependencies {
            if dependency.source.is_none()
                && let Some(replacement) =
                    local.get(&(dependency.name.clone(), dependency.version.clone()))
            {
                *dependency = replacement.clone();
            }
        }
    }
}

/// The lock entries an extracted framework package's own `Cargo.lock` carries
/// at the revision the scaffold pins — the only written record of its resolved
/// graph, since an extracted crate never enters the framework lock.
///
/// An extracted backend's graph can require package identities the `WaterUI`
/// workspace lock does not name — the backend's graph failed the `Water.lock`
/// gate on every edge while Hydrolysis lived out-of-tree (water-rs/cli#197;
/// the in-tree member's graph now resolves from the framework lock itself,
/// #1635). Each pinned repository's lock is annotated with its own pin
/// exactly as the framework lock is annotated with the channel's — member
/// packages become `git+<repo>?rev=<rev>` entries and member edges follow
/// them. Entries naming a framework member, or resolving the framework
/// repository at the extracted crate's own (older) patch pin, are dropped:
/// the channel's lock owns every framework member identity at this
/// revision.
async fn foreign_locked_packages(
    host: &Host,
    framework_lock: &Lockfile,
    packages: &BTreeMap<String, DependencyDetail>,
    repository: &str,
    channel: FrameworkChannel,
) -> Result<Vec<cargo_lock::Package>> {
    let member_names: BTreeSet<&str> = framework_lock
        .packages
        .iter()
        .filter(|package| package.source.is_none())
        .map(|package| package.name.as_str())
        .collect();
    let mut known: BTreeSet<(String, String, String)> = framework_lock
        .packages
        .iter()
        .map(|package| {
            (
                package.name.to_string(),
                package.version.to_string(),
                package
                    .source
                    .as_ref()
                    .map_or_else(String::new, ToString::to_string),
            )
        })
        .collect();
    let mut pins = BTreeSet::new();
    for detail in packages.values() {
        let (Some(git), Some(revision)) = (&detail.git, &detail.rev) else {
            continue;
        };
        if canonical_git_url(git) != canonical_git_url(repository) {
            pins.insert((git.clone(), revision.clone()));
        }
    }
    let mut foreign = Vec::new();
    for (git, revision) in pins {
        let tree = FrameworkTree::fetch(host, &git, &revision).await?;
        let Some(bytes) = tree.optional_file(host, "Cargo.lock").await? else {
            // An extracted crate that keeps no lock of its own contributes
            // nothing the channel can pin.
            continue;
        };
        let mut lock: Lockfile = std::str::from_utf8(&bytes)?.parse()?;
        let reference = generated_git_reference(channel, &git, &revision, repository);
        annotate_workspace_lock(&mut lock, &git, &revision, &reference)?;
        for package in lock.packages {
            if member_names.contains(package.name.as_str()) {
                continue;
            }
            if package.source.as_ref().is_some_and(|source| {
                source.is_git()
                    && canonical_git_url(source.url().as_str()) == canonical_git_url(repository)
            }) {
                continue;
            }
            let key = (
                package.name.to_string(),
                package.version.to_string(),
                package
                    .source
                    .as_ref()
                    .map_or_else(String::new, ToString::to_string),
            );
            if known.insert(key) {
                foreign.push(package);
            }
        }
    }
    Ok(foreign)
}

/// The GitHub owner `repository` belongs to, in the canonical URL spelling.
fn github_owner(repository: &str) -> Option<&str> {
    let slug = canonical_git_url(repository).strip_prefix("https://github.com/")?;
    let (owner, name) = slug.split_once('/')?;
    (!owner.is_empty() && !name.is_empty()).then_some(owner)
}

/// Whether two GitHub repositories belong to one owner — the boundary of the
/// ecosystem whose repositories consume each other through `main`.
fn same_github_owner(repository: &str, framework_repository: &str) -> bool {
    github_owner(repository)
        .zip(github_owner(framework_repository))
        .is_some_and(|(repository_owner, framework_owner)| repository_owner == framework_owner)
}

/// The git reference a generated manifest uses for a pin the channel
/// resolved exactly. Dev writes the ecosystem branch for repositories in the
/// framework owner's ecosystem; every other channel and repository keeps the
/// exact revision.
fn generated_git_reference(
    channel: FrameworkChannel,
    repository: &str,
    revision: &str,
    framework_repository: &str,
) -> GitReference {
    if channel == FrameworkChannel::Dev && same_github_owner(repository, framework_repository) {
        GitReference::Branch(ECOSYSTEM_BRANCH.to_owned())
    } else {
        GitReference::Rev(revision.to_owned())
    }
}

/// The Cargo source identity of `repository` at `reference`, resolved to
/// `precise`.
fn git_source_with_reference(repository: &str, reference: &GitReference, precise: &str) -> String {
    let query = match reference {
        GitReference::Branch(branch) => format!("branch={branch}"),
        GitReference::Tag(tag) => format!("tag={tag}"),
        GitReference::Rev(revision) => format!("rev={revision}"),
    };
    format!("git+{repository}?{query}#{precise}")
}

/// The Cargo source identity a generated manifest resolving `repository` at
/// `revision` produces for `channel`.
fn generated_git_source(
    channel: FrameworkChannel,
    repository: &str,
    revision: &str,
    framework_repository: &str,
) -> String {
    let reference = generated_git_reference(channel, repository, revision, framework_repository);
    git_source_with_reference(repository, &reference, revision)
}

/// A git URL in the spelling Cargo canonicalizes sources to: the query,
/// fragment, `.git` suffix and trailing slash carry no meaning.
pub(crate) fn canonical_git_url(url: &str) -> &str {
    let url = url.split(['?', '#']).next().unwrap_or_default();
    url.trim_end_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches('/')
}

/// Whether two URLs name the same git source — `repo?branch=dev`, `repo.git`
/// and `repo` canonicalize to one source, so a `[patch]` table keyed on any
/// of them patches the framework repository itself.
fn same_git_source(source: &str, repository: &str) -> bool {
    canonical_git_url(source) == canonical_git_url(repository)
}

#[cfg(test)]
mod tests {
    use test_fixtures::{
        dev_framework, nightly_framework, package, stable_framework, test_lock,
        write_apple_pathless_checkout, write_local_checkout,
    };

    use super::*;

    /// The persisted framework selection, the certified `Water.lock`, and the
    /// generated hydrolysis backend's resolved `cargo metadata` graph, all
    /// captured from a real `water create`/`water build` on the recorded `dev`
    /// revision (#203). The captures under `tests/fixtures/dev_channel/` are
    /// trimmed to the subgraph the predicates exercise by
    /// `tests/fixtures/dev_channel/slim.py` — record a fresh `water create` +
    /// `water build` into a scratch directory and run
    /// `python3 slim.py --capture <dir> --out tests/fixtures/dev_channel`
    /// when `dev` moves on.
    #[test]
    fn a_fresh_dev_channel_project_reports_no_lock_conflicts() {
        #[derive(Deserialize)]
        struct Manifest {
            framework: ResolvedFramework,
        }
        let manifest: Manifest =
            toml::from_str(include_str!("../../tests/fixtures/dev_channel/Water.toml")).unwrap();
        let metadata: cargo_metadata::Metadata = serde_json::from_str(include_str!(
            "../../tests/fixtures/dev_channel/hydrolysis-backend.metadata.json"
        ))
        .unwrap();
        manifest
            .framework
            .validate_dependencies(
                &metadata,
                include_bytes!("../../tests/fixtures/dev_channel/Water.lock"),
            )
            .expect("a fresh dev-channel resolution replaces no locked package");
    }

    /// A fixture package row — `(name, version, id, source,
    /// declared-dependencies)` — where `source` `None` spells a workspace
    /// member or path package, the project's own crates.
    type SplitPackage<'a> = (
        &'a str,
        &'a str,
        &'a str,
        Option<&'a str>,
        Vec<(&'a str, &'a str)>,
    );

    /// A `cargo metadata` graph fixture for the re-export split check:
    /// `packages` as `(name, version, id, source, declared-dependencies)`
    /// rows, `edges` mapping each node id to its resolved `(name, pkg)`
    /// dep edges, and `build_edges` marking edges that carry only the
    /// `build` dep-kind.
    fn split_graph_metadata(
        packages: Vec<SplitPackage<'_>>,
        edges: Vec<(&str, Vec<(&str, &str)>)>,
        build_edges: &[(&str, &str)],
    ) -> cargo_metadata::Metadata {
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let packages: Vec<_> = packages
            .into_iter()
            .map(|(name, version, id, source, dependencies)| {
                serde_json::json!({
                    "name": name,
                    "version": version,
                    "id": id,
                    "source": source,
                    "dependencies": dependencies
                        .iter()
                        .map(|(name, req)| serde_json::json!({
                            "name": name,
                            "source": registry,
                            "req": req,
                            "kind": null,
                            "optional": false,
                            "uses_default_features": true,
                            "features": [],
                            "target": null,
                            "rename": null,
                            "registry": null,
                            "path": null
                        }))
                        .collect::<Vec<_>>(),
                    "targets": [],
                    "features": {},
                    "manifest_path": "/project/Cargo.toml",
                    "edition": "2024"
                })
            })
            .collect();
        let nodes: Vec<_> = edges
            .into_iter()
            .map(|(id, deps)| {
                serde_json::json!({
                    "id": id,
                    "deps": deps
                        .iter()
                        .map(|(name, pkg)| serde_json::json!({
                            "name": name,
                            "pkg": pkg,
                            "dep_kinds": [{
                                "kind": if build_edges.contains(&(id, *pkg)) {
                                    "build"
                                } else {
                                    "normal"
                                },
                                "target": null
                            }]
                        }))
                        .collect::<Vec<_>>(),
                    "dependencies": deps
                        .iter()
                        .map(|(_, pkg)| pkg)
                        .collect::<Vec<_>>(),
                    "features": []
                })
            })
            .collect();
        serde_json::from_value::<cargo_metadata::Metadata>(serde_json::json!({
            "version": 1,
            "packages": packages,
            "workspace_members": [],
            "resolve": {"nodes": nodes, "root": null},
            "workspace_root": "/project",
            "target_directory": "/project/target",
            "workspace_metadata": {}
        }))
        .unwrap()
    }

    /// A project that declares a crate the facade re-exports resolves a
    /// second copy beside the framework's own when the requirements are
    /// semver-incompatible; the error names the project's dependency
    /// entry, the framework's version and the facade re-export (#1933).
    #[test]
    fn a_split_reexported_dependency_names_the_entry_and_the_reexport() {
        let mut framework = dev_framework();
        framework.metadata.insert(
            "reexported-dependencies".to_owned(),
            toml::toml! { nami = "waterui::reactive" }.into(),
        );
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let waterui = format!(
            "git+{}?rev={}#waterui@0.5.2",
            framework_repository(),
            'a'.to_string().repeat(40)
        );
        let metadata = |app_nami: &str, app_req: &str| {
            split_graph_metadata(
                vec![
                    ("app", "0.1.0", "app", None, vec![("nami", app_req)]),
                    ("waterui", "0.5.2", &waterui, Some("git"), vec![]),
                    ("nami", "0.13.0", "nami-13", Some(registry), vec![]),
                    ("nami", "0.11.2", "nami-11", Some(registry), vec![]),
                    ("nami", "0.10.0", "nami-10", Some(registry), vec![]),
                    ("dep-lib", "1.0.0", "dep-lib", Some(registry), vec![]),
                ],
                vec![
                    ("app", vec![("nami", app_nami)]),
                    (&waterui, vec![("nami", "nami-13")]),
                    // A third-party crate carrying its own older nami is an
                    // internal copy — it never meets the framework's types.
                    ("dep-lib", vec![("nami", "nami-10")]),
                    ("nami-13", vec![]),
                    ("nami-11", vec![]),
                    ("nami-10", vec![]),
                ],
                &[],
            )
        };
        let error = framework
            .validate_public_api_dependencies(&metadata("nami-11", "^0.11.1"))
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains("nami = \"^0.11.1\""), "{message}");
        assert!(message.contains("0.11.2"), "{message}");
        assert!(message.contains("0.13.0"), "{message}");
        assert!(message.contains("waterui::reactive"), "{message}");
        assert!(
            !message.contains("dep-lib"),
            "a third-party's internal copy is not the project's error: {message}"
        );
        // An edge resolving to the package the framework carries is the
        // unified graph cargo produces for a compatible requirement.
        framework
            .validate_public_api_dependencies(&metadata("nami-13", "^0.13"))
            .expect("a requirement unifying with the framework's copy splits nothing");
    }

    /// The re-export check fires only where the split reaches project code:
    /// a second copy reachable solely through a sourced dependency is that
    /// dependency's own build, and a build-only edge feeds a build script's
    /// graph — neither meets the framework's types.
    #[test]
    fn a_reexported_dependency_split_outside_project_code_is_ignored() {
        let mut framework = dev_framework();
        framework.metadata.insert(
            "reexported-dependencies".to_owned(),
            toml::toml! { nami = "waterui::reactive" }.into(),
        );
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let waterui = format!(
            "git+{}?rev={}#waterui@0.5.2",
            framework_repository(),
            'a'.to_string().repeat(40)
        );
        let metadata = split_graph_metadata(
            vec![
                ("app", "0.1.0", "app", None, vec![("nami", "^0.11.1")]),
                ("waterui", "0.5.2", &waterui, Some("git"), vec![]),
                ("nami", "0.13.0", "nami-13", Some(registry), vec![]),
                ("nami", "0.11.2", "nami-11", Some(registry), vec![]),
            ],
            vec![
                ("app", vec![("nami", "nami-11")]),
                (&waterui, vec![("nami", "nami-13")]),
                ("nami-13", vec![]),
                ("nami-11", vec![]),
            ],
            // The app's edge is build-only: a build script's own nami.
            &[("app", "nami-11")],
        );
        framework
            .validate_public_api_dependencies(&metadata)
            .expect("a build-only edge feeds no app-facing types");
        // A selection resolved before the key existed declares nothing.
        framework.metadata.remove("reexported-dependencies");
        framework
            .validate_public_api_dependencies(&split_graph_metadata(
                vec![
                    ("app", "0.1.0", "app", None, vec![("nami", "^0.11.1")]),
                    ("waterui", "0.5.2", &waterui, Some("git"), vec![]),
                    ("nami", "0.13.0", "nami-13", Some(registry), vec![]),
                    ("nami", "0.11.2", "nami-11", Some(registry), vec![]),
                ],
                vec![
                    ("app", vec![("nami", "nami-11")]),
                    (&waterui, vec![("nami", "nami-13")]),
                    ("nami-13", vec![]),
                    ("nami-11", vec![]),
                ],
                &[],
            ))
            .expect("a selection without the key carries no re-export set");
    }

    /// A project whose resolution carries none of the selected framework
    /// source fails naming the selected revision, the revision the resolved
    /// lock carries for the framework repository — or that it carries none —
    /// and the `water channel` command that re-pins the project (#236).
    #[test]
    fn a_divergent_framework_resolution_names_the_revisions_and_the_command() {
        let repository = framework_repository();
        let selected = 'a'.to_string().repeat(40);
        let resolved = 'b'.to_string().repeat(40);
        let contents = test_lock().to_string();
        let mut framework = dev_framework();
        framework.source = Source::Dev {
            repository: repository.to_owned(),
            revision: selected.clone(),
            lock_sha256: hex::encode(Sha256::digest(contents.as_bytes())),
        };
        let package = |name: &str, version: &str, source: &str| {
            serde_json::json!({
                "name": name,
                "version": version,
                "id": source,
                "source": source,
                "dependencies": [],
                "targets": [],
                "features": {},
                "manifest_path": "/project/Cargo.toml",
                "edition": "2024"
            })
        };
        let metadata = |packages: serde_json::Value| {
            serde_json::from_value::<cargo_metadata::Metadata>(serde_json::json!({
                "version": 1,
                "packages": packages,
                "workspace_members": [],
                "resolve": {"nodes": [], "root": null},
                "workspace_root": "/project",
                "target_directory": "/project/target",
                "workspace_metadata": {}
            }))
            .unwrap()
        };
        // The resolved lock carries the framework repository at another
        // revision than the selection records.
        let error = framework
            .validate_dependencies(
                &metadata(serde_json::json!([package(
                    "waterui",
                    "0.5.2",
                    &format!("git+{repository}?rev={resolved}#{resolved}")
                )])),
                contents.as_bytes(),
            )
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains(&selected), "{message}");
        assert!(message.contains(&resolved), "{message}");
        assert!(message.contains("water channel dev"), "{message}");
        // The resolved lock carries no framework revision at all.
        let error = framework
            .validate_dependencies(
                &metadata(serde_json::json!([package(
                    "serde",
                    "1.0.0",
                    "registry+https://github.com/rust-lang/crates.io-index"
                )])),
                contents.as_bytes(),
            )
            .unwrap_err();
        let message = error.to_string();
        assert!(message.contains(&selected), "{message}");
        assert!(message.contains("no framework revision"), "{message}");
        assert!(message.contains("water channel dev"), "{message}");
    }

    /// A `Water.lock` that no longer hashes to the checksum the selection
    /// records fails naming the channel and the selected revision, the
    /// recorded and the found checksums, and the `water channel` command
    /// that writes the pair again — `dev --rev` re-pinning the recorded
    /// revision on dev, a `nightly` re-resolution on nightly (#1814).
    #[test]
    fn a_mismatched_water_lock_names_the_checksums_and_the_command() {
        let contents = test_lock().to_string();
        let found = hex::encode(Sha256::digest(contents.as_bytes()));
        for framework in [dev_framework(), nightly_framework()] {
            let (revision, recorded, command) = match &framework.source {
                Source::Dev {
                    revision,
                    lock_sha256,
                    ..
                } => (
                    revision.clone(),
                    lock_sha256.clone(),
                    format!("water channel dev --rev {revision}"),
                ),
                Source::Nightly {
                    revision,
                    lock_sha256,
                    ..
                } => (
                    revision.clone(),
                    lock_sha256.clone(),
                    "water channel nightly".to_owned(),
                ),
                _ => unreachable!("dev and nightly selections only"),
            };
            let message = framework
                .cargo_lock(contents.as_bytes())
                .unwrap_err()
                .to_string();
            assert!(message.contains(&revision), "{message}");
            assert!(message.contains(&recorded), "{message}");
            assert!(message.contains(&found), "{message}");
            assert!(message.contains(&command), "{message}");
        }
    }

    /// `water create` seeds the generated crate's lock the way the build
    /// does — `seed_lockfile` writes the channel's certified pins over the
    /// project's — so the create-time resolution the scan performs can never
    /// write a `Cargo.lock` whose `accesskit` family splits across two
    /// incompatible generations, the seed `water build` then could not
    /// resolve (#203). Built from the same `seed_lockfile` call the scan
    /// makes; the resolved lock is the fixture a real create + build
    /// recorded, trimmed by `tests/fixtures/dev_channel/slim.py` (see the
    /// sibling test's doc comment for how to re-cut it).
    #[test]
    fn the_create_time_seed_resolves_one_accesskit_generation() {
        #[derive(Deserialize)]
        struct Manifest {
            framework: ResolvedFramework,
        }
        let manifest: Manifest =
            toml::from_str(include_str!("../../tests/fixtures/dev_channel/Water.toml")).unwrap();
        let canonical = manifest
            .framework
            .canonical_lock_of(
                include_bytes!("../../tests/fixtures/dev_channel/Water.lock").to_vec(),
            )
            .unwrap();
        let project: Lockfile = include_str!("../../tests/fixtures/dev_channel/Cargo.lock")
            .parse()
            .unwrap();

        smol::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let lockfile = dir.path().join("project.lock");
            smol::fs::write(&lockfile, project.to_string())
                .await
                .unwrap();
            let crate_dir = dir.path().join("backends/hydrolysis");
            smol::fs::create_dir_all(&crate_dir).await.unwrap();

            crate::templates::seed_lockfile(&crate_dir, &lockfile, Some(&canonical))
                .await
                .unwrap();
            let seed: Lockfile = smol::fs::read_to_string(crate_dir.join("Cargo.lock"))
                .await
                .unwrap()
                .parse()
                .unwrap();
            for pin in &canonical.lock().unwrap().packages {
                assert!(
                    seed.packages.contains(pin),
                    "the seed must carry the certified identity of {}",
                    pin.name
                );
            }
            // `accesskit_winit` is a name the certified lock does not record:
            // the seed leaves it for the resolution to pick compatibly.
            assert!(
                !seed
                    .packages
                    .iter()
                    .any(|package| package.name.as_str() == "accesskit_winit")
            );

            // The resolution that seed produced: every dependency edge lands
            // on a package the lock records — a family split across
            // generations could not satisfy all of them.
            let resolved: Lockfile =
                include_str!("../../tests/fixtures/dev_channel/hydrolysis-backend.lock")
                    .parse()
                    .unwrap();
            for package in &resolved.packages {
                for dependency in &package.dependencies {
                    assert!(
                        resolved.packages.iter().any(|p| dependency.matches(p)),
                        "{} names {}, which no package in the lock provides",
                        package.name,
                        dependency
                    );
                }
            }
        });
    }

    #[test]
    fn a_second_major_beside_the_locked_one_is_an_addition_not_a_change() {
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let allowed: BTreeSet<_> = [("annotate-snippets", "0.12.16"), ("toml", "0.9.5")]
            .into_iter()
            .map(|(name, version)| LockedPackage {
                name: name.to_owned(),
                version: version.to_owned(),
                source: Some(registry.to_owned()),
            })
            .collect();
        let resolved = |name: &str, version: &str| {
            replaces_locked_package(
                &allowed,
                name,
                &semver::Version::parse(version).unwrap(),
                Some(registry),
            )
        };
        assert!(
            !resolved("annotate-snippets", "0.12.16"),
            "the locked entry itself"
        );
        assert!(
            !resolved("annotate-snippets", "0.11.5"),
            "bindgen's 0.11 line coexists with the locked 0.12"
        );
        assert!(
            !resolved("bincode", "2.0.1"),
            "a name the project never locked"
        );
        assert!(
            resolved("toml", "0.9.8"),
            "the locked 0.9.5 moved within its caret range"
        );
        assert!(
            resolved("annotate-snippets", "0.12.20"),
            "the locked 0.12.16 moved"
        );
    }

    /// The generated crate's lock seed is one resolution: a name the
    /// pinned framework lock records resolves only to the identities the
    /// channel certifies — the union seed handed Cargo the project's
    /// divergent `wasm-bindgen`/`js-sys` pair beside the pin and no
    /// resolution then satisfied `Water.lock` (#177) — while a name the
    /// canonical lock does not record keeps the project's entries, the
    /// previous lock filling the resolution slots neither occupies.
    #[test]
    fn the_seed_resolves_a_canonical_name_to_the_pinned_identity() {
        let registry = Some("registry+https://github.com/rust-lang/crates.io-index");
        let lock = |packages| Lockfile {
            packages,
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let canonical = lock(vec![
            package("wasm-bindgen", "0.2.128", registry),
            package("js-sys", "0.3.128", registry),
            package("cc", "1.4.5", registry),
        ]);
        let project = lock(vec![
            package("app", "0.1.0", None),
            package("wasm-bindgen", "0.2.105", registry),
            package("js-sys", "0.3.105", registry),
            package("cc", "1.4.7", registry),
            package("annotate-snippets", "0.12.16", registry),
            package("toml", "0.9.5", registry),
        ]);
        let previous = lock(vec![
            package("wasm-bindgen", "0.2.105", registry),
            package("annotate-snippets", "0.11.5", registry),
            package("bindgen", "0.72.0", registry),
        ]);

        let seed = seed_packages(Some(&canonical), &project, Some(&previous));
        let versions = |name: &str| {
            let mut versions: Vec<_> = seed
                .iter()
                .filter(|package| package.name.as_str() == name)
                .map(|package| package.version.to_string())
                .collect();
            versions.sort();
            versions
        };
        assert_eq!(versions("wasm-bindgen"), ["0.2.128"]);
        assert_eq!(versions("js-sys"), ["0.3.128"]);
        assert_eq!(versions("cc"), ["1.4.5"]);
        assert_eq!(versions("app"), ["0.1.0"]);
        assert_eq!(versions("toml"), ["0.9.5"]);
        // The previous lock's `annotate-snippets` sits in another caret
        // family than the project's 0.12 — a different resolution slot,
        // not a moved pin — so it still seeds beside the project's
        // entry: a second range the managed crate resolved stays.
        assert_eq!(versions("annotate-snippets"), ["0.11.5", "0.12.16"]);
        assert_eq!(versions("bindgen"), ["0.72.0"]);

        // Without a canonical lock — the stable channel — every input
        // entry still seeds, one resolution per recorded identity.
        let seed = seed_packages(None, &project, Some(&previous));
        assert!(seed.iter().any(|package| {
            package.name.as_str() == "wasm-bindgen" && package.version.to_string() == "0.2.105"
        }));
        assert_eq!(seed.iter().filter(|p| p.name.as_str() == "app").count(), 1);
    }

    fn publish_local_registry_crate(
        registry_dir: &Path,
        name: &str,
        version: &str,
        deps: &[(&str, &str, bool)],
        features: &[(&str, &[&str])],
    ) -> String {
        use std::fmt::Write as _;
        use std::io::Write as _;

        let mut manifest =
            format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n");
        if !features.is_empty() {
            manifest.push_str("[features]\n");
            for (feature, targets) in features {
                let _ = writeln!(manifest, "{feature} = {targets:?}");
            }
        }
        manifest.push_str("[dependencies]\n");
        for (dep_name, req, optional) in deps {
            if *optional {
                let _ = writeln!(
                    manifest,
                    "{dep_name} = {{ version = \"{req}\", optional = true }}"
                );
            } else {
                let _ = writeln!(manifest, "{dep_name} = \"{req}\"");
            }
        }

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        {
            let mut archive = tar::Builder::new(&mut gz);
            let mut append = |rel: &str, bytes: &[u8]| {
                let mut header = tar::Header::new_gnu();
                header.set_size(bytes.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                archive
                    .append_data(&mut header, format!("{name}-{version}/{rel}"), bytes)
                    .expect("append tarball entry");
            };
            append("Cargo.toml", manifest.as_bytes());
            append("src/lib.rs", b"");
            archive.finish().expect("finish tarball");
        }
        let crate_bytes = gz.finish().expect("finish gzip");
        let checksum = hex::encode(Sha256::digest(&crate_bytes));
        std::fs::write(
            registry_dir.join(format!("{name}-{version}.crate")),
            &crate_bytes,
        )
        .expect("write .crate");

        let index_dir = registry_dir
            .join("index")
            .join(&name[..2])
            .join(&name[2..4]);
        std::fs::create_dir_all(&index_dir).expect("create crate index dir");
        let index_deps: Vec<serde_json::Value> = deps
            .iter()
            .map(|(dep_name, req, optional)| {
                serde_json::json!({
                    "name": dep_name,
                    "req": req,
                    "features": [],
                    "optional": optional,
                    "default_features": true,
                    "target": null,
                    "kind": "normal",
                })
            })
            .collect();
        let index_features: serde_json::Map<String, serde_json::Value> = features
            .iter()
            .map(|(k, v)| ((*k).to_string(), serde_json::json!(v)))
            .collect();
        let entry = serde_json::json!({
            "name": name,
            "vers": version,
            "deps": index_deps,
            "cksum": checksum,
            "features": index_features,
            "yanked": false,
        });
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(index_dir.join(name))
            .expect("open index file");
        writeln!(file, "{entry}").expect("append index entry");
        checksum
    }

    #[test]
    fn seed_drops_project_dependents_of_downgraded_canonical_slots() {
        let registry = Some("registry+https://github.com/rust-lang/crates.io-index");
        let lock = |packages| Lockfile {
            packages,
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let dep = |pkg: &cargo_lock::Package| LockedDependency::from(pkg);

        let webpki_10 = package("webpki-roots", "1.0.10", registry);
        let webpki_12 = package("webpki-roots", "1.0.12", registry);
        let serde_228 = package("serde", "1.0.228", registry);
        let mut zenwave = package("zenwave", "0.12.0", registry);
        zenwave.dependencies.push(dep(&webpki_12));
        let mut app = package("app", "0.1.0", None);
        app.dependencies.push(dep(&zenwave));
        app.dependencies.push(dep(&serde_228));

        let canonical = lock(vec![webpki_10]);
        let project = lock(vec![app, zenwave, webpki_12, serde_228]);

        let seeded = seed_packages(Some(&canonical), &project, None);
        let names: Vec<&str> = seeded.iter().map(|pkg| pkg.name.as_str()).collect();
        assert!(
            names.contains(&"webpki-roots"),
            "canonical pin stays: {names:?}"
        );
        assert!(
            names.contains(&"serde"),
            "unrelated project pin stays: {names:?}"
        );
        assert!(
            !names.contains(&"zenwave"),
            "dependent of downgraded slot must be unlocked for Cargo to resolve: {names:?}"
        );
        assert!(
            !names.contains(&"app"),
            "transitive dependent of downgraded slot must be unlocked: {names:?}"
        );
    }

    #[test]
    fn seeded_companion_lock_allows_semver_compatible_transitive_update() {
        let tempdir = tempfile::tempdir().expect("tempdir for local registry");
        let registry_dir = tempdir.path().join("registry");
        std::fs::create_dir_all(registry_dir.join("index")).expect("create index dir");

        let c10 = publish_local_registry_crate(&registry_dir, "shared-roots", "1.0.10", &[], &[]);
        let c12 = publish_local_registry_crate(&registry_dir, "shared-roots", "1.0.12", &[], &[]);
        let cu = publish_local_registry_crate(
            &registry_dir,
            "fake-ureq",
            "3.5.0",
            &[("shared-roots", "^1.0.10", false)],
            &[],
        );
        let cc = publish_local_registry_crate(
            &registry_dir,
            "fake-cef",
            "0.1.0",
            &[("fake-ureq", "^3", false)],
            &[],
        );
        let ca = publish_local_registry_crate(
            &registry_dir,
            "apple-backend",
            "0.1.0",
            &[("fake-cef", "0.1.0", true)],
            &[("webview-cef", &["dep:fake-cef"])],
        );
        let cz = publish_local_registry_crate(
            &registry_dir,
            "fake-zenwave",
            "0.12.0",
            &[("shared-roots", "^1.0.11", false)],
            &[],
        );

        let user_app = tempdir.path().join("user-app");
        std::fs::create_dir_all(user_app.join("src")).expect("create user-app");
        std::fs::write(
            user_app.join("Cargo.toml"),
            "[package]\nname = \"user-app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\nfake-zenwave = \"0.12.0\"\n",
        )
        .expect("write user-app manifest");
        std::fs::write(user_app.join("src/lib.rs"), "").expect("write user-app lib");

        let companion = tempdir.path().join("companion");
        std::fs::create_dir_all(companion.join("src")).expect("create companion");
        std::fs::create_dir_all(companion.join(".cargo")).expect("create .cargo");
        std::fs::write(
            companion.join(".cargo/config.toml"),
            format!(
                "[source.crates-io]\nreplace-with = \"local\"\n[source.local]\nlocal-registry = {:?}\n",
                registry_dir.to_string_lossy()
            ),
        )
        .expect("write cargo config");
        std::fs::write(
            companion.join("Cargo.toml"),
            "[package]\nname = \"companion\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [features]\nwebview-cef = [\"apple-backend/webview-cef\"]\n\
             [dependencies]\nuser-app = { path = \"../user-app\" }\napple-backend = \"0.1.0\"\n",
        )
        .expect("write companion manifest");
        std::fs::write(companion.join("src/lib.rs"), "").expect("write companion lib");

        let reg = "registry+https://github.com/rust-lang/crates.io-index";
        let canonical_lock: Lockfile = format!(
            "version = 4\n\
             [[package]]\nname = \"apple-backend\"\nversion = \"0.1.0\"\nsource = \"{reg}\"\nchecksum = \"{ca}\"\ndependencies = [\"fake-cef\"]\n\
             [[package]]\nname = \"fake-cef\"\nversion = \"0.1.0\"\nsource = \"{reg}\"\nchecksum = \"{cc}\"\ndependencies = [\"fake-ureq\"]\n\
             [[package]]\nname = \"fake-ureq\"\nversion = \"3.5.0\"\nsource = \"{reg}\"\nchecksum = \"{cu}\"\ndependencies = [\"shared-roots\"]\n\
             [[package]]\nname = \"shared-roots\"\nversion = \"1.0.10\"\nsource = \"{reg}\"\nchecksum = \"{c10}\"\n"
        )
        .parse()
        .expect("parse canonical lock");
        let project_lock: Lockfile = format!(
            "version = 4\n\
             [[package]]\nname = \"fake-zenwave\"\nversion = \"0.12.0\"\nsource = \"{reg}\"\nchecksum = \"{cz}\"\ndependencies = [\"shared-roots\"]\n\
             [[package]]\nname = \"shared-roots\"\nversion = \"1.0.12\"\nsource = \"{reg}\"\nchecksum = \"{c12}\"\n\
             [[package]]\nname = \"user-app\"\nversion = \"0.1.0\"\ndependencies = [\"fake-zenwave\"]\n"
        )
        .parse()
        .expect("parse project lock");

        let mut merged = project_lock.clone();
        merged.packages = seed_packages(Some(&canonical_lock), &project_lock, None);
        std::fs::write(companion.join("Cargo.lock"), merged.to_string())
            .expect("write seeded lock");

        let mut command = cargo_metadata::MetadataCommand::new();
        command.manifest_path(companion.join("Cargo.toml"));
        command.current_dir(&companion);
        command.features(cargo_metadata::CargoOpt::AllFeatures);
        let metadata = smol::block_on(Host::current().cargo_metadata(&command))
            .expect("cargo metadata --all-features must resolve semver-compatible update");
        let resolved_roots = metadata
            .packages
            .iter()
            .find(|pkg| pkg.name == "shared-roots")
            .expect("shared-roots resolved");
        assert_eq!(resolved_roots.version, semver::Version::new(1, 0, 12));
    }

    /// A `cargo update -p serde` in the project re-pins the name: the seed
    /// carries the project's new pin, and the previous managed lock's stale
    /// entry — which a union keyed on the locked identity would have kept
    /// beside it — drops. Entries only the managed crate resolved stay.
    #[test]
    fn the_seed_lets_a_project_update_replace_the_previous_pin() {
        let registry = Some("registry+https://github.com/rust-lang/crates.io-index");
        let lock = |packages| Lockfile {
            packages,
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let project = lock(vec![
            package("app", "0.1.0", None),
            package("serde", "1.0.228", registry),
        ]);
        let previous = lock(vec![
            package("serde", "1.0.219", registry),
            package("backend-only-dep", "0.3.0", registry),
        ]);

        let seed = seed_packages(None, &project, Some(&previous));
        let versions = |name: &str| {
            let mut versions: Vec<_> = seed
                .iter()
                .filter(|package| package.name.as_str() == name)
                .map(|package| package.version.to_string())
                .collect();
            versions.sort();
            versions
        };
        assert_eq!(versions("serde"), ["1.0.228"]);
        assert_eq!(versions("backend-only-dep"), ["0.3.0"]);
        assert_eq!(versions("app"), ["0.1.0"]);
    }

    /// The previous managed lock can carry a second compatible range of a
    /// name the project locks — `syn` 1 beside the project's `syn` 2, a
    /// dependency only the managed crate resolved. Same-family precedence
    /// does not apply across ranges: the project's `syn` 2 occupies the
    /// `^2` slot, so the previous `syn` 1 pin keeps seeding the slot it
    /// owns instead of dropping as a superseded pin.
    #[test]
    fn the_seed_keeps_a_previous_pin_in_another_compatible_range() {
        let registry = Some("registry+https://github.com/rust-lang/crates.io-index");
        let lock = |packages| Lockfile {
            packages,
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let project = lock(vec![
            package("app", "0.1.0", None),
            package("syn", "2.0.106", registry),
        ]);
        let previous = lock(vec![
            package("syn", "1.0.109", registry),
            package("syn", "2.0.100", registry),
        ]);

        let seed = seed_packages(None, &project, Some(&previous));
        let mut versions: Vec<_> = seed
            .iter()
            .filter(|package| package.name.as_str() == "syn")
            .map(|package| package.version.to_string())
            .collect();
        versions.sort();
        // The `^2` slot resolves to the project's pin — the previous
        // lock's stale 2.0.100 drops — while the `^1` slot keeps the only
        // entry any lock names for it.
        assert_eq!(versions, ["1.0.109", "2.0.106"]);
    }

    /// A `?branch=` dependency's locked `#<commit>` moves with every push:
    /// Cargo's own `SourceId` comparison ignores that fragment, so the
    /// project's commit and the previous lock's stale commit are the same
    /// resolution slot — the seed keeps only the project's entry, never
    /// both commits of the tracked branch.
    #[test]
    fn the_seed_compares_git_sources_without_the_precise_commit() {
        let lock = |packages| Lockfile {
            packages,
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let commit_b = "b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1";
        let commit_a = "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0";
        let project = lock(vec![
            package("app", "0.1.0", None),
            package(
                "kit",
                "0.4.2",
                Some(&format!(
                    "git+https://github.com/water-rs/kit?branch=main#{commit_b}"
                )),
            ),
        ]);
        let previous = lock(vec![package(
            "kit",
            "0.4.2",
            Some(&format!(
                "git+https://github.com/water-rs/kit?branch=main#{commit_a}"
            )),
        )]);

        let seed = seed_packages(None, &project, Some(&previous));
        let kits: Vec<_> = seed
            .iter()
            .filter(|package| package.name.as_str() == "kit")
            .collect();
        assert_eq!(kits.len(), 1, "one slot keeps one entry: {kits:?}");
        let source = kits[0]
            .source
            .as_ref()
            .expect("a git dependency carries a source")
            .to_string();
        assert!(
            source.ends_with(&format!("#{commit_b}")),
            "the project's commit seeds, not the stale one: {source}"
        );
    }

    #[test]
    fn the_seed_respects_a_git_patch_used_only_by_the_managed_crate() {
        let current = package(
            "kit",
            "0.4.0",
            Some(
                "git+https://github.com/water-rs/waterkit?branch=main#751b631202fb655046c56858ee3e2ac68c46c629",
            ),
        );
        let stale = package(
            "kit",
            "0.4.0",
            Some(
                "git+https://github.com/water-rs/waterkit?branch=main#04ead0e90e926b1e5ba926c4733a383ed67c028c",
            ),
        );
        let mut project = lockfile(Vec::new());
        // An unused patch retains the precise revision, unlike an edge
        // created by LockedDependency::from(&package).
        project.patch.unused.push(LockedDependency {
            name: current.name.clone(),
            version: current.version.clone(),
            source: current.source.clone(),
        });
        let other = package("other", "1.0.0", None);
        let parent = package_with_deps("backend", "0.1.0", None, &[&stale]);
        let previous = lockfile(vec![stale, parent, other.clone()]);

        assert_eq!(
            seed_packages(None, &project, Some(&previous)),
            std::slice::from_ref(&other)
        );
        assert_eq!(
            seed_packages(None, &project, None),
            [] as [cargo_lock::Package; 0]
        );
        let cached = lockfile(vec![current.clone()]);
        assert_eq!(
            seed_packages(None, &project, Some(&cached)),
            cached.packages
        );
        assert_eq!(
            seed_packages(Some(&cached), &project, Some(&previous)),
            [current, other]
        );
    }

    /// The divergence hydroterm hit: the previous generated lock, the
    /// channel's `Water.lock` and the application's `Cargo.lock` all record
    /// `accesskit`, at `0.25.0`, `0.25.0` and `0.25.1` respectively — three
    /// locks, one caret family, two identities. The union seed kept the
    /// application entry beside the pinned one, and Cargo could not satisfy
    /// both the pinned identity and the edges that named the other version.
    /// The seed must carry only the canonical identity for a resolution
    /// slot the channel records — a different caret family is a different
    /// slot, not a divergent pin.
    #[test]
    fn the_seed_drops_a_projects_divergent_patch_of_a_canonical_name() {
        let registry = Some("registry+https://github.com/rust-lang/crates.io-index");
        let lock = |packages| Lockfile {
            packages,
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let canonical = lock(vec![
            package("accesskit", "0.25.0", registry),
            package("dirs", "6.0.0", registry),
        ]);
        let project = lock(vec![
            package("app", "0.1.0", None),
            package("accesskit", "0.25.1", registry),
            package("dirs", "7.0.0", registry),
        ]);
        let previous = lock(vec![
            package("accesskit", "0.25.0", registry),
            package("aither", "0.12.0", registry),
        ]);

        let seed = seed_packages(Some(&canonical), &project, Some(&previous));
        let versions = |name: &str| {
            let mut versions: Vec<_> = seed
                .iter()
                .filter(|package| package.name.as_str() == name)
                .map(|package| package.version.to_string())
                .collect();
            versions.sort();
            versions
        };
        // A caret family the channel records resolves to its certified
        // identity alone — the project's divergent 0.25.1 and the previous
        // lock's duplicate 0.25.0 cannot both enter the seed.
        assert_eq!(versions("accesskit"), ["0.25.0"]);
        // The project's second major is a different resolution slot, not a
        // divergent pin: `dirs` 7 stays beside the framework's 6, the same
        // `syn` 1 beside `syn` 2 case a previous lock can carry.
        assert_eq!(versions("dirs"), ["6.0.0", "7.0.0"]);
        // Names only the previous generated lock knew stay seeded.
        assert_eq!(versions("aither"), ["0.12.0"]);
        assert_eq!(versions("app"), ["0.1.0"]);
    }

    /// A pinned repository's lock folds into the channel lock under the same
    /// rule the seed applies to the project lock: one resolution, the
    /// framework's entry winning every name it records in the same caret
    /// family. The union merge let a foreign `wasm-bindgen 0.2.128` stand
    /// beside the framework's 0.2.129 — the lockstep split #177 reserved for
    /// the seed — so the merged lock keeps the foreign-only package, drops
    /// the displaced copy, and resolves the foreign dependent's edge to the
    /// framework's entry. A caret family the framework does not record is
    /// no collision: the foreign `rand 0.7.3` stays beside the framework's
    /// `rand 0.8.5`, as Cargo keeps two majors of one name, and the edge
    /// onto it stays put (#1865).
    #[test]
    fn the_merged_lock_resolves_every_foreign_edge_to_a_carried_package() {
        let registry = Some("registry+https://github.com/rust-lang/crates.io-index");
        let lock = |packages| Lockfile {
            packages,
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let mut framework_dependent = package("waterui", "0.6.0", None);
        framework_dependent.dependencies = vec![LockedDependency::from(&package(
            "wasm-bindgen",
            "0.2.129",
            registry,
        ))];
        let framework = lock(vec![
            package("wasm-bindgen", "0.2.129", registry),
            package("rand", "0.8.5", registry),
            framework_dependent,
        ]);
        let mut foreign_dependent = package(
            "foreign-dependent",
            "1.0.0",
            Some(&format!(
                "git+https://github.com/water-rs/kit?rev={0}#{0}",
                'b'.to_string().repeat(40)
            )),
        );
        foreign_dependent.dependencies = vec![
            LockedDependency::from(&package("wasm-bindgen", "0.2.128", registry)),
            LockedDependency::from(&package("rand", "0.7.3", registry)),
        ];
        let foreign = vec![
            package("wasm-bindgen", "0.2.128", registry),
            package("rand", "0.7.3", registry),
            foreign_dependent,
            package("foreign-only", "2.0.0", registry),
        ];
        let mut source = Source::Dev {
            repository: framework_repository().to_owned(),
            revision: 'a'.to_string().repeat(40),
            lock_sha256: String::new(),
        };

        let merged_bytes = merge_foreign_lock(
            &framework,
            framework.to_string().into_bytes(),
            foreign,
            &mut source,
        );
        let text = String::from_utf8(merged_bytes).unwrap();
        let merged: Lockfile = text
            .parse()
            .expect("the written lock parses as a Cargo.lock");

        // The channel owns the name: exactly one `wasm-bindgen` entry, the
        // framework's — cargo spells the edge bare once it is unambiguous.
        let versions = |name: &str| {
            merged
                .packages
                .iter()
                .filter(|package| package.name.as_str() == name)
                .map(|package| package.version.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(versions("wasm-bindgen"), ["0.2.129"]);
        assert!(!text.contains("0.2.128"), "{text}");
        assert!(text.contains(" \"wasm-bindgen\","), "{text}");
        // A family the framework does not record is no collision: the
        // foreign `rand` stands beside the framework's, and the foreign-only
        // package enters.
        assert_eq!(versions("rand"), ["0.7.3", "0.8.5"]);
        assert_eq!(versions("foreign-only"), ["2.0.0"]);
        let dependent = merged
            .packages
            .iter()
            .find(|package| package.name.as_str() == "foreign-dependent")
            .expect("the foreign-only dependent entered the merged lock");
        // The displaced edge resolves to the framework's entry; the edge on
        // the unrecorded family stays on the foreign package the merge
        // keeps.
        assert_eq!(
            dependent.dependencies,
            [
                LockedDependency::from(&package("wasm-bindgen", "0.2.129", registry)),
                LockedDependency::from(&package("rand", "0.7.3", registry)),
            ]
        );
        // `cargo metadata --locked` consistency: every edge the merged lock
        // carries resolves to a package it holds.
        for package in &merged.packages {
            for dependency in &package.dependencies {
                assert!(
                    merged
                        .packages
                        .iter()
                        .any(|entry| LockedDependency::from(entry) == *dependency),
                    "{dependency} resolves to no package the merged lock carries"
                );
            }
        }
        // The recorded lock hash follows the merged bytes.
        let Source::Dev { lock_sha256, .. } = source else {
            panic!("the dev source persists its lock hash");
        };
        assert_eq!(lock_sha256, hex::encode(Sha256::digest(text.as_bytes())));
    }

    fn snapshot(lock: &Lockfile) -> (ResolvedFramework, Vec<u8>) {
        let bytes = lock.to_string().into_bytes();
        let scaffold = lock
            .packages
            .iter()
            .map(|package| {
                (
                    format!("{}-version", package.name),
                    package.version.to_string(),
                )
            })
            .collect();
        let repository = framework_repository();
        let revision = "a".repeat(40);
        let framework = ResolvedFramework {
            source: Source::Nightly {
                repository: repository.to_owned(),
                revision: revision.clone(),
                tag: "nightly-test".into(),
                lock_sha256: hex::encode(Sha256::digest(&bytes)),
            },
            minimum_cli_version: None,
            rust_version: None,
            metadata: toml::toml! {
                backend-contract = 2
                android-min-api-level = 33
                android-gradle-version = "9.7.1"
                apple-backend-path = "backends/apple"
                hydrolysis-path = "backends/hydrolysis"
            },
            packages: resolve_packages(&scaffold, lock, repository, &revision).unwrap(),
            scaffold,
            experimental_packages: BTreeMap::new(),
            patches: PatchSet::default(),
            locked_versions: locked_package_versions(lock),
        };
        (framework, bytes)
    }

    #[test]
    fn cli_requirement_uses_semver_precedence() {
        for (minimum, current, compatible) in [
            ("0.1.4", "0.1.3", false),
            ("0.1.4", "0.1.4", true),
            ("0.1.9", "0.1.10", true),
            ("0.1.4", "0.1.4-rc.1", false),
            ("0.1.4-rc.1", "0.1.4-rc.2", true),
            ("0.1.4+z", "0.1.4+a", true),
            ("0.1.4", "1.0.0", true),
        ] {
            let minimum = minimum.parse().unwrap();
            let current = current.parse().unwrap();
            let update = registry_cli_update(&minimum);
            let result = validate_cli_version(&Host::current(), &minimum, &current, &update);
            assert_eq!(result.is_ok(), compatible, "{current} against {minimum}");
            if let Err(error) = result {
                let message = error.to_string();
                assert!(message.contains(&minimum.to_string()));
                assert!(message.contains(&current.to_string()));
                assert!(message.contains(&update));
                assert!(message.contains("water --version"));
            }
        }
    }

    #[test]
    fn cli_requirement_metadata_rejects_invalid_versions() {
        let mut metadata = toml::toml! {
            minimum-cli-version = "0.1.4"
        };
        assert_eq!(
            minimum_cli_version(&metadata).unwrap(),
            Some("0.1.4".parse().unwrap())
        );
        metadata["minimum-cli-version"] = toml::Value::String(">=0.1.4".into());
        assert!(minimum_cli_version(&metadata).is_err());
        assert!(minimum_cli_version(&toml::Table::new()).unwrap().is_none());
    }

    #[test]
    fn backend_contract_metadata_parses_and_treats_missing_as_zero() {
        let mut metadata = toml::toml! {
            backend-contract = 1
        };
        assert_eq!(backend_contract(&metadata).unwrap(), 1);
        assert_eq!(backend_contract(&toml::Table::new()).unwrap(), 0);
        for invalid in [
            toml::Value::String("1".into()),
            toml::Value::Integer(-1),
            toml::Value::Boolean(true),
            toml::Value::Float(1.0),
        ] {
            metadata["backend-contract"] = invalid;
            assert!(backend_contract(&metadata).is_err());
        }
    }

    #[test]
    fn backend_contract_rejects_older_and_newer_frameworks_with_channel_guidance() {
        let host = Host::current();
        validate_backend_contract_version(
            &host,
            BACKEND_CONTRACT,
            &checkout_cli_update(),
            &framework_update_hint_for_channel(FrameworkChannel::Dev),
        )
        .unwrap();

        let missing = validate_backend_contract_version(
            &host,
            0,
            &checkout_cli_update(),
            &framework_update_hint_for_channel(FrameworkChannel::Nightly),
        )
        .unwrap_err()
        .to_string();
        assert!(
            missing.contains("none (older than contract 1)"),
            "{missing}"
        );
        assert!(
            missing.contains(&format!("backend-contract {BACKEND_CONTRACT}")),
            "{missing}"
        );
        assert!(missing.contains("water channel nightly"), "{missing}");

        let newer = validate_backend_contract_version(
            &host,
            BACKEND_CONTRACT + 1,
            &checkout_cli_update(),
            &framework_update_hint_for_channel(FrameworkChannel::Dev),
        )
        .unwrap_err()
        .to_string();
        assert!(
            newer.contains(&format!("backend-contract {}", BACKEND_CONTRACT + 1)),
            "{newer}"
        );
        assert!(
            newer.contains(&format!("backend-contract {BACKEND_CONTRACT}")),
            "{newer}"
        );
        assert!(newer.contains(&checkout_cli_update()), "{newer}");

        for (mut framework, expected_hint) in [
            (test_fixtures::dev_framework(), "water channel dev"),
            (test_fixtures::nightly_framework(), "water channel nightly"),
            (test_fixtures::stable_framework(), "water channel stable"),
        ] {
            framework.metadata.remove("backend-contract");
            let error = framework.validate_cli(&host).unwrap_err().to_string();
            assert!(error.contains("none (older than contract 1)"), "{error}");
            assert!(error.contains(expected_hint), "{error}");
        }

        let mut old_cert = certification(FrameworkChannel::Nightly, "nightly-test");
        old_cert.metadata.remove("backend-contract");
        let cert_error = verify_certification(&host, &old_cert, None, framework_repository())
            .unwrap_err()
            .to_string();
        assert!(cert_error.contains("water channel nightly"), "{cert_error}");

        let resolved_metadata = |contract: serde_json::Value| -> cargo_metadata::Metadata {
            serde_json::from_value(serde_json::json!({
                "packages": [{
                    "name": "waterui",
                    "version": "0.6.0",
                    "id": "registry+https://github.com/rust-lang/crates.io-index#waterui@0.6.0",
                    "source": "registry+https://github.com/rust-lang/crates.io-index",
                    "dependencies": [],
                    "targets": [],
                    "features": {},
                    "manifest_path": "/tmp/waterui/Cargo.toml",
                    "metadata": { "waterui": contract },
                }],
                "workspace_members": [],
                "workspace_default_members": [],
                "resolve": null,
                "target_directory": "/tmp/target",
                "version": 1,
                "workspace_root": "/tmp",
            }))
            .unwrap()
        };
        validate_resolved_cli(
            &host,
            &resolved_metadata(serde_json::json!({ "backend-contract": BACKEND_CONTRACT })),
            None,
        )
        .unwrap();
        let resolved_missing = validate_resolved_cli(
            &host,
            &resolved_metadata(serde_json::json!({ "minimum-cli-version": "0.1.0" })),
            None,
        )
        .unwrap_err()
        .to_string();
        assert!(
            resolved_missing.contains("water channel stable"),
            "{resolved_missing}"
        );
    }

    #[test]
    fn apple_deployment_floor_is_required_and_names_the_revision() {
        let mut framework = test_fixtures::dev_framework();
        framework.metadata.remove("apple-deployment-targets");
        let error = framework.validated().unwrap_err().to_string();
        assert!(error.contains("apple-deployment-targets.macos"), "{error}");
        assert!(error.contains(&"a".repeat(40)), "{error}");
    }

    #[test]
    fn apple_deployment_env_reads_the_selected_framework() {
        let mut framework = test_fixtures::dev_framework();
        framework.metadata["apple-deployment-targets"]["ios"] = toml::Value::String("27.1".into());
        let triple = "aarch64-apple-ios-macabi".parse().unwrap();
        let none = AppleDeploymentTargets::default();
        assert_eq!(
            crate::apple::platform::apple_deployment_target_env(&framework, &none, &triple)
                .unwrap(),
            Some(("IPHONEOS_DEPLOYMENT_TARGET", "27.1".to_owned()))
        );
        // A project declaration above the floor reaches the environment; the
        // other platform keeps the floor.
        let mut declared = AppleDeploymentTargets::default();
        declared.declare("ios", AppleVersion::parse("28.0").unwrap());
        assert_eq!(
            crate::apple::platform::apple_deployment_target_env(&framework, &declared, &triple)
                .unwrap(),
            Some(("IPHONEOS_DEPLOYMENT_TARGET", "28.0".to_owned()))
        );
        let host = "aarch64-apple-darwin".parse().unwrap();
        assert_eq!(
            crate::apple::platform::apple_deployment_target_env(&framework, &declared, &host)
                .unwrap(),
            Some(("MACOSX_DEPLOYMENT_TARGET", "26.0".to_owned()))
        );
        declared.declare("ios", AppleVersion::parse("25.0").unwrap());
        assert!(
            crate::apple::platform::apple_deployment_target_env(&framework, &declared, &triple)
                .is_err()
        );
        for invalid in ["", " 26.0", "26.", "26.a"] {
            framework.metadata["apple-deployment-targets"]["ios"] =
                toml::Value::String(invalid.into());
            assert!(framework.apple_deployment_target("ios").is_err());
        }
    }

    #[test]
    fn cargo_config_carries_the_effective_deployment_targets() {
        smol::block_on(async {
            let framework = stable_framework();
            let root = tempfile::tempdir().unwrap();
            let mut declared = AppleDeploymentTargets::default();
            declared.declare("ios", AppleVersion::parse("27.0").unwrap());
            let config = framework
                .cargo_config(root.path(), &declared)
                .await
                .unwrap();
            assert_eq!(
                config["env"]["IPHONEOS_DEPLOYMENT_TARGET"].as_str(),
                Some("27.0")
            );
            assert_eq!(
                config["env"]["MACOSX_DEPLOYMENT_TARGET"].as_str(),
                Some("26.0")
            );
            declared.declare("macos", AppleVersion::parse("25.0").unwrap());
            assert!(
                framework
                    .cargo_config(root.path(), &declared)
                    .await
                    .is_err()
            );
        });
    }

    #[test]
    fn building_syncs_the_cargo_config_to_a_changed_declaration() {
        smol::block_on(async {
            let framework = stable_framework();
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join(".cargo/config.toml");
            let mut declared = AppleDeploymentTargets::default();
            framework
                .sync_cargo_config(root.path(), &declared)
                .await
                .unwrap();
            let config: toml::Value =
                toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                config["env"]["IPHONEOS_DEPLOYMENT_TARGET"].as_str(),
                Some("26.0")
            );

            declared.declare("ios", AppleVersion::parse("27.0").unwrap());
            framework
                .sync_cargo_config(root.path(), &declared)
                .await
                .unwrap();
            let config: toml::Value =
                toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(
                config["env"]["IPHONEOS_DEPLOYMENT_TARGET"].as_str(),
                Some("27.0")
            );
        });
    }

    #[test]
    fn web_frontend_deployment_targets_cover_every_apple_platform() {
        let targets = stable_framework()
            .web_frontend_apple_deployment_targets()
            .unwrap();
        for platform in APPLE_PLATFORMS {
            assert_eq!(targets.declared(platform).unwrap().as_str(), "27.0");
        }
        let mut missing = stable_framework();
        missing
            .metadata
            .remove("web-frontend-apple-deployment-targets");
        let error = missing
            .web_frontend_apple_deployment_targets()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("web-frontend-apple-deployment-targets"),
            "{error}"
        );
    }

    #[test]
    fn android_min_api_level_is_required_framework_metadata() {
        assert_eq!(stable_framework().android_min_api_level().unwrap(), 33);

        let mut missing = stable_framework();
        missing.metadata.remove("android-min-api-level");
        let error = missing.android_min_api_level().unwrap_err().to_string();
        assert!(error.contains("android-min-api-level"), "{error}");
        assert!(error.contains("v0.4.1"), "{error}");

        let mut invalid = stable_framework();
        invalid.metadata["android-min-api-level"] = toml::Value::String("31".to_owned());
        let error = invalid.android_min_api_level().unwrap_err().to_string();
        assert!(error.contains("android-min-api-level"), "{error}");
    }

    #[test]
    fn android_gradle_version_is_required_framework_metadata() {
        assert_eq!(
            stable_framework().android_gradle_version().unwrap(),
            "9.7.1"
        );

        let mut missing = stable_framework();
        missing.metadata.remove("android-gradle-version");
        let error = missing.android_gradle_version().unwrap_err().to_string();
        assert!(error.contains("android-gradle-version"), "{error}");
        assert!(error.contains("v0.4.1"), "{error}");

        let mut invalid = stable_framework();
        invalid.metadata["android-gradle-version"] = toml::Value::Integer(97);
        let error = invalid.android_gradle_version().unwrap_err().to_string();
        assert!(error.contains("android-gradle-version"), "{error}");
    }

    #[test]
    fn a_rejected_recorded_selection_reports_the_inner_error() {
        let mut framework = stable_framework();
        framework.metadata.remove("android-min-api-level");
        let mut manifest = crate::project::Manifest::new(crate::project::Package::new(
            "Water Example",
            crate::project_types::BundleIdentifier::try_from("dev.waterui.waterexample")
                .expect("bundle identifier"),
        ));
        manifest.set_framework(Some(framework));

        let scratch = tempfile::tempdir().unwrap();
        let facts = Facts::new(
            &crate::toolchain::Host::current(),
            scratch.path(),
            &scratch.path().join("facts"),
        )
        .unwrap();
        let error = smol::block_on(ResolvedFramework::for_manifest(
            &facts,
            &manifest,
            Path::new("."),
        ))
        .expect_err("the saved framework record is missing required metadata");
        let message = error.to_string();
        assert!(
            message.contains("does not declare package.metadata.waterui.android-min-api-level"),
            "{message}"
        );
        assert!(
            message.contains("Water.toml records a framework selection"),
            "{message}"
        );
        assert!(!message.contains("re-run `water channel`"), "{message}");
    }

    #[test]
    fn persisted_cli_requirement_blocks_an_older_cli_with_update_guidance() {
        let mut minimum: cargo_toml::SemVer = env!("CARGO_PKG_VERSION").parse().unwrap();
        minimum.major += 1;
        let mut framework = stable_framework();
        framework.minimum_cli_version = Some(minimum.clone());
        let contents = toml::to_string(&framework).unwrap();
        let framework: ResolvedFramework = toml::from_str(&contents).unwrap();
        let error = framework
            .validate_cli(&crate::toolchain::Host::current())
            .unwrap_err()
            .to_string();
        assert!(error.contains(&registry_cli_update(&minimum)));
        assert_eq!(framework.minimum_cli_version, Some(minimum));
    }

    #[test]
    fn snapshot_preserves_independent_package_sources() {
        let backend_revision = "b".repeat(40);
        let backend_source = format!(
            "git+https://example.com/waterui-gtk?rev={backend_revision}#{backend_revision}"
        );
        let lock = Lockfile {
            packages: vec![
                package("waterui", "0.3.0", None),
                package("waterui-gtk", "0.1.0", Some(&backend_source)),
                package(
                    "hydrolysis-m3",
                    "0.1.0",
                    Some("registry+https://github.com/rust-lang/crates.io-index"),
                ),
            ],
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let (framework, _) = snapshot(&lock);
        let persisted = toml::to_string(&framework).unwrap();
        let framework: ResolvedFramework = toml::from_str(&persisted).unwrap();
        assert_eq!(framework.channel(), Some(FrameworkChannel::Nightly));
        assert_eq!(framework.dependency("waterui").rev, Some("a".repeat(40)));
        let backend = framework.dependency("waterui-gtk");
        assert_eq!(
            backend.git.as_deref(),
            Some("https://example.com/waterui-gtk")
        );
        assert_eq!(backend.rev, Some(backend_revision));
        let theme = framework.dependency("hydrolysis-m3");
        assert!(theme.git.is_none());
        assert_eq!(theme.version.unwrap().to_string(), "=0.1.0");
    }

    #[test]
    fn extracted_crate_absent_from_the_lock_resolves_to_its_declared_requirement() {
        // A crate released from its own repository and not consumed by the
        // framework never enters the framework lock — the scaffold's declared
        // requirement is the requirement a dev/nightly resolution pins,
        // whether the workspace names a version or a git revision.
        let lock = Lockfile {
            packages: vec![package("waterui", "0.3.0", None)],
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let gtk_revision = "b".repeat(40);
        let scaffold = BTreeMap::from([
            ("waterui-version".to_string(), "0.3.0".to_string()),
            ("hydrolysis-m3-version".to_string(), "0.2.1".to_string()),
            ("waterui-gtk-version".to_string(), "0.2.0".to_string()),
            (
                "waterui-gtk-git".to_string(),
                "https://github.com/water-rs/gtk-backend".to_string(),
            ),
            ("waterui-gtk-rev".to_string(), gtk_revision.clone()),
        ]);
        let packages =
            resolve_packages(&scaffold, &lock, framework_repository(), &"a".repeat(40)).unwrap();
        assert!(packages["waterui"].git.is_some());
        let m3 = &packages["hydrolysis-m3"];
        assert!(m3.git.is_none());
        assert_eq!(m3.version.as_ref().unwrap().to_string(), "=0.2.1");
        let gtk = &packages["waterui-gtk"];
        assert_eq!(
            gtk.git.as_deref(),
            Some("https://github.com/water-rs/gtk-backend")
        );
        assert_eq!(gtk.rev.as_deref(), Some(gtk_revision.as_str()));
        assert_eq!(gtk.version.as_ref().unwrap().to_string(), "^0.2.0");
    }

    #[test]
    fn declared_git_source_must_agree_with_the_lock() {
        // The declared pin is authoritative, but a framework that also builds
        // the crate in-tree must not lock a different commit than it declares.
        let locked_revision = "b".repeat(40);
        let drifted_revision = "c".repeat(40);
        for (lock_revision, expected) in [
            (locked_revision.as_str(), true),
            (drifted_revision.as_str(), false),
        ] {
            let source = format!(
                "git+https://github.com/water-rs/gtk-backend?rev={lock_revision}#{lock_revision}"
            );
            let lock = Lockfile {
                packages: vec![package("waterui-gtk", "0.2.0", Some(&source))],
                version: cargo_lock::ResolveVersion::V4,
                root: None,
                metadata: BTreeMap::default(),
                patch: cargo_lock::Patch::default(),
            };
            let scaffold = BTreeMap::from([
                ("waterui-gtk-version".to_string(), "0.2.0".to_string()),
                (
                    "waterui-gtk-git".to_string(),
                    "https://github.com/water-rs/gtk-backend".to_string(),
                ),
                ("waterui-gtk-rev".to_string(), locked_revision.clone()),
            ]);
            let result =
                resolve_packages(&scaffold, &lock, framework_repository(), &"a".repeat(40));
            assert_eq!(result.is_ok(), expected, "lock revision {lock_revision}");
            if expected {
                assert_eq!(
                    result.unwrap()["waterui-gtk"].rev.as_deref(),
                    Some(locked_revision.as_str())
                );
            }
        }
    }

    #[test]
    fn resolve_packages_matches_the_requirement_against_the_lock() {
        // The scaffold value is a requirement: a declaration satisfied by a
        // newer locked version — `hydrolysis-m3 = "0.2.0"` where the lock
        // carries the pinned 0.2.1 — still resolves the lock candidate's git
        // source instead of pinning `=0.2.0`, a registry release the patch
        // table cannot rescue and the framework never certified.
        let m3_revision = "14a35e3ef69ced36557a3c7ab11d52e0afb53ad5";
        let m3_source = format!(
            "git+https://github.com/water-rs/hydrolysis-m3?rev={m3_revision}#{m3_revision}"
        );
        let lock = Lockfile {
            packages: vec![
                package("waterui", "0.3.0", None),
                package("hydrolysis-m3", "0.2.1", Some(&m3_source)),
            ],
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let scaffold = BTreeMap::from([
            ("waterui-version".to_string(), "0.3.0".to_string()),
            ("hydrolysis-m3-version".to_string(), "0.2.0".to_string()),
        ]);
        let packages =
            resolve_packages(&scaffold, &lock, framework_repository(), &"a".repeat(40)).unwrap();
        let m3 = &packages["hydrolysis-m3"];
        assert_eq!(
            m3.git.as_deref(),
            Some("https://github.com/water-rs/hydrolysis-m3")
        );
        assert_eq!(m3.rev.as_deref(), Some(m3_revision));
    }

    #[test]
    fn a_branch_pinned_scaffold_package_resolves_its_locked_commit() {
        // A `[patch]` following a moving branch — `hydrolysis-m3`'s
        // `branch = "dev"` while its split surfaces stabilize — locks a
        // `?branch=dev#<commit>` source. The selection records the precise
        // commit the lock records; whether a generated manifest names a
        // branch or a revision is the channel's emission decision below.
        let m3_commit = "0add1da1efe14f4b42349de93c687df033ec258e";
        let m3_source =
            format!("git+https://github.com/water-rs/hydrolysis-m3?branch=dev#{m3_commit}");
        let lock = Lockfile {
            packages: vec![
                package("waterui", "0.3.0", None),
                package("hydrolysis-m3", "0.3.1", Some(&m3_source)),
            ],
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let scaffold = BTreeMap::from([
            ("waterui-version".to_string(), "0.3.0".to_string()),
            ("hydrolysis-m3-version".to_string(), "0.3.1".to_string()),
        ]);
        let packages =
            resolve_packages(&scaffold, &lock, framework_repository(), &"a".repeat(40)).unwrap();
        let m3 = &packages["hydrolysis-m3"];
        assert_eq!(
            m3.git.as_deref(),
            Some("https://github.com/water-rs/hydrolysis-m3")
        );
        assert_eq!(m3.rev.as_deref(), Some(m3_commit));
    }

    #[test]
    fn dev_emits_main_while_the_selection_keeps_exact_revisions() {
        let mut framework = dev_framework();
        let revision = "a".repeat(40);
        let pin = || {
            toml::from_str::<toml::Value>(&format!(
                "git = \"{}\"\nrev = \"{revision}\"",
                framework_repository()
            ))
            .unwrap()
            .try_into::<Dependency>()
            .unwrap()
        };
        framework
            .patches
            .entry("crates-io".into())
            .or_default()
            .insert("waterui-core".into(), pin());

        let waterui = framework.dependency("waterui");
        assert_eq!(waterui.branch.as_deref(), Some("main"));
        assert_eq!(waterui.rev, None);
        let gtk = framework.dependency("waterui-gtk");
        assert_eq!(gtk.branch.as_deref(), Some("main"));
        assert_eq!(gtk.rev, None);
        let Dependency::Detailed(patch) = &framework.patches()["crates-io"]["waterui-core"] else {
            panic!("the patch is detailed");
        };
        assert_eq!(patch.branch.as_deref(), Some("main"));
        assert_eq!(patch.rev, None);

        let mut document: toml_edit::DocumentMut =
            "[dependencies]\nwaterui = \"0.3\"\n".parse().unwrap();
        framework
            .update_manifest(&mut document, &PatchSet::default())
            .unwrap();
        let written = &document["dependencies"]["waterui"];
        assert_eq!(written["branch"].as_str(), Some("main"));
        assert!(written.get("rev").is_none());
        let written_patch = &document["patch"]["crates-io"]["waterui-core"];
        assert_eq!(written_patch["branch"].as_str(), Some("main"));
        assert!(written_patch.get("rev").is_none());

        // Emission is the only moving part: the resolved selection, including
        // the serialized Water.toml record, keeps exact commits.
        assert_eq!(
            framework.packages["waterui"].rev.as_deref(),
            Some(revision.as_str())
        );
        let Dependency::Detailed(stored_patch) = &framework.patches["crates-io"]["waterui-core"]
        else {
            panic!("the stored patch is detailed");
        };
        assert_eq!(stored_patch.rev.as_deref(), Some(revision.as_str()));
        let persisted = toml::to_string(&framework).unwrap();
        let persisted: ResolvedFramework = toml::from_str(&persisted).unwrap();
        let Source::Dev {
            revision: stored_revision,
            ..
        } = &persisted.source
        else {
            panic!("the fixture is a dev selection");
        };
        assert_eq!(stored_revision, &revision);
        assert_eq!(
            persisted.packages["waterui"].rev.as_deref(),
            Some(revision.as_str())
        );

        let nightly = nightly_framework().dependency("waterui");
        assert_eq!(nightly.rev.as_deref(), Some(revision.as_str()));
        assert_eq!(nightly.branch, None);
    }

    #[test]
    fn stable_dependency_honors_a_declared_git_source() {
        // A persisted stable selection written before `experimental-packages`
        // existed can still carry a `{name}-git`/`{name}-rev` pair in
        // `scaffold`; `dependency` keeps honoring the declared pin.
        let mut framework = stable_framework();
        let revision = "b".repeat(40);
        framework
            .scaffold
            .insert("waterui-gtk-version".to_owned(), "0.1.2".to_owned());
        framework.scaffold.insert(
            "waterui-gtk-git".to_owned(),
            "https://github.com/water-rs/gtk-backend".to_owned(),
        );
        framework
            .scaffold
            .insert("waterui-gtk-rev".to_owned(), revision.clone());
        let gtk = framework.dependency("waterui-gtk");
        assert_eq!(
            gtk.git.as_deref(),
            Some("https://github.com/water-rs/gtk-backend")
        );
        assert_eq!(gtk.rev.as_deref(), Some(revision.as_str()));
        assert_eq!(gtk.version.as_ref().unwrap().to_string(), "^0.1.2");
        // A scaffold package declared by version alone still resolves the
        // registry pin.
        let m3 = framework.dependency("hydrolysis-m3");
        assert!(m3.git.is_none());
        assert_eq!(m3.version.as_ref().unwrap().to_string(), "=0.2.0");
    }

    #[test]
    fn stable_withholds_the_git_pinned_scaffold_packages() {
        // `waterui-gtk` and `waterui-winui` are git pins, so a
        // stable manifest withholds them — recorded under
        // `experimental-packages`, absent from `scaffold` — and scaffolding
        // one fails naming the package, the channel and the fix.
        let framework = stable_framework();
        for name in ["waterui-gtk", "waterui-winui"] {
            let package = &framework.experimental_packages[name];
            assert_eq!(package.rev.len(), 40);
            assert!(!framework.scaffold.contains_key(&format!("{name}-version")));
            assert!(!framework.scaffold.contains_key(&format!("{name}-git")));
            let error = framework
                .require_distributable(name)
                .unwrap_err()
                .to_string();
            assert!(error.contains(name), "{error}");
            assert!(error.contains("stable"), "{error}");
            assert!(error.contains(&package.git), "{error}");
            assert!(error.contains(&package.rev), "{error}");
            // The gate checks the pin, not the registry, so the refusal must
            // not claim the package is unreleased — `waterui-gtk` is on
            // crates.io while the framework still pins it by revision.
            assert!(!error.contains("registry release"), "{error}");
            assert!(error.contains("--channel dev"), "{error}");
            assert!(error.contains("--channel nightly"), "{error}");
        }
        // Registry-backed scaffold packages stay distributable on stable.
        for name in ["waterui", "hydrolysis-m3"] {
            framework
                .require_distributable(name)
                .unwrap_or_else(|error| panic!("{name} must scaffold on stable: {error}"));
        }
    }

    #[test]
    fn dev_and_nightly_distribute_the_experimental_packages() {
        for framework in [dev_framework(), nightly_framework()] {
            for name in ["waterui-gtk", "waterui-winui"] {
                framework
                    .require_distributable(name)
                    .unwrap_or_else(|error| panic!("{name} must scaffold off stable: {error}"));
                let dependency = framework.dependency(name);
                assert!(
                    dependency.git.is_some(),
                    "{name} must keep its declared git source"
                );
                if framework.channel() == Some(FrameworkChannel::Dev) {
                    assert_eq!(dependency.branch.as_deref(), Some("main"));
                    assert_eq!(dependency.rev, None);
                } else {
                    assert_eq!(dependency.rev.as_deref().map(str::len), Some(40));
                    assert_eq!(dependency.branch, None);
                }
            }
        }
    }

    #[test]
    fn a_legacy_stable_selection_re_derives_the_withheld_set() {
        // A `Water.toml` written before `experimental-packages` existed
        // keeps the git pins inside `scaffold`; validation restores the
        // split so the withheld packages stay unscaffoldable.
        let mut framework = stable_framework();
        for (name, package) in framework.experimental_packages.clone() {
            framework
                .scaffold
                .insert(format!("{name}-version"), package.version);
            framework
                .scaffold
                .insert(format!("{name}-git"), package.git);
            framework
                .scaffold
                .insert(format!("{name}-rev"), package.rev);
        }
        framework.experimental_packages.clear();

        let framework = framework.validated().expect("fixture validates");
        assert_eq!(framework.experimental_packages.len(), 2);
        assert!(
            framework.require_distributable("waterui-winui").is_err(),
            "a stale `waterui-winui-git` entry must not resurrect the package"
        );
    }

    #[test]
    fn a_stable_certification_must_agree_on_the_withheld_set() {
        let repository = framework_repository();
        let revision = "a".repeat(40);
        let lock_sha256 = "f".repeat(64);
        let metadata = toml::toml! { android-min-api-level = 33 android-gradle-version = "9.7.1" };
        let mut scaffold = BTreeMap::from([
            ("waterui-version".to_owned(), "0.4.1".to_owned()),
            ("waterui-winui-version".to_owned(), "0.1.0".to_owned()),
            (
                "waterui-winui-git".to_owned(),
                "https://github.com/water-rs/winui-backend".to_owned(),
            ),
            ("waterui-winui-rev".to_owned(), "e".repeat(40)),
        ]);
        let experimental_packages = split_experimental_packages(&mut scaffold);

        let stable_certification = |experimental: BTreeMap<_, _>, scaffold| Certification {
            schema_version: 2,
            channel: FrameworkChannel::Stable,
            repository: "water-rs/waterui".to_owned(),
            revision: revision.clone(),
            tag: "v0.4.1".to_owned(),
            lockfiles: BTreeMap::from([("Cargo.lock".to_owned(), lock_sha256.clone())]),
            submodules: BTreeMap::new(),
            scaffold,
            experimental_packages: experimental,
            metadata: metadata.clone(),
        };
        let source = certified_source(
            &stable_certification(experimental_packages.clone(), scaffold.clone()),
            repository,
            &revision,
            &metadata,
            &scaffold,
            &experimental_packages,
            &lock_sha256,
        )
        .expect("a manifest carrying the withheld set verifies");
        assert!(matches!(source, Source::Stable { .. }));

        // Dropping a git-pinned package without recording it is not a valid
        // stable manifest.
        let error = certified_source(
            &stable_certification(BTreeMap::new(), scaffold.clone()),
            repository,
            &revision,
            &metadata,
            &scaffold,
            &experimental_packages,
            &lock_sha256,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("experimental packages"), "{error}");

        // Neither is recording it while still scaffolding it.
        let mut doubled = scaffold.clone();
        doubled.insert("waterui-winui-version".to_owned(), "0.1.0".to_owned());
        let error = certified_source(
            &stable_certification(experimental_packages.clone(), doubled),
            repository,
            &revision,
            &metadata,
            &scaffold,
            &experimental_packages,
            &lock_sha256,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("waterui-winui-version"), "{error}");
    }

    #[test]
    fn extracted_crate_validation_accepts_only_the_sanctioned_source() {
        // `Water.lock` cannot record an extracted crate, so
        // `validate_dependencies` holds it to its declared pin instead: the
        // exact commit for a git source, the exact version for the registry.
        let gtk_revision = "b".repeat(40);
        let mut framework = stable_framework();
        framework.packages.insert(
            "waterui-gtk".to_owned(),
            DependencyDetail {
                version: Some("0.2.0".parse().unwrap()),
                git: Some("https://github.com/water-rs/gtk-backend".to_owned()),
                rev: Some(gtk_revision.clone()),
                ..Default::default()
            },
        );
        framework.packages.insert(
            "hydrolysis-m3".to_owned(),
            DependencyDetail {
                version: Some("=0.2.1".parse().unwrap()),
                ..Default::default()
            },
        );
        let identity = |name: &str, version: &str, source: String| LockedPackage {
            name: name.to_owned(),
            version: version.to_owned(),
            source: Some(source),
        };
        let gtk_source = |revision: &str| {
            format!("git+https://github.com/water-rs/gtk-backend?rev={revision}#{revision}")
        };
        assert!(framework.sanctioned_source(&identity(
            "waterui-gtk",
            "0.2.0",
            gtk_source(&gtk_revision)
        )));
        // The pinned commit carries whatever version its manifest declares.
        assert!(framework.sanctioned_source(&identity(
            "waterui-gtk",
            "0.2.1",
            gtk_source(&gtk_revision)
        )));
        // A different commit is a different pin.
        let drifted = "c".repeat(40);
        assert!(!framework.sanctioned_source(&identity(
            "waterui-gtk",
            "0.2.0",
            gtk_source(&drifted)
        )));
        // The registry pin holds only its exact version.
        let registry = || "registry+https://github.com/rust-lang/crates.io-index".to_owned();
        assert!(framework.sanctioned_source(&identity("hydrolysis-m3", "0.2.1", registry())));
        assert!(!framework.sanctioned_source(&identity("hydrolysis-m3", "0.2.2", registry())));
    }

    /// The exact requirement a stable channel writes for one scaffold entry.
    ///
    /// Spelling the number out here would put a third copy of it beside the two
    /// the manifest and the workspace already keep in step (#548), and it would
    /// have to be edited on every release.
    fn scaffolded(field: &str) -> String {
        let version = &stable_framework().scaffold[field];
        format!("={version}")
    }

    #[test]
    fn channel_update_preserves_aliases_features_and_unrelated_dependencies() {
        let manifest = toml::toml! {
            [dependencies.ui]
            package = "waterui"
            path = "../waterui"
            default-features = false
            features = ["gpu"]
            [dependencies.serde]
            version = "1"
            features = ["derive"]
            [target."cfg(unix)".build-dependencies]
            waterui-core = "0.2"
        };
        let mut document = toml_edit::ser::to_document(&manifest).unwrap();
        stable_framework()
            .update_manifest(&mut document, &PatchSet::default())
            .unwrap();
        assert_eq!(
            document["dependencies"]["ui"]["package"].as_str(),
            Some("waterui")
        );
        assert!(document["dependencies"]["ui"].get("path").is_none());
        assert_eq!(
            document["dependencies"]["ui"]["version"].as_str(),
            Some(scaffolded("waterui-version").as_str())
        );
        assert_eq!(
            document["dependencies"]["ui"]["default-features"].as_bool(),
            Some(false)
        );
        assert_eq!(
            document["dependencies"]["ui"]["features"][0].as_str(),
            Some("gpu")
        );
        let updated: toml::Value = toml::from_str(&document.to_string()).unwrap();
        assert_eq!(
            updated["dependencies"]["serde"],
            manifest["dependencies"]["serde"]
        );
        assert_eq!(
            updated["target"]["cfg(unix)"]["build-dependencies"]["waterui-core"]["version"]
                .as_str(),
            Some(scaffolded("waterui-core-version").as_str())
        );
    }

    #[test]
    fn channel_update_writes_patches_as_tables_and_clears_stale_ones() {
        let mut document: toml_edit::DocumentMut =
            "[package]\nname = \"app\"\n\n[dependencies]\nwaterui = \"0.3.0\"\n"
                .parse()
                .unwrap();
        let (dev, _) = snapshot(&Lockfile {
            packages: vec![package("waterui", "0.3.0", None)],
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        });
        let mut dev = dev;
        let vello: Dependency = toml::from_str::<toml::Value>(
            r#"git = "https://github.com/lexoliu/vello"
rev = "d68d9e9825bcd1ffee762323881c13a2e7a3f639""#,
        )
        .unwrap()
        .try_into()
        .unwrap();
        dev.patches
            .entry("crates-io".into())
            .or_default()
            .insert("vello".into(), vello);
        dev.update_manifest(&mut document, &PatchSet::default())
            .unwrap();
        let rendered = document.to_string();
        assert!(rendered.starts_with("[package]"), "{rendered}");
        assert!(rendered.contains("[patch.crates-io]\n"), "{rendered}");
        assert!(!rendered.contains("\n[patch]\n"), "{rendered}");
        assert_eq!(
            document["patch"]["crates-io"]["vello"]["rev"].as_str(),
            Some("d68d9e9825bcd1ffee762323881c13a2e7a3f639")
        );
        assert_eq!(
            document["dependencies"]["waterui"]["rev"].as_str(),
            Some("a".repeat(40).as_str())
        );

        stable_framework()
            .update_manifest(&mut document, &dev.patches())
            .unwrap();
        let rendered = document.to_string();
        assert!(!rendered.contains("patch"), "{rendered}");
        assert_eq!(
            document["dependencies"]["waterui"]["version"].as_str(),
            Some(scaffolded("waterui-version").as_str())
        );
    }

    /// The stale source an earlier selection wrote — the `hydrolysis` git pin
    /// from before the backend moved into the monorepo — names a package the
    /// new selection provides through `[patch.crates-io]`, so the update
    /// rewrites it to the registry requirement the patch redirects (#1849).
    #[test]
    fn channel_update_rewrites_patch_provided_dependencies_to_the_patched_version() {
        let mut framework = dev_framework();
        let pin = |git: &str| {
            toml::from_str::<toml::Value>(&format!(
                "git = \"{git}\"\nrev = \"{}\"",
                'a'.to_string().repeat(40)
            ))
            .unwrap()
            .try_into::<Dependency>()
            .unwrap()
        };
        framework
            .patches
            .entry("crates-io".into())
            .or_default()
            .extend([
                (
                    "hydrolysis".into(),
                    pin("https://github.com/water-rs/waterui"),
                ),
                ("nami".into(), pin("https://github.com/water-rs/nami")),
            ]);
        framework
            .locked_versions
            .insert("nami".into(), vec!["0.3.4".to_owned()]);

        let manifest = toml::toml! {
            [dependencies]
            hydrolysis = { git = "https://github.com/water-rs/hydrolysis", rev = "01172c0b1c2ec7ad99dba3e6e0e12c0a57a72e4a", default-features = false, features = ["winit"], optional = true }
            vendored = { git = "https://github.com/example/vendored", rev = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" }
            [target."cfg(unix)".dependencies]
            nami = { git = "https://github.com/water-rs/nami", rev = "cccccccccccccccccccccccccccccccccccccccc" }
        };
        let mut document = toml_edit::ser::to_document(&manifest).unwrap();
        framework
            .update_manifest(&mut document, &PatchSet::default())
            .unwrap();

        // The patched member becomes the registry requirement its patch
        // redirects — the version the channel's lock records — while the
        // entry's feature selection is kept.
        let hydrolysis = &document["dependencies"]["hydrolysis"];
        assert_eq!(hydrolysis["version"].as_str(), Some("0.2.1"));
        assert_eq!(hydrolysis["features"][0].as_str(), Some("winit"));
        assert_eq!(hydrolysis["default-features"].as_bool(), Some(false));
        assert_eq!(hydrolysis["optional"].as_bool(), Some(true));
        for key in ["git", "rev", "path", "branch", "tag"] {
            assert!(
                hydrolysis.get(key).is_none(),
                "{key} must be stripped: {hydrolysis}"
            );
        }

        // The same rewrite lands inside a target table.
        let nami = &document["target"]["cfg(unix)"]["dependencies"]["nami"];
        assert_eq!(nami["version"].as_str(), Some("0.3.4"));
        for key in ["git", "rev"] {
            assert!(nami.get(key).is_none(), "{key} must be stripped: {nami}");
        }

        // A dependency the selection provides nothing for keeps its source.
        let vendored = &document["dependencies"]["vendored"];
        assert_eq!(
            vendored["git"].as_str(),
            Some("https://github.com/example/vendored")
        );
        assert_eq!(
            vendored["rev"].as_str(),
            Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        );
        assert!(vendored.get("version").is_none());
    }

    /// Two lock entries under one patch-pinned name leave the registry
    /// requirement unresolvable — the update refuses and names the package
    /// and the versions rather than picking one.
    #[test]
    fn channel_update_rejects_an_ambiguously_locked_patch_package() {
        let mut framework = dev_framework();
        let hydrolysis: Dependency =
            toml::from_str::<toml::Value>("git = \"https://github.com/water-rs/waterui\"")
                .unwrap()
                .try_into()
                .unwrap();
        framework
            .patches
            .entry("crates-io".into())
            .or_default()
            .insert("hydrolysis".into(), hydrolysis);
        framework.locked_versions.insert(
            "hydrolysis".into(),
            vec!["0.2.1".to_owned(), "0.3.0".to_owned()],
        );

        let mut document: toml_edit::DocumentMut =
            "[dependencies]\nhydrolysis = { git = \"https://github.com/water-rs/hydrolysis\" }\n"
                .parse()
                .unwrap();
        let error = framework
            .update_manifest(&mut document, &PatchSet::default())
            .expect_err("two lock entries for one patch-pinned name is an error");
        let text = format!("{error:#}");
        for expected in ["hydrolysis", "0.2.1", "0.3.0"] {
            assert!(text.contains(expected), "{text}");
        }
    }

    /// Several lock entries under one patch-pinned name resolve through the
    /// dependency's own requirement — `wgpu = "30"` names the 30 series of
    /// the two `wgpu` versions the dev channel's lock records (#1903).
    #[test]
    fn channel_update_selects_the_recorded_version_the_requirement_matches() {
        let mut framework = dev_framework();
        let wgpu: Dependency =
            toml::from_str::<toml::Value>("git = \"https://github.com/water-rs/waterui\"")
                .unwrap()
                .try_into()
                .unwrap();
        framework
            .patches
            .entry("crates-io".into())
            .or_default()
            .insert("wgpu".into(), wgpu);
        framework.locked_versions.insert(
            "wgpu".into(),
            vec!["29.0.4".to_owned(), "30.0.1".to_owned()],
        );

        let manifest = toml::toml! {
            [dependencies]
            wgpu = "30"
            [build-dependencies]
            wgpu-29 = { package = "wgpu", version = "29", features = ["spirv"] }
            [target."cfg(unix)".dependencies]
            wgpu = { version = "29.0.4" }
        };
        let mut document = toml_edit::ser::to_document(&manifest).unwrap();
        framework
            .update_manifest(&mut document, &PatchSet::default())
            .unwrap();

        // The string form and the `version` key both select the highest
        // recorded version the requirement matches.
        let wgpu = &document["dependencies"]["wgpu"];
        assert_eq!(wgpu["version"].as_str(), Some("30.0.1"));
        let wgpu_29 = &document["target"]["cfg(unix)"]["dependencies"]["wgpu"];
        assert_eq!(wgpu_29["version"].as_str(), Some("29.0.4"));

        // A renamed entry resolves on its `package` name and keeps the
        // rename and its features.
        let renamed = &document["build-dependencies"]["wgpu-29"];
        assert_eq!(renamed["package"].as_str(), Some("wgpu"));
        assert_eq!(renamed["version"].as_str(), Some("29.0.4"));
        assert_eq!(renamed["features"][0].as_str(), Some("spirv"));
    }

    /// Only a dependency the lock cannot place is an error: a stale `git`
    /// entry with no requirement while several versions are recorded, or a
    /// requirement no recorded version satisfies (#1903).
    #[test]
    fn channel_update_rejects_a_patch_dependency_the_lock_cannot_place() {
        let mut framework = dev_framework();
        let wgpu: Dependency =
            toml::from_str::<toml::Value>("git = \"https://github.com/water-rs/waterui\"")
                .unwrap()
                .try_into()
                .unwrap();
        framework
            .patches
            .entry("crates-io".into())
            .or_default()
            .insert("wgpu".into(), wgpu);
        framework.locked_versions.insert(
            "wgpu".into(),
            vec!["29.0.4".to_owned(), "30.0.1".to_owned()],
        );

        let mut document: toml_edit::DocumentMut =
            "[dependencies]\nwgpu = { git = \"https://github.com/gfx-rs/wgpu\" }\n"
                .parse()
                .unwrap();
        let error = framework
            .update_manifest(&mut document, &PatchSet::default())
            .expect_err("a git entry on several recorded versions is an error");
        let text = format!("{error:#}");
        for expected in [
            "dependencies.wgpu",
            "29.0.4",
            "30.0.1",
            "version = \"30.0.1\"",
        ] {
            assert!(text.contains(expected), "{text}");
        }

        let mut document: toml_edit::DocumentMut =
            "[dependencies]\nwgpu = \"31\"\n".parse().unwrap();
        let error = framework
            .update_manifest(&mut document, &PatchSet::default())
            .expect_err("a requirement the lock cannot satisfy is an error");
        let text = format!("{error:#}");
        for expected in ["dependencies.wgpu", "31", "29.0.4", "30.0.1"] {
            assert!(text.contains(expected), "{text}");
        }
    }

    #[test]
    fn snapshot_lock_preserves_external_sources_and_rewrites_local_edges() {
        let core = package("waterui-core", "0.3.0", None);
        let mut facade = package("waterui", "0.3.0", None);
        facade.dependencies.push(LockedDependency::from(&core));
        let theme = package(
            "hydrolysis-m3",
            "0.1.0",
            Some("registry+https://github.com/rust-lang/crates.io-index"),
        );
        let lock = Lockfile {
            packages: vec![facade, core, theme.clone()],
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let (framework, bytes) = snapshot(&lock);
        let resolved = framework.cargo_lock(&bytes).unwrap();
        let facade = resolved
            .packages
            .iter()
            .find(|package| package.name.as_str() == "waterui")
            .unwrap();
        let core = resolved
            .packages
            .iter()
            .find(|package| package.name.as_str() == "waterui-core")
            .unwrap();
        assert_eq!(facade.dependencies, vec![LockedDependency::from(core)]);
        assert!(core.source.as_ref().unwrap().is_git());
        assert!(resolved.packages.contains(&theme));
        let mut changed = bytes;
        changed.push(b'\n');
        assert!(
            framework
                .cargo_lock(&changed)
                .unwrap_err()
                .to_string()
                .contains("does not match")
        );
    }

    #[test]
    fn rebase_patches_onto_source_redirects_git_source_dependencies() {
        let mut patches = PatchSet::default();
        let mut crates_io = std::collections::BTreeMap::new();
        crates_io.insert(
            "waterui-core".to_string(),
            Dependency::Detailed(Box::new(DependencyDetail {
                path: Some("core".to_string()),
                ..DependencyDetail::default()
            })),
        );
        crates_io.insert(
            "waterkit-audio".to_string(),
            Dependency::Detailed(Box::new(DependencyDetail {
                path: Some("kit/multimedia/audio".to_string()),
                ..DependencyDetail::default()
            })),
        );
        crates_io.insert(
            "vello".to_string(),
            Dependency::Detailed(Box::new(DependencyDetail {
                git: Some("https://github.com/lexoliu/vello".to_string()),
                rev: Some("5e5f538556be16527f67379b105af82f408b747d".to_string()),
                ..DependencyDetail::default()
            })),
        );
        patches.insert("crates-io".to_string(), crates_io);
        // A fetched table keyed on the framework repository itself — in any
        // spelling Cargo canonicalizes to it — must not survive: a patch may
        // not point at the source it patches.
        patches.insert(
            "https://github.com/water-rs/waterui".to_string(),
            std::collections::BTreeMap::new(),
        );
        patches.insert(
            "https://github.com/water-rs/waterui.git?branch=dev".to_string(),
            std::collections::BTreeMap::new(),
        );

        let submodules = BTreeMap::from([(
            "kit".to_string(),
            SubmodulePin {
                repository: "https://github.com/water-rs/waterkit".to_string(),
                commit: "98c89ee702c5629094030023fb8d55464592d35d".to_string(),
            },
        )]);
        let rebased = rebase_patches_onto_source(
            patches,
            "https://github.com/water-rs/waterui",
            "475b4bb884a5f4e2b1156f1af74c40feaf71fdc1",
            &submodules,
        );

        // The crates-io path entry became a git pin at the channel revision.
        let Dependency::Detailed(core) = &rebased["crates-io"]["waterui-core"] else {
            panic!("a path patch stays a detailed dependency");
        };
        assert!(core.path.is_none());
        assert_eq!(
            core.git.as_deref(),
            Some("https://github.com/water-rs/waterui")
        );
        assert_eq!(
            core.rev.as_deref(),
            Some("475b4bb884a5f4e2b1156f1af74c40feaf71fdc1")
        );

        // A path under a submodule rebases onto the submodule's repository at
        // the pinned commit — the superproject holds a gitlink, not the crate.
        let Dependency::Detailed(audio) = &rebased["crates-io"]["waterkit-audio"] else {
            panic!("a submodule path patch stays a detailed dependency");
        };
        assert_eq!(
            audio.git.as_deref(),
            Some("https://github.com/water-rs/waterkit")
        );
        assert_eq!(
            audio.rev.as_deref(),
            Some("98c89ee702c5629094030023fb8d55464592d35d")
        );

        // Dependencies patched to another source stay untouched, and no
        // repository-source table is synthesized — it would patch a source
        // onto itself.
        let Dependency::Detailed(vello) = &rebased["crates-io"]["vello"] else {
            panic!("a git patch stays a detailed dependency");
        };
        assert_eq!(
            vello.git.as_deref(),
            Some("https://github.com/lexoliu/vello")
        );
        assert!(!rebased.contains_key("https://github.com/water-rs/waterui"));
        assert!(!rebased.contains_key("https://github.com/water-rs/waterui.git?branch=dev"));
    }

    #[test]
    fn coherence_admits_a_submodule_crate_at_either_source() {
        let revision = "a".repeat(40);
        let pin = "98c89ee702c5629094030023fb8d55464592d35d";
        let framework_source = format!("git+{}?rev={revision}#{revision}", framework_repository());
        let pin_source = format!("git+https://github.com/water-rs/waterkit?rev={pin}#{pin}");
        let (mut framework, _) = snapshot(&test_lock());
        framework
            .patches
            .entry("crates-io".into())
            .or_default()
            .insert(
                "waterkit-codec".into(),
                Dependency::Detailed(Box::new(DependencyDetail {
                    git: Some("https://github.com/water-rs/waterkit".into()),
                    rev: Some(pin.into()),
                    ..DependencyDetail::default()
                })),
            );
        framework
            .patches
            .entry("crates-io".into())
            .or_default()
            .insert(
                "waterkit-fs".into(),
                Dependency::Detailed(Box::new(DependencyDetail {
                    git: Some("https://github.com/water-rs/waterkit".into()),
                    rev: Some(pin.into()),
                    ..DependencyDetail::default()
                })),
            );
        let packages = vec![
            // Recorded at the framework's own source — a submodule path dep
            // cargo vendors in-source.
            package("waterkit-codec", "0.1.1", Some(&framework_source)),
            // Recorded at the submodule repository the patch pins it to.
            package("waterkit-fs", "0.1.1", Some(&pin_source)),
            package(
                "serde",
                "1.0.0",
                Some("registry+https://github.com/rust-lang/crates.io-index"),
            ),
        ];
        let allowed = framework.allowed_packages(&packages);
        let identity = |name: &str, source: &str| LockedPackage {
            name: name.to_owned(),
            version: "0.1.1".to_owned(),
            source: Some(source.to_owned()),
        };
        assert!(allowed.contains(&identity("waterkit-codec", &framework_source)));
        assert!(allowed.contains(&identity("waterkit-codec", &pin_source)));
        assert!(allowed.contains(&identity("waterkit-fs", &pin_source)));
        assert!(allowed.contains(&identity("waterkit-fs", &framework_source)));
        // A registry package gains no variants.
        assert_eq!(
            allowed
                .iter()
                .filter(|package| package.name == "serde")
                .count(),
            1
        );
    }

    #[test]
    fn parse_gitmodules_reads_submodule_paths_and_urls() {
        let submodules = parse_gitmodules(
            "[submodule \"utils/nami\"]\n\
             \tpath = utils/nami\n\
             \turl = https://github.com/water-rs/nami.git\n\
             \tbranch = dev\n\
             [submodule \"kit\"]\n\
             \tpath = kit\n\
             \turl = \"https://github.com/water-rs/waterkit.git\"\n",
        );
        assert_eq!(
            submodules,
            BTreeMap::from([
                (
                    "utils/nami".to_string(),
                    "https://github.com/water-rs/nami.git".to_string(),
                ),
                (
                    "kit".to_string(),
                    "https://github.com/water-rs/waterkit.git".to_string(),
                ),
            ])
        );
    }

    fn release(tag: &str, draft: bool, prerelease: bool, published_at: &str) -> Release {
        Release {
            tag_name: tag.to_owned(),
            draft,
            prerelease,
            published_at: Some(published_at.to_owned()),
            assets: vec![ReleaseAsset {
                name: "framework.json".to_owned(),
                browser_download_url: format!(
                    "https://github.com/water-rs/waterui/releases/download/{tag}/framework.json"
                ),
            }],
        }
    }

    #[test]
    fn stable_version_is_the_highest_published_unyanked_bare_semver() {
        let index = concat!(
            r#"{"name":"waterui","vers":"0.4.0","yanked":false}"#,
            "\n",
            // A prerelease is not a stable distribution no matter how recent.
            r#"{"name":"waterui","vers":"0.5.0-rc.1","yanked":false}"#,
            "\n",
            r#"{"name":"waterui","vers":"0.4.1","yanked":false}"#,
            "\n",
            // A yanked version has no release a user should scaffold against.
            r#"{"name":"waterui","vers":"0.9.9","yanked":true}"#,
            "\n",
            // A backport published after a newer version does not outrank it:
            // stable is ordered by version, not by publication order.
            r#"{"name":"waterui","vers":"0.3.9","yanked":false}"#,
            "\n",
        );
        let version = newest_registry_version(index.as_bytes()).unwrap();
        assert_eq!(version.to_string(), "0.4.1");
    }

    #[test]
    fn stable_index_with_nothing_publishable_names_the_other_channels() {
        let index = r#"{"name":"waterui","vers":"0.1.0","yanked":true}"#;
        let error = newest_registry_version(index.as_bytes())
            .unwrap_err()
            .to_string();
        assert!(error.contains("dev or nightly"), "{error}");
    }

    #[test]
    fn sparse_index_paths_follow_the_registry_layout() {
        assert_eq!(
            sparse_index_url("waterui"),
            "https://index.crates.io/wa/te/waterui"
        );
        assert_eq!(sparse_index_url("ab"), "https://index.crates.io/2/ab");
        assert_eq!(sparse_index_url("abc"), "https://index.crates.io/3/a/abc");
    }

    #[test]
    fn stable_release_without_a_manifest_reports_it_predates_publishing() {
        let error = StableReleaseWithoutManifest {
            tag: "v0.4.1".to_owned(),
        }
        .to_string();
        assert!(error.contains("v0.4.1"), "{error}");
        assert!(error.contains("predates manifest publishing"), "{error}");
        assert!(
            error.contains(FIRST_STABLE_MANIFEST_RELEASE),
            "{error} must name the first manifest-carrying stable release"
        );
        assert!(
            error.contains("--channel dev") && error.contains("--channel nightly"),
            "{error} must name the channels that resolve today"
        );
    }

    #[test]
    fn nightly_selection_takes_the_newest_published_prerelease() {
        let releases = vec![
            release("nightly-2025-12-01", false, true, "2025-12-02T00:00:00Z"),
            // Stable tags, drafts and non-prerelease tags are not nightlies.
            release("v0.4.1", false, false, "2025-12-03T00:00:00Z"),
            release("nightly-2025-12-04", true, true, "2025-12-05T00:00:00Z"),
            release("nightly-2025-12-03", false, true, "2025-12-04T00:00:00Z"),
        ];
        let newest = releases
            .into_iter()
            .filter(is_nightly_release)
            .max_by(|left, right| left.published_at.cmp(&right.published_at))
            .unwrap();
        assert_eq!(newest.tag_name, "nightly-2025-12-03");
        assert_eq!(certification_asset(&newest).unwrap().name, "framework.json");
    }

    #[test]
    fn only_github_api_requests_carry_the_token() {
        let host = Host::current();
        assert!(
            github_api_token(
                &host,
                "https://github.com/water-rs/waterui/releases/download/v0.5.0/framework.json"
            )
            .is_none()
        );
        assert!(github_api_token(&host, "https://index.crates.io/wa/te/waterui").is_none());
        assert!(
            github_api_token(
                &host,
                "https://raw.githubusercontent.com/water-rs/waterui/abc/Cargo.toml"
            )
            .is_none()
        );
    }

    fn certification(channel: FrameworkChannel, tag: &str) -> Certification {
        Certification {
            schema_version: 2,
            channel,
            repository: "water-rs/waterui".to_owned(),
            revision: "a".repeat(40),
            tag: tag.to_owned(),
            lockfiles: BTreeMap::from([("Cargo.lock".to_owned(), "f".repeat(64))]),
            submodules: BTreeMap::new(),
            scaffold: BTreeMap::new(),
            experimental_packages: BTreeMap::new(),
            metadata: toml::toml! {
                backend-contract = 2
                android-min-api-level = 33
                android-gradle-version = "9.7.1"
                apple-backend-path = "backends/apple"
                hydrolysis-path = "backends/hydrolysis"
            },
        }
    }

    #[test]
    fn certification_verification_rejects_uncertified_or_mismatched_manifests() {
        let repository = framework_repository();
        let release = release("v0.4.1", false, false, "2025-11-01T00:00:00Z");

        let dev = certification(FrameworkChannel::Dev, "dev");
        assert!(
            verify_certification(&crate::toolchain::Host::current(), &dev, None, repository)
                .unwrap_err()
                .to_string()
                .contains("dev")
        );

        let mut wrong_schema = certification(FrameworkChannel::Stable, "v0.4.1");
        wrong_schema.schema_version = 1;
        assert!(
            verify_certification(
                &crate::toolchain::Host::current(),
                &wrong_schema,
                None,
                repository
            )
            .unwrap_err()
            .to_string()
            .contains("schema")
        );
        let nightly_on_a_stable_tag = certification(FrameworkChannel::Nightly, "v0.4.1");
        let error = certifies_channel(&nightly_on_a_stable_tag, FrameworkChannel::Stable)
            .unwrap_err()
            .to_string();
        assert!(error.contains("certifies the nightly channel"), "{error}");
        certifies_channel(&nightly_on_a_stable_tag, FrameworkChannel::Nightly).unwrap();

        // A schema-1 manifest has no `metadata`; the schema is still what the
        // error names, not the field the newer schema happens to require.
        let error = parse_certification(
            br#"{"schema_version": 1, "channel": "nightly", "repository": "water-rs/waterui"}"#,
        )
        .err()
        .expect("a schema-1 manifest is rejected")
        .to_string();
        assert!(
            error.contains("schema version 1 is not supported"),
            "{error}"
        );

        let mut wrong_repository = certification(FrameworkChannel::Stable, "v0.4.1");
        wrong_repository.repository = "water-rs/not-waterui".to_owned();
        assert!(
            verify_certification(
                &crate::toolchain::Host::current(),
                &wrong_repository,
                None,
                repository
            )
            .unwrap_err()
            .to_string()
            .contains("water-rs/not-waterui")
        );

        let wrong_tag = certification(FrameworkChannel::Stable, "v0.4.0");
        assert!(
            verify_certification(
                &crate::toolchain::Host::current(),
                &wrong_tag,
                Some(&release),
                repository
            )
            .unwrap_err()
            .to_string()
            .contains("does not match its release")
        );

        // A manifest read from disk has no release; the tag check is skipped.
        verify_certification(
            &crate::toolchain::Host::current(),
            &wrong_tag,
            None,
            repository,
        )
        .unwrap();

        let stable = certification(FrameworkChannel::Stable, "v0.4.1");
        verify_certification(
            &crate::toolchain::Host::current(),
            &stable,
            Some(&release),
            repository,
        )
        .unwrap();
    }

    #[test]
    fn manifest_loading_verifies_a_certification_from_disk() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("framework.json");
        let manifest = serde_json::json!({
            "schema_version": 2,
            "channel": "stable",
            "repository": "water-rs/waterui",
            "revision": "a".repeat(40),
            "tag": "v0.4.1",
            "lockfiles": {"Cargo.lock": "f".repeat(64)},
            "submodules": {
                "kit": "c".repeat(40),
            },
            "scaffold": {
                "hydrolysis-path": "backends/hydrolysis",
                "hydrolysis-m3-version": "0.2.0",
                "waterui-gtk-version": "0.1.2",
                "apple-backend-path": "backends/apple",
            },
            "metadata": {
                "minimum-cli-version": "0.1.0",
                "backend-contract": 2,
                "android-min-api-level": 33,
                "android-gradle-version": "9.7.1",
                "apple-backend-path": "backends/apple",
                "hydrolysis-path": "backends/hydrolysis",
            },
        });
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let repository = framework_repository();
        let certification = smol::block_on(load_manifest(
            &crate::toolchain::Host::current(),
            &path,
            repository,
        ))
        .unwrap();
        assert_eq!(certification.channel, FrameworkChannel::Stable);
        assert_eq!(certification.tag, "v0.4.1");

        std::fs::write(&path, b"not json").unwrap();
        assert!(
            smol::block_on(load_manifest(
                &crate::toolchain::Host::current(),
                &path,
                repository
            ))
            .is_err()
        );
    }

    /// The Rust scaffold derivation and `framework_manifest.py`'s must produce
    /// the same table for the same tree — this asserts the Rust side against
    /// the fixture manifest, which carries the framework root manifest's
    /// metadata table and the workspace requirements `scaffold-packages`
    /// names.
    #[test]
    fn framework_scaffold_derives_from_the_framework_manifest() {
        let root: toml::Value = toml::from_str(include_str!(
            "../../tests/fixtures/framework_checkout_manifest.toml"
        ))
        .unwrap();
        let scaffold = framework_scaffold(&root).unwrap();
        let workspace = |name: &str| {
            let pins = &root["package"]["metadata"]["waterui"]["scaffold-pins"];
            let dependency = pins
                .get(name)
                .unwrap_or_else(|| &root["workspace"]["dependencies"][name]);
            dependency
                .as_str()
                .or_else(|| dependency.get("version").and_then(toml::Value::as_str))
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            scaffold,
            BTreeMap::from([
                (
                    "hydrolysis-m3-version".to_owned(),
                    workspace("hydrolysis-m3")
                ),
                ("waterui-gtk-version".to_owned(), workspace("waterui-gtk")),
                (
                    "waterui-gtk-git".to_owned(),
                    "https://github.com/water-rs/gtk-backend".to_owned()
                ),
                (
                    "waterui-gtk-rev".to_owned(),
                    "3162043e618e759bea6d6e52ec75c6ee1273c080".to_owned()
                ),
                (
                    "waterui-winui-version".to_owned(),
                    workspace("waterui-winui")
                ),
                (
                    "waterui-winui-git".to_owned(),
                    "https://github.com/water-rs/winui-backend".to_owned()
                ),
                (
                    "waterui-winui-rev".to_owned(),
                    "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee".to_owned()
                ),
                ("apple-backend-path".to_owned(), "backends/apple".to_owned()),
                (
                    "hydrolysis-path".to_owned(),
                    "backends/hydrolysis".to_owned()
                ),
                (
                    "hydrolysis-android-host-subdirectory".to_owned(),
                    "backends/hydrolysis/android".to_owned()
                ),
            ])
        );
    }

    #[test]
    fn framework_scaffold_rejects_a_git_package_without_a_revision() {
        let mut root: toml::Value = toml::from_str(include_str!(
            "../../tests/fixtures/framework_checkout_manifest.toml"
        ))
        .unwrap();
        let gtk = &mut root["package"]["metadata"]["waterui"]["scaffold-pins"]["waterui-gtk"];
        gtk.as_table_mut()
            .unwrap()
            .insert("branch".to_owned(), toml::Value::String("dev".to_owned()));
        gtk.as_table_mut().unwrap().remove("rev");
        let error = framework_scaffold(&root).unwrap_err();
        assert!(error.to_string().contains("waterui-gtk"), "{error:?}");
    }

    #[test]
    fn framework_scaffold_validates_the_member_and_host_paths() {
        for (key, value) in [
            ("hydrolysis-android-host-subdirectory", "../outside"),
            ("hydrolysis-android-host-subdirectory", "/absolute"),
            ("hydrolysis-android-host-subdirectory", ""),
            ("hydrolysis-path", "../outside"),
            ("hydrolysis-path", "/absolute"),
            ("hydrolysis-path", ""),
        ] {
            let mut root: toml::Value = toml::from_str(include_str!(
                "../../tests/fixtures/framework_checkout_manifest.toml"
            ))
            .unwrap();
            root["package"]["metadata"]["waterui"][key] = toml::Value::String(value.to_owned());
            let error = framework_scaffold(&root).unwrap_err();
            assert!(error.to_string().contains(key), "{key}={value}: {error:?}");
        }
    }

    /// The Git member every channel emits — the framework repository at the
    /// selected revision; `stable` resolves the certified release's
    /// provenance — and never a backend repository of its own. `hydrolysis`
    /// resolves through the same shared `member_source` (#1635). Dev emits
    /// the ecosystem branch while the selection keeps the exact revision.
    #[test]
    fn member_sources_pin_the_framework_source_on_every_channel() {
        let repository = framework_repository();
        let revision = 'a'.to_string().repeat(40);
        for framework in [stable_framework(), dev_framework(), nightly_framework()] {
            for member in [APPLE_BACKEND, HYDROLYSIS] {
                let detail = framework.member_source(member).unwrap();
                assert_eq!(detail.git.as_deref(), Some(repository));
                if framework.channel() == Some(FrameworkChannel::Dev) {
                    assert_eq!(detail.branch.as_deref(), Some("main"));
                    assert_eq!(detail.rev, None);
                } else {
                    assert_eq!(detail.rev.as_deref(), Some(revision.as_str()));
                    assert_eq!(detail.branch, None);
                }
            }
        }
    }

    #[test]
    fn member_sources_require_the_declared_member_path() {
        for (key, member) in [
            ("apple-backend-path", APPLE_BACKEND),
            ("hydrolysis-path", HYDROLYSIS),
        ] {
            let mut framework = stable_framework();
            framework.metadata.remove(key);
            let error = framework.member_source(member).unwrap_err().to_string();
            assert!(error.contains(key), "{error}");
        }
    }

    #[test]
    fn in_tree_member_requirement_accepts_the_declared_layout_on_every_channel() {
        for framework in [stable_framework(), dev_framework(), nightly_framework()] {
            for member in [APPLE_BACKEND, HYDROLYSIS] {
                framework.require_in_tree_member(member).unwrap();
            }
        }
    }

    /// The pre-move layout failure must name the installed CLI, the selected
    /// framework's coordinates, the declaration it lacks, and the channels
    /// that carry the member — the remedies #1953 asks the failure to state.
    #[test]
    fn in_tree_member_requirement_names_the_cli_framework_and_remedy() {
        let mut framework = stable_framework();
        framework.metadata.remove("apple-backend-path");
        let error = framework
            .require_in_tree_member(APPLE_BACKEND)
            .unwrap_err()
            .to_string();
        assert!(error.contains(env!("CARGO_PKG_VERSION")), "{error}");
        assert!(error.contains("apple-backend-path"), "{error}");
        assert!(error.contains("waterui-apple"), "{error}");
        assert!(error.contains("water channel dev"), "{error}");
        assert!(error.contains("water channel nightly"), "{error}");
    }

    fn patch_version(dependencies: &BTreeMap<String, Dependency>, name: &str) -> String {
        match &dependencies[name] {
            Dependency::Detailed(detail) => detail.version.as_ref().unwrap().to_string(),
            other => panic!("{name} resolved to {other:?}"),
        }
    }

    fn lockfile(packages: Vec<cargo_lock::Package>) -> Lockfile {
        Lockfile {
            packages,
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        }
    }

    fn package_with_deps(
        name: &str,
        version: &str,
        source: Option<&str>,
        deps: &[&cargo_lock::Package],
    ) -> cargo_lock::Package {
        let mut pkg = package(name, version, source);
        pkg.dependencies = deps.iter().copied().map(LockedDependency::from).collect();
        pkg
    }

    fn collect_manifest_member_deps(
        checkout: &Path,
        manifest_rel: &str,
        workspace_dependencies: &toml::Table,
    ) -> BTreeSet<String> {
        let manifest: toml::Value =
            toml::from_str(&std::fs::read_to_string(checkout.join(manifest_rel)).unwrap()).unwrap();
        let mut tables: Vec<&toml::Table> = Vec::new();
        for section in ["dependencies", "build-dependencies"] {
            if let Some(table) = manifest.get(section).and_then(toml::Value::as_table) {
                tables.push(table);
            }
        }
        if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
            for target in targets.values() {
                for section in ["dependencies", "build-dependencies"] {
                    if let Some(table) = target.get(section).and_then(toml::Value::as_table) {
                        tables.push(table);
                    }
                }
            }
        }
        let mut found = BTreeSet::new();
        for table in tables {
            for (name, spec) in table {
                if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true) {
                    if let Some(ws_spec) = workspace_dependencies.get(name)
                        && ws_spec.get("path").is_some()
                    {
                        let package = ws_spec
                            .get("package")
                            .and_then(toml::Value::as_str)
                            .unwrap_or(name);
                        found.insert(package.to_owned());
                    }
                } else if spec.get("path").is_some() {
                    let package = spec
                        .get("package")
                        .and_then(toml::Value::as_str)
                        .unwrap_or(name);
                    found.insert(package.to_owned());
                }
            }
        }
        found
    }

    /// The stable member-substitution table: every published workspace member
    /// transitively reachable from the Git-sourced `*-path` members in the
    /// certified lock — `path` entries in `[patch.crates-io]`, `path` +
    /// `version` entries in `[workspace.dependencies]`, publishable
    /// `release-plz.toml` packages, and the `waterui` facade — resolves to the
    /// exact version the certified lock records, under the framework's Git
    /// source. The `*-path` members (`waterui-apple`, `hydrolysis`) are never
    /// substituted, and the crates.io table keeps the framework's Git pins
    /// plus a member-source entry for the member the workspace redirects — the
    /// row `hydrolysis-m3`'s `hydrolysis` requirement resolves through (#1635).
    #[test]
    fn stable_member_substitutions_patch_path_members_to_lock_versions() {
        let root: toml::Value = toml::from_str(
            r#"
[patch.crates-io]
waterui-core = { path = "core" }
waterui-graphics = { path = "components/visual/graphics" }
hydrolysis = { path = "backends/hydrolysis" }
nami = { git = "https://github.com/water-rs/nami", rev = "f1db5017f5d64cb45b9b304c74ff420377258476" }
hydrolysis-m3 = { git = "https://github.com/water-rs/hydrolysis-m3", rev = "d8872e5" }
"#,
        )
        .unwrap();
        let core = package("waterui-core", "0.5.1", None);
        let graphics = package_with_deps("waterui-graphics", "0.5.1", None, &[&core]);
        let facade = package_with_deps("waterui", "0.4.1", None, &[&core]);
        let nami = package(
            "nami",
            "0.11.1",
            Some(
                "git+https://github.com/water-rs/nami?rev=f1db5017f5d64cb45b9b304c74ff420377258476#f1db5017",
            ),
        );
        let apple = package_with_deps("waterui-apple", "0.4.1", None, &[&facade, &graphics, &nami]);
        let hydrolysis = package_with_deps("hydrolysis", "0.3.1", None, &[&facade]);
        let lock = Lockfile {
            packages: vec![facade, core, graphics, apple, hydrolysis, nami],
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let metadata = toml::toml! {
            apple-backend-path = "backends/apple"
            hydrolysis-path = "backends/hydrolysis"
        };
        let repository = framework_repository();
        let revision = "a".repeat(40);
        let patches =
            stable_member_substitutions(&root, None, &lock, repository, &revision, &metadata)
                .unwrap();
        let dependencies = &patches[repository];
        let version = |name: &str| match &dependencies[name] {
            Dependency::Detailed(detail) => detail.version.as_ref().unwrap().to_string(),
            other => panic!("{name} resolved to {other:?}"),
        };
        assert_eq!(version("waterui"), "=0.4.1");
        assert_eq!(version("waterui-core"), "=0.5.1");
        assert_eq!(version("waterui-graphics"), "=0.5.1");
        assert!(!dependencies.contains_key("waterui-apple"));
        assert!(!dependencies.contains_key("hydrolysis"));
        assert!(!dependencies.contains_key("nami"));

        let crates_io = &patches["crates-io"];
        let Dependency::Detailed(hydrolysis) = &crates_io["hydrolysis"] else {
            panic!("hydrolysis resolves as a member of the framework source");
        };
        assert_eq!(hydrolysis.git.as_deref(), Some(repository));
        assert_eq!(hydrolysis.rev.as_deref(), Some(revision.as_str()));
        assert!(hydrolysis.path.is_none());
        assert!(!crates_io.contains_key("waterui-apple"));
        let Dependency::Detailed(nami) = &crates_io["nami"] else {
            panic!("the framework's git pins ride verbatim");
        };
        assert_eq!(
            nami.git.as_deref(),
            Some("https://github.com/water-rs/nami")
        );
        let Dependency::Detailed(m3) = &crates_io["hydrolysis-m3"] else {
            panic!("the theme's own pin rides verbatim");
        };
        assert_eq!(
            m3.git.as_deref(),
            Some("https://github.com/water-rs/hydrolysis-m3")
        );

        // A reachable member or declared `*-path` root missing from the lock
        // fails fast rather than silently dropping substitutions.
        for missing in ["waterui-graphics", "waterui-apple"] {
            let mut incomplete = lock.clone();
            incomplete
                .packages
                .retain(|package| package.name.as_str() != missing);
            let error = stable_member_substitutions(
                &root,
                None,
                &incomplete,
                repository,
                &revision,
                &metadata,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(missing), "{error}");
        }

        // A revision declaring no `*-path` member resolves no Git member —
        // nothing needs substituting.
        let patches = stable_member_substitutions(
            &root,
            None,
            &lock,
            repository,
            &revision,
            &toml::Table::new(),
        )
        .unwrap();
        assert!(patches.is_empty());
    }

    #[test]
    fn stable_member_substitutions_include_workspace_path_and_release_plz_members() {
        let root: toml::Value = toml::from_str(
            r#"
[workspace.dependencies]
waterui-frame-rate = { version = "0.6.0", path = "utils/frame-rate", default-features = false }
easing-alias = { package = "waterui-easing", version = "0.6.0", path = "utils/easing" }
internal-fixture = { path = "tests/fixture" }
hydrolysis = { version = "0.7.0", path = "backends/hydrolysis" }
waterui-apple = { version = "0.1.0", path = "backends/apple" }
serde = "1.0"

[patch.crates-io]
waterui-core = { path = "core" }
hydrolysis = { path = "backends/hydrolysis" }
"#,
        )
        .unwrap();
        let release_plz: toml::Value = toml::from_str(
            "[workspace]\npublish = true\n\
             [[package]]\nname = \"cocoa-ui\"\n\
             [[package]]\nname = \"hydrolysis\"\n\
             [[package]]\nname = \"unpublished-tool\"\npublish = false\n\
             [[package]]\nname = \"unreleased-tool\"\nrelease = false\n",
        )
        .unwrap();
        let core = package("waterui-core", "0.6.0", None);
        let facade = package_with_deps("waterui", "0.6.1", None, &[&core]);
        let frame_rate = package("waterui-frame-rate", "0.6.0", None);
        let easing = package("waterui-easing", "0.6.0", None);
        let cocoa_ui = package_with_deps("cocoa-ui", "0.1.0", None, &[&easing]);
        let internal_fixture = package("internal-fixture", "0.0.0", None);
        let unpublished_tool = package("unpublished-tool", "0.0.0", None);
        let unreleased_tool = package("unreleased-tool", "0.0.0", None);
        let apple_deps = [
            &facade,
            &frame_rate,
            &cocoa_ui,
            &internal_fixture,
            &unpublished_tool,
            &unreleased_tool,
        ];
        let apple = package_with_deps("waterui-apple", "0.1.0", None, &apple_deps);
        let hydrolysis = package_with_deps("hydrolysis", "0.7.0", None, &[&facade]);
        let lock = lockfile(vec![
            facade,
            core,
            frame_rate,
            easing,
            cocoa_ui,
            internal_fixture,
            unpublished_tool,
            unreleased_tool,
            apple,
            hydrolysis,
        ]);
        let metadata = toml::toml! {
            apple-backend-path = "backends/apple"
            hydrolysis-path = "backends/hydrolysis"
        };
        let patches = stable_member_substitutions(
            &root,
            Some(&release_plz),
            &lock,
            framework_repository(),
            &"b".repeat(40),
            &metadata,
        )
        .unwrap();
        let dependencies = &patches[framework_repository()];
        for (name, expected) in [
            ("waterui", "=0.6.1"),
            ("waterui-core", "=0.6.0"),
            ("waterui-frame-rate", "=0.6.0"),
            ("waterui-easing", "=0.6.0"),
            ("cocoa-ui", "=0.1.0"),
        ] {
            assert_eq!(patch_version(dependencies, name), expected);
        }
        for excluded in [
            "easing-alias",
            "internal-fixture",
            "unpublished-tool",
            "unreleased-tool",
            "waterui-apple",
            "hydrolysis",
            "serde",
        ] {
            assert!(
                !dependencies.contains_key(excluded),
                "unexpected `{excluded}`"
            );
        }
    }

    #[test]
    fn stable_member_substitutions_exclude_unreachable_workspace_crates() {
        let root: toml::Value = toml::from_str(
            r#"
[workspace.dependencies]
waterui-mcp-protocol = { version = "0.6.0", path = "components/devtools/mcp/protocol" }

[patch.crates-io]
waterui-core = { path = "core" }
waterui-chromium = { path = "components/platform/chromium" }
hydrolysis = { path = "backends/hydrolysis" }
"#,
        )
        .unwrap();
        let release_plz: toml::Value = toml::from_str(
            r#"
[workspace]
publish = true

[[package]]
name = "waterui-cli"
"#,
        )
        .unwrap();
        let core = package("waterui-core", "0.6.0", None);
        let facade = package_with_deps("waterui", "0.6.1", None, &[&core]);
        let mcp_protocol = package("waterui-mcp-protocol", "0.6.0", None);
        let chromium = package("waterui-chromium", "0.6.0", None);
        let cli = package_with_deps("waterui-cli", "0.6.1", None, &[&core, &mcp_protocol]);
        let apple = package_with_deps("waterui-apple", "0.1.0", None, &[&facade]);
        let hydrolysis = package_with_deps("hydrolysis", "0.7.0", None, &[&facade]);
        let lock = Lockfile {
            packages: vec![facade, core, mcp_protocol, chromium, cli, apple, hydrolysis],
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let metadata = toml::toml! {
            apple-backend-path = "backends/apple"
            hydrolysis-path = "backends/hydrolysis"
        };
        let repository = framework_repository();
        let revision = "d".repeat(40);
        let patches = stable_member_substitutions(
            &root,
            Some(&release_plz),
            &lock,
            repository,
            &revision,
            &metadata,
        )
        .unwrap();
        let dependencies = &patches[repository];

        assert!(dependencies.contains_key("waterui"));
        assert!(dependencies.contains_key("waterui-core"));
        for excluded in ["waterui-cli", "waterui-mcp-protocol", "waterui-chromium"] {
            assert!(
                !dependencies.contains_key(excluded),
                "unexpected `{excluded}`"
            );
        }
    }

    #[test]
    fn stable_member_substitutions_cover_current_workspace_backends() {
        let checkout = crate::pinned_framework::checkout();
        let root: toml::Value =
            toml::from_str(&std::fs::read_to_string(checkout.join("Cargo.toml")).unwrap()).unwrap();
        let release_plz: toml::Value =
            toml::from_str(&std::fs::read_to_string(checkout.join("release-plz.toml")).unwrap())
                .unwrap();
        let lock: Lockfile = std::fs::read_to_string(checkout.join("Cargo.lock"))
            .unwrap()
            .parse()
            .unwrap();
        let metadata = framework_metadata(&root).unwrap();
        let repository = framework_repository();
        let revision = "c".repeat(40);
        let patches = stable_member_substitutions(
            &root,
            Some(&release_plz),
            &lock,
            repository,
            &revision,
            &metadata,
        )
        .unwrap();
        let dependencies = &patches[repository];

        for expected in [
            "waterui",
            "waterui-core",
            "waterui-frame-rate",
            "waterui-apple-menu",
            "waterui-easing",
            "waterui-contract",
            "apple-availability",
            "waterui-resources",
            "cocoa-ui",
            "hydrolysis-style",
            "cherenkov",
            "cherenkov-gpu",
        ] {
            assert!(
                dependencies.contains_key(expected),
                "expected `{expected}` in stable git patch table"
            );
        }
        for excluded in [
            "waterui-apple",
            "hydrolysis",
            "waterui-cli",
            "waterui-mcp",
            "waterui-mcp-protocol",
            "waterui-inspector-app",
            "waterui-catalog",
            "waterui-chromium",
            "waterui-dylib",
            "cherenkov-oracle",
            "cherenkov-scene",
        ] {
            assert!(
                !dependencies.contains_key(excluded),
                "unexpected `{excluded}` in stable git patch table"
            );
        }

        // Every non-dev workspace-member dependency directly referenced by the
        // Git-sourced backends (and their in-tree helper `cocoa-ui`) must be
        // substituted so Cargo never resolves a second git copy beside crates.io.
        let workspace_dependencies = root["workspace"]["dependencies"].as_table().unwrap();
        for manifest_rel in [
            "backends/apple/Cargo.toml",
            "backends/hydrolysis/Cargo.toml",
            "backends/apple/cocoa-ui/Cargo.toml",
        ] {
            for dep in collect_manifest_member_deps(&checkout, manifest_rel, workspace_dependencies)
            {
                assert!(
                    dependencies.contains_key(&dep),
                    "{manifest_rel} depends on workspace member `{dep}`, which is missing from the stable git patch table"
                );
            }
        }
    }

    /// `stable` certifies a canonical lock the way `dev` and `nightly` do
    /// (#1240): `cargo_lock` verifies the recorded checksum and annotates
    /// the release lock's member identities the way a stable project
    /// resolves them — a `*-path` member at the release's Git source,
    /// every other member at the registry, and a member edge onto either
    /// rewritten to the same identity — while a sourced package keeps the
    /// pin that lets Cargo select a version the index no longer offers.
    #[test]
    fn a_stable_canonical_lock_annotates_member_identities() {
        let repository = framework_repository();
        let revision = 'a'.to_string().repeat(40);
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let git = format!("git+{repository}?rev={revision}#{revision}");
        let mut facade = package("waterui", "0.5.2", None);
        let core = package("waterui-core", "0.5.2", None);
        let apple = package("waterui-apple", "0.5.2", None);
        facade.dependencies = vec![
            LockedDependency::from(&core),
            LockedDependency::from(&apple),
        ];
        let lock = Lockfile {
            packages: vec![
                facade,
                core,
                apple,
                package("hydrolysis", "0.3.1", None),
                package("waterkit-audio", "0.1.4", Some(registry)),
            ],
            version: cargo_lock::ResolveVersion::V4,
            root: None,
            metadata: BTreeMap::default(),
            patch: cargo_lock::Patch::default(),
        };
        let contents = lock.to_string();
        // The fixture's stable release already pins revision 'a'×40, the
        // identity `git` above names.
        let framework = test_fixtures::stable_framework_certifying(contents.as_bytes());
        let parsed = framework
            .cargo_lock(contents.as_bytes())
            .expect("the recorded checksum admits the canonical lock");
        let source_of = |name: &str| {
            parsed
                .packages
                .iter()
                .find(|package| package.name.as_str() == name)
                .unwrap_or_else(|| panic!("the annotated lock carries {name}"))
                .source
                .as_ref()
                .map(ToString::to_string)
        };
        assert_eq!(source_of("waterui").as_deref(), Some(registry));
        assert_eq!(source_of("waterui-core").as_deref(), Some(registry));
        assert_eq!(source_of("waterui-apple").as_deref(), Some(git.as_str()));
        assert_eq!(source_of("hydrolysis").as_deref(), Some(git.as_str()));
        assert_eq!(source_of("waterkit-audio").as_deref(), Some(registry));

        // A member edge follows the member's annotated source: `waterui`'s
        // `waterui-core` requirement resolves at the registry, its
        // `waterui-apple` requirement at the release's Git source — the
        // identities `stable_member_substitutions` writes.
        let facade = parsed
            .packages
            .iter()
            .find(|package| package.name.as_str() == "waterui")
            .unwrap();
        let edge = |name: &str| {
            facade
                .dependencies
                .iter()
                .find(|dependency| dependency.name.as_str() == name)
                .unwrap_or_else(|| panic!("waterui names {name}"))
                .source
                .as_ref()
                .map(ToString::to_string)
        };
        // A dependency edge carries the requirement's source form — the
        // git source without its `#` precise fragment, as Cargo emits it.
        let edge_git = format!("git+{repository}?rev={revision}");
        assert_eq!(edge("waterui-core").as_deref(), Some(registry));
        assert_eq!(edge("waterui-apple").as_deref(), Some(edge_git.as_str()));

        // `Water.lock` bytes that drifted from the recorded checksum are
        // rejected with the reconcile command — the same guard `dev` and
        // `nightly` apply.
        let mut drifted = lock;
        drifted
            .packages
            .push(package("serde", "1.0.228", Some(registry)));
        let error = framework
            .cargo_lock(drifted.to_string().as_bytes())
            .unwrap_err()
            .to_string();
        assert!(error.contains("water channel stable"), "{error}");
        assert!(error.contains(&revision), "{error}");
    }

    /// A stable selection written before the channel carried a canonical
    /// lock records no checksum: `canonical_lock` finds no seed and
    /// `canonical_lock_of` refuses one — the behavior those selections
    /// were created under is preserved (#1240).
    #[test]
    fn a_stable_selection_without_a_lock_checksum_seeds_nothing() {
        let framework = test_fixtures::stable_framework();
        smol::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            assert!(
                framework
                    .canonical_lock(directory.path())
                    .await
                    .unwrap()
                    .is_none()
            );
        });
        let error = framework
            .canonical_lock_of(b"version = 4\n".to_vec())
            .err()
            .expect("a checksum-less stable selection has no canonical lock")
            .to_string();
        assert!(error.contains("canonical lock"), "{error}");
    }

    /// The Hydrolysis Android host is the selected framework source itself:
    /// a channel answers its own `(repository, revision)` — `stable` the
    /// certified release's provenance — a local checkout its own root, and
    /// the subdirectory names the Gradle root inside that source (#1428,
    /// #1635).
    #[test]
    fn the_hydrolysis_android_host_is_the_selected_framework_source() {
        let repository = framework_repository();
        let revision = 'a'.to_string().repeat(40);
        for framework in [stable_framework(), dev_framework(), nightly_framework()] {
            let HydrolysisAndroidHost::Git {
                url,
                revision: resolved,
            } = framework.hydrolysis_android_host().unwrap()
            else {
                panic!("a channel framework resolves its host by Git source");
            };
            assert_eq!(url, repository);
            assert_eq!(resolved, revision);
            assert_eq!(
                framework.hydrolysis_android_host_subdirectory().unwrap(),
                "backends/hydrolysis/android"
            );
        }

        let mut missing = stable_framework();
        missing
            .scaffold
            .remove("hydrolysis-android-host-subdirectory");
        let error = missing
            .hydrolysis_android_host_subdirectory()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("hydrolysis-android-host-subdirectory"),
            "{error}"
        );
    }

    #[test]
    fn declared_apple_backend_path_resolves_without_a_gitlink() -> std::io::Result<()> {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("waterui");
        write_local_checkout(&root)?;

        let framework = smol::block_on(ResolvedFramework::for_local_checkout(
            &crate::toolchain::Host::current(),
            &root,
        ))
        .unwrap();
        assert_eq!(framework.member_path(APPLE_BACKEND), Some("backends/apple"));
        assert!(framework.git_source().is_none());
        Ok(())
    }

    /// A checkout from before the backend's return declares no
    /// `apple-backend-path`: the CLI cannot scaffold it, so resolution
    /// rejects it before anything is written — nothing is invented from an
    /// old gitlink or a separate repository — and names the missing key and
    /// the ways forward.
    #[test]
    fn a_checkout_without_a_member_declaration_is_rejected() -> std::io::Result<()> {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("waterui");
        write_apple_pathless_checkout(&root)?;

        let error = smol::block_on(ResolvedFramework::for_local_checkout(
            &crate::toolchain::Host::current(),
            &root,
        ))
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("declares no `apple-backend-path`:"),
            "{error}"
        );
        assert!(!error.contains("hydrolysis-path"), "{error}");
        assert!(error.contains("--channel dev"), "{error}");
        assert!(
            error.contains(&format!("<{FRAMEWORK_MEMBERS_CLI_VERSION}' --locked")),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn local_checkout_resolves_from_its_own_manifest() -> std::io::Result<()> {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("waterui");
        write_local_checkout(&root)?;
        let framework = smol::block_on(ResolvedFramework::for_local_checkout(
            &crate::toolchain::Host::current(),
            &root,
        ))
        .unwrap();
        assert_eq!(framework.channel(), None);
        assert_eq!(
            framework.scaffold_value("hydrolysis-path"),
            "backends/hydrolysis"
        );
        let HydrolysisAndroidHost::Local { root: host_root } =
            framework.hydrolysis_android_host().unwrap()
        else {
            panic!("a local checkout resolves its host in place");
        };
        assert_eq!(host_root, root);
        assert_eq!(
            framework.hydrolysis_android_host_subdirectory().unwrap(),
            "backends/hydrolysis/android"
        );
        assert_eq!(
            framework.scaffold_value("apple-backend-path"),
            "backends/apple"
        );
        assert_eq!(framework.scaffold_value("waterui-version"), "0.4.1");
        assert!(framework.git_source().is_none());
        Ok(())
    }

    #[test]
    fn rev_argument_accepts_only_a_commit_hash() {
        assert!(validate_rev("225259c80").is_ok());
        assert!(validate_rev(&"a".repeat(40)).is_ok());
        for rev in ["abc", "main", "dev", "HEAD~1", "", &"a".repeat(41)] {
            assert!(validate_rev(rev).is_err(), "`{rev}` must be rejected");
        }
    }

    fn git_fact_host(machine: &crate::toolchain::testing::TestMachine) -> Host {
        machine.install("git");
        machine.respond("GIT_REVISION", &"a".repeat(40));
        machine.respond("GIT_HEAD", &"b".repeat(40));
        machine.respond("GIT_SHALLOW", "true");
        machine.host([("WATERUI_FAKE_LOG", machine.root().join("git.log"))])
    }

    fn gate_url() -> String {
        format!(
            "https://api.github.com/repos/water-rs/waterui/actions/workflows/ci.yml/runs?branch=main&head_sha={}&status=success&event=push&per_page=1",
            "a".repeat(40)
        )
    }

    #[test]
    fn channel_git_facts_reads_files_and_gitlinks_without_http() {
        let machine = crate::toolchain::testing::TestMachine::new();
        let host = git_fact_host(&machine);
        let tree = smol::block_on(FrameworkTree::fetch(
            &host,
            framework_repository(),
            &"a".repeat(40),
        ))
        .unwrap();
        for path in ["Cargo.toml", "Cargo.lock", ".gitmodules"] {
            machine.respond("GIT_FILE", "file contents");
            machine.respond(
                "GIT_ENTRY",
                &format!("100644 blob {}\t{path}", "c".repeat(40)),
            );
            assert_eq!(
                smol::block_on(tree.optional_file(&host, path))
                    .unwrap()
                    .unwrap(),
                b"file contents\n"
            );
        }
        machine.respond(
            "GIT_ENTRY",
            &format!("160000 commit {}\tkit", "d".repeat(40)),
        );
        assert_eq!(
            smol::block_on(tree.submodule_pin(&host, "kit")).unwrap(),
            Some("d".repeat(40))
        );
        machine.respond("GIT_ENTRY", &format!("040000 tree {}\tkit", "e".repeat(40)));
        assert!(
            smol::block_on(tree.submodule_pin(&host, "kit"))
                .unwrap()
                .is_none()
        );
        machine.respond("GIT_ENTRY", "");
        assert!(
            smol::block_on(tree.optional_file(&host, ".gitmodules"))
                .unwrap()
                .is_none()
        );
        let log = std::fs::read_to_string(machine.root().join("git.log")).unwrap();
        assert!(log.contains("fetch -q --depth=1 origin"), "{log}");
        assert!(
            log.contains(&format!(
                "git -c core.longpaths=true show {}:Cargo.toml",
                "a".repeat(40)
            )),
            "{log}"
        );
        assert!(log.contains("ls-tree -z"), "{log}");
    }

    #[test]
    fn channel_git_facts_pinned_dev_only_requests_the_actions_gate() {
        for rev in ["aaaa".to_owned(), "a".repeat(40)] {
            let machine = crate::toolchain::testing::TestMachine::new();
            let host = git_fact_host(&machine).with_http_response(&gate_url(), zenwave::Response::new(
                serde_json::json!({"workflow_runs": [{"head_sha": "a".repeat(40), "conclusion": "success"}]}).to_string().into()
            ));
            let tree = smol::block_on(resolve_dev_at(
                &host,
                framework_repository(),
                "water-rs/waterui",
                &rev,
            ))
            .unwrap();
            assert_eq!(tree.revision, "a".repeat(40));
            let log = std::fs::read_to_string(machine.root().join("git.log")).unwrap();
            assert!(log.contains("merge-base --is-ancestor"), "{log}");
            assert!(!log.contains("--unshallow"), "{log}");
        }
    }

    #[test]
    fn channel_git_facts_fetches_treeless_commit_graph_for_historical_shallow_rev() {
        for status in ["0", "1", "128"] {
            let machine = crate::toolchain::testing::TestMachine::new();
            let host =
                git_fact_host(&machine).with_env("WATERUI_FAKE_GIT_ANCESTOR_COMPLETE", status);
            let tree = smol::block_on(FrameworkTree::fetch(
                &host,
                framework_repository(),
                &"a".repeat(40),
            ))
            .unwrap();
            let result = smol::block_on(tree.ensure_dev_ancestor(&host));
            match status {
                "0" => result.unwrap(),
                "1" => assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("is not an ancestor")
                ),
                _ => assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("git ancestry check failed")
                ),
            }
            let log = std::fs::read_to_string(machine.root().join("git.log")).unwrap();
            assert!(log.contains("ls-remote origin refs/heads/main"), "{log}");
            assert!(log.contains("--filter=tree:0"), "{log}");
            assert!(!log.contains("--unshallow"), "{log}");
            assert_eq!(log.matches("merge-base --is-ancestor").count(), 1, "{log}");
        }
    }

    #[test]
    fn channel_git_facts_skips_graph_fetch_when_shallow_rev_matches_main_tip() {
        let machine = crate::toolchain::testing::TestMachine::new();
        let host = git_fact_host(&machine);
        machine.respond("GIT_HEAD", &"a".repeat(40));
        let tree = smol::block_on(FrameworkTree::fetch(
            &host,
            framework_repository(),
            &"a".repeat(40),
        ))
        .unwrap();
        smol::block_on(tree.ensure_dev_ancestor(&host)).unwrap();
        let log = std::fs::read_to_string(machine.root().join("git.log")).unwrap();
        assert!(log.contains("ls-remote origin refs/heads/main"), "{log}");
        assert!(!log.contains("--filter=tree:0"), "{log}");
        assert!(!log.contains("--unshallow"), "{log}");
    }

    #[test]
    fn channel_git_facts_rate_limit_names_limit_reset_and_remedy() {
        for status in [403, 429] {
            let machine = crate::toolchain::testing::TestMachine::new();
            let mut response = zenwave::Response::new("rate limited".into());
            *response.status_mut() = zenwave::StatusCode::from_u16(status).unwrap();
            response
                .headers_mut()
                .insert("x-ratelimit-remaining", "0".parse().unwrap());
            response
                .headers_mut()
                .insert("x-ratelimit-limit", "60".parse().unwrap());
            response
                .headers_mut()
                .insert("x-ratelimit-reset", "1791582104".parse().unwrap());
            let host = git_fact_host(&machine).with_http_response(&gate_url(), response);
            let error = smol::block_on(resolve_dev_at(
                &host,
                framework_repository(),
                "water-rs/waterui",
                &"a".repeat(40),
            ))
            .unwrap_err()
            .to_string();
            assert!(error.contains("0/60"), "{error}");
            assert!(error.contains("2026-10-09T21:41:44Z"), "{error}");
            assert!(error.contains("WATERUI_GITHUB_TOKEN"), "{error}");
            assert!(!error.contains("does not name a commit"), "{error}");
        }
    }

    #[test]
    fn channel_git_facts_http_errors_are_not_all_rate_limits() {
        let machine = crate::toolchain::testing::TestMachine::new();
        let url = "https://api.github.com/repos/water-rs/waterui/releases";
        let mut response = zenwave::Response::new("forbidden".into());
        *response.status_mut() = zenwave::StatusCode::FORBIDDEN;
        let host = git_fact_host(&machine).with_http_response(url, response);
        let error = smol::block_on(fetch(&host, url)).unwrap_err().to_string();
        assert!(error.contains("HTTP 403"), "{error}");
        assert!(!error.contains("rate limit"), "{error}");
    }

    /// A pinned revision is held to the tip's own promise: the gate decision
    /// accepts only a successful run that names the commit itself — a run on
    /// another sha, a failed conclusion, or a response without runs all fail.
    #[test]
    fn the_gate_decision_requires_a_successful_run_on_the_commit() {
        let pin = "a".repeat(40);
        let other = "b".repeat(40);
        let run = |sha: &str, conclusion: &str| serde_json::json!({"head_sha": sha, "conclusion": conclusion});
        assert!(gate_run_succeeded(
            &serde_json::json!({"workflow_runs": [run(&pin, "success")]}),
            &pin
        ));
        assert!(gate_run_succeeded(
            &serde_json::json!({"workflow_runs": [run(&other, "success"), run(&pin, "success")]}),
            &pin
        ));
        for response in [
            serde_json::json!({"workflow_runs": [run(&pin, "failure")]}),
            serde_json::json!({"workflow_runs": [run(&other, "success")]}),
            serde_json::json!({"workflow_runs": []}),
            serde_json::json!({}),
        ] {
            assert!(
                !gate_run_succeeded(&response, &pin),
                "{response} must not pass the gate for {pin}"
            );
        }
    }

    /// A `--rev` pin beside a certified channel fails inside `resolve` —
    /// before any release is listed — the same refusal the flag layer makes.
    #[test]
    fn a_certified_channel_rejects_a_rev_pin_before_resolving() {
        for channel in [FrameworkChannel::Stable, FrameworkChannel::Nightly] {
            let message = smol::block_on(ResolvedFramework::resolve(
                &crate::toolchain::Host::current(),
                channel,
                Some("225259c80"),
            ))
            .unwrap_err()
            .to_string();
            assert!(message.contains("dev"), "{message} must name dev");
        }
    }

    #[test]
    fn workspace_root_manifest_updates_workspace_dependencies_and_root_patches() {
        let mut framework = dev_framework();
        let patch_dep: Dependency = toml::from_str::<toml::Value>(&format!(
            "git = \"https://github.com/water-rs/waterui\"\nrev = \"{}\"",
            "a".repeat(40)
        ))
        .unwrap()
        .try_into()
        .unwrap();
        framework
            .patches
            .entry("crates-io".into())
            .or_default()
            .insert("wgpu".into(), patch_dep.clone());
        framework
            .patches
            .entry("crates-io".into())
            .or_default()
            .insert("waterkit-audio".into(), patch_dep);
        framework.locked_versions.insert(
            "wgpu".into(),
            vec!["29.0.4".to_owned(), "30.0.1".to_owned()],
        );
        framework
            .locked_versions
            .insert("waterkit-audio".into(), vec!["0.4.2".to_owned()]);

        let mut previous_patches = PatchSet::default();
        let stale: Dependency =
            toml::from_str::<toml::Value>("git = \"https://github.com/water-rs/stale\"")
                .unwrap()
                .try_into()
                .unwrap();
        previous_patches
            .entry("crates-io".into())
            .or_default()
            .insert("old-framework-crate".into(), stale);

        let mut document: toml_edit::DocumentMut = r#"[workspace]
members = ["shared", "host", "client"]

[workspace.dependencies]
waterui = "0.2.0"
ui-alias = { package = "waterui", version = "0.2.0", features = ["serde"] }
waterkit-audio = { version = "0.4", features = ["aac"] }
wgpu = "30"
serde = { version = "1", features = ["derive"] }

[dependencies]
waterui = { workspace = true }

[patch.crates-io]
old-framework-crate = { git = "https://github.com/water-rs/stale" }
user-custom = { path = "../custom" }
"#
        .parse()
        .unwrap();

        framework
            .update_workspace_root_manifest(&mut document, &previous_patches)
            .unwrap();

        let ws_deps = &document["workspace"]["dependencies"];
        assert_eq!(
            ws_deps["waterui"]["git"].as_str(),
            Some(framework_repository())
        );
        assert_eq!(ws_deps["waterui"]["branch"].as_str(), Some("main"));
        assert!(ws_deps["waterui"].get("version").is_none());

        assert_eq!(ws_deps["ui-alias"]["package"].as_str(), Some("waterui"));
        assert_eq!(
            ws_deps["ui-alias"]["git"].as_str(),
            Some(framework_repository())
        );
        assert_eq!(ws_deps["ui-alias"]["features"][0].as_str(), Some("serde"));

        assert_eq!(ws_deps["waterkit-audio"]["version"].as_str(), Some("0.4.2"));
        assert_eq!(
            ws_deps["waterkit-audio"]["features"][0].as_str(),
            Some("aac")
        );
        assert_eq!(ws_deps["wgpu"]["version"].as_str(), Some("30.0.1"));
        assert_eq!(ws_deps["serde"]["version"].as_str(), Some("1"));

        // Root package's own workspace-inherited dependency stays intact.
        assert_eq!(
            document["dependencies"]["waterui"]["workspace"].as_bool(),
            Some(true)
        );

        let patches = &document["patch"]["crates-io"];
        assert!(patches.get("old-framework-crate").is_none());
        assert_eq!(patches["user-custom"]["path"].as_str(), Some("../custom"));
        assert_eq!(
            patches["waterkit-audio"]["git"].as_str(),
            Some(framework_repository())
        );
        assert_eq!(patches["waterkit-audio"]["branch"].as_str(), Some("main"));
    }

    #[test]
    fn workspace_member_manifest_keeps_inherited_dependencies_and_strips_framework_patches() {
        let mut framework = dev_framework();
        let patch_dep: Dependency = toml::from_str::<toml::Value>(&format!(
            "git = \"https://github.com/water-rs/waterui\"\nrev = \"{}\"",
            "a".repeat(40)
        ))
        .unwrap()
        .try_into()
        .unwrap();
        framework
            .patches
            .entry("crates-io".into())
            .or_default()
            .insert("wgpu".into(), patch_dep);
        framework.locked_versions.insert(
            "wgpu".into(),
            vec!["29.0.4".to_owned(), "30.0.1".to_owned()],
        );

        let mut previous_patches = PatchSet::default();
        let stale: Dependency =
            toml::from_str::<toml::Value>("git = \"https://github.com/water-rs/stale\"")
                .unwrap()
                .try_into()
                .unwrap();
        previous_patches
            .entry("crates-io".into())
            .or_default()
            .insert("old-framework-crate".into(), stale);

        let mut document: toml_edit::DocumentMut = r#"[package]
name = "host"
version = "0.1.0"
edition = "2024"

[dependencies]
waterui = { workspace = true, features = ["graphics"] }
wgpu = { workspace = true }

[dev-dependencies]
waterui-direct = { package = "waterui", version = "0.2.0" }

[patch.crates-io]
old-framework-crate = { git = "https://github.com/water-rs/stale" }
"#
        .parse()
        .unwrap();

        framework
            .update_workspace_member_manifest(&mut document, &previous_patches)
            .unwrap();

        assert_eq!(
            document["dependencies"]["waterui"]["workspace"].as_bool(),
            Some(true)
        );
        assert_eq!(
            document["dependencies"]["waterui"]["features"][0].as_str(),
            Some("graphics")
        );
        assert_eq!(
            document["dependencies"]["wgpu"]["workspace"].as_bool(),
            Some(true)
        );
        assert_eq!(
            document["dev-dependencies"]["waterui-direct"]["git"].as_str(),
            Some(framework_repository())
        );
        assert!(document.get("patch").is_none());
    }

    #[test]
    fn standalone_manifest_still_rejects_workspace_inherited_dependency() {
        let framework = dev_framework();
        let mut document: toml_edit::DocumentMut =
            "[dependencies]\nwaterui = { workspace = true }\n"
                .parse()
                .unwrap();
        let error = framework
            .update_manifest(&mut document, &PatchSet::default())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("select the framework at its Cargo workspace root"),
            "{error}"
        );
    }

    #[test]
    fn preview_backends_parse_from_framework_metadata() {
        let mut framework = dev_framework();
        let table: toml::Value = toml::from_str(
            r#"
[apple]
crate = "waterui-apple"
feature = "preview"
entry = "waterui_apple::preview::run"
session-entry = "waterui_apple::preview::run_session"
preamble = "waterui_apple::preview_info_plist!();"
platforms = ["macos", "ios"]

[tui]
crate = "waterui-tui"
feature = "preview"
entry = "waterui_tui::preview::run"
platforms = ["linux", "macos"]
"#,
        )
        .unwrap();
        framework
            .metadata
            .insert("preview-backends".to_owned(), table);

        let parsed = framework
            .preview_backends()
            .expect("parse preview-backends");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed["apple"].crate_name, "waterui-apple");
        assert_eq!(
            parsed["apple"].preamble.as_deref(),
            Some("waterui_apple::preview_info_plist!();")
        );
        assert_eq!(parsed["tui"].crate_name, "waterui-tui");
        assert_eq!(parsed["tui"].platforms, vec!["linux", "macos"]);
        assert_eq!(parsed["tui"].session_entry, None);
    }
}
