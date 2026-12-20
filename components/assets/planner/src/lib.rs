//! Shared asset discovery and planning for `WaterUI` applications.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use heck::ToSnakeCase;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use walkdir::WalkDir;
use waterui_assets_core::AssetKind;
use waterui_meta::{DirRecord, dir_record};

mod color;
#[cfg(feature = "font-declarations")]
mod font_declarations;
mod launch;

pub use color::{HexColor, InvalidHexColor};
#[cfg(feature = "font-declarations")]
pub use font_declarations::{
    FontDeclaration, FontDeclarationError, FontPlatform, FontSource, GraphScope,
    dependency_font_declarations, font_platform_scope,
};
pub use launch::{ColorScheme, LaunchConfig, LaunchPlan};

/// One `with_<slot>` builder method per theme color slot.
macro_rules! theme_slot_setters {
    ($($(#[$doc:meta])* $method:ident => $slot:ident;)*) => {
        $(
            $(#[$doc])*
            #[must_use]
            pub const fn $method(mut self, color: HexColor) -> Self {
                self.$slot = Some(color);
                self
            }
        )*
    };
}

/// The `[theme]` section of `Water.toml`: the theme color slots.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ThemeConfig {
    /// Window or page background color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    background: Option<HexColor>,
    /// Main surface color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    surface: Option<HexColor>,
    /// Secondary surface color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    surface_variant: Option<HexColor>,
    /// Border color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    border: Option<HexColor>,
    /// Primary foreground color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    foreground: Option<HexColor>,
    /// Muted foreground color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    muted_foreground: Option<HexColor>,
    /// Accent color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accent: Option<HexColor>,
    /// Foreground color used on accent surfaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accent_foreground: Option<HexColor>,
}

impl ThemeConfig {
    /// Window or page background color.
    #[must_use]
    pub const fn background(&self) -> Option<HexColor> {
        self.background
    }

    /// Sets the `background`.
    pub const fn set_background(&mut self, background: Option<HexColor>) {
        self.background = background;
    }

    /// Main surface color.
    #[must_use]
    pub const fn surface(&self) -> Option<HexColor> {
        self.surface
    }

    /// Secondary surface color.
    #[must_use]
    pub const fn surface_variant(&self) -> Option<HexColor> {
        self.surface_variant
    }

    /// Border color.
    #[must_use]
    pub const fn border(&self) -> Option<HexColor> {
        self.border
    }

    /// Primary foreground color.
    #[must_use]
    pub const fn foreground(&self) -> Option<HexColor> {
        self.foreground
    }

    /// Muted foreground color.
    #[must_use]
    pub const fn muted_foreground(&self) -> Option<HexColor> {
        self.muted_foreground
    }

    /// Accent color.
    #[must_use]
    pub const fn accent(&self) -> Option<HexColor> {
        self.accent
    }

    /// Foreground color used on accent surfaces.
    #[must_use]
    pub const fn accent_foreground(&self) -> Option<HexColor> {
        self.accent_foreground
    }
}

impl ThemeConfig {
    /// Returns whether no theme colors are configured.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.background.is_none()
            && self.surface.is_none()
            && self.surface_variant.is_none()
            && self.border.is_none()
            && self.foreground.is_none()
            && self.muted_foreground.is_none()
            && self.accent.is_none()
            && self.accent_foreground.is_none()
    }

    theme_slot_setters! {
        /// Sets the window or page background color.
        with_background => background;
        /// Sets the main surface color.
        with_surface => surface;
        /// Sets the secondary surface color.
        with_surface_variant => surface_variant;
        /// Sets the border color.
        with_border => border;
        /// Sets the primary foreground color.
        with_foreground => foreground;
        /// Sets the muted foreground color.
        with_muted_foreground => muted_foreground;
        /// Sets the accent color.
        with_accent => accent;
        /// Sets the foreground color used on accent surfaces.
        with_accent_foreground => accent_foreground;
    }
}

/// Asset bundle mounted from an application or included bundle root.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BundleMount {
    /// Logical mount name.
    name: String,
    /// Filesystem root for this mount.
    root: PathBuf,
}

impl BundleMount {
    /// Logical mount name.
    #[must_use]
    pub const fn name(&self) -> &str {
        self.name.as_str()
    }

    /// Filesystem root for this mount.
    #[must_use]
    pub const fn root(&self) -> &PathBuf {
        &self.root
    }
}

impl BundleMount {
    /// The mount `name` rooted at `root`.
    #[must_use]
    pub const fn new(name: String, root: PathBuf) -> Self {
        Self { name, root }
    }
}

/// Name prefix for `include_bundle!` mount metadata records.
///
/// `include_bundle!` emits one record per mounted directory into the
/// artifact's metadata directory section whose name is
/// `{BUNDLE_META_PREFIX}<mount>`; the CLI walks the section's records,
/// matches the prefix, and decodes the matching [`BundleMountMeta`]
/// payload.
pub const BUNDLE_META_PREFIX: &str = "waterui_meta_bundle_";

/// One bundle mount declared by `include_bundle!`, carried to the CLI as the
/// NUL-terminated payload of a `waterui_meta_bundle_*` record in the app
/// crate's metadata directory section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct BundleMountMeta {
    /// Logical mount name; `"assets"` is the main application asset root.
    mount: String,
    /// Absolute path of the mounted directory at expansion time.
    path: PathBuf,
    /// Absolute path of the toolchain project that produces `path` — the
    /// frontend root for a web mount (`include_web!`), `None` for a plain
    /// `include_bundle!`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<PathBuf>,
}

impl BundleMountMeta {
    /// Logical mount name; `"assets"` is the main application asset root.
    #[must_use]
    pub const fn mount(&self) -> &str {
        self.mount.as_str()
    }

    /// Absolute path of the mounted directory at expansion time.
    #[must_use]
    pub const fn path(&self) -> &PathBuf {
        &self.path
    }

    /// Sets the `path`.
    pub fn set_path(&mut self, path: PathBuf) {
        self.path = path;
    }

    /// Absolute path of the toolchain project that produces `path` — the
    /// frontend root for a web mount (`include_web!`), `None` for a plain
    /// `include_bundle!`.
    #[must_use]
    pub const fn project(&self) -> Option<&PathBuf> {
        self.project.as_ref()
    }

    /// Sets the toolchain project that produces `path`.
    pub fn set_project(&mut self, project: Option<PathBuf>) {
        self.project = project;
    }

    /// Takes the value apart into its fields, in declaration order.
    #[must_use]
    pub fn into_parts(self) -> (String, PathBuf, Option<PathBuf>) {
        (self.mount, self.path, self.project)
    }
}

impl BundleMountMeta {
    /// The mount `mount` of the directory `path`, produced by the toolchain
    /// project at `project` when it is a web mount.
    #[must_use]
    pub const fn new(mount: String, path: PathBuf, project: Option<PathBuf>) -> Self {
        Self {
            mount,
            path,
            project,
        }
    }

    /// The record's name — also the emitted static's item name, since a
    /// record names itself.
    #[must_use]
    pub fn record_name(&self) -> String {
        format!("{BUNDLE_META_PREFIX}{}", rust_identifier(&self.mount))
    }

    /// The directory record the emitter bakes: [`record_name`](Self::record_name),
    /// NUL, the payload, NUL — one [`dir_entry`](waterui_meta::dir_entry)-shaped
    /// record.
    ///
    /// # Panics
    ///
    /// Panics if serialization fails, which cannot happen for this type.
    #[must_use]
    pub fn to_record(&self) -> Vec<u8> {
        dir_record(self.record_name().as_bytes(), &self.to_payload())
    }

    /// Serialize as the record's payload field: JSON followed by a NUL
    /// terminator.
    ///
    /// # Panics
    ///
    /// Panics if serialization fails, which cannot happen for this type.
    #[must_use]
    pub fn to_payload(&self) -> Vec<u8> {
        let mut payload =
            serde_json::to_vec(self).expect("BundleMountMeta serialization cannot fail");
        payload.push(0);
        payload
    }

    /// Decode one metadata-directory record into the mount it describes.
    ///
    /// The record's name must carry the [`BUNDLE_META_PREFIX`]; its payload
    /// decodes like [`from_payload`](Self::from_payload).
    ///
    /// # Errors
    ///
    /// Returns [`PlannerError::NotABundleRecord`] when `record.name` does not
    /// start with [`BUNDLE_META_PREFIX`], and
    /// [`PlannerError::InvalidMountMeta`] when the payload is not a
    /// serialized [`BundleMountMeta`].
    pub fn from_record(record: DirRecord<'_>) -> Result<Self, PlannerError> {
        if !record.name.starts_with(BUNDLE_META_PREFIX.as_bytes()) {
            return Err(PlannerError::NotABundleRecord {
                name: String::from_utf8_lossy(record.name).into_owned(),
            });
        }
        Self::from_payload(record.payload)
    }

    /// Decode a record's payload field read from an artifact.
    ///
    /// A trailing NUL terminator is tolerated; anything else malformed is an
    /// error.
    ///
    /// # Errors
    ///
    /// Returns [`PlannerError::InvalidMountMeta`] when the payload is not a
    /// serialized [`BundleMountMeta`].
    pub fn from_payload(bytes: &[u8]) -> Result<Self, PlannerError> {
        let json = bytes.split(|byte| *byte == 0).next().unwrap_or_default();
        serde_json::from_slice(json).map_err(|source| PlannerError::InvalidMountMeta { source })
    }
}

/// Semantic role assigned to a planned asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AssetRole {
    /// Normal asset exposed through generated asset modules.
    Regular,
    /// Root-level application icon asset (`Icon.*`).
    AppIcon,
    /// Root-level launch screen artwork (`Launch.*`).
    LaunchImage,
}

impl AssetRole {
    /// The file stem that claims this role at the asset root, or `None` for
    /// a regular asset.
    #[must_use]
    pub const fn root_stem(self) -> Option<&'static str> {
        match self {
            Self::Regular => None,
            Self::AppIcon => Some("Icon"),
            Self::LaunchImage => Some("Launch"),
        }
    }

    /// The roles a file at the asset root can claim by its stem.
    const ROOT_ARTWORK: [Self; 2] = [Self::AppIcon, Self::LaunchImage];

    fn for_root_stem(stem: &str) -> Self {
        Self::ROOT_ARTWORK
            .into_iter()
            .find(|role| role.root_stem() == Some(stem))
            .unwrap_or(Self::Regular)
    }
}

/// The root-level artwork files seen so far while planning, by stem: each
/// role may be claimed by exactly one file.
#[derive(Default)]
struct RootArtwork(BTreeMap<&'static str, PathBuf>);

impl RootArtwork {
    fn claim(&mut self, role: AssetRole, path: &Path) -> Result<(), PlannerError> {
        let Some(stem) = role.root_stem() else {
            return Ok(());
        };
        self.0
            .insert(stem, path.to_path_buf())
            .map_or(Ok(()), |first| {
                Err(PlannerError::DuplicateArtwork {
                    stem,
                    first,
                    second: path.to_path_buf(),
                })
            })
    }
}

/// Asset discovered during bundle planning.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlannedAsset {
    /// Mount name, empty for the main application asset root.
    mount: String,
    /// Absolute source path on disk.
    source_path: PathBuf,
    /// Path relative to the asset mount.
    relative_path: PathBuf,
    /// Logical path exposed to generated code.
    logical_path: PathBuf,
    /// Inferred asset kind.
    kind: AssetKind,
    /// Inferred semantic role.
    role: AssetRole,
}

impl PlannedAsset {
    /// Mount name, empty for the main application asset root.
    #[must_use]
    pub const fn mount(&self) -> &str {
        self.mount.as_str()
    }

    /// Absolute source path on disk.
    #[must_use]
    pub const fn source_path(&self) -> &PathBuf {
        &self.source_path
    }

    /// Sets the `source_path`.
    pub fn set_source_path(&mut self, source_path: PathBuf) {
        self.source_path = source_path;
    }

    /// Path relative to the asset mount.
    #[must_use]
    pub const fn relative_path(&self) -> &PathBuf {
        &self.relative_path
    }

    /// Logical path exposed to generated code.
    #[must_use]
    pub const fn logical_path(&self) -> &PathBuf {
        &self.logical_path
    }

    /// Inferred asset kind.
    #[must_use]
    pub const fn kind(&self) -> AssetKind {
        self.kind
    }

    /// Inferred semantic role.
    #[must_use]
    pub const fn role(&self) -> AssetRole {
        self.role
    }
}

impl PlannedAsset {
    /// The asset at `source_path`, mounted under `mount` at `relative_path`
    /// and exposed to generated code as `logical_path`, with its kind and
    /// role.
    #[must_use]
    pub const fn new(
        mount: String,
        source_path: PathBuf,
        relative_path: PathBuf,
        logical_path: PathBuf,
        kind: AssetKind,
        role: AssetRole,
    ) -> Self {
        Self {
            mount,
            source_path,
            relative_path,
            logical_path,
            kind,
            role,
        }
    }

    /// Returns Rust module path segments for this asset, relative to its
    /// mount's generated module.
    #[must_use]
    pub fn module_segments(&self) -> Vec<String> {
        self.relative_path
            .parent()
            .into_iter()
            .flat_map(Path::components)
            .filter_map(|component| match component {
                std::path::Component::Normal(value) => value.to_str(),
                _ => None,
            })
            .map(rust_identifier)
            .collect()
    }

    /// Returns the generated Rust item name for this asset.
    ///
    /// # Panics
    ///
    /// Panics when the planned asset has no UTF-8 file stem.
    #[must_use]
    pub fn item_name(&self) -> String {
        let stem = self
            .logical_path
            .file_stem()
            .and_then(OsStr::to_str)
            .expect("planned asset must have a UTF-8 stem");
        rust_identifier(stem)
    }
}

/// Complete manifest describing assets discovered for a crate.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BundleManifest {
    /// Root directory of the application crate.
    crate_root: PathBuf,
    /// Main application assets directory.
    assets_root: PathBuf,
    /// Additional bundle mounts discovered from `include_bundle!`.
    mounts: Vec<BundleMount>,
    /// Planned assets across the main root and all mounts.
    assets: Vec<PlannedAsset>,
}

impl BundleManifest {
    /// Takes the value apart into its fields, in declaration order.
    #[must_use]
    pub fn into_parts(self) -> (PathBuf, PathBuf, Vec<BundleMount>, Vec<PlannedAsset>) {
        (self.crate_root, self.assets_root, self.mounts, self.assets)
    }

    /// Root directory of the application crate.
    #[must_use]
    pub const fn crate_root(&self) -> &PathBuf {
        &self.crate_root
    }

    /// Main application assets directory.
    #[must_use]
    pub const fn assets_root(&self) -> &PathBuf {
        &self.assets_root
    }

    /// Additional bundle mounts discovered from `include_bundle!`.
    #[must_use]
    pub const fn mounts(&self) -> &[BundleMount] {
        self.mounts.as_slice()
    }

    /// The mounts the bundle declares, for in-place edits.
    pub const fn mounts_mut(&mut self) -> &mut Vec<BundleMount> {
        &mut self.mounts
    }

    /// Planned assets across the main root and all mounts.
    #[must_use]
    pub const fn assets(&self) -> &[PlannedAsset] {
        self.assets.as_slice()
    }

    /// The planned assets, for in-place edits.
    pub const fn assets_mut(&mut self) -> &mut Vec<PlannedAsset> {
        &mut self.assets
    }
}

impl BundleManifest {
    /// The manifest of the crate at `crate_root` whose main assets live in
    /// `assets_root`, with its additional mounts and every planned asset.
    #[must_use]
    pub const fn new(
        crate_root: PathBuf,
        assets_root: PathBuf,
        mounts: Vec<BundleMount>,
        assets: Vec<PlannedAsset>,
    ) -> Self {
        Self {
            crate_root,
            assets_root,
            mounts,
            assets,
        }
    }

    /// The root-level artwork claiming `role` (`Icon.*`, `Launch.*`), if the
    /// project provides one.
    #[must_use]
    pub fn root_artwork(&self, role: AssetRole) -> Option<&PlannedAsset> {
        self.assets.iter().find(|asset| asset.role == role)
    }
}

/// Errors produced while discovering and planning asset bundles.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PlannerError {
    /// Failed to read `Water.toml`.
    #[error("Failed to read Water.toml at '{path}': {source}")]
    ReadWaterToml {
        /// Path to `Water.toml`.
        path: PathBuf,
        /// Underlying I/O error.
        source: std::io::Error,
    },
    /// Failed to parse `Water.toml`.
    #[error("Invalid Water.toml at '{path}': {source}")]
    InvalidWaterToml {
        /// Path to `Water.toml`.
        path: PathBuf,
        /// Underlying TOML parse error.
        source: toml::de::Error,
    },
    /// A metadata-directory record's name does not mark it as bundle mount
    /// metadata.
    #[error("Record '{name}' is not a `{BUNDLE_META_PREFIX}*` metadata record")]
    NotABundleRecord {
        /// The record's name.
        name: String,
    },
    /// A `waterui_meta_bundle_*` record payload is malformed.
    #[error("Invalid bundle mount metadata payload: {source}")]
    InvalidMountMeta {
        /// Underlying JSON decode error.
        source: serde_json::Error,
    },
    /// Included bundle root does not exist.
    #[error("include_bundle mount '{name}' points to missing directory '{path}'")]
    MissingMountRoot {
        /// Mount name.
        name: String,
        /// Missing mount root path.
        path: PathBuf,
    },
    /// A directory walk or file lookup failed inside an asset mount.
    #[error("Failed to read asset path '{path}': {source}")]
    ReadMount {
        /// The directory being walked or link being resolved.
        path: PathBuf,
        /// The failed lookup, including the offending path.
        source: std::io::Error,
    },
    /// Two assets resolve to the same logical path.
    #[error("Asset path collision at '{logical_path}' between '{first}' and '{second}'")]
    AssetCollision {
        /// Colliding logical asset path.
        logical_path: String,
        /// First source path seen.
        first: PathBuf,
        /// Second source path seen.
        second: PathBuf,
    },
    /// Two assets resolve to the same generated Rust module path.
    #[error(
        "Generated Rust asset path collision at '{module_path}' between '{first}' and '{second}'"
    )]
    ModuleCollision {
        /// Colliding generated module path.
        module_path: String,
        /// First source path seen.
        first: PathBuf,
        /// Second source path seen.
        second: PathBuf,
    },
    /// Root-level artwork (`Icon.*`, `Launch.*`) is not a supported image.
    #[error("Root-level {stem}.* asset '{path}' must be a square raster image or SVG")]
    InvalidArtworkSource {
        /// The file stem that names the role.
        stem: &'static str,
        /// Invalid artwork source path.
        path: PathBuf,
    },
    /// More than one root-level file claims the same artwork role.
    #[error("Only one root-level {stem}.* asset is allowed, found '{first}' and '{second}'")]
    DuplicateArtwork {
        /// The file stem that names the role.
        stem: &'static str,
        /// First artwork path seen.
        first: PathBuf,
        /// Second artwork path seen.
        second: PathBuf,
    },
}

#[derive(Debug, Deserialize)]
struct WaterToml {
    #[serde(default)]
    package: WaterPackage,
}

#[derive(Debug, Deserialize, Default)]
struct WaterPackage {
    #[serde(default = "default_assets_path")]
    assets_path: String,
}

fn default_assets_path() -> String {
    "assets".to_string()
}

#[must_use]
/// Converts an arbitrary path segment into a Rust identifier.
pub fn rust_identifier(segment: &str) -> String {
    let mut ident = segment.to_snake_case();
    ident.retain(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    ident = ident.trim_matches('_').to_string();
    if ident.is_empty() {
        ident = "asset".to_string();
    }
    if ident
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_digit())
    {
        ident.insert_str(0, "asset_");
    }
    if is_rust_keyword(&ident) {
        format!("r#{ident}")
    } else {
        ident
    }
}

/// Reads the configured assets path from `Water.toml`.
///
/// # Errors
///
/// Returns [`PlannerError`] when `Water.toml` cannot be read or parsed.
pub fn read_assets_path(crate_root: &Path) -> Result<String, PlannerError> {
    let path = crate_root.join("Water.toml");
    let text = fs::read_to_string(&path).map_err(|source| PlannerError::ReadWaterToml {
        path: path.clone(),
        source,
    })?;
    let water: WaterToml =
        toml::from_str(&text).map_err(|source| PlannerError::InvalidWaterToml { path, source })?;
    Ok(water.package.assets_path)
}

/// Plans one mounted directory.
///
/// `mount` is `""` or `"assets"` for the main application asset root; root
/// artwork roles and unprefixed logical paths apply only to that main mount.
/// Every other mount prefixes its logical paths with the mount name and
/// yields only [`AssetRole::Regular`] assets.
///
/// # Errors
///
/// Returns [`PlannerError`] when `root` is not a directory, an entry inside
/// the mount cannot be read, or assets collide by logical path, generated
/// module path, or root artwork role.
pub fn plan_mount(root: &Path, mount: &str) -> Result<Vec<PlannedAsset>, PlannerError> {
    let main = mount.is_empty() || mount == "assets";
    let mount_name = if main { "" } else { mount };
    if !root.is_dir() {
        return Err(PlannerError::MissingMountRoot {
            name: mount.to_string(),
            path: root.to_path_buf(),
        });
    }
    let mut assets = Vec::new();
    let mut by_logical = BTreeMap::<String, PathBuf>::new();
    let mut by_module = BTreeMap::<String, PathBuf>::new();
    let mut root_artwork = RootArtwork::default();
    collect_mount_assets(
        mount_name,
        root,
        &mut assets,
        &mut by_logical,
        &mut by_module,
        &mut root_artwork,
    )?;
    assets.sort_by(|left, right| left.logical_path.cmp(&right.logical_path));
    Ok(assets)
}

fn collect_mount_assets(
    mount_name: &str,
    root: &Path,
    assets: &mut Vec<PlannedAsset>,
    by_logical: &mut BTreeMap<String, PathBuf>,
    by_module: &mut BTreeMap<String, PathBuf>,
    root_artwork: &mut RootArtwork,
) -> Result<(), PlannerError> {
    for entry in WalkDir::new(root) {
        let entry = entry.map_err(|error| PlannerError::ReadMount {
            path: error.path().unwrap_or(root).to_path_buf(),
            source: error.into(),
        })?;
        let path = entry.path();
        // Follow file links for packaging without descending into linked directories.
        let file_type = entry.file_type();
        if !file_type.is_file() {
            if !file_type.is_symlink() {
                continue;
            }
            let target = fs::metadata(path).map_err(|source| PlannerError::ReadMount {
                path: path.to_path_buf(),
                source,
            })?;
            if !target.is_file() {
                continue;
            }
        }
        let Some(file_name) = path.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        if is_ignored_metadata_file(file_name) {
            continue;
        }
        let relative_path = path
            .strip_prefix(root)
            .expect("asset path must remain under mount root")
            .to_path_buf();
        let logical_path = if mount_name.is_empty() {
            relative_path.clone()
        } else {
            Path::new(mount_name).join(&relative_path)
        };
        let logical_key = logical_path.to_string_lossy().replace('\\', "/");
        if let Some(first) = by_logical.insert(logical_key.clone(), path.to_path_buf()) {
            return Err(PlannerError::AssetCollision {
                logical_path: logical_key,
                first,
                second: path.to_path_buf(),
            });
        }

        let role = infer_role(mount_name, &relative_path, path, root_artwork)?;
        let kind = infer_kind(path);
        let asset = PlannedAsset {
            mount: mount_name.to_string(),
            source_path: path.to_path_buf(),
            relative_path,
            logical_path,
            kind,
            role,
        };

        let module_key = asset_module_key(&asset);
        if let Some(first) = by_module.insert(module_key.clone(), path.to_path_buf()) {
            return Err(PlannerError::ModuleCollision {
                module_path: module_key,
                first,
                second: path.to_path_buf(),
            });
        }

        assets.push(asset);
    }
    Ok(())
}

fn asset_module_key(asset: &PlannedAsset) -> String {
    let mut parts = asset.module_segments();
    parts.push(asset.item_name());
    parts.join("::")
}

fn infer_role(
    mount_name: &str,
    relative_path: &Path,
    absolute_path: &Path,
    root_artwork: &mut RootArtwork,
) -> Result<AssetRole, PlannerError> {
    if !mount_name.is_empty() {
        return Ok(AssetRole::Regular);
    }
    if relative_path.components().count() != 1 {
        return Ok(AssetRole::Regular);
    }
    let Some(stem) = relative_path.file_stem().and_then(OsStr::to_str) else {
        return Ok(AssetRole::Regular);
    };
    let role = AssetRole::for_root_stem(stem);
    let Some(stem) = role.root_stem() else {
        return Ok(AssetRole::Regular);
    };
    if !matches!(infer_kind(absolute_path), AssetKind::Image) {
        return Err(PlannerError::InvalidArtworkSource {
            stem,
            path: absolute_path.to_path_buf(),
        });
    }
    root_artwork.claim(role, absolute_path)?;
    Ok(role)
}

fn infer_kind(path: &Path) -> AssetKind {
    let Some(ext) = path.extension().and_then(OsStr::to_str) else {
        return AssetKind::Data;
    };
    let lowered = ext.to_ascii_lowercase();
    AssetKind::from_extension(lowered.as_str())
}

fn is_ignored_metadata_file(name: &str) -> bool {
    matches!(name, ".DS_Store" | "Thumbs.db" | "desktop.ini")
}

fn is_rust_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "as" | "break"
            | "const"
            | "continue"
            | "crate"
            | "else"
            | "enum"
            | "extern"
            | "false"
            | "fn"
            | "for"
            | "if"
            | "impl"
            | "in"
            | "let"
            | "loop"
            | "match"
            | "mod"
            | "move"
            | "mut"
            | "pub"
            | "ref"
            | "return"
            | "self"
            | "Self"
            | "static"
            | "struct"
            | "super"
            | "trait"
            | "true"
            | "type"
            | "unsafe"
            | "use"
            | "where"
            | "while"
            | "async"
            | "await"
            | "dyn"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use tempfile::tempdir;
    use waterui_meta::dir_records;

    #[test]
    fn a_failed_walk_does_not_produce_an_empty_mount() {
        let temp = tempdir().unwrap();
        // The root can disappear between validation and enumeration.
        let root = temp.path().join("gone");
        let error = collect_mount_assets(
            "web",
            &root,
            &mut Vec::new(),
            &mut BTreeMap::new(),
            &mut BTreeMap::new(),
            &mut RootArtwork::default(),
        )
        .expect_err("a missing tree is not an empty bundle");
        assert!(
            matches!(error, PlannerError::ReadMount { path, source } if path == root && source.kind() == std::io::ErrorKind::NotFound)
        );
    }

    #[cfg(unix)]
    #[test]
    fn file_links_are_planned_but_an_unresolvable_link_fails_the_mount() {
        use std::os::unix::fs::symlink;
        let temp = tempdir().unwrap();
        let root = temp.path().join("assets");
        fs::create_dir(&root).unwrap();
        let target = temp.path().join("data.txt");
        fs::write(&target, b"data").unwrap();
        symlink(&target, root.join("linked.txt")).unwrap();
        symlink(temp.path(), root.join("directory")).unwrap();
        let planned = plan_mount(&root, "web").unwrap();
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].logical_path(), Path::new("web/linked.txt"));
        let broken = root.join("broken.txt");
        symlink(temp.path().join("missing"), &broken).unwrap();
        let error = plan_mount(&root, "web").expect_err("an unreadable asset fails the plan");
        assert!(
            matches!(error, PlannerError::ReadMount { path, source } if path == broken && source.kind() == std::io::ErrorKind::NotFound)
        );
    }

    #[test]
    fn rust_identifier_normalizes_segments() {
        assert_eq!(rust_identifier("hello-world"), "hello_world");
        assert_eq!(rust_identifier("123abc"), "asset_123abc");
        assert_eq!(rust_identifier("match"), "r#match");
    }

    #[test]
    fn ignores_known_metadata_files() {
        assert!(is_ignored_metadata_file(".DS_Store"));
        assert!(is_ignored_metadata_file("Thumbs.db"));
        assert!(!is_ignored_metadata_file(".well-known"));
    }

    #[test]
    fn plan_mount_marks_root_icon() {
        let temp = tempdir().expect("tempdir");
        let assets = temp.path().join("assets");
        fs::create_dir_all(&assets).expect("create assets");
        fs::write(assets.join("Icon.png"), b"png").expect("write icon");

        let planned = plan_mount(&assets, "").expect("plan mount");
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].role, AssetRole::AppIcon);
        assert_eq!(planned[0].logical_path, Path::new("Icon.png"));
    }

    #[test]
    fn plan_mount_marks_root_launch_artwork_and_rejects_a_second_one() {
        let temp = tempdir().expect("tempdir");
        let assets = temp.path().join("assets");
        fs::create_dir_all(assets.join("nested")).expect("create assets");
        fs::write(assets.join("Launch.svg"), b"<svg/>").expect("write launch");
        // A nested Launch.* is a regular asset, not a second claim.
        fs::write(assets.join("nested/Launch.png"), b"png").expect("write nested");

        let planned = plan_mount(&assets, "").expect("plan mount");
        let launch = planned
            .iter()
            .find(|asset| asset.role == AssetRole::LaunchImage)
            .expect("root Launch.svg is the launch image");
        assert!(launch.source_path.ends_with("Launch.svg"));
        assert!(!planned.iter().any(|asset| asset.role == AssetRole::AppIcon));

        fs::write(assets.join("Launch.png"), b"png").expect("write second launch");
        let error = plan_mount(&assets, "").expect_err("two root Launch.* files");
        assert!(matches!(
            error,
            PlannerError::DuplicateArtwork { stem: "Launch", .. }
        ));
    }

    #[test]
    fn plan_mount_prefixes_non_main_mounts() {
        let temp = tempdir().expect("tempdir");
        let dist = temp.path().join("dist");
        fs::create_dir_all(&dist).expect("create dist");
        fs::write(dist.join("app.js"), b"console.log(1)").expect("write asset");
        fs::write(dist.join("Icon.png"), b"png").expect("write icon");

        let planned = plan_mount(&dist, "web").expect("plan mount");
        assert_eq!(planned.len(), 2);
        for asset in &planned {
            assert_eq!(asset.mount, "web");
            assert_eq!(asset.role, AssetRole::Regular);
            assert_eq!(
                asset.logical_path,
                Path::new("web").join(&asset.relative_path)
            );
        }
    }

    #[test]
    fn plan_mount_rejects_missing_root() {
        let temp = tempdir().expect("tempdir");
        let error =
            plan_mount(&temp.path().join("missing"), "web").expect_err("missing root must error");
        assert!(matches!(error, PlannerError::MissingMountRoot { .. }));
    }

    #[test]
    fn bundle_mount_meta_record_round_trips() {
        let meta = BundleMountMeta {
            mount: "web".to_string(),
            path: PathBuf::from("/abs/path/dist"),
            project: Some(PathBuf::from("/abs/path")),
        };
        assert_eq!(meta.record_name(), "waterui_meta_bundle_web");
        let record = meta.to_record();
        let parsed: Vec<_> = dir_records(&record).collect();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].name, b"waterui_meta_bundle_web");
        let decoded = BundleMountMeta::from_record(parsed[0]).expect("decode record");
        assert_eq!(decoded, meta);
        // A record from another channel must not decode as a bundle mount.
        let foreign_bytes = dir_record(b"waterui_meta_tsprops_X", b"\x02\x0c");
        let foreign = dir_records(&foreign_bytes).next().expect("one record");
        assert!(matches!(
            BundleMountMeta::from_record(foreign),
            Err(PlannerError::NotABundleRecord { .. })
        ));
        // Decoding the payload without its terminator must still work.
        let payload = meta.to_payload();
        let decoded = BundleMountMeta::from_payload(&payload[..payload.len() - 1])
            .expect("decode without terminator");
        assert_eq!(decoded, meta);
    }
}
