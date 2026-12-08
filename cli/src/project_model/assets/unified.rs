use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use askama::Template;
use eyre::{Context, bail};
use futures_util::{StreamExt as _, TryStreamExt as _};
use image::ImageEncoder;
use serde::Serialize;
use sha2::{Digest, Sha256};
use smol::fs;
use waterui_assets_core::AssetKind;
use waterui_assets_planner::{
    AssetRole, BUNDLE_META_PREFIX, BundleManifest, BundleMount, ColorScheme, HexColor, LaunchPlan,
    PlannedAsset, ThemeConfig, plan_mount,
};

#[cfg(target_os = "macos")]
use super::icon::encode_macos_icns;
use super::icon::{
    IconSource, LINUX_HICOLOR_SIZES, WINDOW_ICON_SIZE, encode_png, render_android_foreground,
};
use crate::artifact_symbols::ArtifactSymbols;
use crate::project::Project;

pub const ASSET_ROOT_DIR: &str = "waterui_assets";
/// The accent every platform falls back to when `[theme]` names none.
const DEFAULT_ACCENT: HexColor = HexColor::from_rgb([0x0A, 0x84, 0xFF]);
/// Point size of the iOS launch image, rendered at 1x, 2x and 3x.
const APPLE_LAUNCH_IMAGE_POINTS: u32 = 128;
/// Asset-catalog names the generated Xcode project refers to.
const APPLE_LAUNCH_BACKGROUND_SET: &str = "LaunchBackground";
const APPLE_LAUNCH_IMAGE_SET: &str = "LaunchImage";
const ANDROID_VALUES_DIR: &str = "app/src/main/res/values";
const ANDROID_VALUES_NIGHT_DIR: &str = "app/src/main/res/values-night";
const ANDROID_DRAWABLE_DIR: &str = "app/src/main/res/drawable";
/// File name of the staged sync stamp inside the asset bundle.
const SYNC_STAMP_FILE: &str = "waterui-sync-stamp";
/// The version of what staging writes for a given source: the copy and
/// [`optimize_image`]'s re-encoding. It is part of every bundle stamp, so
/// raising it restages every bundle; raise it with any change to the bytes
/// staging produces from unchanged sources.
const STAGING_VERSION: u32 = 1;
/// Asset-catalog directory name the generated Xcode project refers to.
const APPLE_APP_ICON_SET: &str = "AppIcon.appiconset";
/// The accent color set's name inside the generated asset catalog.
const APPLE_ACCENT_COLOR_SET: &str = "AccentColor";
/// The scales `Launch.*` artwork renders at inside the launch image set.
const APPLE_LAUNCH_SCALES: &[(&str, u32)] = &[("1x", 1), ("2x", 2), ("3x", 3)];
/// The `AppIcon.appiconset` spec: `(idiom, size, scale, rendered pixels)`.
const APPLE_APP_ICON_SPECS: &[(&str, &str, &str, u32)] = &[
    ("iphone", "20x20", "2x", 40),
    ("iphone", "20x20", "3x", 60),
    ("iphone", "29x29", "2x", 58),
    ("iphone", "29x29", "3x", 87),
    ("iphone", "40x40", "2x", 80),
    ("iphone", "40x40", "3x", 120),
    ("iphone", "60x60", "2x", 120),
    ("iphone", "60x60", "3x", 180),
    ("ipad", "20x20", "1x", 20),
    ("ipad", "20x20", "2x", 40),
    ("ipad", "29x29", "1x", 29),
    ("ipad", "29x29", "2x", 58),
    ("ipad", "40x40", "1x", 40),
    ("ipad", "40x40", "2x", 80),
    ("ipad", "76x76", "1x", 76),
    ("ipad", "76x76", "2x", 152),
    ("ipad", "83.5x83.5", "2x", 167),
    ("mac", "16x16", "1x", 16),
    ("mac", "16x16", "2x", 32),
    ("mac", "32x32", "1x", 32),
    ("mac", "32x32", "2x", 64),
    ("mac", "128x128", "1x", 128),
    ("mac", "128x128", "2x", 256),
    ("mac", "256x256", "1x", 256),
    ("mac", "256x256", "2x", 512),
    ("mac", "512x512", "1x", 512),
    ("mac", "512x512", "2x", 1024),
    ("ios-marketing", "1024x1024", "1x", 1024),
];
const ANDROID_MIPMAP_DIRS: &[(&str, u32)] = &[
    ("mipmap-mdpi", 48),
    ("mipmap-hdpi", 72),
    ("mipmap-xhdpi", 96),
    ("mipmap-xxhdpi", 144),
    ("mipmap-xxxhdpi", 192),
];

/// Stage the project's assets for an Apple bundle. `symbols` comes from the
/// library artifact the target build already produced
/// (`crate::build::BuiltTarget::app_symbols`): the `waterui_meta_bundle_*`
/// statics it carries declare the `include_bundle!`/`include_web!` mounts.
pub async fn stage_for_apple(
    project: &Project,
    dest_dir: &Path,
    symbols: &ArtifactSymbols,
    dev_server: bool,
) -> eyre::Result<BundleManifest> {
    let manifest = stage_library_resources(project, dest_dir, symbols, dev_server).await?;

    let launch = launch_assets_from(project, &manifest)?;
    let plan = launch.plan();

    let xcassets_dest = dest_dir.join("WaterUIAssets.xcassets");
    fs::create_dir_all(&xcassets_dest).await?;
    // Everything the catalog does not keep is a stale set or file from an
    // earlier run: prune it once up front, then write through the
    // if-changed helpers so an unchanged build touches no mtime.
    prune_unlisted(&xcassets_dest, &apple_catalog_files(&launch)).await?;
    write_apple_root_contents(&xcassets_dest).await?;
    let accent = project
        .manifest()
        .theme()
        .as_ref()
        .and_then(|theme| theme.accent());

    let icon = load_project_icon(&manifest)?;
    write_apple_app_icon(&icon, &xcassets_dest).await?;
    write_apple_color_set(
        APPLE_ACCENT_COLOR_SET,
        accent.unwrap_or(DEFAULT_ACCENT),
        None,
        &xcassets_dest,
    )
    .await?;

    // The launch screen: a color set with a dark appearance when one differs,
    // and the artwork as a universal image set. Neither exists when nothing
    // is configured, and the generated project then names neither.
    if let Some(background) = plan.background(ColorScheme::Light) {
        let dark = plan
            .has_distinct_dark_background()
            .then(|| plan.background(ColorScheme::Dark).copied())
            .flatten();
        write_apple_color_set(
            APPLE_LAUNCH_BACKGROUND_SET,
            *background,
            dark,
            &xcassets_dest,
        )
        .await?;
    }
    if let Some(artwork) = launch.artwork() {
        write_apple_launch_image(artwork, &xcassets_dest).await?;
    }

    Ok(manifest)
}

/// Stage compiler-discovered resources without an application's icon or launch catalog.
pub async fn stage_library_resources(
    project: &Project,
    dest_dir: &Path,
    symbols: &ArtifactSymbols,
    dev_server: bool,
) -> eyre::Result<BundleManifest> {
    let manifest = build_manifest(project, symbols, dev_server).await?;
    write_library_resources(&manifest, dest_dir).await?;
    Ok(manifest)
}

/// Write one complete resource plan, including the content stamp, into
/// `dest_dir`'s [`ASSET_ROOT_DIR`], and answer that stamp — see
/// [`stage_bundle`].
pub async fn write_library_resources(
    manifest: &BundleManifest,
    dest_dir: &Path,
) -> eyre::Result<String> {
    stage_bundle(manifest, &dest_dir.join(ASSET_ROOT_DIR), &[]).await
}

/// [`write_library_resources`] for an Android target: `fonts` ship inside
/// the bundle, as [`with_bundled_fonts`] plans them.
pub async fn write_android_library_resources(
    manifest: &BundleManifest,
    dest_dir: &Path,
    fonts: &[super::ResolvedFont],
) -> eyre::Result<String> {
    let staged = with_bundled_fonts(manifest, fonts)?;
    stage_bundle(&staged, &dest_dir.join(ASSET_ROOT_DIR), &[]).await
}

/// `manifest` with `fonts` and its own font assets planned inside the
/// bundle's [`STAGED_FONTS_DIR`], where a Hydrolysis Android runtime reads
/// an application's faces from.
///
/// An Android package namespaces exactly one asset tree — the bundle — and
/// the host application wins whatever a library stages beside it
/// (water-rs/waterui#2348), so the faces ride inside it instead of in a
/// `fonts` directory of their own the way every other platform stages them.
/// Planning them as assets is what makes them ordinary bundle content: the
/// content stamp covers them, so a changed face re-syncs on device; pruning
/// drops a face the build no longer declares; and the copy skips bytes that
/// did not change.
///
/// The result stages a bundle and is never the manifest generated code is
/// built from — the font entries name no asset an application declared.
fn with_bundled_fonts(
    manifest: &BundleManifest,
    fonts: &[super::ResolvedFont],
) -> eyre::Result<BundleManifest> {
    let mut staged = manifest.clone();
    // A font the project itself ships as an asset is already in the plan at
    // its own logical path, and a runtime that scans one directory does not
    // find it there.
    let project_fonts = scan_project_fonts(manifest)?;
    let fonts_root = Path::new(waterui_assets_core::STAGED_FONTS_DIR);
    let mut planned: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for font in fonts.iter().chain(&project_fonts) {
        let file_name = font
            .path
            .file_name()
            .ok_or_else(|| eyre::eyre!("font path '{}' has no file name", font.path.display()))?;
        let logical_path = fonts_root.join(file_name);
        if let Some(previous) = planned.insert(logical_path.clone(), font.path.clone())
            && previous != font.path
        {
            bail!(
                "fonts '{}' and '{}' both stage as '{}'; rename one of the files",
                previous.display(),
                font.path.display(),
                logical_path.display()
            );
        }
    }
    staged
        .assets_mut()
        .extend(planned.into_iter().map(|(logical_path, source_path)| {
            PlannedAsset::new(
                String::new(),
                source_path,
                logical_path.clone(),
                logical_path,
                AssetKind::Font,
                AssetRole::Regular,
            )
        }));
    Ok(staged)
}

/// Stage `manifest`'s bundle into `dest_root` and answer its stamp — see
/// [`manifest_stamp`]. `extras` names further files the caller writes
/// beside the assets, like the runtime window icon.
///
/// Whatever the plan no longer names is dropped first. A bundle whose
/// recorded [`SYNC_STAMP_FILE`] matches the stamp and still holds every
/// planned asset is current and left as it is: nothing is re-encoded,
/// copied or rewritten. Any other bundle has its stamp removed, its assets
/// written through the if-changed helpers — an unchanged file stays byte-
/// and mtime-identical (#2252) — and the stamp written last, so a stage cut
/// short is never taken for a current one.
async fn stage_bundle(
    manifest: &BundleManifest,
    dest_root: &Path,
    extras: &[&str],
) -> eyre::Result<String> {
    fs::create_dir_all(dest_root).await?;
    let planned = staged_bundle_files(manifest, extras);
    let (stamp, ()) = futures_util::try_join!(
        manifest_stamp(manifest),
        prune_unlisted(dest_root, &planned),
    )?;
    let stamp_path = dest_root.join(SYNC_STAMP_FILE);
    let recorded = match fs::read(&stamp_path).await {
        Ok(recorded) => Some(recorded),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error).wrap_err_with(|| format!("failed to read {}", stamp_path.display()));
        }
    };
    if recorded.as_deref() == Some(stamp.as_bytes()) && assets_present(manifest, dest_root).await {
        return Ok(stamp);
    }
    remove_file_if_exists(stamp_path.clone()).await?;
    copy_manifest_assets(manifest, dest_root).await?;
    fs::write(&stamp_path, stamp.as_bytes())
        .await
        .wrap_err_with(|| format!("failed to write {}", stamp_path.display()))?;
    Ok(stamp)
}

/// Whether every asset `manifest` plans is still a file in `dest_root`: a
/// recorded stamp vouches only for a bundle whose files are all still
/// there — one removed since must be restaged, not shipped without it.
async fn assets_present(manifest: &BundleManifest, dest_root: &Path) -> bool {
    for asset in manifest.assets() {
        match fs::metadata(dest_root.join(asset.logical_path())).await {
            Ok(metadata) if metadata.is_file() => {}
            _ => return false,
        }
    }
    true
}

/// The project's launch screen, resolved, with the artwork it shows.
pub struct LaunchAssets {
    plan: LaunchPlan,
    artwork: Option<IconSource>,
    app_icon: IconSource,
}

impl LaunchAssets {
    /// The resolved `[launch]` colors and artwork path.
    #[must_use]
    pub const fn plan(&self) -> &LaunchPlan {
        &self.plan
    }

    /// Whether a `Launch.*` artwork exists.
    #[must_use]
    pub const fn has_artwork(&self) -> bool {
        self.artwork.is_some()
    }

    /// The `Launch.*` artwork, for platforms whose default is no artwork
    /// (iOS) or the OS's own (Android).
    #[must_use]
    pub(super) const fn artwork(&self) -> Option<&IconSource> {
        self.artwork.as_ref()
    }

    /// The `Launch.*` artwork, or the app icon where that is the platform's
    /// default (the web).
    #[must_use]
    pub(super) const fn artwork_or_app_icon(&self) -> &IconSource {
        match &self.artwork {
            Some(artwork) => artwork,
            None => &self.app_icon,
        }
    }

    /// The `Launch.*` artwork or the app icon, rendered `size` pixels square
    /// as PNG bytes.
    ///
    /// # Errors
    ///
    /// Fails when the artwork cannot be rendered or encoded.
    pub fn artwork_or_app_icon_png(&self, size: u32) -> eyre::Result<Vec<u8>> {
        encode_png(&self.artwork_or_app_icon().render(size)?)
    }
}

/// Resolves the project's launch screen: `[launch]` over `[theme]`, and the
/// root `Launch.*` artwork.
///
/// # Errors
///
/// Fails when the assets cannot be planned or an artwork file cannot be
/// decoded.
pub fn launch_assets(project: &Project) -> eyre::Result<LaunchAssets> {
    let manifest = build_main_manifest(project)?;
    launch_assets_from(project, &manifest)
}

/// Resolves the project's launch screen — `[launch]` over `[theme]`, and
/// the root `Launch.*` artwork path — without decoding any artwork, for
/// callers that only name what the launch screen holds.
///
/// # Errors
///
/// Fails when the assets cannot be planned.
pub fn launch_plan(project: &Project) -> eyre::Result<LaunchPlan> {
    let manifest = build_main_manifest(project)?;
    let water = project.manifest();
    Ok(LaunchPlan::resolve(
        water.launch(),
        water.theme(),
        &manifest,
    ))
}

fn launch_assets_from(project: &Project, manifest: &BundleManifest) -> eyre::Result<LaunchAssets> {
    let water = project.manifest();
    let plan = LaunchPlan::resolve(water.launch(), water.theme(), manifest);
    let artwork = plan
        .image()
        .map(|path| IconSource::load(path))
        .transpose()?;
    let app_icon = load_project_icon(manifest)?;
    Ok(LaunchAssets {
        plan,
        artwork,
        app_icon,
    })
}

/// Loads the project's `Icon.*` asset, or the bundled `WaterUI` logo when the
/// project does not provide one.
///
/// # Errors
/// Fails when the assets cannot be planned or the icon cannot be decoded.
pub fn project_icon(project: &Project) -> eyre::Result<IconSource> {
    load_project_icon(&build_main_manifest(project)?)
}

/// Loads the project's `Icon.*` asset, or the bundled `WaterUI` logo when the
/// project does not provide one.
fn load_project_icon(manifest: &BundleManifest) -> eyre::Result<IconSource> {
    manifest.root_artwork(AssetRole::AppIcon).map_or_else(
        || Ok(IconSource::default_logo()),
        |icon| IconSource::load(icon.source_path()),
    )
}

/// Stage the project's assets under the Android backend's `res`/`assets`
/// tree. `symbols` is the target build's app library — see
/// [`stage_for_apple`].
///
/// `fonts` are the declared faces to ship inside the bundle, as
/// [`with_bundled_fonts`] plans them — the Hydrolysis runtime reads an
/// application's fonts from there.
///
/// The returned manifest is the project's plan, without the bundled font
/// entries.
pub async fn stage_for_android(
    project: &Project,
    backend_path: &Path,
    symbols: &ArtifactSymbols,
    dev_server: bool,
    fonts: &[super::ResolvedFont],
) -> eyre::Result<BundleManifest> {
    let manifest = build_manifest(project, symbols, dev_server).await?;
    let assets_dest = backend_path
        .join("app/src/main/assets")
        .join(ASSET_ROOT_DIR);
    let staged = with_bundled_fonts(&manifest, fonts)?;
    stage_bundle(&staged, &assets_dest, &[]).await?;

    let res_root = backend_path.join("app/src/main/res");
    fs::create_dir_all(&res_root).await?;

    let icon = load_project_icon(&manifest)?;
    let icon_background = icon.edge_color()?;
    let launch = launch_assets_from(project, &manifest)?;

    let theme = project.manifest().theme();
    write_android_theme_files(theme, icon_background, &launch, backend_path).await?;

    // Older CLI versions staged the foreground as a vector drawable; a PNG
    // and an XML with the same resource name cannot coexist.
    remove_file_if_exists(res_root.join("drawable/ic_launcher_foreground.xml")).await?;
    write_android_icon_resources(&icon, icon_background, backend_path).await?;
    write_android_launch_artwork(&launch, backend_path).await?;

    Ok(manifest)
}

/// Stage the project's assets under an Android library module's `assets`
/// tree. A host mounts `waterui_assets` out of the merged assets, so only the raw asset files and their sync stamp ship —
/// the app-level `res`/`theme`/launcher artwork belongs to the host.
/// `symbols` is the target build's app library — see [`stage_for_apple`].
///
/// `fonts` are the declared faces, staged inside the bundle like the app
/// module's — see [`stage_for_android`].
///
/// Returns the manifest and the staged `waterui_assets` directory — the
/// only entry the library writes under `src/main/assets`, which AAR asset
/// merging shares with the host application.
pub async fn stage_for_android_library(
    project: &Project,
    module_dir: &Path,
    symbols: &ArtifactSymbols,
    dev_server: bool,
    fonts: &[super::ResolvedFont],
) -> eyre::Result<(BundleManifest, PathBuf)> {
    let manifest = build_manifest(project, symbols, dev_server).await?;
    let bundle = module_dir.join("src/main/assets").join(ASSET_ROOT_DIR);
    stage_bundle(&with_bundled_fonts(&manifest, fonts)?, &bundle, &[]).await?;

    Ok((manifest, bundle))
}

/// Renders the project's macOS `.icns` app icon for hand-assembled bundles
/// (self-drawn backends that do not go through an Xcode asset catalog).
///
/// Gated to macOS because the only caller — the macOS packaging path in
/// `hydrolysis::platform` — is gated the same way.
///
/// # Errors
///
/// Fails when the icon asset cannot be loaded or rendered.
#[cfg(target_os = "macos")]
pub fn macos_icns(project: &Project) -> eyre::Result<Vec<u8>> {
    // Only the main mount can claim the AppIcon role, so enumerating
    // `include_bundle!` mounts is unnecessary here.
    let manifest = build_main_manifest(project)?;
    let icon = load_project_icon(&manifest)?;
    encode_macos_icns(&icon)
}

/// Renders the project's Windows `.ico` app icon for embedding into the
/// packaged executable.
///
/// # Errors
///
/// Fails when the icon asset cannot be loaded or rendered.
pub fn windows_ico(project: &Project) -> eyre::Result<Vec<u8>> {
    let manifest = build_main_manifest(project)?;
    let icon = load_project_icon(&manifest)?;
    super::icon::encode_windows_ico(&icon)
}

/// Stage the project's assets under a GTK-style resources directory.
/// `symbols` is the target build's app library — see [`stage_for_apple`].
pub async fn stage_for_gtk(
    project: &Project,
    resources_dir: &Path,
    symbols: &ArtifactSymbols,
    dev_server: bool,
) -> eyre::Result<BundleManifest> {
    let manifest = build_manifest(project, symbols, dev_server).await?;
    let assets_dest = resources_dir.join(ASSET_ROOT_DIR);
    stage_bundle(
        &manifest,
        &assets_dest,
        &[waterui_assets_core::WINDOW_ICON_FILE],
    )
    .await?;

    // Self-drawn desktop backends read this at startup to set the runtime
    // window icon (taskbars on X11 and Windows show it; macOS uses the
    // bundle's icns instead).
    let icon = load_project_icon(&manifest)?;
    write_png(
        &icon.render(WINDOW_ICON_SIZE)?,
        &assets_dest.join(waterui_assets_core::WINDOW_ICON_FILE),
    )
    .await?;

    remove_file_if_exists(resources_dir.join("resources.gresource")).await?;
    remove_file_if_exists(resources_dir.join("resources.gresource.xml")).await?;
    Ok(manifest)
}

/// Installs the app icon into a freedesktop hicolor icon-theme tree rooted at
/// `icons_root`, named after the bundle identifier so desktop entries and
/// GTK icon-name lookup resolve it.
pub async fn stage_hicolor_icons(project: &Project, icons_root: &Path) -> eyre::Result<()> {
    let manifest = build_main_manifest(project)?;
    let icon = load_project_icon(&manifest)?;
    let name = format!("{}.png", project.bundle_identifier());
    for &size in LINUX_HICOLOR_SIZES {
        let dir = icons_root.join(format!("hicolor/{size}x{size}/apps"));
        write_png(&icon.render(size)?, &dir.join(&name)).await?;
    }
    Ok(())
}

/// Resolves the fonts inside an already-staged manifest; the staging call
/// that produced it owns the artifact enumeration, so this stays pure.
pub fn scan_project_fonts(manifest: &BundleManifest) -> eyre::Result<Vec<super::ResolvedFont>> {
    resolve_font_families(font_paths(manifest))
}

fn font_paths(manifest: &BundleManifest) -> Vec<PathBuf> {
    manifest
        .assets()
        .iter()
        .filter(|asset| asset.kind() == AssetKind::Font)
        .map(|asset| asset.source_path().clone())
        .collect()
}

fn resolve_font_families(paths: Vec<PathBuf>) -> eyre::Result<Vec<super::ResolvedFont>> {
    paths
        .into_iter()
        .map(|path| {
            Ok(super::ResolvedFont {
                name: detect_font_family(&path)?,
                path,
            })
        })
        .collect()
}

/// Reuse family names while the planned font files retain their contents.
pub async fn cached_project_fonts(
    project: &Project,
    manifest: &BundleManifest,
) -> eyre::Result<Vec<super::ResolvedFont>> {
    let paths = font_paths(manifest);
    Ok(project
        .facts()
        .answer(&FontFamilies { paths })
        .await?
        .as_ref()
        .clone())
}

struct FontFamilies {
    paths: Vec<PathBuf>,
}

impl crate::project_model::facts::Fact for FontFamilies {
    const KIND: &'static str = "asset-font-families";
    type Question = Vec<PathBuf>;
    type Value = Vec<super::ResolvedFont>;

    fn question(&self) -> Self::Question {
        self.paths.clone()
    }

    async fn resolve(
        &self,
        scope: &crate::project_model::facts::Scope<'_>,
    ) -> eyre::Result<Self::Value> {
        for path in &self.paths {
            scope.file(path);
        }
        let paths = self.paths.clone();
        smol::unblock(move || resolve_font_families(paths)).await
    }
}

/// Plans only the main application asset root.
///
/// Enough for the icon paths: `include_bundle!` mounts are sibling namespaces
/// that can never claim the `AppIcon` role.
fn build_main_manifest(project: &Project) -> eyre::Result<BundleManifest> {
    Ok(BundleManifest::new(
        project.root().to_path_buf(),
        project.assets_dir(),
        Vec::new(),
        plan_main_assets(project)?,
    ))
}

fn plan_main_assets(project: &Project) -> eyre::Result<Vec<PlannedAsset>> {
    let assets_dir = project.assets_dir();
    if assets_dir.is_dir() {
        // `water create` writes `assets/README.md` to document the asset
        // workflow — documentation, not an asset, so it never ships inside
        // a packaged artifact. Bundles mounted with `include_bundle!` are
        // declared wholesale and keep every file they name.
        Ok(plan_mount(&assets_dir, "")?
            .into_iter()
            .filter(|asset| asset.logical_path() != Path::new("README.md"))
            .collect())
    } else {
        Ok(Vec::new())
    }
}

/// Plans the full manifest: the main asset root plus every `include_bundle!`
/// mount enumerated from the compiled library's `waterui_meta_bundle_*`
/// statics. `symbols` is the library artifact the target build produced for
/// the project crate — planning runs after the build, so nothing here spawns
/// a compile of its own.
pub async fn build_manifest(
    project: &Project,
    symbols: &ArtifactSymbols,
    dev_server: bool,
) -> eyre::Result<BundleManifest> {
    let mut assets = plan_main_assets(project)?;

    // The declared frontend toolchain is a manifest concern: `[web]` absent
    // means bun, and the declared manager is never substituted.
    let package_manager = project
        .manifest()
        .web()
        .as_ref()
        .map_or_else(crate::web::PackageManager::default, |web| {
            web.package_manager()
        });
    // The main root is always planned; a second `assets` declaration is a
    // duplicate mount.
    let mut seen = BTreeSet::new();
    let mut mounts = Vec::new();
    for leaf in symbols.leaves_with_prefix(BUNDLE_META_PREFIX) {
        let meta = symbols.bundle_mount_meta(&leaf)?;
        // The `assets` mount is the main root, already planned above.
        if meta.mount() == "assets" {
            continue;
        }
        if !seen.insert(meta.mount().to_owned()) {
            bail!(
                "include_bundle mount '{}' is declared more than once",
                meta.mount()
            );
        }
        // An `include_web!` mount carries the toolchain project that produces
        // its output directory; build it before staging. Staging runs once
        // per `water` invocation — callers reuse the returned manifest — so
        // the frontend build rides that same exactly-once guarantee. In
        // dev-server mode the app opens the bundler's URL instead, so neither
        // the build nor the staged copy happens.
        if meta.project().is_some() {
            if dev_server {
                continue;
            }
            crate::web::build_frontend(project.host(), package_manager, &meta).await?;
        }
        let (mount, path, _) = meta.into_parts();
        assets.extend(plan_mount(&path, &mount)?);
        mounts.push(BundleMount::new(mount, path));
    }

    assets.sort_by(|left, right| left.logical_path().cmp(right.logical_path()));
    Ok(BundleManifest::new(
        project.root().to_path_buf(),
        project.assets_dir(),
        mounts,
        assets,
    ))
}

async fn copy_manifest_assets(manifest: &BundleManifest, dest_root: &Path) -> eyre::Result<()> {
    let workers = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let copies: Vec<_> = manifest
        .assets()
        .iter()
        .map(|asset| {
            copy_asset(
                asset.kind(),
                asset.source_path().clone(),
                dest_root.join(asset.logical_path()),
            )
        })
        .collect();
    futures_util::stream::iter(copies)
        .buffer_unordered(workers)
        .try_collect()
        .await
}

/// Copy one asset of `kind` from `source` to `dest`, re-encoding an image
/// on a blocking thread.
async fn copy_asset(kind: AssetKind, source: PathBuf, dest: PathBuf) -> eyre::Result<()> {
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).await?;
    }
    match kind {
        AssetKind::Image => {
            let optimized = smol::unblock(move || {
                let bytes = std::fs::read(&source)
                    .wrap_err_with(|| format!("failed to read {}", source.display()))?;
                optimize_image(&bytes, &source)
            })
            .await?;
            super::super::templates::write_file_if_changed(&dest, &optimized).await?;
        }
        _ => {
            crate::utils::copy_file_if_changed(&source, &dest).await?;
        }
    }
    Ok(())
}

fn optimize_image(bytes: &[u8], source: &Path) -> eyre::Result<Vec<u8>> {
    let ext = source
        .extension()
        .and_then(OsStr::to_str)
        .map_or_default(str::to_ascii_lowercase);
    match ext.as_str() {
        "png" => {
            let image = image::load_from_memory(bytes)
                .map_err(|error| {
                    eyre::eyre!("Failed to decode PNG '{}': {error}", source.display())
                })?
                .to_rgba8();
            let mut out = Vec::new();
            let encoder = image::codecs::png::PngEncoder::new_with_quality(
                &mut out,
                image::codecs::png::CompressionType::Best,
                image::codecs::png::FilterType::Adaptive,
            );
            encoder.write_image(
                image.as_raw(),
                image.width(),
                image.height(),
                image::ExtendedColorType::Rgba8,
            )?;
            Ok(out)
        }
        "jpg" | "jpeg" => {
            let image = image::load_from_memory(bytes)
                .map_err(|error| {
                    eyre::eyre!("Failed to decode JPEG '{}': {error}", source.display())
                })?
                .to_rgb8();
            let mut out = Vec::new();
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85);
            encoder.encode(
                image.as_raw(),
                image.width(),
                image.height(),
                image::ExtendedColorType::Rgb8,
            )?;
            Ok(out)
        }
        _ => Ok(bytes.to_vec()),
    }
}

/// The digest a staged bundle is a function of: [`STAGING_VERSION`], then
/// every asset's logical path and its source's length and bytes, in
/// manifest order. The sources are read on a blocking thread.
async fn manifest_stamp(manifest: &BundleManifest) -> eyre::Result<String> {
    let sources: Vec<(PathBuf, PathBuf)> = manifest
        .assets()
        .iter()
        .map(|asset| (asset.logical_path().clone(), asset.source_path().clone()))
        .collect();
    smol::unblock(move || {
        let mut hasher = Sha256::new();
        hasher.update(STAGING_VERSION.to_le_bytes());
        for (logical_path, source_path) in &sources {
            hasher.update(logical_path.to_string_lossy().as_bytes());
            hasher.update([0]);
            crate::utils::hash_file_into(&mut hasher, source_path)
                .wrap_err("failed to read an asset for the bundle stamp")?;
        }
        Ok(hex::encode(hasher.finalize()))
    })
    .await
}

/// The relative file set a staged bundle holds once `manifest` is written:
/// every planned asset's logical path, the sync stamp, and any `extras`
/// the caller adds beside them.
fn staged_bundle_files(manifest: &BundleManifest, extras: &[&str]) -> BTreeSet<PathBuf> {
    manifest
        .assets()
        .iter()
        .map(|asset| asset.logical_path().clone())
        .chain(
            std::iter::once(SYNC_STAMP_FILE)
                .chain(extras.iter().copied())
                .map(PathBuf::from),
        )
        .collect()
}

/// The relative file set a generated `WaterUIAssets.xcassets` holds once
/// staging finishes: the root `Contents.json`, the app-icon and accent
/// sets, and whichever launch sets `launch` produces.
fn apple_catalog_files(launch: &LaunchAssets) -> BTreeSet<PathBuf> {
    let mut files = BTreeSet::from([
        PathBuf::from("Contents.json"),
        PathBuf::from(APPLE_APP_ICON_SET).join("Contents.json"),
        PathBuf::from(apple_color_set_dir(APPLE_ACCENT_COLOR_SET)).join("Contents.json"),
    ]);
    for &(idiom, size, scale, _) in APPLE_APP_ICON_SPECS {
        files.insert(
            PathBuf::from(APPLE_APP_ICON_SET).join(apple_app_icon_file(idiom, size, scale)),
        );
    }
    if launch.plan().background(ColorScheme::Light).is_some() {
        files.insert(
            PathBuf::from(apple_color_set_dir(APPLE_LAUNCH_BACKGROUND_SET)).join("Contents.json"),
        );
    }
    if launch.has_artwork() {
        let set_dir = PathBuf::from(apple_launch_image_set_dir());
        for &(scale, _) in APPLE_LAUNCH_SCALES {
            files.insert(set_dir.join(apple_launch_image_file(scale)));
        }
        files.insert(set_dir.join("Contents.json"));
    }
    files
}

/// Directory of the named color set inside the asset catalog.
fn apple_color_set_dir(name: &str) -> String {
    format!("{name}.colorset")
}

/// Directory of the launch image set inside the asset catalog.
fn apple_launch_image_set_dir() -> String {
    format!("{APPLE_LAUNCH_IMAGE_SET}.imageset")
}

/// File name of the launch artwork rendered at `scale`.
fn apple_launch_image_file(scale: &str) -> String {
    format!("{APPLE_LAUNCH_IMAGE_SET}@{scale}.png")
}

/// File name of one `AppIcon.appiconset` entry.
fn apple_app_icon_file(idiom: &str, size: &str, scale: &str) -> String {
    format!("AppIcon-{idiom}-{size}@{scale}.png")
}

/// Removes every file under `dir` that `keep` does not name, where `keep`
/// holds the relative paths the run is about to write. A directory
/// survives only while a kept path sits under it, so the tree ends
/// holding exactly the produced files — the same guarantee `reset_dir`
/// gave by deleting everything, except unchanged files keep their bytes
/// and mtimes and a stale entry blocking a produced path is still
/// cleared before the write.
async fn prune_unlisted(dir: &Path, keep: &BTreeSet<PathBuf>) -> eyre::Result<()> {
    // Directories that are a proper ancestor of a kept path descend.
    let keep_dirs: BTreeSet<&Path> = keep
        .iter()
        .flat_map(|path| path.ancestors().skip(1))
        .collect();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let mut entries = fs::read_dir(&current).await?;
        while let Some(entry) = entries.next().await {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(dir)
                .expect("read_dir yields entries under the walked root");
            if entry.file_type().await?.is_dir() {
                if keep_dirs.contains(relative) {
                    stack.push(path);
                } else {
                    fs::remove_dir_all(&path).await?;
                }
            } else if !keep.contains(relative) {
                fs::remove_file(&path).await?;
            }
        }
    }
    Ok(())
}

async fn remove_file_if_exists(path: PathBuf) -> eyre::Result<()> {
    match fs::remove_file(&path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn detect_font_family(path: &Path) -> eyre::Result<String> {
    let bytes = std::fs::read(path)
        .wrap_err_with(|| format!("Failed to read font '{}'", path.display()))?;
    let face = ttf_parser::Face::parse(&bytes, 0)
        .map_err(|_| eyre::eyre!("Failed to parse font family from '{}'", path.display()))?;
    let family = face
        .names()
        .into_iter()
        .find(|name| name.name_id == ttf_parser::name_id::FULL_NAME)
        .or_else(|| {
            face.names()
                .into_iter()
                .find(|name| name.name_id == ttf_parser::name_id::TYPOGRAPHIC_FAMILY)
        })
        .or_else(|| {
            face.names()
                .into_iter()
                .find(|name| name.name_id == ttf_parser::name_id::FAMILY)
        })
        .and_then(|name| name.to_string())
        .ok_or_else(|| {
            eyre::eyre!(
                "Font '{}' does not contain a readable family name",
                path.display()
            )
        })?;
    Ok(family)
}

/// Writes a named color set with a universal color and, when given, a dark
/// appearance.
async fn write_apple_color_set(
    name: &str,
    light: HexColor,
    dark: Option<HexColor>,
    xcassets_dest: &Path,
) -> eyre::Result<()> {
    #[derive(Serialize)]
    struct Components {
        red: String,
        green: String,
        blue: String,
        alpha: &'static str,
    }

    #[derive(Serialize)]
    struct Color {
        #[serde(rename = "color-space")]
        color_space: &'static str,
        components: Components,
    }

    #[derive(Serialize)]
    struct Appearance {
        appearance: &'static str,
        value: &'static str,
    }

    #[derive(Serialize)]
    struct ColorItem {
        #[serde(skip_serializing_if = "Vec::is_empty")]
        appearances: Vec<Appearance>,
        idiom: &'static str,
        color: Color,
    }

    #[derive(Serialize)]
    struct Info {
        version: u8,
        author: &'static str,
    }

    #[derive(Serialize)]
    struct Contents {
        colors: Vec<ColorItem>,
        info: Info,
    }

    fn item(color: HexColor, appearances: Vec<Appearance>) -> ColorItem {
        let [red, green, blue] = color.rgb();
        ColorItem {
            appearances,
            idiom: "universal",
            color: Color {
                color_space: "srgb",
                components: Components {
                    red: component_string(red),
                    green: component_string(green),
                    blue: component_string(blue),
                    alpha: "1.000000",
                },
            },
        }
    }

    let mut colors = vec![item(light, Vec::new())];
    if let Some(dark) = dark {
        colors.push(item(
            dark,
            vec![Appearance {
                appearance: "luminosity",
                value: "dark",
            }],
        ));
    }
    let set_dir = xcassets_dest.join(apple_color_set_dir(name));
    fs::create_dir_all(&set_dir).await?;
    let json = serde_json::to_vec_pretty(&Contents {
        colors,
        info: Info {
            version: 1,
            author: "water",
        },
    })?;
    super::super::templates::write_file_if_changed(&set_dir.join("Contents.json"), &json).await?;
    Ok(())
}

/// Writes the launch artwork as a universal image set at 1x, 2x and 3x of
/// its point size; iOS centers it at that size inside the safe area.
async fn write_apple_launch_image(source: &IconSource, xcassets_dest: &Path) -> eyre::Result<()> {
    #[derive(Serialize)]
    struct ImageItem {
        idiom: &'static str,
        scale: &'static str,
        filename: String,
    }

    #[derive(Serialize)]
    struct Info {
        version: u8,
        author: &'static str,
    }

    #[derive(Serialize)]
    struct Contents {
        images: Vec<ImageItem>,
        info: Info,
    }

    let set_dir = xcassets_dest.join(apple_launch_image_set_dir());
    fs::create_dir_all(&set_dir).await?;
    let mut images = Vec::new();
    for &(scale, factor) in APPLE_LAUNCH_SCALES {
        let filename = apple_launch_image_file(scale);
        write_png(
            &source.render(APPLE_LAUNCH_IMAGE_POINTS * factor)?,
            &set_dir.join(&filename),
        )
        .await?;
        images.push(ImageItem {
            idiom: "universal",
            scale,
            filename,
        });
    }
    let json = serde_json::to_vec_pretty(&Contents {
        images,
        info: Info {
            version: 1,
            author: "water",
        },
    })?;
    super::super::templates::write_file_if_changed(&set_dir.join("Contents.json"), &json).await?;
    Ok(())
}

async fn write_apple_root_contents(xcassets_dest: &Path) -> eyre::Result<()> {
    #[derive(Serialize)]
    struct Info<'a> {
        version: u8,
        author: &'a str,
    }

    #[derive(Serialize)]
    struct Root<'a> {
        info: Info<'a>,
    }

    let json = serde_json::to_vec_pretty(&Root {
        info: Info {
            version: 1,
            author: "water",
        },
    })?;
    super::super::templates::write_file_if_changed(&xcassets_dest.join("Contents.json"), &json)
        .await?;
    Ok(())
}

/// Writes every `AppIcon.appiconset` slot full-bleed — the `mac` idiom
/// included. The asset catalog renders `mac` slots through the system icon
/// plate, which applies its own mask and inset, so baking the icon-grid
/// inset into the PNG would shrink the artwork twice (#1656). The loose
/// `.icns` a hand-assembled bundle serves keeps the inset shape instead —
/// `render_macos_icon` in `icon.rs`.
async fn write_apple_app_icon(source: &IconSource, xcassets_dest: &Path) -> eyre::Result<()> {
    #[derive(Serialize)]
    struct ImageItem<'a> {
        idiom: &'a str,
        size: &'a str,
        scale: &'a str,
        filename: String,
    }

    #[derive(Serialize)]
    struct Info<'a> {
        version: u8,
        author: &'a str,
    }

    #[derive(Serialize)]
    struct Contents<'a> {
        images: Vec<ImageItem<'a>>,
        info: Info<'a>,
    }

    let appicon_dir = xcassets_dest.join(APPLE_APP_ICON_SET);
    fs::create_dir_all(&appicon_dir).await?;

    let mut images = Vec::new();
    for &(idiom, size, scale, pixels) in APPLE_APP_ICON_SPECS {
        let file_name = apple_app_icon_file(idiom, size, scale);
        write_png(&source.render(pixels)?, &appicon_dir.join(&file_name)).await?;
        images.push(ImageItem {
            idiom,
            size,
            scale,
            filename: file_name,
        });
    }

    let json = serde_json::to_vec_pretty(&Contents {
        images,
        info: Info {
            version: 1,
            author: "water",
        },
    })?;
    super::super::templates::write_file_if_changed(&appicon_dir.join("Contents.json"), &json)
        .await?;
    Ok(())
}

async fn write_android_icon_resources(
    icon: &IconSource,
    icon_background: Option<[u8; 3]>,
    backend_path: &Path,
) -> eyre::Result<()> {
    let drawable_dir = backend_path.join(ANDROID_DRAWABLE_DIR);
    fs::create_dir_all(&drawable_dir).await?;

    let foreground = render_android_foreground(icon, icon_background)?;
    write_png(
        &foreground,
        &drawable_dir.join("ic_launcher_foreground.png"),
    )
    .await?;

    for (dir, size) in ANDROID_MIPMAP_DIRS {
        let target_dir = backend_path.join("app/src/main/res").join(dir);
        fs::create_dir_all(&target_dir).await?;
        let icon = icon.render(*size)?;
        write_png(&icon, &target_dir.join("ic_launcher.png")).await?;
        write_png(&icon, &target_dir.join("ic_launcher_round.png")).await?;
    }

    Ok(())
}

/// One `<color>` resource.
#[derive(Debug, PartialEq, Eq)]
struct AndroidColor {
    name: &'static str,
    value: HexColor,
}

/// One theme attribute bound to a color resource.
#[derive(Debug, PartialEq, Eq)]
struct AndroidThemeItem {
    attr: &'static str,
    color_name: &'static str,
}

#[derive(Template)]
#[template(path = "src/templates/android_res/colors.xml.tpl", escape = "xml")]
struct AndroidColorsTemplate {
    colors: Vec<AndroidColor>,
}

#[derive(Template)]
#[template(path = "src/templates/android_res/themes.xml.tpl", escape = "xml")]
struct AndroidThemesTemplate {
    theme_parent: &'static str,
    theme_items: Vec<AndroidThemeItem>,
    launch_background: bool,
    launch_artwork: bool,
}

#[derive(Template)]
#[template(
    path = "src/templates/android_res/ic_launch_artwork.xml.tpl",
    escape = "xml"
)]
struct AndroidLaunchArtworkTemplate;

/// The same theme tokens as framework attributes: what a generated app
/// without appcompat or the Material components library — the Hydrolysis
/// host — can bind against `Theme.Material`.
const fn android_platform_theme_slots(
    theme: &ThemeConfig,
) -> [(&'static str, &'static str, Option<HexColor>); 4] {
    [
        (
            "android:colorBackground",
            "waterui_background",
            theme.background(),
        ),
        ("android:colorPrimary", "waterui_accent", theme.accent()),
        ("android:colorAccent", "waterui_accent", theme.accent()),
        (
            "android:textColorPrimary",
            "waterui_foreground",
            theme.foreground(),
        ),
    ]
}

/// The color behind an adaptive icon's foreground: the artwork's own edge
/// color so the two layers join seamlessly, else `fallback`.
fn android_adaptive_background(edge: Option<[u8; 3]>, fallback: HexColor) -> HexColor {
    edge.map_or(fallback, HexColor::from_rgb)
}

async fn write_android_theme_files(
    theme: Option<&ThemeConfig>,
    icon_background: Option<[u8; 3]>,
    launch: &LaunchAssets,
    backend_path: &Path,
) -> eyre::Result<()> {
    let values_dir = backend_path.join(ANDROID_VALUES_DIR);
    let values_night_dir = backend_path.join(ANDROID_VALUES_NIGHT_DIR);
    fs::create_dir_all(&values_dir).await?;
    fs::create_dir_all(&values_night_dir).await?;

    let colors = android_colors(theme, icon_background, launch)?;
    super::super::templates::write_file_if_changed(
        &values_dir.join("colors.xml"),
        render_android(&colors.day)?.as_bytes(),
    )
    .await?;
    match colors.night {
        Some(night) => {
            super::super::templates::write_file_if_changed(
                &values_night_dir.join("colors.xml"),
                render_android(&night)?.as_bytes(),
            )
            .await?;
        }
        None => remove_file_if_exists(values_night_dir.join("colors.xml")).await?,
    }

    let plan = launch.plan();
    let themes = AndroidThemesTemplate {
        theme_parent: "@android:style/Theme.Material.NoActionBar",
        theme_items: theme.map_or_else(Vec::new, |theme| {
            android_platform_theme_slots(theme)
                .into_iter()
                .filter(|(_, _, value)| value.is_some())
                .map(|(attr, color_name, _)| AndroidThemeItem { attr, color_name })
                .collect()
        }),
        launch_background: plan.background(ColorScheme::Light).is_some(),
        launch_artwork: launch.has_artwork(),
    };
    super::super::templates::write_file_if_changed(
        &values_dir.join("themes.xml"),
        render_android(&themes)?.as_bytes(),
    )
    .await?;
    // The theme is appearance-neutral: every color it names resolves through
    // `values-night/colors.xml`, so a night copy of it would only be a
    // duplicate. Earlier CLIs wrote one; drop it.
    remove_file_if_exists(values_night_dir.join("themes.xml")).await?;
    Ok(())
}

fn render_android<T: Template>(template: &T) -> eyre::Result<String> {
    template
        .render()
        .map_err(|error| eyre::eyre!("Failed to render Android resource: {error}"))
}

/// The day color table and, when the dark launch background differs, the
/// night table that overrides it.
struct AndroidColorTables {
    day: AndroidColorsTemplate,
    night: Option<AndroidColorsTemplate>,
}

fn android_colors(
    theme: Option<&ThemeConfig>,
    icon_background: Option<[u8; 3]>,
    launch: &LaunchAssets,
) -> eyre::Result<AndroidColorTables> {
    let accent = theme
        .and_then(ThemeConfig::accent)
        .unwrap_or(DEFAULT_ACCENT);
    let mut colors = vec![AndroidColor {
        name: "ic_launcher_background",
        value: android_adaptive_background(icon_background, accent),
    }];
    if let Some(theme) = theme {
        colors.extend(
            android_platform_theme_slots(theme)
                .into_iter()
                .filter_map(|(_, name, value)| value.map(|value| AndroidColor { name, value })),
        );
    }

    let plan = launch.plan();
    let launch_background = plan.background(ColorScheme::Light).copied();
    if let Some(background) = launch_background {
        colors.push(AndroidColor {
            name: "waterui_launch_background",
            value: background,
        });
    }
    if let Some(artwork) = launch.artwork() {
        colors.push(AndroidColor {
            name: "ic_launch_artwork_background",
            value: android_adaptive_background(
                artwork.edge_color()?,
                launch_background.unwrap_or(accent),
            ),
        });
    }

    let night = plan
        .has_distinct_dark_background()
        .then(|| plan.background(ColorScheme::Dark).copied())
        .flatten()
        .map(|dark| AndroidColorsTemplate {
            colors: vec![AndroidColor {
                name: "waterui_launch_background",
                value: dark,
            }],
        });
    Ok(AndroidColorTables {
        day: AndroidColorsTemplate { colors },
        night,
    })
}

/// Stages `Launch.*` as the adaptive splash icon: Android masks the splash
/// icon to a circle, so the artwork goes through the same safe-zone
/// placement as the launcher icon.
async fn write_android_launch_artwork(
    launch: &LaunchAssets,
    backend_path: &Path,
) -> eyre::Result<()> {
    let drawable_dir = backend_path.join(ANDROID_DRAWABLE_DIR);
    let icon_xml = drawable_dir.join("ic_launch_artwork.xml");
    let foreground_png = drawable_dir.join("ic_launch_artwork_foreground.png");
    let Some(artwork) = launch.artwork() else {
        remove_file_if_exists(icon_xml).await?;
        remove_file_if_exists(foreground_png).await?;
        return Ok(());
    };
    fs::create_dir_all(&drawable_dir).await?;
    write_png(
        &render_android_foreground(artwork, artwork.edge_color()?)?,
        &foreground_png,
    )
    .await?;
    super::super::templates::write_file_if_changed(
        &icon_xml,
        render_android(&AndroidLaunchArtworkTemplate)?.as_bytes(),
    )
    .await?;
    Ok(())
}

fn component_string(value: u8) -> String {
    format!("{:.6}", f32::from(value) / 255.0)
}

async fn write_png(image: &image::RgbaImage, path: &Path) -> eyre::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    super::super::templates::write_file_if_changed(path, &encode_png(image)?).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn font_family_cache_tracks_font_contents() {
        use crate::project_model::facts::Facts;
        use crate::toolchain::testing::TestMachine;
        smol::block_on(async {
            let machine = TestMachine::new();
            let host = machine.host([] as [(&str, &str); 0]);
            let root = machine.root();
            let font = root.join("face.ttf");
            std::fs::copy(
                Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/fonts/Roboto-Regular.ttf"),
                &font,
            )
            .unwrap();
            // Settle the input before the fact cache's timestamp granularity.
            filetime::set_file_mtime(&font, filetime::FileTime::from_unix_time(1_700_000_000, 0))
                .unwrap();
            let question = super::FontFamilies {
                paths: vec![font.clone()],
            };
            let records = root.join("facts");
            let first = Facts::new(&host, root, &records)
                .unwrap()
                .answer(&question)
                .await
                .unwrap();
            let second = Facts::new(&host, root, &records)
                .unwrap()
                .answer(&question)
                .await
                .unwrap();
            assert_eq!(first[0].name, second[0].name);
            std::fs::write(font, b"invalid replacement").unwrap();
            assert!(
                Facts::new(&host, root, &records)
                    .unwrap()
                    .answer(&question)
                    .await
                    .is_err()
            );
        });
    }

    use super::*;
    use crate::project::ManagedBackends;
    use waterui_assets_planner::LaunchConfig;

    /// A minimal project under `root` — `Water.toml`, `Cargo.toml`,
    /// `Cargo.lock`, `src/lib.rs` — opened through [`Project::open`].
    /// `host_root` backs the machine's toolchain directory.
    async fn open_fixture_project(host_root: &Path, root: &Path) -> Project {
        std::fs::create_dir_all(root.join("src")).expect("src");
        std::fs::write(
            root.join("Water.toml"),
            "[package]\nname = \"Fixture\"\nbundle_identifier = \"dev.waterui.fixture\"\n",
        )
        .expect("Water.toml");
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .expect("Cargo.toml");
        std::fs::write(
            root.join("Cargo.lock"),
            "version = 4\n\n[[package]]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
        )
        .expect("Cargo.lock");
        std::fs::write(root.join("src/lib.rs"), "").expect("lib.rs");
        Project::open(
            &crate::toolchain::testing::real_toolchain_host(host_root),
            root,
            ManagedBackends::NONE,
        )
        .await
        .expect("fixture project opens")
    }

    #[test]
    fn the_scaffold_assets_readme_never_ships() {
        smol::block_on(async {
            let tempdir = tempfile::tempdir().expect("tempdir");
            let root = tempdir.path().join("fixture");
            std::fs::create_dir_all(root.join("assets")).expect("assets");
            std::fs::write(root.join("assets/README.md"), "# Assets\n").expect("readme");
            std::fs::write(root.join("assets/note.txt"), "hello").expect("asset");

            let project = open_fixture_project(tempdir.path(), &root).await;
            let assets = plan_main_assets(&project).expect("assets plan");
            assert_eq!(
                assets
                    .iter()
                    .map(|asset| asset.logical_path().as_path())
                    .collect::<Vec<_>>(),
                [Path::new("note.txt")],
                "the scaffold README stays out of the package"
            );
        });
    }

    /// A declared face, as `resolve_fonts` answers one.
    fn declared_font(dir: &Path, file_name: &str, bytes: &[u8]) -> super::super::ResolvedFont {
        let path = dir.join(file_name);
        std::fs::write(&path, bytes).expect("font file");
        super::super::ResolvedFont {
            name: "Fixture Sans".to_string(),
            path,
        }
    }

    /// AAR asset merging shares `src/main/assets` with the host application
    /// and the host's files win, so the library's bundle is the one thing
    /// the stage may place there — a sibling top-level directory like a
    /// `fonts/` tree collides with whatever the host ships (#2348). The
    /// faces the application declared therefore ship inside the bundle,
    /// where `hydrolysis`'s Android font collection reads them from
    /// (#2433).
    #[test]
    fn android_library_staging_writes_only_the_namespaced_bundle() {
        smol::block_on(async {
            let tempdir = tempfile::tempdir().expect("tempdir");
            let root = tempdir.path().join("fixture");
            std::fs::create_dir_all(root.join("assets")).expect("assets");
            std::fs::write(root.join("assets/note.txt"), "hello").expect("asset");
            let project = open_fixture_project(tempdir.path(), &root).await;
            let font = declared_font(tempdir.path(), "Fixture-Regular.ttf", b"face");

            let module_dir = tempdir.path().join("waterui");
            let (_manifest, bundle) = stage_for_android_library(
                &project,
                &module_dir,
                &ArtifactSymbols::empty(),
                false,
                std::slice::from_ref(&font),
            )
            .await
            .expect("library assets stage");

            let assets_root = module_dir.join("src/main/assets");
            assert_eq!(bundle, assets_root.join(ASSET_ROOT_DIR));
            let entries = std::fs::read_dir(&assets_root)
                .expect("the module's assets root exists")
                .map(|entry| entry.expect("a readable entry").file_name())
                .collect::<Vec<_>>();
            assert_eq!(
                entries.as_slice(),
                &[OsStr::new(ASSET_ROOT_DIR)],
                "the library stages nothing beside the waterui_assets bundle"
            );
            assert!(bundle.join("note.txt").is_file());
            assert!(bundle.join(SYNC_STAMP_FILE).is_file());
            assert_eq!(
                std::fs::read(
                    bundle
                        .join(waterui_assets_core::STAGED_FONTS_DIR)
                        .join("Fixture-Regular.ttf")
                )
                .expect("the declared face ships inside the bundle"),
                b"face",
                "the bundle carries the declared face byte for byte"
            );
        });
    }

    /// A face the build no longer declares is pruned from the bundle, and a
    /// changed face changes the bundle's stamp — what the device sync
    /// compares, so a restaged font actually reaches a running app.
    #[test]
    fn bundled_fonts_are_stamped_and_pruned_like_any_asset() {
        smol::block_on(async {
            let tempdir = tempfile::tempdir().expect("tempdir");
            let root = tempdir.path().join("fixture");
            std::fs::create_dir_all(root.join("assets")).expect("assets");
            std::fs::write(root.join("assets/note.txt"), "hello").expect("asset");
            let project = open_fixture_project(tempdir.path(), &root).await;
            let module_dir = tempdir.path().join("waterui");

            let stage = |fonts: Vec<super::super::ResolvedFont>| {
                let project = &project;
                let module_dir = &module_dir;
                async move {
                    let (_manifest, bundle) = stage_for_android_library(
                        project,
                        module_dir,
                        &ArtifactSymbols::empty(),
                        false,
                        &fonts,
                    )
                    .await
                    .expect("library assets stage");
                    let stamp = std::fs::read_to_string(bundle.join(SYNC_STAMP_FILE))
                        .expect("the staged bundle records its stamp");
                    (bundle, stamp)
                }
            };

            let (bundle, with_font) = stage(vec![declared_font(
                tempdir.path(),
                "Fixture-Regular.ttf",
                b"face",
            )])
            .await;
            let staged = bundle
                .join(waterui_assets_core::STAGED_FONTS_DIR)
                .join("Fixture-Regular.ttf");

            let (_, rewritten) = stage(vec![declared_font(
                tempdir.path(),
                "Fixture-Regular.ttf",
                b"other",
            )])
            .await;
            assert_ne!(
                with_font, rewritten,
                "a changed face changes the stamp the device sync compares"
            );
            assert_eq!(
                std::fs::read(&staged).expect("the face stays staged"),
                b"other"
            );

            let (_, without_font) = stage(Vec::new()).await;
            assert_ne!(
                rewritten, without_font,
                "dropping a declared face changes the stamp"
            );
            assert!(
                !staged.exists(),
                "a face the build no longer declares is pruned from the bundle"
            );
        });
    }

    #[test]
    fn android_icon_resources_write_launcher_pngs() {
        smol::block_on(async {
            let tempdir = tempfile::tempdir().expect("failed to create tempdir");
            let backend_path = tempdir.path();

            let icon = IconSource::default_logo();
            let background = icon.edge_color().expect("edge probe must render");
            write_android_icon_resources(&icon, background, backend_path)
                .await
                .expect("failed to write android icon resources");

            let foreground = backend_path
                .join(ANDROID_DRAWABLE_DIR)
                .join("ic_launcher_foreground.png");
            let decoded = image::open(&foreground).expect("foreground must be a decodable png");
            assert_eq!(decoded.width(), decoded.height());

            for (dir, size) in ANDROID_MIPMAP_DIRS {
                let launcher = backend_path
                    .join("app/src/main/res")
                    .join(dir)
                    .join("ic_launcher.png");
                let decoded = image::open(&launcher).expect("launcher must be a decodable png");
                assert_eq!(decoded.width(), *size, "wrong launcher size in {dir}");
            }
        });
    }

    #[test]
    fn apple_color_set_carries_a_dark_appearance_only_when_given() {
        let temp = tempfile::tempdir().expect("tempdir");
        smol::block_on(async {
            let light = HexColor::from_rgb([0x0B, 0x1E, 0x3F]);
            let dark = HexColor::from_rgb([0, 0, 0]);
            write_apple_color_set("LaunchBackground", light, Some(dark), temp.path())
                .await
                .expect("color set with dark appearance");
            let json: serde_json::Value = serde_json::from_slice(
                &std::fs::read(temp.path().join("LaunchBackground.colorset/Contents.json"))
                    .expect("contents"),
            )
            .expect("valid json");
            let colors = json["colors"].as_array().expect("colors");
            assert_eq!(colors.len(), 2);
            assert!(colors[0].get("appearances").is_none());
            assert_eq!(colors[0]["color"]["components"]["red"], "0.043137");
            assert_eq!(colors[1]["appearances"][0]["value"], "dark");
            assert_eq!(colors[1]["color"]["components"]["red"], "0.000000");

            write_apple_color_set("AccentColor", light, None, temp.path())
                .await
                .expect("color set without dark appearance");
            let json: serde_json::Value = serde_json::from_slice(
                &std::fs::read(temp.path().join("AccentColor.colorset/Contents.json"))
                    .expect("contents"),
            )
            .expect("valid json");
            assert_eq!(json["colors"].as_array().expect("colors").len(), 1);
        });
    }

    /// The asset catalog's `mac` slots render through the system icon
    /// plate, which owns the mask and inset — the PNGs must be full-bleed
    /// or the artwork is shrunk twice (#1656). The loose-`.icns` path keeps
    /// the baked inset — `macos_icns_icon_is_inset_and_rounded` in
    /// `icon.rs`.
    #[test]
    fn apple_app_icon_mac_slots_render_full_bleed() {
        let temp = tempfile::tempdir().expect("tempdir");
        smol::block_on(async {
            write_apple_app_icon(&IconSource::default_logo(), temp.path())
                .await
                .expect("app icon set");
            let decoded = image::open(
                temp.path()
                    .join(APPLE_APP_ICON_SET)
                    .join("AppIcon-mac-512x512@2x.png"),
            )
            .expect("mac slot must be a decodable png")
            .to_rgba8();
            assert_eq!(decoded.dimensions(), (1024, 1024));
            assert_eq!(
                decoded.get_pixel(0, 0).0[3],
                u8::MAX,
                "the plate owns the macOS mask: the catalog slot keeps the \
                 artwork's corner"
            );
        });
    }

    #[test]
    fn apple_launch_image_is_written_at_three_scales() {
        let temp = tempfile::tempdir().expect("tempdir");
        smol::block_on(async {
            write_apple_launch_image(&IconSource::default_logo(), temp.path())
                .await
                .expect("launch image set");
            let set = temp.path().join("LaunchImage.imageset");
            for (scale, factor) in [("1x", 1), ("2x", 2), ("3x", 3)] {
                let decoded = image::open(set.join(format!("LaunchImage@{scale}.png")))
                    .expect("launch image must decode");
                assert_eq!(decoded.width(), APPLE_LAUNCH_IMAGE_POINTS * factor);
                assert_eq!(decoded.height(), decoded.width());
            }
            let json: serde_json::Value = serde_json::from_slice(
                &std::fs::read(set.join("Contents.json")).expect("contents"),
            )
            .expect("valid json");
            assert_eq!(json["images"].as_array().expect("images").len(), 3);
        });
    }

    #[test]
    fn android_colors_derive_the_launcher_background_and_carry_the_launch_colors() {
        let theme = ThemeConfig::default().with_accent(DEFAULT_ACCENT);
        let no_launch = LaunchAssets {
            plan: LaunchPlan::resolve(None, None, &empty_manifest()),
            artwork: None,
            app_icon: IconSource::default_logo(),
        };
        let colors = android_colors(Some(&theme), Some([255, 255, 255]), &no_launch)
            .expect("colors must build");
        assert_eq!(
            colors.day.colors[0],
            AndroidColor {
                name: "ic_launcher_background",
                value: HexColor::from_rgb([255, 255, 255])
            },
            "derived icon background must win over the accent color"
        );
        assert!(colors.night.is_none());
        let xml = colors.day.render().expect("colors.xml renders");
        assert!(
            xml.contains("<color name=\"waterui_accent\">#0A84FF</color>"),
            "{xml}"
        );
        assert!(!xml.contains("waterui_launch_background"));

        let colors = android_colors(Some(&theme), None, &no_launch).expect("colors must build");
        assert_eq!(colors.day.colors[0].value, DEFAULT_ACCENT);

        let launch = LaunchAssets {
            plan: LaunchPlan::resolve(
                Some(&LaunchConfig::new(
                    Some(HexColor::from_rgb([0x0B, 0x1E, 0x3F])),
                    Some(HexColor::from_rgb([0, 0, 0])),
                )),
                None,
                &empty_manifest(),
            ),
            artwork: Some(IconSource::default_logo()),
            app_icon: IconSource::default_logo(),
        };
        let colors = android_colors(None, None, &launch).expect("colors must build");
        let day = colors.day.render().expect("colors.xml renders");
        assert!(day.contains("<color name=\"waterui_launch_background\">#0B1E3F</color>"));
        assert!(day.contains("<color name=\"ic_launch_artwork_background\">"));
        let night = colors
            .night
            .expect("distinct dark background needs a night table");
        assert_eq!(
            night.colors,
            vec![AndroidColor {
                name: "waterui_launch_background",
                value: HexColor::from_rgb([0, 0, 0])
            }]
        );
    }

    #[test]
    fn android_themes_bind_only_configured_slots_and_the_launch_theme() {
        let xml = AndroidThemesTemplate {
            theme_parent: "@android:style/Theme.Material.NoActionBar",
            theme_items: vec![AndroidThemeItem {
                attr: "colorPrimary",
                color_name: "waterui_accent",
            }],
            launch_background: true,
            launch_artwork: false,
        }
        .render()
        .expect("themes.xml renders");
        assert!(xml.contains("<item name=\"colorPrimary\">@color/waterui_accent</item>"));
        assert!(!xml.contains("colorSurface"));
        assert!(xml.contains("parent=\"Theme.SplashScreen\""));
        assert!(
            xml.contains("<item name=\"postSplashScreenTheme\">@style/Theme.WaterUIApp</item>")
        );
        assert!(xml.contains("windowSplashScreenBackground"));
        assert!(!xml.contains("windowSplashScreenAnimatedIcon"));

        let xml = AndroidThemesTemplate {
            theme_parent: "@android:style/Theme.Material.NoActionBar",
            theme_items: Vec::new(),
            launch_background: false,
            launch_artwork: true,
        }
        .render()
        .expect("themes.xml renders");
        assert!(!xml.contains("windowSplashScreenBackground"));
        assert!(xml.contains(
            "<item name=\"windowSplashScreenAnimatedIcon\">@drawable/ic_launch_artwork</item>"
        ));
    }

    fn empty_manifest() -> BundleManifest {
        BundleManifest::new(PathBuf::new(), PathBuf::new(), Vec::new(), Vec::new())
    }

    /// Re-staging an unchanged manifest must rewrite nothing: a full
    /// rewrite re-stamps every file's mtime on each no-op build, and every
    /// watcher then treats the bundle as fresh input (#2252). Entries the
    /// plan dropped still disappear, and a changed input still lands.
    #[test]
    fn restaging_an_unchanged_bundle_rewrites_nothing() {
        smol::block_on(async {
            let tempdir = tempfile::tempdir().expect("tempdir");
            let source = tempdir.path().join("note.txt");
            std::fs::write(&source, b"asset bytes").expect("write source");
            let manifest = BundleManifest::new(
                tempdir.path().to_path_buf(),
                tempdir.path().to_path_buf(),
                Vec::new(),
                vec![PlannedAsset::new(
                    String::new(),
                    source.clone(),
                    PathBuf::from("note.txt"),
                    PathBuf::from("note.txt"),
                    AssetKind::Data,
                    AssetRole::Regular,
                )],
            );
            let bundle = tempdir.path().join("staged").join(ASSET_ROOT_DIR);
            write_library_resources(&manifest, &tempdir.path().join("staged"))
                .await
                .expect("first stage");

            let staged_file = bundle.join("note.txt");
            let stamp = bundle.join(SYNC_STAMP_FILE);
            let stale_file = bundle.join("dropped.txt");
            let stale_dir = bundle.join("dropped/nested.txt");
            std::fs::write(&stale_file, b"no longer planned").expect("write stale file");
            std::fs::create_dir_all(stale_dir.parent().expect("stale dir"))
                .expect("create stale dir");
            std::fs::write(&stale_dir, b"no longer planned").expect("write stale nested");
            let old = filetime::FileTime::from_unix_time(1_500_000_000, 0);
            for path in [&staged_file, &stamp, &stale_file, &stale_dir] {
                filetime::set_file_mtime(path, old).expect("backdate mtime");
            }

            write_library_resources(&manifest, &tempdir.path().join("staged"))
                .await
                .expect("unchanged re-stage");
            assert!(
                !stale_file.exists() && !stale_dir.exists(),
                "an entry the plan no longer names is pruned"
            );
            for path in [&staged_file, &stamp] {
                let modified = filetime::FileTime::from_system_time(
                    std::fs::metadata(path)
                        .expect("metadata")
                        .modified()
                        .expect("mtime"),
                );
                assert_eq!(
                    modified,
                    old,
                    "an unchanged stage must not rewrite {}",
                    path.display()
                );
            }

            std::fs::remove_file(&staged_file).expect("remove the staged asset");
            write_library_resources(&manifest, &tempdir.path().join("staged"))
                .await
                .expect("re-stage over a removed asset");
            assert_eq!(
                std::fs::read(&staged_file).expect("staged asset"),
                b"asset bytes",
                "a current stamp does not vouch for an asset removed since"
            );

            std::fs::write(&source, b"changed bytes").expect("change the source");
            write_library_resources(&manifest, &tempdir.path().join("staged"))
                .await
                .expect("changed re-stage");
            assert_eq!(
                std::fs::read(&staged_file).expect("staged asset"),
                b"changed bytes",
                "a changed input is still written"
            );
        });
    }
}
