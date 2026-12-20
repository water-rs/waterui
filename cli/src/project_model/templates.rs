//! Type-safe template scaffolding for `WaterUI` project backends.
//!
//! Uses `include_dir` to embed templates at compile time and provides
//! a type-safe substitution API for generating Apple and Android backend projects.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

use askama::Template;

use crate::framework::{
    APPLE_BACKEND, FRAMEWORK_MEMBERS, FrameworkMember, HYDROLYSIS, ResolvedFramework,
};
use crate::project::ResolvedWebViewBackend;
use crate::project_model::facts::{Fact, Facts, Scope};

use include_dir::{Dir, include_dir};
use smol::fs;

use crate::project_types::{BundleIdentifier, CrateName, RustIdent};

/// Normalize a path to use forward slashes for config files (Cargo.toml, package manifests, etc.)
/// This is necessary because Windows uses backslashes and extended-length verbatim prefixes
/// (`\\?\`), whereas Cargo manifests expect plain forward-slash paths.
fn normalize_path_for_config(path: &Path) -> String {
    let normalized = dunce::simplified(path).to_string_lossy().replace('\\', "/");
    if let Some(unc) = normalized
        .strip_prefix("//?/UNC/")
        .or_else(|| normalized.strip_prefix("//?/unc/"))
    {
        return format!("//{unc}");
    }
    if let Some(stripped) = normalized.strip_prefix("//?/") {
        return stripped.to_string();
    }
    normalized
}

/// Canonicalize a path before computing a relative diff, tolerating trailing
/// components that do not exist yet at scaffold time.
///
/// Walks up ancestors until the deepest existing prefix resolves through
/// `dunce::canonicalize` (resolving symlinks such as `/tmp` -> `/private/tmp`
/// and stripping Windows extended-length prefixes), then re-appends the
/// remaining components with lexical `.`/`..` normalization.
fn canonicalize_for_diff(path: &Path) -> PathBuf {
    use std::path::Component;

    let components: Vec<Component<'_>> = path.components().collect();
    for existing_len in (1..=components.len()).rev() {
        // On Windows a bare drive prefix (`C:`) without `RootDir` resolves
        // against that drive's process working directory rather than its root.
        if matches!(components[existing_len - 1], Component::Prefix(_)) {
            continue;
        }
        let prefix: PathBuf = components[..existing_len].iter().collect();
        if let Ok(mut resolved) = dunce::canonicalize(&prefix) {
            for component in &components[existing_len..] {
                match component {
                    Component::CurDir => {}
                    Component::ParentDir => {
                        resolved.pop();
                    }
                    Component::Normal(segment) => {
                        resolved.push(segment);
                    }
                    Component::RootDir | Component::Prefix(_) => {
                        resolved.push(component.as_os_str());
                    }
                }
            }
            return resolved;
        }
    }

    let mut normalized = PathBuf::new();
    for component in components {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            Component::Normal(_) | Component::RootDir | Component::Prefix(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    dunce::simplified(&normalized).to_path_buf()
}

fn cargo_semver(version: &str) -> cargo_toml::SemVer {
    version
        .parse()
        .unwrap_or_else(|error| panic!("Invalid Cargo semantic version `{version}`: {error}"))
}

fn cargo_version_req(version: &str) -> cargo_toml::VersionReq {
    version
        .parse()
        .unwrap_or_else(|error| panic!("Invalid Cargo version requirement `{version}`: {error}"))
}

/// Embedded template directories.
/// A stable digest of every scaffold template baked into this CLI.
///
/// The generated host crates are a product of these templates, so anything that
/// caches a generated crate has to treat a template edit the same way it treats
/// a runtime source edit. Without this, upgrading the CLI leaves previously
/// generated crates in place, and they fail to compile against the API they
/// were meant to be regenerated for.
pub fn scaffold_template_digest() -> String {
    use sha2::Digest as _;

    fn hash_dir(hasher: &mut sha2::Sha256, dir: &Dir<'_>) {
        // `include_dir` yields entries in a stable order, but sort anyway so the
        // digest cannot depend on directory-walk order.
        let mut files: Vec<_> = dir.files().collect();
        files.sort_by_key(|file| file.path());
        for file in files {
            hasher.update(file.path().to_string_lossy().as_bytes());
            hasher.update(file.contents());
        }
        let mut dirs: Vec<_> = dir.dirs().collect();
        dirs.sort_by_key(|entry| entry.path());
        for entry in dirs {
            hash_dir(hasher, entry);
        }
    }

    let mut hasher = sha2::Sha256::new();
    for dir in [
        &embedded::ROOT,
        &embedded::HYDROLYSIS,
        &embedded::INSPECTOR,
        &embedded::APPLE_COMPANION,
        &embedded::TUI,
    ] {
        hash_dir(&mut hasher, dir);
    }
    let digest = hasher.finalize();
    digest.iter().take(8).fold(String::new(), |mut out, byte| {
        use core::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
        out
    })
}

pub mod embedded {
    use super::{Dir, include_dir};

    pub static APPLE: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/templates/apple");
    pub static ANDROID_SHARED: Dir<'_> =
        include_dir!("$CARGO_MANIFEST_DIR/src/templates/android_shared");
    pub static APPLE_COMPANION: Dir<'_> =
        include_dir!("$CARGO_MANIFEST_DIR/src/templates/apple_companion");
    pub static GTK4: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/templates/gtk4");
    pub static HYDROLYSIS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/templates/hydrolysis");
    pub static HYDROLYSIS_ANDROID: Dir<'_> =
        include_dir!("$CARGO_MANIFEST_DIR/src/templates/hydrolysis_android");
    pub static HYDROLYSIS_ANDROID_PREVIEW: Dir<'_> =
        include_dir!("$CARGO_MANIFEST_DIR/src/templates/hydrolysis_android_preview");
    pub static HYDROLYSIS_ANDROID_SHARED: Dir<'_> =
        include_dir!("$CARGO_MANIFEST_DIR/src/templates/hydrolysis_android_shared");
    pub static HYDROLYSIS_ANDROID_EMBEDDED: Dir<'_> =
        include_dir!("$CARGO_MANIFEST_DIR/src/templates/hydrolysis_android_embedded");
    pub static INSPECTOR: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/templates/inspector");
    pub static TUI: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/templates/tui");
    pub static WINUI: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/templates/winui");
    pub static ROOT: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/src/templates");
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IosPermissionTemplateEntry {
    pub plist_key: &'static str,
    pub description: String,
}

impl IosPermissionTemplateEntry {
    #[must_use]
    pub fn escaped_description(&self) -> String {
        self.description.replace('"', "\\\"")
    }
}

/// What the launch screen staged into the Apple asset catalog contains, so
/// the generated Apple scaffold names only the assets that exist.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaunchTemplateEntry {
    /// A `LaunchBackground` color set was staged (a background is configured).
    pub has_background: bool,
    /// A `LaunchImage` image set was staged (`Launch.*` exists).
    pub has_image: bool,
}

/// The Hydrolysis Android app scaffold's parameters: the managed host
/// checkout it `includeBuild`s, the painter module that checkout supplies,
/// and the app's native library name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydrolysisAndroidTemplateEntry {
    /// The cdylib `System.loadLibrary` name (e.g. `waterui_hydrolysis_backend_lib`).
    pub native_library_name: String,
    /// The Gradle project inside the pinned host checkout, relative to the
    /// generated `android/` directory (e.g. `../android-host/<rev>/android`).
    pub host_project_dir: String,
    /// The application project root, relative to the generated `android/`
    /// directory — Gradle tasks that invoke `water` resolve the project
    /// against it. The shared `project_root_relative_path` diffs against the
    /// backend dir one level up, which only the launcher crate may use.
    pub project_root: String,
    /// The `dev.waterui.hydrolysis` painter artifact the app module links
    /// (e.g. `dev.waterui.hydrolysis:gpu`).
    pub painter_dependency: String,
    /// The painter's Gradle project inside the host checkout (e.g. `gpu`) —
    /// the `includeBuild` `dependencySubstitution` uses it for both the
    /// `dev.waterui.hydrolysis` module name and the substituted project.
    pub painter_module: String,
    /// The generated app's `minSdk`: the higher of the framework's Android
    /// API floor and the selected painter's.
    pub min_api_level: u32,
    /// Import path of the band `View` the painter mounts as child 0 of the
    /// host view — `None` for a painter that draws through the host view
    /// itself and ships no band.
    pub painter_band_import: Option<String>,
    /// The band class [`painter_band_import`](Self::painter_band_import)
    /// supplies, when set.
    pub painter_band_class: Option<String>,
    /// Import path of the region band `View` the painter's platform-view
    /// registry stacks after each embedded platform view — the GPU
    /// painter's (water-rs/waterui#2225) — `None` for a painter without one.
    pub painter_region_band_import: Option<String>,
    /// The region band class
    /// [`painter_region_band_import`](Self::painter_region_band_import)
    /// supplies, when set.
    pub painter_region_band_class: Option<String>,
}

/// The two `WebView` answers one generated-manifest section gets from the
/// application's own graphs: whether the standard `WebView` component is
/// used at all, and which engine crate draws it when it is.
#[derive(Debug, Clone, Copy, Default)]
pub struct BrowserAnswers {
    /// The application's `cargo tree --edges features` evaluation enables
    /// a `webview` feature — the component is used.
    pub webview_enabled: bool,
    /// The browser engine crate the application's normal-edge graph
    /// links, if any.
    pub engine: Option<ResolvedWebViewBackend>,
    /// The application's graph enables a `video-gpu` feature — the GPU
    /// video player is linked, and Android's backend realizes its decoder
    /// plane.
    pub video_gpu: bool,
    /// The application's graph enables `waterui/map-gpu` or links
    /// `waterui-map-gpu` — Hydrolysis realizes `Map` with the GPU map.
    pub map_gpu: bool,
}

/// The Hydrolysis Android preview host scaffold's parameters: the managed
/// host checkout it `includeBuild`s and the `versionCode` the template's
/// fingerprint derives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydrolysisAndroidPreviewTemplateEntry {
    /// The pinned host checkout's Gradle root, relative to the generated
    /// `android-preview-host/` directory (e.g. `../android-host/<rev>/android`).
    pub host_project_dir: String,
    /// The generated host app's `minSdk`: the framework's Android API floor.
    pub min_api_level: u32,
    /// The `versionCode` stamped into the built APK — the host fingerprint's
    /// projection, so a changed template or host module reinstalls the APK.
    pub version_code: u32,
}

/// What the application's own dependency graph says about browser
/// components, for exactly the OSes the manifest's sections serve.
///
/// Nothing here is configuration: the engine that draws a `WebView` is a crate
/// the application links and installs, so the generated backend only has to
/// know whether it should bridge the platform's own engine, and whether the
/// package needs a CEF subprocess helper. The answers legitimately differ
/// per OS — `waterui-browser-wpe` enters the graph on Linux only — so every
/// `cfg(...)` section whose serving set is one OS renders from that OS's
/// own answers.
///
/// Each generated manifest renders answers for a fixed set of OSes, and
/// each variant carries exactly that set — an OS nobody resolved is
/// unrepresentable here, so a section can never read answers for a graph
/// nobody ran.
#[derive(Debug, Clone)]
pub enum BrowserTemplateContext {
    /// The shared native manifest's `cfg` sections — one per desktop OS.
    Desktop(DesktopBrowserContext),
    /// The managed Apple crates — the Apple companion and the Apple preview
    /// package. Their tables read only the macOS engine, so no other
    /// answer is representable.
    AppleManaged {
        /// The engine the macOS table links, if any.
        macos_engine: Option<ResolvedWebViewBackend>,
    },
    /// The GTK4 manifest — one Linux `[dependencies]` table.
    Linux(BrowserAnswers),
}

/// What the application's wasm32 graph uses of the platform primitives
/// Hydrolysis bridges on the web, so the generated web build compiles
/// exactly those bridges and no other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WebAnswers {
    /// Whether the application enables `video`: the browser's `<video>`
    /// element realizes it (the `video` Hydrolysis feature).
    pub video: bool,
    /// Whether the application enables the standard `WebView`: an `<iframe>`
    /// realizes it (the `webview-system` Hydrolysis feature).
    pub webview: bool,
    /// Whether the application enables `waterui/map-gpu` or links
    /// `waterui-map-gpu`: the GPU map realizes `Map` (the `map-gpu`
    /// Hydrolysis feature).
    pub map_gpu: bool,
}

impl WebAnswers {
    /// The Hydrolysis features the generated wasm32 table enables.
    fn hydrolysis_features(self) -> Vec<&'static str> {
        let mut features = vec!["web"];
        if self.video {
            features.push("video");
        }
        if self.webview {
            features.push("webview-system");
        }
        if self.map_gpu {
            features.push("map-gpu");
        }
        features
    }
}

/// What the application's iOS graph uses of the GPU capabilities
/// Hydrolysis realizes on iOS (`video-gpu` and `map-gpu`), so the generated
/// iOS build compiles exactly those capabilities and no other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IosAnswers {
    /// Whether the application enables `video-gpu`: the GPU video player
    /// realizes `Video` / `VideoPlayer` (the `video-gpu` Hydrolysis feature).
    pub video_gpu: bool,
    /// Whether the application enables `waterui/map-gpu` or links
    /// `waterui-map-gpu`: the GPU map realizes `Map` (the `map-gpu`
    /// Hydrolysis feature).
    pub map_gpu: bool,
}

impl IosAnswers {
    /// The Hydrolysis features the generated `cfg(target_os = "ios")` table
    /// enables.
    fn hydrolysis_features(self) -> Vec<&'static str> {
        let mut features = Vec::new();
        if self.video_gpu {
            features.push("video-gpu");
        }
        if self.map_gpu {
            features.push("map-gpu");
        }
        features
    }
}

/// The `BrowserAnswers` for each desktop OS — the serving set the shared
/// native manifest's per-OS sections render.
#[derive(Debug, Clone, Default)]
pub struct DesktopBrowserContext {
    /// macOS's `cfg` section.
    pub macos: BrowserAnswers,
    /// Linux's `cfg` section.
    pub linux: BrowserAnswers,
    /// Windows's `cfg` section.
    pub windows: BrowserAnswers,
    /// The Android `cfg` section — the shared native manifest's fourth
    /// table. Android is not a `NativeOs` — its serving set is ABI
    /// triples, not host OSes — so its answers stay a field instead of a
    /// `for_os` arm.
    pub android: BrowserAnswers,
}

impl DesktopBrowserContext {
    /// The answers `os`'s generated-manifest section renders — all three
    /// fields are recorded, so the lookup is total.
    pub(crate) const fn for_os(&self, os: crate::platform::NativeOs) -> BrowserAnswers {
        match os {
            crate::platform::NativeOs::MacOs => self.macos,
            crate::platform::NativeOs::Linux => self.linux,
            crate::platform::NativeOs::Windows => self.windows,
        }
    }

    /// The `hydrolysis` webview engine feature `os` selects.
    const fn webview_backend_feature(&self, os: crate::platform::NativeOs) -> Option<&'static str> {
        webview_backend_feature(self.for_os(os))
    }
}

/// The `hydrolysis` backend feature `answers`'s section selects — `webview-cef`,
/// `webview-wpe`, or `webview-system`.
const fn webview_backend_feature(answers: BrowserAnswers) -> Option<&'static str> {
    if !answers.webview_enabled {
        return None;
    }
    match answers.engine {
        None | Some(ResolvedWebViewBackend::System) => Some("webview-system"),
        Some(ResolvedWebViewBackend::Cef) => Some("webview-cef"),
        Some(ResolvedWebViewBackend::Wpe) => Some("webview-wpe"),
    }
}

/// The `waterui-gtk` backend feature `answers` selects — `webview-system` when
/// the application enables `WebView` without an engine crate of its own.
const fn system_webview_backend_feature(answers: BrowserAnswers) -> Option<&'static str> {
    if answers.webview_enabled
        && matches!(answers.engine, None | Some(ResolvedWebViewBackend::System))
    {
        Some("webview-system")
    } else {
        None
    }
}

impl Default for BrowserTemplateContext {
    fn default() -> Self {
        Self::Desktop(DesktopBrowserContext::default())
    }
}

impl BrowserTemplateContext {
    /// A context for the shared native manifest — every desktop OS's
    /// section renders its own resolved answers, and the Android `cfg`
    /// section renders `android`.
    #[must_use]
    pub(crate) const fn desktop(
        macos: BrowserAnswers,
        linux: BrowserAnswers,
        windows: BrowserAnswers,
        android: BrowserAnswers,
    ) -> Self {
        Self::Desktop(DesktopBrowserContext {
            macos,
            linux,
            windows,
            android,
        })
    }

    /// A context for the managed Apple crates — the only browser input
    /// their sections read is macOS's engine, so that is all it carries.
    #[must_use]
    pub(crate) const fn apple_managed(macos_engine: Option<ResolvedWebViewBackend>) -> Self {
        Self::AppleManaged { macos_engine }
    }

    /// A context for the GTK4 manifest — its one section is Linux's.
    #[must_use]
    pub(crate) const fn linux(answers: BrowserAnswers) -> Self {
        Self::Linux(answers)
    }

    /// The whole desktop set — the shared native manifest's per-OS
    /// sections require it, and a context that serves fewer OSes is an
    /// error rather than a partial render.
    fn desktop_answers(&self) -> io::Result<&DesktopBrowserContext> {
        match self {
            Self::Desktop(context) => Ok(context),
            Self::AppleManaged { .. } | Self::Linux(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the shared native manifest renders one section per desktop OS, \
                 so its context must carry all three",
            )),
        }
    }

    /// Linux's answers — the GTK4 manifest's `[dependencies]` table
    /// requires them; a context serving other OSes only is an error.
    fn linux_answers(&self) -> io::Result<BrowserAnswers> {
        match self {
            Self::Linux(answers) => Ok(*answers),
            Self::Desktop(context) => Ok(context.linux),
            Self::AppleManaged { .. } => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the GTK4 manifest renders a Linux section, so its context \
                 must carry Linux's answers",
            )),
        }
    }

    /// Android's answers — the shared native manifest's
    /// `cfg(target_os = "android")` table requires them; a context that
    /// serves no Android section is an error.
    fn android_answers(&self) -> io::Result<BrowserAnswers> {
        match self {
            Self::Desktop(context) => Ok(context.android),
            Self::AppleManaged { .. } | Self::Linux(_) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the shared native manifest renders an Android section, so \
                 its context must carry Android's answers",
            )),
        }
    }

    /// The engine this manifest's CEF runtime init gates on — macOS's
    /// engine for the shared native and managed Apple contexts (the init
    /// is a macOS-only code path), Linux's own for the GTK4 manifest.
    const fn cef_engine(&self) -> Option<ResolvedWebViewBackend> {
        match self {
            Self::Desktop(context) => context.macos.engine,
            Self::AppleManaged { macos_engine } => *macos_engine,
            Self::Linux(answers) => answers.engine,
        }
    }

    /// The `(os, engine)` pair for every OS this context serves — the
    /// CEF helper's `#[cfg]` predicate iterates exactly the set its
    /// manifest's sections render.
    fn os_engines(&self) -> Vec<(crate::platform::NativeOs, Option<ResolvedWebViewBackend>)> {
        match self {
            Self::Desktop(context) => crate::platform::NativeOs::ALL
                .iter()
                .map(|os| (*os, context.for_os(*os).engine))
                .collect(),
            Self::AppleManaged { macos_engine } => {
                vec![(crate::platform::NativeOs::MacOs, *macos_engine)]
            }
            Self::Linux(answers) => vec![(crate::platform::NativeOs::Linux, answers.engine)],
        }
    }

    /// Whether any served OS links the CEF engine. An OS outside the
    /// served set contributes nothing — its manifest writes no browser
    /// table for it either way.
    fn declares_cef_helper(&self) -> bool {
        self.os_engines()
            .into_iter()
            .any(|(_, engine)| crate::project_model::project_types::declares_cef_helper(engine))
    }
}

/// A single Android keystore entry rendered into the generated Gradle project.
///
/// Carries the keystore path and key alias from `Water.toml`, escaped for the
/// Kotlin string literals they render into, paired with the environment
/// variables its generated `signingConfig` reads passwords from at build time.
#[derive(Debug, Clone)]
pub struct AndroidKeystoreTemplateEntry {
    /// The keystore path as declared in `Water.toml` (project-root-relative),
    /// escaped for the Kotlin literal it renders into.
    pub keystore: String,
    /// The alias of the signing key inside the keystore, escaped for the
    /// Kotlin literal it renders into.
    pub key_alias: String,
    /// The environment variable the generated `signingConfig` reads the store
    /// password from.
    pub store_password_env: &'static str,
    /// The environment variable the generated `signingConfig` reads the key
    /// password from.
    pub key_password_env: &'static str,
}

impl AndroidKeystoreTemplateEntry {
    fn for_debug(config: &crate::android::signing::AndroidKeystoreConfig) -> Self {
        Self {
            keystore: kotlin_string_literal(&config.keystore().to_string_lossy()),
            key_alias: kotlin_string_literal(config.key_alias()),
            store_password_env: crate::android::signing::DEBUG_STORE_PASSWORD_ENV,
            key_password_env: crate::android::signing::DEBUG_KEY_PASSWORD_ENV,
        }
    }

    fn for_release(config: &crate::android::signing::AndroidKeystoreConfig) -> Self {
        Self {
            keystore: kotlin_string_literal(&config.keystore().to_string_lossy()),
            key_alias: kotlin_string_literal(config.key_alias()),
            store_password_env: crate::android::signing::STORE_PASSWORD_ENV,
            key_password_env: crate::android::signing::KEY_PASSWORD_ENV,
        }
    }
}

/// `[signing.android]` rendered into the generated Gradle project: optional
/// debug and release keystore entries. Passwords never enter the context — the
/// generated `signingConfigs` read them from the environment at build time.
#[derive(Debug, Clone)]
pub struct AndroidSigningTemplateEntry {
    /// `[signing.android.debug]` entry, if configured.
    pub debug: Option<AndroidKeystoreTemplateEntry>,
    /// `[signing.android.release]` entry, if configured.
    pub release: Option<AndroidKeystoreTemplateEntry>,
    /// The environment variable `water package --unsigned` sets so the
    /// generated release `signingConfig` stays unused.
    pub unsigned_env: &'static str,
}

impl AndroidSigningTemplateEntry {
    /// Whether neither debug nor release signing is configured.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.debug.is_none() && self.release.is_none()
    }
}

impl From<&crate::android::signing::AndroidSigningConfig> for AndroidSigningTemplateEntry {
    fn from(config: &crate::android::signing::AndroidSigningConfig) -> Self {
        Self {
            debug: config.debug().map(AndroidKeystoreTemplateEntry::for_debug),
            release: config
                .release()
                .map(AndroidKeystoreTemplateEntry::for_release),
            unsigned_env: crate::android::signing::UNSIGNED_ENV,
        }
    }
}

/// Escape a value for the `"..."` literal it renders into in a generated
/// Kotlin source: a bare `$` would open a Kotlin string template that
/// evaluates arbitrary build-script code.
fn kotlin_string_literal(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('$', "\\$")
}

/// Local checkouts of the experimental backends, the escape hatch for
/// developing a backend itself: a generated launcher depends on the checkout
/// in place of the backend's published coordinate.
#[derive(Debug, Clone, Default)]
pub struct BackendDevCheckouts {
    /// `WATERUI_WINUI_PATH`: a `water-rs/winui-backend` checkout.
    pub winui: Option<PathBuf>,
    /// `WATERUI_TUI_PATH`: a `water-rs/tui-backend` checkout.
    pub tui: Option<PathBuf>,
}

impl BackendDevCheckouts {
    /// The checkouts `host`'s environment names.
    #[must_use]
    pub fn from_host(host: &crate::toolchain::Host) -> Self {
        Self {
            winui: host.env("WATERUI_WINUI_PATH").map(PathBuf::from),
            tui: host.env("WATERUI_TUI_PATH").map(PathBuf::from),
        }
    }
}

/// Context for rendering templates with type-safe substitutions.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct TemplateContext {
    /// The application display name (e.g., "My App")
    pub app_display_name: String,
    /// The application name for file/folder naming (e.g., "`MyApp`")
    pub app_name: String,
    /// The Rust crate name (e.g., "`my_app`")
    pub crate_name: CrateName,
    /// The Rust crate version — the Maven coordinate version the embedded
    /// Android AAR publishes under.
    pub crate_version: String,
    /// The bundle identifier (e.g., "dev.waterui.myapp")
    pub bundle_identifier: BundleIdentifier,
    /// The author name
    pub author: String,
    /// Whether the Apple pieces render — the `waterui-apple` pin and the
    /// entry-owning bin. This is a host fact, not a backend selection:
    /// every companion render on a macOS host carries them whatever backend the
    /// invocation selected, because macOS is the only host an Apple build
    /// can run from; a host that cannot produce an Apple build must not
    /// resolve the backend crate.
    pub apple_pieces: bool,
    /// Path to local `WaterUI` repository (for dev mode)
    pub waterui_path: Option<PathBuf>,
    /// Local checkouts of the experimental backends the host points at.
    pub backend_checkouts: BackendDevCheckouts,
    /// The canonical local backend sources the `waterui_path` checkout
    /// supplies, resolved before the context was built.
    pub local_sources: LocalBackendSources,
    /// Persisted framework source and native backend revisions.
    pub framework: ResolvedFramework,
    /// Browser engine and component selections for generated backend manifests.
    pub browser: BrowserTemplateContext,
    /// The platform primitives the generated web build bridges.
    pub web: WebAnswers,
    /// The GPU capabilities the generated iOS Hydrolysis build enables.
    pub ios: IosAnswers,
    /// Path to the backend project being scaffolded.
    ///
    /// This may be relative to the project root or an absolute cache path.
    pub backend_project_path: Option<PathBuf>,
    /// Absolute path to the user project root when scaffolding generated backend projects.
    pub project_root_path: Option<PathBuf>,
    /// iOS permissions to include in Info.plist (e.g., "microphone", "camera")
    pub ios_permissions: Vec<IosPermissionTemplateEntry>,
    /// Whether to build as an accessory (headless) app on macOS.
    pub accessory: bool,
    /// The project's own packages — the set `generated_profiles` writes
    /// `[profile.dev.package.<name>]` overrides for, so the user's own crates
    /// build at `opt-level = 0` with line tables while every other dependency
    /// keeps `"*"`'s `opt-level = 2, debug = false`.
    ///
    /// `None` until [`Self::with_project_packages`] supplies the real set: a
    /// context that never received one must fail rather than write a plausible
    /// but wrong override — for the generated crate's own name, say — so every
    /// manifest writer calls `generated_profiles` with this field directly.
    pub project_packages: Option<BTreeSet<String>>,
    /// The `include_web!` argument when the root view is a web frontend:
    /// `"web"` for the conventional layout, a path relative to the project
    /// root for a frontend referenced in place. `None` renders the demo
    /// `lib.rs` instead.
    pub web_frontend_arg: Option<String>,
    /// Android debug and release signing rendered into the Gradle project.
    ///
    /// Populated from `[signing.android.debug]` and `[signing.android.release]`
    /// in `Water.toml`. `None` renders no `signingConfigs`, so debug keeps
    /// Gradle's default debug keystore and release packaging fails in
    /// `crate::android::signing::PreparedSigning::resolve` unless the caller
    /// asked for unsigned output.
    pub android_signing: Option<AndroidSigningTemplateEntry>,
    /// The launch screen assets the Apple templates refer to.
    pub launch: LaunchTemplateEntry,
    /// Hydrolysis Android scaffold parameters — set only while the
    /// `hydrolysis_android` templates render.
    pub hydrolysis_android: Option<HydrolysisAndroidTemplateEntry>,
    /// Hydrolysis Android preview host parameters — set only while the
    /// `hydrolysis_android_preview` templates render.
    pub hydrolysis_android_preview: Option<HydrolysisAndroidPreviewTemplateEntry>,

    /// Hydrolysis Android embedded-library parameters — set only while the
    /// `hydrolysis_android_embedded` templates render. Its `app` entry
    /// carries the same painter/host values the app scaffold's entry does.
    pub hydrolysis_android_embedded: Option<HydrolysisAndroidEmbeddedTemplateEntry>,

    /// The widget theme generated Hydrolysis entry points construct.
    pub hydrolysis_theme: crate::backend::HydrolysisTheme,
    /// Cross-platform transport-security and cleartext HTTP configuration
    /// (`[network]` in `Water.toml`), lowered into Android's manifest and
    /// `waterui_network_security_config.xml`.
    pub network: crate::network::NetworkConfig,
    /// Cross-platform deep links, Universal Links / App Links, and Passkey /
    /// Web Credentials configuration (`[links]` in `Water.toml`), lowered into
    /// Android's manifest and `waterui_asset_statements.xml`.
    pub links: crate::links::LinksConfig,
    /// `package.embedded` in `Water.toml` — the host links the backend's
    /// published artifact rather than the companion's sources, so the
    /// Apple companion's Cargo manifest enables `swiftui` only then.
    pub embedded: bool,
    /// Whether the project's compiled host rlib carries `tsx!` mounts —
    /// selects `waterui`'s `ts` feature (and target JS engine) in generated
    /// leaf crates only when TypeScript views are actually mounted.
    pub ts_enabled: bool,
}

/// The `hydrolysis_android_embedded` scaffold's parameters: the app entry the
/// shared accessors read plus the Maven version this build publishes the
/// host modules under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydrolysisAndroidEmbeddedTemplateEntry {
    /// The shared host/painter parameters, rendered relative to the
    /// generated `android-embedded/` Gradle root.
    pub app: HydrolysisAndroidTemplateEntry,
    /// The `dev.waterui.hydrolysis` version the host modules publish as for
    /// this build.
    pub host_version: String,
    /// The host checkout's Gradle module names the embedded build
    /// substitutes, fingerprints, and publishes — `host`, the painter
    /// module, and any further host modules that join through
    /// `embedded::publish_modules`.
    pub host_modules: Vec<String>,
    /// The `compileSdk` the host modules build against, which the library
    /// module compiles against too and declares as its consumers' minimum.
    pub compile_sdk: u32,
}

impl TemplateContext {
    /// The `include_web!` argument rendered into `web_lib.rs.tpl`.
    #[must_use]
    pub fn web_arg(&self) -> &str {
        self.web_frontend_arg.as_deref().unwrap_or("web")
    }

    /// Whether the generated Hydrolysis entry points construct the glass theme.
    #[must_use]
    pub const fn hydrolysis_theme_is_glass(&self) -> bool {
        matches!(
            self.hydrolysis_theme,
            crate::backend::HydrolysisTheme::Glass
        )
    }

    /// Build a template context for a new root project scaffold.
    #[must_use]
    pub fn for_create_options(
        host: &crate::toolchain::Host,
        options: &crate::project::CreateOptions,
        crate_name: CrateName,
        framework: &ResolvedFramework,
        local_sources: &LocalBackendSources,
    ) -> Self {
        let waterui_path = options.waterui_path().map(std::path::Path::to_path_buf);
        Self {
            app_display_name: options.name().to_owned(),
            app_name: options.name().replace(' ', ""),
            crate_name,
            crate_version: String::new(),
            bundle_identifier: options.bundle_identifier().clone(),
            author: options.author().to_owned(),
            apple_pieces: false,
            waterui_path,
            backend_checkouts: BackendDevCheckouts::from_host(host),
            local_sources: local_sources.clone(),
            framework: framework.clone(),
            browser: BrowserTemplateContext::default(),
            web: WebAnswers::default(),
            ios: IosAnswers::default(),
            backend_project_path: None,
            project_root_path: None,
            ios_permissions: Vec::new(),
            accessory: false,
            project_packages: None,
            web_frontend_arg: options.web().map(|web| web.include_arg().to_owned()),
            android_signing: None,
            launch: LaunchTemplateEntry::default(),
            hydrolysis_android: None,
            hydrolysis_android_preview: None,
            hydrolysis_android_embedded: None,
            hydrolysis_theme: crate::backend::HydrolysisTheme::Material3,
            network: crate::network::NetworkConfig::default(),
            links: crate::links::LinksConfig::default(),
            embedded: false,
            ts_enabled: false,
        }
    }

    /// Build a context from an existing project manifest for backend scaffolding.
    /// `local_sources` is the manifest's `waterui_path` resolved through
    /// [`project_local_backend_sources`], never the raw manifest path — a
    /// checkout carrying a malformed canonical slot already failed there.
    #[must_use]
    pub fn for_project_manifest(
        host: &crate::toolchain::Host,
        manifest: &crate::project::Manifest,
        crate_name: CrateName,
        app_name: impl Into<String>,
        framework: &ResolvedFramework,
        local_sources: &LocalBackendSources,
    ) -> Self {
        Self {
            app_display_name: manifest.package().name().to_owned(),
            app_name: app_name.into(),
            crate_name,
            crate_version: String::new(),
            bundle_identifier: manifest.package().bundle_identifier().clone(),
            author: String::new(),
            // Selected at invocation, never from declared config.
            apple_pieces: false,
            waterui_path: manifest.waterui_path().map(PathBuf::from),
            backend_checkouts: BackendDevCheckouts::from_host(host),
            local_sources: local_sources.clone(),
            framework: framework.clone(),
            browser: BrowserTemplateContext::default(),
            web: WebAnswers::default(),
            ios: IosAnswers::default(),
            backend_project_path: None,
            project_root_path: None,
            ios_permissions: Vec::new(),
            accessory: manifest.package().accessory(),
            project_packages: None,
            web_frontend_arg: manifest.web().map(|_| "web".to_string()),
            embedded: manifest.package().embedded(),
            android_signing: manifest
                .signing()
                .android()
                .filter(|config| !config.is_empty())
                .map(AndroidSigningTemplateEntry::from),
            launch: LaunchTemplateEntry::default(),
            hydrolysis_android: None,
            hydrolysis_android_preview: None,
            hydrolysis_android_embedded: None,
            hydrolysis_theme: manifest
                .hydrolysis()
                .and_then(crate::backend::HydrolysisConfig::theme)
                .unwrap_or_default(),
            network: manifest.network().clone(),
            links: manifest.links().clone(),
            ts_enabled: false,
        }
    }

    /// Build a context for the CLI's own support applications.
    #[must_use]
    pub fn for_support_app(
        host: &crate::toolchain::Host,
        identity: SupportAppIdentity,
        waterui_path: Option<PathBuf>,
        framework: &ResolvedFramework,
        accessory: bool,
        local_sources: &LocalBackendSources,
    ) -> Self {
        // A support app exists to host one specific WaterUI runtime, so it has
        // to resolve dependencies exactly the way that runtime's own workspace
        // does — `[patch]` included. Cargo only honours `[patch]` from the root
        // of the workspace being built, and a support app scaffolded outside
        // that tree has no such root: it silently resolves the unpatched
        // crates.io version of every forked dependency. The app then links a
        // different graphics stack than the module it loads, and the module
        // fails to `dlopen` against symbols that no longer match.
        let project_root_path = waterui_path.clone();
        let SupportAppIdentity {
            display_name,
            crate_name,
            bundle_identifier,
        } = identity;
        Self {
            app_name: display_name.replace(' ', ""),
            app_display_name: display_name,
            crate_name,
            crate_version: String::new(),
            bundle_identifier,
            author: String::new(),
            apple_pieces: false,
            waterui_path,
            backend_checkouts: BackendDevCheckouts::from_host(host),
            local_sources: local_sources.clone(),
            framework: framework.clone(),
            browser: BrowserTemplateContext::default(),
            web: WebAnswers::default(),
            ios: IosAnswers::default(),
            backend_project_path: None,
            project_root_path,
            ios_permissions: Vec::new(),
            accessory,
            project_packages: None,
            web_frontend_arg: None,
            android_signing: None,
            launch: LaunchTemplateEntry::default(),
            hydrolysis_android: None,
            hydrolysis_android_preview: None,
            hydrolysis_android_embedded: None,
            hydrolysis_theme: crate::backend::HydrolysisTheme::Material3,
            network: crate::network::NetworkConfig::default(),
            links: crate::links::LinksConfig::default(),
            embedded: false,
            ts_enabled: false,
        }
    }

    /// Set the crate version published as the embedded artifact's Maven
    /// coordinate.
    #[must_use]
    pub fn with_crate_version(mut self, version: impl Into<String>) -> Self {
        self.crate_version = version.into();
        self
    }

    /// Enable the `waterui/ts` feature on generated leaf crates.
    #[must_use]
    pub const fn with_ts_enabled(mut self, ts_enabled: bool) -> Self {
        self.ts_enabled = ts_enabled;
        self
    }

    /// Set the Hydrolysis Android embedded-library scaffold parameters.
    #[must_use]
    pub fn with_hydrolysis_android_embedded(
        mut self,
        entry: HydrolysisAndroidEmbeddedTemplateEntry,
    ) -> Self {
        self.hydrolysis_android_embedded = Some(entry);
        self
    }

    /// Set backend project path for template rendering.
    #[must_use]
    pub fn with_backend_project_path(mut self, path: PathBuf) -> Self {
        self.backend_project_path = Some(path);
        self
    }

    /// Set absolute project root path for template rendering.
    #[must_use]
    pub fn with_project_root_path(mut self, path: PathBuf) -> Self {
        self.project_root_path = Some(path);
        self
    }

    /// Set whether the Apple pieces render — the Apple companion only emits
    /// its `waterui-apple` dependency and entry-owning bin when this is
    /// set.
    #[must_use]
    pub const fn with_apple_pieces(mut self, apple_pieces: bool) -> Self {
        self.apple_pieces = apple_pieces;
        self
    }

    /// Record the `WebView` answers this manifest's sections render — the
    /// context carries exactly the OS set the manifest serves.
    #[must_use]
    pub(crate) const fn with_browser(mut self, browser: BrowserTemplateContext) -> Self {
        self.browser = browser;
        self
    }

    /// Records the answers the generated web build's backend features follow.
    #[must_use]
    pub(crate) const fn with_web(mut self, web: WebAnswers) -> Self {
        self.web = web;
        self
    }

    /// Records the GPU capability answers the generated iOS Hydrolysis build's
    /// target features follow.
    #[must_use]
    pub(crate) const fn with_ios(mut self, ios: IosAnswers) -> Self {
        self.ios = ios;
        self
    }

    /// Whether this manifest's CEF runtime init compiles — the early-init
    /// code path the Apple entry points and the Hydrolysis `main` emit
    /// exists only where the recorded engine is CEF.
    const fn cef_runtime_enabled(&self) -> bool {
        crate::project_model::project_types::declares_cef_helper(self.browser.cef_engine())
    }

    /// Whether any served OS's section links the CEF engine. The
    /// subprocess helper `[[bin]]` is declared once for the whole
    /// manifest — it exists wherever any OS's table gives it a crate to
    /// call — while the dependency itself lives in that OS's table.
    fn declares_cef_helper(&self) -> bool {
        self.browser.declares_cef_helper()
    }

    /// The backend feature the launcher's Android section selects —
    /// `webview-system` when the application enables the standard
    /// `WebView` and the Android serving set links no engine crate of
    /// its own.
    pub(crate) fn webview_backend_feature(&self) -> io::Result<Option<&'static str>> {
        Ok(webview_backend_feature(self.browser.android_answers()?))
    }

    /// The backend feature the launcher's Android section selects for the
    /// GPU video player — `video-gpu` when the application's graph links it,
    /// so the backend realizes the player's decoder plane and an app
    /// without the player links none of it.
    pub(crate) fn video_gpu_backend_feature(&self) -> io::Result<Option<&'static str>> {
        Ok(self
            .browser
            .android_answers()?
            .video_gpu
            .then_some("video-gpu"))
    }

    /// The backend feature the launcher's Android section selects for the
    /// GPU map — `map-gpu` when the application's graph links it.
    pub(crate) fn map_gpu_backend_feature(&self) -> io::Result<Option<&'static str>> {
        Ok(self.browser.android_answers()?.map_gpu.then_some("map-gpu"))
    }

    /// The `cfg` predicate matching the OSes whose tables link the CEF
    /// engine. The subprocess helper's source compiles its dispatch only
    /// where an OS's table provides `waterui-browser-cef` — on every other
    /// target the bin is never spawned and exits rather than missing the
    /// crate. No OS is CEF: `any()` is false for the empty set, which keeps
    /// the still-rendered source compiling with an empty dispatch.
    fn cef_helper_condition(&self) -> String {
        let oses: Vec<&'static str> = self
            .browser
            .os_engines()
            .into_iter()
            .filter(|(_, engine)| crate::project_model::project_types::declares_cef_helper(*engine))
            .map(|(os, _)| os.cfg_predicate())
            .collect();
        format!("any({})", oses.join(", "))
    }

    /// Set the project's own packages — the set `generated_profiles` writes
    /// `[profile.dev.package.<name>]` overrides for. Every context a generated
    /// manifest renders through must carry the set
    /// [`crate::project::Project::project_packages`] resolves; a context left
    /// unset fails its manifest writes rather than render a wrong override.
    #[must_use]
    pub fn with_project_packages(mut self, packages: BTreeSet<String>) -> Self {
        self.project_packages = Some(packages);
        self
    }

    /// The `[signing.android]` entry the Gradle templates render, if any.
    #[must_use]
    pub fn android_signing(&self) -> Option<&AndroidSigningTemplateEntry> {
        self.android_signing
            .as_ref()
            .filter(|entry| !entry.is_empty())
    }

    /// Set transport-security / cleartext HTTP settings for template rendering.
    #[must_use]
    pub fn with_network(mut self, network: crate::network::NetworkConfig) -> Self {
        self.network = network;
        self
    }

    /// Whether Android's `<application>` should declare `android:usesCleartextTraffic="true"`.
    #[must_use]
    pub const fn android_uses_cleartext_traffic(&self) -> bool {
        self.network.allow_arbitrary_loads()
    }

    /// Whether Android's `<application>` should reference `@xml/waterui_network_security_config`.
    #[must_use]
    pub const fn android_has_network_security_config(&self) -> bool {
        self.network.has_android_cleartext_policy()
    }

    /// Set deep link / associated domain settings for template rendering.
    #[must_use]
    pub fn with_links(mut self, links: crate::links::LinksConfig) -> Self {
        self.links = links;
        self
    }

    /// Whether Android's `<application>` should declare `<meta-data
    /// android:name="asset_statements" android:resource="@string/asset_statements" />`.
    #[must_use]
    pub const fn android_has_asset_statements(&self) -> bool {
        self.links.has_android_asset_statements()
    }

    /// Set iOS permissions for template rendering.
    #[must_use]
    pub fn with_ios_permissions(mut self, permissions: Vec<IosPermissionTemplateEntry>) -> Self {
        self.ios_permissions = permissions;
        self
    }

    /// Name the launch screen assets staged into the Apple asset catalog.
    #[must_use]
    pub const fn with_launch(mut self, launch: LaunchTemplateEntry) -> Self {
        self.launch = launch;
        self
    }

    /// Set the Hydrolysis Android scaffold parameters.
    #[must_use]
    pub fn with_hydrolysis_android(mut self, entry: HydrolysisAndroidTemplateEntry) -> Self {
        self.hydrolysis_android = Some(entry);
        self
    }

    /// Set the Hydrolysis Android preview host parameters.
    #[must_use]
    pub fn with_hydrolysis_android_preview(
        mut self,
        entry: HydrolysisAndroidPreviewTemplateEntry,
    ) -> Self {
        self.hydrolysis_android_preview = Some(entry);
        self
    }

    const fn hydrolysis_android_preview_entry(&self) -> &HydrolysisAndroidPreviewTemplateEntry {
        self.hydrolysis_android_preview
            .as_ref()
            .expect("TemplateContext missing the Hydrolysis Android preview host entry")
    }

    /// The pinned host checkout's Gradle root, relative to the generated
    /// `android-preview-host/` directory, that `settings.gradle.kts`
    /// `includeBuild`s.
    #[must_use]
    pub fn hydrolysis_android_preview_host_project_dir(&self) -> &str {
        &self.hydrolysis_android_preview_entry().host_project_dir
    }

    /// The generated preview host's `minSdk`.
    #[must_use]
    pub const fn hydrolysis_android_preview_min_api_level(&self) -> u32 {
        self.hydrolysis_android_preview_entry().min_api_level
    }

    /// The `versionCode` stamped into the generated preview host.
    #[must_use]
    pub const fn hydrolysis_android_preview_version_code(&self) -> u32 {
        self.hydrolysis_android_preview_entry().version_code
    }

    const fn hydrolysis_android_entry(&self) -> &HydrolysisAndroidTemplateEntry {
        if let Some(entry) = self.hydrolysis_android.as_ref() {
            entry
        } else {
            &self
                .hydrolysis_android_embedded
                .as_ref()
                .expect("TemplateContext missing the Hydrolysis Android entry")
                .app
        }
    }

    /// The embedded-library scaffold's parameters; only valid while the
    /// `hydrolysis_android_embedded` templates render.
    #[must_use]
    pub const fn hydrolysis_android_embedded(&self) -> &HydrolysisAndroidEmbeddedTemplateEntry {
        self.hydrolysis_android_embedded
            .as_ref()
            .expect("TemplateContext missing the Hydrolysis Android embedded entry")
    }

    /// The cdylib name the generated `MainActivity` loads.
    #[must_use]
    pub fn hydrolysis_android_native_library_name(&self) -> &str {
        &self.hydrolysis_android_entry().native_library_name
    }

    /// The pinned host checkout's Gradle root, relative to the generated
    /// `android/` directory, that `settings.gradle.kts` `includeBuild`s.
    #[must_use]
    pub fn hydrolysis_android_host_project_dir(&self) -> &str {
        &self.hydrolysis_android_entry().host_project_dir
    }

    /// The application project root relative to the generated `android/`
    /// directory.
    #[must_use]
    pub fn hydrolysis_android_project_root(&self) -> &str {
        &self.hydrolysis_android_entry().project_root
    }

    /// The `dev.waterui.hydrolysis` painter artifact the app module links.
    #[must_use]
    pub fn hydrolysis_android_painter_dependency(&self) -> &str {
        &self.hydrolysis_android_entry().painter_dependency
    }

    /// The painter's Gradle project inside the host checkout
    /// ([`HydrolysisAndroidTemplateEntry::painter_module`]).
    pub fn hydrolysis_android_painter_module(&self) -> &str {
        &self.hydrolysis_android_entry().painter_module
    }

    /// Whether the selected host uses the retained HWUI session painter.
    #[must_use]
    pub fn hydrolysis_android_is_hwui(&self) -> bool {
        self.hydrolysis_android_entry().painter_module == "hwui"
    }

    /// The generated app's `minSdk`.
    #[must_use]
    pub const fn hydrolysis_android_min_api_level(&self) -> u32 {
        self.hydrolysis_android_entry().min_api_level
    }

    /// Whether the selected painter mounts a band `View` under the host.
    #[must_use]
    pub const fn hydrolysis_android_has_painter_band(&self) -> bool {
        self.hydrolysis_android_entry().painter_band_class.is_some()
    }

    /// The painter band `View`'s import path; only valid when
    /// [`Self::hydrolysis_android_has_painter_band`].
    #[must_use]
    pub fn hydrolysis_android_painter_band_import(&self) -> &str {
        self.hydrolysis_android_entry()
            .painter_band_import
            .as_deref()
            .expect("Hydrolysis Android entry has no painter band")
    }

    /// The painter band `View`'s class name; only valid when
    /// [`Self::hydrolysis_android_has_painter_band`].
    #[must_use]
    pub fn hydrolysis_android_painter_band_class(&self) -> &str {
        self.hydrolysis_android_entry()
            .painter_band_class
            .as_deref()
            .expect("Hydrolysis Android entry has no painter band")
    }

    /// Whether the selected painter stacks a region band `View` after each
    /// embedded platform view.
    #[must_use]
    pub const fn hydrolysis_android_has_region_band(&self) -> bool {
        self.hydrolysis_android_entry()
            .painter_region_band_class
            .is_some()
    }

    /// The region band `View`'s import path; only valid when
    /// [`Self::hydrolysis_android_has_region_band`].
    #[must_use]
    pub fn hydrolysis_android_region_band_import(&self) -> &str {
        self.hydrolysis_android_entry()
            .painter_region_band_import
            .as_deref()
            .expect("Hydrolysis Android entry has no region band")
    }

    /// The region band `View`'s class name; only valid when
    /// [`Self::hydrolysis_android_has_region_band`].
    #[must_use]
    pub fn hydrolysis_android_region_band_class(&self) -> &str {
        self.hydrolysis_android_entry()
            .painter_region_band_class
            .as_deref()
            .expect("Hydrolysis Android entry has no region band")
    }

    /// Whether the app bridges the system `WebView` — the pinned host's
    /// `webview/` module substitutes and joins the classpath.
    ///
    /// A context without the Hydrolysis Android entry scaffolds no Android
    /// host and so bridges nothing.
    ///
    /// # Errors
    ///
    /// Fails when the context carries the Android entry but was built
    /// without Android's browser answers.
    pub fn hydrolysis_android_has_system_webview(&self) -> io::Result<bool> {
        if self.hydrolysis_android.is_none() {
            return Ok(false);
        }
        Ok(self.webview_backend_feature()?.is_some())
    }

    #[must_use]
    pub fn crate_name_ident(&self) -> RustIdent {
        self.crate_name.rust_ident()
    }

    /// The generated Apple companion crate's Rust identifier — the crate the
    /// Apple entry binary imports `waterui_apple_main` from.
    #[must_use]
    pub fn apple_companion_ident(&self) -> RustIdent {
        crate::project_model::project_types::generated_crate_name(
            &self.crate_name,
            "apple",
            self.project_root_path
                .as_deref()
                .expect("apple companion ident is rendered for a project"),
        )
        .rust_ident()
    }

    /// The Android package name the Gradle templates render for
    /// `applicationId`/`namespace`/`group`. The Android backend validates the
    /// manifest's identifier against the Java package grammar before it
    /// scaffolds or packages, so the conversion cannot fail here.
    #[must_use]
    pub fn android_package_name(&self) -> crate::project_types::AndroidPackageName {
        self.bundle_identifier
            .android_package_name()
            .expect("the Android path validates bundle_identifier before rendering")
    }

    /// The Android API floor the selected framework's metadata declares —
    /// rendered into the scaffolded app's `minSdk`.
    #[must_use]
    pub fn android_min_api_level(&self) -> u32 {
        self.framework
            .android_min_api_level()
            .unwrap_or_else(|error| panic!("{error:#}"))
    }

    /// The Gradle release the scaffolded `gradle-wrapper.properties` pins —
    /// the `android-gradle-version` the selected framework's metadata
    /// declares, so a generated project's `./gradlew` downloads the release
    /// the framework's own Android host builds with.
    #[must_use]
    pub fn android_gradle_version(&self) -> &str {
        self.framework
            .android_gradle_version()
            .unwrap_or_else(|error| panic!("{error:#}"))
    }

    /// The JDK major version the generated app compiles against, rendered as
    /// `JavaVersion.VERSION_{value}` — the value `water doctor` enforces on the
    /// installed JDK, from the same `[package.metadata.waterui-scaffold]` key.
    #[must_use]
    #[expect(
        clippy::unused_self,
        reason = "Askama calls it as a context method on the template struct"
    )]
    pub const fn android_jdk_version(&self) -> &'static str {
        crate::build_info::ANDROID_JDK_VERSION
    }

    #[must_use]
    pub const fn macos_lsuielement(&self) -> &'static str {
        if self.accessory { "YES" } else { "NO" }
    }

    /// Transform a path by replacing "`AppName`" with the actual app name.
    #[must_use]
    pub fn transform_path(&self, path: &Path) -> PathBuf {
        let path_str = path.to_string_lossy();
        PathBuf::from(path_str.replace("AppName", &self.app_name))
    }

    /// Compute the path a generated backend project's config references for
    /// `target`, resolved from the backend project's directory.
    ///
    /// `target` is absolute, or relative to the project root the way
    /// `waterui_path` is. This accounts
    /// for the project being in a generated backend subdirectory.
    fn backend_relative_path(&self, target: &Path) -> String {
        // If `target` is absolute, use it directly. This avoids producing
        // invalid paths like `../../../..//Users/...` in generated config files.
        if target.is_absolute() {
            return normalize_path_for_config(target);
        }

        if let Some(backend_project_path) = self
            .backend_project_path
            .as_ref()
            .filter(|path| path.is_absolute())
        {
            let project_root = self.project_root_path.as_ref().unwrap_or_else(|| {
                panic!(
                    "TemplateContext missing project_root_path for absolute backend project {}",
                    backend_project_path.display()
                )
            });
            let absolute_backend_path = canonicalize_for_diff(&project_root.join(target));
            let canonical_backend_project_path = canonicalize_for_diff(backend_project_path);
            let relative_path =
                pathdiff::diff_paths(&absolute_backend_path, &canonical_backend_project_path)
                    .unwrap_or_else(|| {
                        panic!(
                            "Failed to compute backend dependency path from {} to {}",
                            canonical_backend_project_path.display(),
                            absolute_backend_path.display()
                        )
                    });
            return normalize_path_for_config(&relative_path);
        }

        // Count how many levels deep the project is from the project root.
        // Default is 1 level (e.g., "android"), generated backends may be deeper.
        let project_depth = self
            .backend_project_path
            .as_ref()
            .map_or(1, |p| p.components().count());

        // Build the relative path: go up `project_depth` levels, then down to
        // the target. Use `PathBuf` joins to avoid accidental `//` sequences
        // and to keep behavior consistent across platforms.
        let mut backend_path = PathBuf::new();
        for _ in 0..project_depth {
            backend_path.push("..");
        }
        backend_path.push(target);

        normalize_path_for_config(&backend_path)
    }

    /// The path to the local checkout `member`'s canonical slot supplies —
    /// `waterui_path/<member.subdirectory>` resolved from the generated
    /// project's directory. `None` consumes the pinned remote source
    /// instead.
    ///
    /// The canonical checkout slot is the only local source: without the
    /// probe every local-checkout build — including the backend's own e2e
    /// suite — would silently retarget onto the pinned remote release.
    fn compute_member_backend_path(&self, member: FrameworkMember) -> Option<String> {
        self.local_sources.member(member)?;
        Some(self.backend_relative_path(&self.waterui_path.as_ref()?.join(member.subdirectory)))
    }

    /// Absolute path of the `WaterUI` workspace root when building against a
    /// local checkout, resolved against the project root for relative
    /// `waterui_path` values. `None` in remote-backend mode.
    fn waterui_workspace_root(&self) -> Option<PathBuf> {
        let waterui_path = self.waterui_path.as_ref()?;
        if waterui_path.is_absolute() {
            return Some(waterui_path.clone());
        }
        self.project_root_path
            .as_ref()
            .map(|project_root| project_root.join(waterui_path))
    }

    /// Compute the relative path from the backend project directory to the project root.
    ///
    /// For a backend at `apple/`, returns `..` (go up 1 level).
    /// For a backend at `managed_backends/apple/`, returns `../..` (go up 2 levels).
    fn project_root_relative_path(&self) -> String {
        if let Some(backend_project_path) = self
            .backend_project_path
            .as_ref()
            .filter(|path| path.is_absolute())
        {
            let project_root = self.project_root_path.as_ref().unwrap_or_else(|| {
                panic!(
                    "TemplateContext missing project_root_path for absolute backend project {}",
                    backend_project_path.display()
                )
            });
            let canonical_project_root = canonicalize_for_diff(project_root);
            let canonical_backend_project_path = canonicalize_for_diff(backend_project_path);
            let relative_path =
                pathdiff::diff_paths(&canonical_project_root, &canonical_backend_project_path)
                    .unwrap_or_else(|| {
                        panic!(
                            "Failed to compute project root path from {} to {}",
                            canonical_backend_project_path.display(),
                            canonical_project_root.display()
                        )
                    });
            return normalize_path_for_config(&relative_path);
        }

        let depth = self
            .backend_project_path
            .as_ref()
            .map_or(1, |p| p.components().count());

        (0..depth).map(|_| "..").collect::<Vec<_>>().join("/")
    }

    /// The dependency a generated crate declares for `member` — an in-tree
    /// framework workspace crate: a `path` into the `waterui_path` checkout's
    /// canonical slot when one is staged, and the framework's own repository
    /// at the selected revision otherwise — the member is a framework
    /// workspace crate, so the channel's `(repository, revision)` pins it
    /// the same way the Rust packages are pinned.
    ///
    /// A `waterui_path` checkout that carries no `member.subdirectory`
    /// cannot supply the crate — there is no remote fallback for a missing
    /// local member — and a selected framework revision that declares no
    /// `member.path_key` carries no such member either.
    fn member_dependency(&self, member: FrameworkMember) -> io::Result<GeneratedDependencyDetail> {
        if let Some(backend_path) = self.compute_member_backend_path(member) {
            return Ok(GeneratedDependencyDetail {
                path: Some(backend_path),
                ..GeneratedDependencyDetail::default()
            });
        }
        if let Some(waterui_path) = &self.waterui_path {
            return Err(io::Error::other(format!(
                "the WaterUI checkout `{}` carries no `{}` crate — \
                 the `{}` dependency cannot be resolved",
                waterui_path.display(),
                member.subdirectory,
                member.package
            )));
        }
        let source = self.framework.member_source(member).map_err(|error| {
            io::Error::other(format!(
                "the selected framework supplies no `{}` member: {error:#}",
                member.package
            ))
        })?;
        Ok(GeneratedDependencyDetail {
            git: source.git,
            rev: source.rev,
            branch: source.branch,
            ..GeneratedDependencyDetail::default()
        })
    }

    /// The `waterui-apple` dependency the generated companion crate declares —
    /// the `apple-backend-path` member of the selected framework.
    fn waterui_apple_dependency(&self) -> io::Result<GeneratedDependencyDetail> {
        self.member_dependency(APPLE_BACKEND)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemplateNamespace {
    Apple,
    AndroidShared,
    AppleCompanion,
    Gtk4,
    Hydrolysis,
    HydrolysisAndroid,
    HydrolysisAndroidPreview,
    HydrolysisAndroidShared,
    HydrolysisAndroidEmbedded,
    Inspector,
    Tui,
    WinUi,
    Root,
}

impl TemplateNamespace {
    const fn scaffold_template_prefix(self) -> &'static str {
        match self {
            Self::Apple => "src/templates/apple",
            Self::AndroidShared => "src/templates/android_shared",
            Self::AppleCompanion => "src/templates/apple_companion",
            Self::Gtk4 => "src/templates/gtk4",
            Self::Hydrolysis => "src/templates/hydrolysis",
            Self::HydrolysisAndroid => "src/templates/hydrolysis_android",
            Self::HydrolysisAndroidPreview => "src/templates/hydrolysis_android_preview",
            Self::HydrolysisAndroidShared => "src/templates/hydrolysis_android_shared",
            Self::HydrolysisAndroidEmbedded => "src/templates/hydrolysis_android_embedded",
            Self::Inspector => "src/templates/inspector",
            Self::Tui => "src/templates/tui",
            Self::WinUi => "src/templates/winui",
            Self::Root => "src/templates",
        }
    }
}

/// The canonical local backend sources a `waterui_path` checkout supplies.
///
/// Resolved once when a [`crate::project::Project`] opens or is created,
/// before any template or backend generation runs; the resolved paths are
/// absolute (a relative `waterui_path` is joined onto the project root).
/// An absent slot is `None` — a `*-path` framework member has no remote
/// fallback: a checkout without the member's canonical directory fails the
/// generated dependency instead. A present-but-malformed slot is an error at
/// resolution, never a silent remote fallback.
#[derive(Debug, Clone, Default)]
pub struct LocalBackendSources {
    members: BTreeMap<&'static str, PathBuf>,
    workspace_members: Vec<crate::framework::CheckoutMember>,
}

impl LocalBackendSources {
    /// The member packages of the checkout's workspace — the crates a
    /// generated crate pins into the checkout beside the ones its `[patch]`
    /// tables name. Empty without a checkout.
    pub(crate) fn workspace_members(&self) -> &[crate::framework::CheckoutMember] {
        &self.workspace_members
    }

    /// The validated checkout `member`'s canonical slot supplies, when
    /// present.
    pub(crate) fn member(&self, member: FrameworkMember) -> Option<&Path> {
        self.members.get(member.subdirectory).map(PathBuf::as_path)
    }

    /// The validated `backends/apple` checkout, when present.
    #[must_use]
    pub fn apple(&self) -> Option<&Path> {
        self.member(APPLE_BACKEND)
    }
}

/// The identity a CLI-owned support application (the inspector) declares —
/// everything else about it derives from the
/// `WaterUI` runtime it exists to host.
#[derive(Debug, Clone)]
pub struct SupportAppIdentity {
    /// Human-facing name; the app's crate/binary names derive from it.
    pub display_name: String,
    /// Rust crate name of the support binary.
    pub crate_name: CrateName,
    /// Platform bundle identifier.
    pub bundle_identifier: BundleIdentifier,
}

/// Resolve the canonical local backend sources under a `WaterUI` checkout
/// root: every `*-path` framework member's canonical directory must hold a
/// Rust manifest. A slot is an explicit source choice when present —
/// an absent slot is `None`, a malformed one an error naming the slot and
/// the manifest it lacks.
///
/// # Errors
/// Returns an error when a slot's entry exists but does not resolve to a
/// directory containing the required manifest — a dangling symlink, a
/// non-directory, an unreadable path, or a checkout missing `Cargo.toml`.
pub async fn local_backend_sources(
    waterui_root: &Path,
    workspace_members: Vec<crate::framework::CheckoutMember>,
) -> eyre::Result<LocalBackendSources> {
    let mut members = BTreeMap::new();
    for member in FRAMEWORK_MEMBERS {
        if let Some(path) =
            canonical_backend_source(waterui_root, member.subdirectory, "Cargo.toml").await?
        {
            members.insert(member.subdirectory, path);
        }
    }
    Ok(LocalBackendSources {
        members,
        workspace_members,
    })
}

/// Resolve the canonical local backend sources a project's `waterui_path`
/// names — `None` (and an empty [`LocalBackendSources`]) means remote
/// sources. A relative `waterui_path` resolves against `project_root`;
/// `workspace_members` are that checkout's member packages.
///
/// # Errors
/// Returns an error when a present slot is malformed; see
/// [`local_backend_sources`].
pub async fn project_local_backend_sources(
    waterui_path: Option<&Path>,
    project_root: &Path,
    workspace_members: Vec<crate::framework::CheckoutMember>,
) -> eyre::Result<LocalBackendSources> {
    let Some(waterui_path) = waterui_path else {
        return Ok(LocalBackendSources::default());
    };
    let root = if waterui_path.is_absolute() {
        waterui_path.to_path_buf()
    } else {
        project_root.join(waterui_path)
    };
    local_backend_sources(&root, workspace_members).await
}

/// One canonical `backends/<name>` slot under a checkout root: `Ok(None)`
/// only when no entry exists at all. Anything that IS there must resolve
/// through links to a directory containing `probe`.
async fn canonical_backend_source(
    waterui_root: &Path,
    slot: &str,
    probe: &str,
) -> eyre::Result<Option<PathBuf>> {
    use eyre::WrapErr as _;

    let entry = waterui_root.join(slot);
    match smol::fs::symlink_metadata(&entry).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).wrap_err_with(|| {
                format!("`{slot}` under `{}` cannot be read", waterui_root.display())
            });
        }
    }
    smol::fs::metadata(&entry)
        .await
        .wrap_err_with(|| {
            format!(
                "`{slot}` under `{}` does not resolve (a dangling link or unreadable target)",
                waterui_root.display()
            )
        })?
        .is_dir()
        .then_some(())
        .ok_or_else(|| {
            eyre::eyre!(
                "`{slot}` under `{}` is not a directory — remove it or stage a real checkout there",
                waterui_root.display()
            )
        })?;
    let manifest = entry.join(probe);
    match smol::fs::metadata(&manifest).await {
        Ok(metadata) if metadata.is_file() => Ok(Some(entry)),
        Ok(_) | Err(_) => Err(eyre::eyre!(
            "`{slot}` under `{}` is not a backend checkout — it has no `{probe}`; \
             stage a real backend checkout there, or remove it to consume the pinned \
             remote source",
            waterui_root.display()
        )),
    }
}

fn scaffold_template_dispatch_path(namespace: TemplateNamespace, relative_path: &Path) -> String {
    let relative_path = normalize_path_for_config(relative_path);
    if relative_path.starts_with("src/templates/") {
        return relative_path;
    }
    format!("{}/{relative_path}", namespace.scaffold_template_prefix())
}

macro_rules! define_scaffold_templates {
    ($($name:ident => ($namespace:ident, $path:literal)),* $(,)?) => {
        $(
            #[derive(Template)]
            #[template(path = $path, escape = "none")]
            struct $name<'a> {
                ctx: &'a TemplateContext,
            }
        )*

        fn render_scaffold_template(
            namespace: TemplateNamespace,
            relative_path: &Path,
            content: &str,
            ctx: &TemplateContext,
        ) -> io::Result<String> {
            let display_path = relative_path.to_string_lossy();
            let dispatch_path = scaffold_template_dispatch_path(namespace, relative_path);
            match dispatch_path.as_str() {
                $(
                    $path => $name { ctx }
                        .render()
                        .map_err(|error| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!("Failed to render template {display_path}: {error}"),
                            )
                        }),
                )*
                _ => Ok(content.to_string()),
            }
        }
    };
}

define_scaffold_templates! {
    AssetsReadmeTemplate => (Root, "src/templates/assets_readme.md.tpl"),
    AndroidSharedGradleWrapperTemplate => (AndroidShared, "src/templates/android_shared/gradle/wrapper/gradle-wrapper.properties.tpl"),
    AppleCompanionBuildScriptTemplate => (AppleCompanion, "src/templates/apple_companion/build.rs.tpl"),
    AppleCompanionLibTemplate => (AppleCompanion, "src/templates/apple_companion/src/lib.rs.tpl"),
    AppleCompanionMainTemplate => (AppleCompanion, "src/templates/apple_companion/src/bin/waterui-apple-main.rs.tpl"),
    AppleCompanionCefHelperTemplate => (AppleCompanion, "src/templates/apple_companion/src/bin/waterui-cef-helper.rs.tpl"),
    Gtk4BuildScriptTemplate => (Gtk4, "src/templates/gtk4/build.rs.tpl"),
    Gtk4MainTemplate => (Gtk4, "src/templates/gtk4/src/main.rs.tpl"),
    HydrolysisBuildScriptTemplate => (Hydrolysis, "src/templates/hydrolysis/build.rs.tpl"),
    HydrolysisAndroidSettingsTemplate => (HydrolysisAndroid, "src/templates/hydrolysis_android/settings.gradle.kts.tpl"),
    HydrolysisAndroidStringsTemplate => (HydrolysisAndroid, "src/templates/hydrolysis_android/app/src/main/res/values/strings.xml.tpl"),
    HydrolysisAndroidBuildGradleTemplate => (HydrolysisAndroid, "src/templates/hydrolysis_android/app/build.gradle.kts.tpl"),
    HydrolysisAndroidManifestTemplate => (HydrolysisAndroid, "src/templates/hydrolysis_android/app/src/main/AndroidManifest.xml.tpl"),
    HydrolysisAndroidMainActivityTemplate => (HydrolysisAndroid, "src/templates/hydrolysis_android/app/src/main/java/MainActivity.kt.tpl"),
    HydrolysisAndroidPreviewSettingsTemplate => (HydrolysisAndroidPreview, "src/templates/hydrolysis_android_preview/settings.gradle.kts.tpl"),
    HydrolysisAndroidPreviewBuildGradleTemplate => (HydrolysisAndroidPreview, "src/templates/hydrolysis_android_preview/app/build.gradle.kts.tpl"),
    HydrolysisAndroidEmbeddedSettingsTemplate => (HydrolysisAndroidEmbedded, "src/templates/hydrolysis_android_embedded/settings.gradle.kts.tpl"),
    HydrolysisAndroidEmbeddedModuleTemplate => (HydrolysisAndroidEmbedded, "src/templates/hydrolysis_android_embedded/waterui/build.gradle.kts.tpl"),
    HydrolysisAndroidEmbeddedWaterUiTemplate => (HydrolysisAndroidEmbedded, "src/templates/hydrolysis_android_embedded/waterui/src/main/java/WaterUi.kt.tpl"),
    RootLibTemplate => (Root, "src/templates/lib.rs.tpl"),
    RootWebLibTemplate => (Root, "src/templates/web_lib.rs.tpl"),
    HydrolysisLibTemplate => (Hydrolysis, "src/templates/hydrolysis/src/lib.rs.tpl"),
    HydrolysisCefHelperTemplate => (Hydrolysis, "src/templates/hydrolysis/src/bin/waterui-cef-helper.rs.tpl"),
    HydrolysisMainTemplate => (Hydrolysis, "src/templates/hydrolysis/src/main.rs.tpl"),
    HydrolysisPreviewRuntimeTemplate => (Hydrolysis, "src/templates/hydrolysis/src/preview_runtime.rs.tpl"),
    HydrolysisPreviewTestRuntimeTemplate => (Hydrolysis, "src/templates/hydrolysis/src/preview_test_runtime.rs.tpl"),
    HydrolysisMcpRuntimeTemplate => (Hydrolysis, "src/templates/hydrolysis/src/mcp_runtime.rs.tpl"),
    TuiBuildScriptTemplate => (Tui, "src/templates/tui/build.rs.tpl"),
    TuiMainTemplate => (Tui, "src/templates/tui/src/main.rs.tpl"),
    WinUiBuildScriptTemplate => (WinUi, "src/templates/winui/build.rs.tpl"),
    WinUiMainTemplate => (WinUi, "src/templates/winui/src/main.rs.tpl"),
}

#[cfg(test)]
mod tests {
    use super::{
        BrowserTemplateContext, HydrolysisAndroidEmbeddedTemplateEntry,
        HydrolysisAndroidPreviewTemplateEntry, HydrolysisAndroidTemplateEntry, LaunchTemplateEntry,
        ResolvedFramework, ResolvedWebViewBackend, TemplateContext, TemplateNamespace, embedded,
        generated_profiles, gtk4, local_backend_sources, normalize_path_for_config,
        render_scaffold_template,
    };
    use crate::framework::{
        framework_repository,
        test_fixtures::{dev_framework, nightly_framework, stable_framework, write_local_checkout},
    };
    use crate::project_types::{BundleIdentifier, CrateName};
    use include_dir::Dir;
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use tempfile::{TempDir, tempdir};

    fn ctx(
        waterui_path: Option<PathBuf>,
        backend_project_path: Option<PathBuf>,
        project_root_path: Option<PathBuf>,
    ) -> TemplateContext {
        let project_root = project_root_path
            .as_deref()
            .unwrap_or_else(|| Path::new(""));
        let workspace_members = waterui_path.as_deref().map_or_else(Vec::new, |path| {
            crate::framework::checkout_member_packages(&project_root.join(path))
                .expect("fixture checkout members read")
        });
        let local_sources = smol::block_on(crate::templates::project_local_backend_sources(
            waterui_path.as_deref(),
            project_root,
            workspace_members,
        ))
        .expect("fixture checkout resolves canonical backend sources");
        // Fixture contexts answer "no webview, no engine" for every desktop
        // OS — the sections a render writes still need answers recorded.
        let browser = BrowserTemplateContext::default();
        TemplateContext {
            app_display_name: String::new(),
            app_name: String::new(),
            crate_name: CrateName::try_from("waterui_test").expect("test crate name must be valid"),
            crate_version: "0.0.0".to_string(),
            bundle_identifier: BundleIdentifier::try_from("com.example.test")
                .expect("test bundle identifier must be valid"),
            author: String::new(),
            apple_pieces: true,
            waterui_path,
            backend_checkouts: super::BackendDevCheckouts::default(),
            local_sources,
            framework: stable_framework(),
            browser,
            web: super::WebAnswers::default(),
            ios: super::IosAnswers::default(),
            backend_project_path,
            project_root_path,
            ios_permissions: Vec::new(),
            accessory: false,
            project_packages: Some(BTreeSet::from(["waterui_test".to_string()])),
            web_frontend_arg: None,
            android_signing: None,
            hydrolysis_android: None,
            hydrolysis_android_preview: None,
            hydrolysis_android_embedded: None,
            hydrolysis_theme: crate::backend::HydrolysisTheme::Material3,
            network: crate::network::NetworkConfig::default(),
            links: crate::links::LinksConfig::default(),
            embedded: false,
            launch: LaunchTemplateEntry::default(),
            ts_enabled: false,
        }
    }

    fn project_ctx() -> TemplateContext {
        // Generated crate names tag the project root, so any template that
        // renders one needs a root even when nothing else consumes it.
        ctx(None, None, Some(PathBuf::from("/tmp/test-app")))
    }

    fn write_local_glass_crate(temp: &TempDir) -> PathBuf {
        let glass_crate = temp.path().join("glass-crate");
        std::fs::create_dir_all(&glass_crate).expect("create glass crate dir");
        std::fs::write(
            glass_crate.join("Cargo.toml"),
            "[package]\nname = \"hydrolysis-glass\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .expect("write local glass manifest");
        glass_crate
    }

    /// `ctx` with `webview_enabled`/`engine` recorded for every desktop OS
    /// — the hydrolysis manifest writes a `cfg` section per OS, so all
    /// three must answer for a render to compute.
    fn all_os_browser(
        ctx: TemplateContext,
        webview_enabled: bool,
        engine: Option<ResolvedWebViewBackend>,
    ) -> TemplateContext {
        let answers = super::BrowserAnswers {
            webview_enabled,
            engine,
            video_gpu: false,
            map_gpu: false,
        };
        ctx.with_browser(BrowserTemplateContext::desktop(
            answers, answers, answers, answers,
        ))
    }

    /// A fake local framework checkout the generated crate's feature forwards
    /// read their destinations from: a Rust Apple backend at `backends/apple`
    /// declaring `apple_features` — the `Package.swift` marker makes
    /// `waterui_path` consume it as the local backend — and the `waterui`
    /// facade at the root.
    /// A minimal crate manifest: package header plus a `[features]` table.
    fn fixture_manifest(name: &str, version: &str, features: &[&str]) -> String {
        use std::fmt::Write as _;
        let mut text =
            format!("[package]\nname = \"{name}\"\nversion = \"{version}\"\nedition = \"2021\"\n");
        if !features.is_empty() {
            text.push_str("\n[features]\n");
            for feature in features {
                let _ = writeln!(text, "{feature} = []");
            }
        }
        text
    }

    /// A minimal crate fixture — manifest plus an empty lib target — written
    /// under `dir`.
    fn write_fixture_crate(dir: &Path, name: &str, features: &[&str]) {
        std::fs::create_dir_all(dir.join("src")).expect("fixture src dir");
        std::fs::write(
            dir.join("Cargo.toml"),
            fixture_manifest(name, "0.0.0", features),
        )
        .expect("fixture manifest");
        std::fs::write(dir.join("src/lib.rs"), "").expect("fixture lib");
    }

    fn write_fake_framework_checkout(root: &Path, apple_features: &[&str]) {
        fn manifest(name: &str, features: &[&str]) -> String {
            fixture_manifest(name, "0.0.0", features)
        }
        // The root package doubles as the workspace root: the `waterui`
        // facade resolves to it as a path dependency, so its `[features]`
        // table is what the forward filter learns for `waterui/*` forwards —
        // `gpu` and `video` here, so a facade missing `image`/`webview` keeps
        // those forwards off the generated manifest — and
        // `local_checkout_dependency` reads `waterui-browser-cef` out of
        // `[workspace.dependencies]`.
        std::fs::create_dir_all(root).expect("checkout root");
        std::fs::write(
            root.join("Cargo.toml"),
            format!(
                "{}\n[workspace]\nmembers = [\"backends/apple\", \"backends/cef\", \"utils/dylib\"]\n\n[workspace.dependencies]\nwaterui-browser-cef = {{ path = \"backends/cef\" }}\n",
                manifest("waterui", &["gpu", "video"])
            ),
        )
        .expect("write waterui manifest");
        std::fs::create_dir_all(root.join("src")).expect("waterui src");
        std::fs::write(root.join("src/lib.rs"), "// fixture\n").expect("waterui lib");
        write_fixture_crate(
            &root.join("utils/dylib"),
            "waterui-dylib",
            &["gpu", "video"],
        );
        let apple = root.join("backends/apple");
        std::fs::create_dir_all(&apple).expect("apple backend dir");
        std::fs::write(apple.join("Package.swift"), "// swift-tools-version:6.0\n")
            .expect("Package.swift marker");
        std::fs::write(
            apple.join("Cargo.toml"),
            manifest("waterui-apple", apple_features),
        )
        .expect("write waterui-apple manifest");
        std::fs::create_dir_all(apple.join("src")).expect("waterui-apple src");
        std::fs::write(apple.join("src/lib.rs"), "// fixture\n").expect("waterui-apple lib");
        write_fixture_crate(
            &root.join("backends/cef"),
            "waterui-browser-cef",
            &["chromium", "webview"],
        );
    }

    /// The `=<version>` requirement the fixture framework pins `key` at.
    fn pinned(key: &str) -> String {
        format!("={}", stable_framework().scaffold_value(key))
    }

    fn render_embedded(
        namespace: TemplateNamespace,
        embedded_dir: &Dir<'_>,
        relative: &str,
        ctx: &TemplateContext,
    ) -> String {
        let template = embedded_dir
            .get_file(relative)
            .unwrap_or_else(|| panic!("template {relative} must exist"))
            .contents_utf8()
            .expect("template must be utf-8");
        render_scaffold_template(namespace, std::path::Path::new(relative), template, ctx)
            .unwrap_or_else(|error| panic!("template {relative} render: {error}"))
    }

    #[test]
    fn root_lib_templates_render_app_display_name() {
        let mut ctx = project_ctx();
        ctx.app_display_name = "Bench282 Demo".to_owned();

        for (relative, template) in [
            ("lib.rs.tpl", include_str!("../templates/lib.rs.tpl")),
            (
                "web_lib.rs.tpl",
                include_str!("../templates/web_lib.rs.tpl"),
            ),
        ] {
            let rendered = render_scaffold_template(
                TemplateNamespace::Root,
                std::path::Path::new(relative),
                template,
                &ctx,
            )
            .unwrap_or_else(|error| panic!("template {relative} render: {error}"));
            assert!(
                rendered.contains("Window::new(\"Bench282 Demo\", main)"),
                "root template {relative} must substitute app_display_name: {rendered}"
            );
            assert!(
                !rendered.contains("{{"),
                "root template {relative} must not leave unrendered placeholders: {rendered}"
            );
            assert!(
                !rendered.contains('\r'),
                "root template {relative} must use LF line endings"
            );
        }
    }

    #[test]
    fn generated_runtime_templates_install_app_catalog() {
        // #732: runtime `text("...")` resolves through the `TranslationCatalog`
        // `configure_environment!` installs, so every environment boundary the
        // CLI generates must go through it — previews, preview tests and
        // firmware alike.
        let mut ctx =
            project_ctx().with_backend_project_path(PathBuf::from("managed_backends/hydrolysis"));
        // The gtk4 manifest resolves a git-pinned scaffold package `stable`
        // withholds — the assertions below render it on `dev`.
        ctx.framework = dev_framework();

        for relative in [
            "src/main.rs.tpl",
            "src/lib.rs.tpl",
            "src/mcp_runtime.rs.tpl",
        ] {
            let rendered = render_embedded(
                TemplateNamespace::Hydrolysis,
                &embedded::HYDROLYSIS,
                relative,
                &ctx,
            );
            assert!(
                rendered.contains("waterui::configure_environment!"),
                "hydrolysis {relative} must create its environment through `configure_environment!`"
            );
        }

        // Preview runtimes reach `configure_environment!` through the
        // generated bindings: `app_environment()` hands the configured
        // environment to the application's `app(env)` composition root, which
        // is what installs application-owned values such as
        // `waterui_map_gpu::MapGpu` (#93 / #96). A runtime that built a bare
        // `Environment` would render components the app never could.
        for relative in [
            "src/preview_runtime.rs.tpl",
            "src/preview_test_runtime.rs.tpl",
        ] {
            let rendered = render_embedded(
                TemplateNamespace::Hydrolysis,
                &embedded::HYDROLYSIS,
                relative,
                &ctx,
            );
            assert!(
                rendered.contains("app_environment("),
                "hydrolysis {relative} must take its environment from the generated `app_environment` binding"
            );
        }
        let preview_bindings = include_str!("../templates/preview_target.rs.tpl");
        assert!(
            preview_bindings.contains("waterui::configure_environment!")
                && preview_bindings.contains("::app(env)"),
            "hydrolysis preview bindings must build the preview environment \
             through `configure_environment!` and the application's `app(env)`"
        );

        for (namespace, embedded_dir, relative) in [
            (TemplateNamespace::Gtk4, &embedded::GTK4, "src/main.rs.tpl"),
            (TemplateNamespace::Tui, &embedded::TUI, "src/main.rs.tpl"),
        ] {
            let rendered = render_embedded(namespace, embedded_dir, relative, &ctx);
            assert!(
                rendered.contains("configure_environment!"),
                "{relative} must create its environment through `configure_environment!`"
            );
        }

        // A generated crate's `CARGO_MANIFEST_DIR` has no `i18n/`, so each one
        // that creates an environment exports `WATERUI_I18N_DIR` from its build
        // script — `catalog!` then embeds the application's translations.
        for (namespace, embedded_dir) in [
            (TemplateNamespace::Hydrolysis, &embedded::HYDROLYSIS),
            (
                TemplateNamespace::AppleCompanion,
                &embedded::APPLE_COMPANION,
            ),
            (TemplateNamespace::Gtk4, &embedded::GTK4),
            (TemplateNamespace::Tui, &embedded::TUI),
        ] {
            let rendered = render_embedded(namespace, embedded_dir, "build.rs.tpl", &ctx);
            assert!(
                rendered.contains("cargo:rustc-env=WATERUI_I18N_DIR="),
                "generated build.rs must export WATERUI_I18N_DIR for `catalog!`"
            );
            assert!(
                rendered.contains(".join(\"../..\")") && rendered.contains(".join(\"i18n\")"),
                "generated build.rs must resolve i18n/ relative to the project root: {rendered}"
            );
            assert!(
                rendered.contains("cargo:rerun-if-changed={}"),
                "generated build.rs must watch i18n/ so locale changes rebuild the crate"
            );
        }

        // gtk4's entry point calls `waterui::configure_environment!`, so its
        // manifest must depend on the facade.
        let gtk4_manifest = gtk4::rendered_outputs(&ctx, "test-gtk4")
            .expect("gtk4 manifest should render")
            .into_iter()
            .find(|(path, _)| path == std::path::Path::new("Cargo.toml"))
            .map(|(_, content)| String::from_utf8(content).expect("manifest is utf-8"))
            .expect("gtk4 rendered outputs must include Cargo.toml");
        let gtk4_manifest = gtk4_manifest
            .parse::<toml::Table>()
            .expect("gtk4 Cargo.toml should parse");
        assert!(
            gtk4_manifest["dependencies"].get("waterui").is_some(),
            "gtk4 manifest must depend on waterui for `configure_environment!`"
        );
    }

    #[test]
    fn hydrolysis_android_hwui_session_factory_reaches_both_hosts() {
        use crate::hydrolysis::android::HydrolysisAndroidPainter;

        for painter in [
            HydrolysisAndroidPainter::Gpu,
            HydrolysisAndroidPainter::Cpu,
            HydrolysisAndroidPainter::Hwui,
        ] {
            let app = HydrolysisAndroidTemplateEntry {
                native_library_name: "waterui_test_hydrolysis".to_owned(),
                host_project_dir: "../android-host/rev/android".to_owned(),
                project_root: "..".to_owned(),
                painter_dependency: painter.gradle_dependency(),
                painter_module: painter.host_module().to_owned(),
                min_api_level: 33,
                painter_band_import: painter.band_import(),
                painter_band_class: painter.band_class(),
                painter_region_band_import: painter.region_band_import(),
                painter_region_band_class: painter.region_band_class(),
            };
            let standalone = project_ctx().with_hydrolysis_android(app.clone());
            let embedded_context = project_ctx().with_hydrolysis_android_embedded(
                HydrolysisAndroidEmbeddedTemplateEntry {
                    app,
                    host_version: "test".to_owned(),
                    host_modules: vec!["host".to_owned(), painter.host_module().to_owned()],
                    compile_sdk: 37,
                },
            );
            let activity = render_embedded(
                TemplateNamespace::HydrolysisAndroid,
                &embedded::HYDROLYSIS_ANDROID,
                "app/src/main/java/MainActivity.kt.tpl",
                &standalone,
            );
            let waterui = render_embedded(
                TemplateNamespace::HydrolysisAndroidEmbedded,
                &embedded::HYDROLYSIS_ANDROID_EMBEDDED,
                "waterui/src/main/java/WaterUi.kt.tpl",
                &embedded_context,
            );
            let is_hwui = painter == HydrolysisAndroidPainter::Hwui;
            for (label, rendered) in [("MainActivity", &activity), ("WaterUi", &waterui)] {
                assert_eq!(
                    is_hwui,
                    rendered.contains("import dev.waterui.hydrolysis.hwui.HwuiPainter"),
                    "{painter} {label} HwuiPainter import: {rendered}"
                );
            }
            // `SessionPainter` names the standalone override's return type;
            // the embedded path passes `{ HwuiPainter() }` without it.
            assert_eq!(
                is_hwui,
                activity.contains("SessionPainter"),
                "{painter} standalone SessionPainter surface: {activity}"
            );
            assert_eq!(
                is_hwui,
                activity.contains("override fun createPainter(): SessionPainter = HwuiPainter()"),
                "{painter} standalone factory: {activity}"
            );
            assert_eq!(
                is_hwui,
                waterui.contains("createPainter = { HwuiPainter() },"),
                "{painter} embedded factory: {waterui}"
            );
            assert_eq!(
                painter == HydrolysisAndroidPainter::Gpu,
                activity.contains("import dev.waterui.hydrolysis.gpu.HydrolysisGpuBand"),
                "{painter} standalone band import: {activity}"
            );
            assert_eq!(
                painter == HydrolysisAndroidPainter::Cpu,
                activity.contains("import dev.waterui.hydrolysis.cpu.HydrolysisCpuBand"),
                "{painter} standalone cpu band import: {activity}"
            );
        }
    }

    #[test]
    fn local_checkout_patches_are_rebased_onto_the_waterui_path() {
        let tempdir = tempdir().expect("temporary checkout dir");
        let checkout = tempdir.path().join("waterui");
        std::fs::create_dir_all(&checkout).expect("checkout dir");
        std::fs::write(
            checkout.join("Cargo.toml"),
            include_str!("../../tests/fixtures/local_checkout_patches.toml"),
        )
        .expect("checkout manifest");
        let project_root = tempdir.path().join("app");
        std::fs::create_dir_all(&project_root).expect("project dir");

        let members = crate::framework::checkout_member_packages(&project_root.join("../waterui"))
            .expect("checkout members");
        let patches = super::local_framework_patches(
            &project_root,
            std::path::Path::new("../waterui"),
            &members,
        )
        .expect("patches from the checkout");
        let crates_io = &patches["crates-io"];
        let cargo_toml::Dependency::Detailed(core) = &crates_io["waterui-core"] else {
            panic!("a path patch stays a detailed dependency");
        };
        assert_eq!(core.path.as_deref(), Some("../waterui/core"));
        let cargo_toml::Dependency::Detailed(vello) = &crates_io["vello"] else {
            panic!("a git patch stays a detailed dependency");
        };
        assert_eq!(
            vello.git.as_deref(),
            Some("https://github.com/testerliu/vello")
        );
        assert!(vello.path.is_none());

        // The path-patched names are mirrored onto the framework's repository
        // source so extracted crates' git-source dependencies resolve to the
        // same checkout; the fork's git pin is not mirrored.
        let repository = &patches["https://github.com/water-rs/waterui"];
        let cargo_toml::Dependency::Detailed(core) = &repository["waterui-core"] else {
            panic!("a repository-source patch stays a detailed dependency");
        };
        assert_eq!(core.path.as_deref(), Some("../waterui/core"));
        assert!(!repository.contains_key("vello"));
    }

    #[test]
    fn native_backend_manifest_carries_the_checkout_patch_tables() {
        let tempdir = tempdir().expect("temporary checkout dir");
        let checkout = tempdir.path().join("waterui");
        std::fs::create_dir_all(&checkout).expect("checkout dir");
        std::fs::write(
            checkout.join("Cargo.toml"),
            include_str!("../../tests/fixtures/local_checkout_patches.toml"),
        )
        .expect("checkout manifest");

        let ctx = ctx(
            Some(checkout.clone()),
            None,
            Some(tempdir.path().join("app")),
        );
        let manifest = super::render_native_backend_bin_cargo_toml(&ctx, "waterui-test-gtk4", &[])
            .expect("generated manifest renders");

        let core_path = checkout.join("core");
        let manifest: toml::Value = toml::from_str(&manifest).expect("generated manifest parses");
        let patched_path = |source: &str| {
            manifest["patch"][source]["waterui-core"]["path"]
                .as_str()
                .map_or_else(
                    || panic!("no waterui-core path patch under [patch.{source:?}]:\n{manifest}"),
                    std::path::PathBuf::from,
                )
        };
        assert_eq!(patched_path("crates-io"), core_path);
        assert_eq!(
            patched_path("https://github.com/water-rs/waterui"),
            core_path
        );
    }

    #[test]
    fn relative_waterui_path_produces_clean_relative_backend_path() {
        let root = tempdir().expect("tempdir");
        let waterui_root = root.path().join("waterui");
        let backend_dir = waterui_root.join("backends/apple");
        std::fs::create_dir_all(&backend_dir).expect("backend dir");
        std::fs::write(
            backend_dir.join("Cargo.toml"),
            "[package]\nname = \"waterui-apple\"\n",
        )
        .expect("backend Cargo.toml");
        let project_root = root.path().join("proj");
        std::fs::create_dir_all(&project_root).expect("project root");

        let ctx = ctx(
            Some(PathBuf::from("../waterui")),
            Some(project_root.join("managed_backends/apple")),
            Some(project_root.clone()),
        );

        let path = ctx
            .compute_member_backend_path(crate::framework::APPLE_BACKEND)
            .expect("expected relative backend path");
        let expected =
            pathdiff::diff_paths(&backend_dir, project_root.join("managed_backends/apple"))
                .expect("backend diff path");

        assert_eq!(path, normalize_path_for_config(&expected));
        assert!(!path.contains("//"));
    }

    #[test]
    fn absolute_waterui_path_backends_apple_is_used_directly() {
        let waterui_root = tempdir().expect("waterui root");
        let backend_dir = waterui_root.path().join("backends/apple");
        std::fs::create_dir_all(&backend_dir).expect("backend dir");
        std::fs::write(
            backend_dir.join("Cargo.toml"),
            "[package]\nname = \"waterui-apple\"\n",
        )
        .expect("backend Cargo.toml");

        let ctx = ctx(
            Some(waterui_root.path().to_path_buf()),
            Some(PathBuf::from("apple")),
            None,
        );
        let path = ctx
            .compute_member_backend_path(crate::framework::APPLE_BACKEND)
            .expect("expected backend path");

        assert_eq!(path, normalize_path_for_config(&backend_dir));
    }

    #[test]
    fn waterui_path_backends_apple_is_used() {
        let waterui_root = tempdir().expect("tempdir");
        let backend_dir = waterui_root.path().join("backends/apple");
        std::fs::create_dir_all(&backend_dir).expect("backend dir");
        std::fs::write(
            backend_dir.join("Cargo.toml"),
            "[package]\nname = \"waterui-apple\"\nversion = \"0.1.0\"\n",
        )
        .expect("backend Cargo.toml");
        let project_root = tempdir().expect("tempdir");

        let ctx = ctx(
            Some(waterui_root.path().to_path_buf()),
            Some(project_root.path().join("managed_backends/apple")),
            Some(project_root.path().to_path_buf()),
        );

        let path = ctx
            .compute_member_backend_path(crate::framework::APPLE_BACKEND)
            .expect("waterui_path/backends/apple must resolve");
        assert!(
            path.ends_with("backends/apple"),
            "expected the staged backend path, got {path}"
        );
    }

    /// A `waterui_path` checkout with no `backends/apple` crate cannot supply
    /// `waterui-apple`: the dependency errors naming the checkout rather than
    /// silently retargeting a remote source (water-rs/cli#278).
    #[test]
    fn missing_local_apple_backend_is_an_error() {
        let waterui_root = tempdir().expect("tempdir");
        std::fs::create_dir_all(waterui_root.path().join("backends")).expect("backends dir");

        let ctx = ctx(
            Some(waterui_root.path().to_path_buf()),
            Some(PathBuf::from("managed_backends/apple")),
            None,
        );

        assert!(
            ctx.compute_member_backend_path(crate::framework::APPLE_BACKEND)
                .is_none()
        );
        let error = ctx.waterui_apple_dependency().err().unwrap().to_string();
        assert!(error.contains("backends/apple"), "{error}");
    }

    /// Absent canonical slots select the remote channel; a slot that is
    /// present but malformed — a directory without its required manifest,
    /// a non-directory entry, or a dangling symlink — is a resolution
    /// error naming the slot, never a silent remote fallback (water-rs/cli#276).
    #[test]
    fn malformed_local_backend_sources_fail_at_resolution() {
        let root = tempdir().expect("waterui root");

        let sources = smol::block_on(local_backend_sources(root.path(), Vec::new()))
            .expect("absent slots resolve to the remote source");
        assert!(sources.apple().is_none());

        let apple = root.path().join("backends/apple");
        std::fs::create_dir_all(&apple).expect("empty apple slot");
        let error = smol::block_on(local_backend_sources(root.path(), Vec::new()))
            .expect_err("a slot without its manifest is malformed");
        assert!(error.to_string().contains("backends/apple"), "{error}");

        std::fs::remove_dir(&apple).expect("remove empty slot");
        std::fs::write(&apple, "not a directory\n").expect("file at slot path");
        let error = smol::block_on(local_backend_sources(root.path(), Vec::new()))
            .expect_err("a non-directory slot is malformed");
        assert!(error.to_string().contains("backends/apple"), "{error}");

        #[cfg(unix)]
        {
            std::fs::remove_file(&apple).expect("remove file slot");
            std::os::unix::fs::symlink(root.path().join("gone"), &apple).expect("dangling link");
            let error = smol::block_on(local_backend_sources(root.path(), Vec::new()))
                .expect_err("a dangling symlink is malformed");
            assert!(error.to_string().contains("backends/apple"), "{error}");
        }
    }

    #[test]
    fn waterui_apple_dependency_prefers_a_local_checkout() {
        let waterui_root = tempdir().expect("waterui root");
        let backend_dir = waterui_root.path().join("backends/apple");
        std::fs::create_dir_all(&backend_dir).expect("backend dir");
        std::fs::write(
            backend_dir.join("Cargo.toml"),
            "[package]\nname = \"waterui-apple\"\n",
        )
        .expect("backend Cargo.toml");
        let ctx = ctx(
            Some(waterui_root.path().to_path_buf()),
            Some(PathBuf::from("managed_backends/apple")),
            None,
        );

        let detail = ctx.waterui_apple_dependency().unwrap();
        assert_eq!(
            detail.path.as_deref(),
            Some(normalize_path_for_config(&backend_dir).as_str())
        );
        assert!(detail.git.is_none() && detail.rev.is_none() && detail.tag.is_none());
    }

    #[test]
    fn absolute_backend_project_path_uses_real_project_root() {
        let project_root = if cfg!(windows) {
            PathBuf::from(r"C:\Users\tester\demo")
        } else {
            PathBuf::from("/Users/tester/demo")
        };
        let backend_project_path = if cfg!(windows) {
            PathBuf::from(
                r"C:\Users\tester\.water\build_cache\drive-C\Users\tester\demo\managed_backends\apple",
            )
        } else {
            PathBuf::from(
                "/Users/tester/.water/build_cache/Users/tester/demo/managed_backends/apple",
            )
        };

        let waterui_root = tempdir().expect("waterui root");
        let backend_dir = waterui_root.path().join("backends/apple");
        std::fs::create_dir_all(&backend_dir).expect("backend dir");
        std::fs::write(
            backend_dir.join("Cargo.toml"),
            "[package]\nname = \"waterui-apple\"\n",
        )
        .expect("backend Cargo.toml");
        let ctx = ctx(
            Some(waterui_root.path().to_path_buf()),
            Some(backend_project_path.clone()),
            Some(project_root.clone()),
        );

        let path = ctx
            .compute_member_backend_path(crate::framework::APPLE_BACKEND)
            .expect("expected backend path");
        assert_eq!(path, normalize_path_for_config(&backend_dir));

        let expected_project_root =
            pathdiff::diff_paths(&project_root, &backend_project_path).expect("project root diff");
        assert_eq!(
            ctx.project_root_relative_path(),
            normalize_path_for_config(&expected_project_root)
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_backend_path_produces_clean_relative_paths() {
        let temp = tempdir().expect("tempdir");
        let real_base = dunce::canonicalize(temp.path()).expect("canonical tempdir");
        // Put the real root one level deeper than the symlink, mirroring
        // `/tmp` -> `/private/tmp` where uncanonicalized diffs escape above
        // the real root and descend into `/private/private/...`.
        let real_space = real_base.join("nested").join("real_space");
        let project_root = real_space.join("preview_app");
        let waterui_backend_dir = real_space.join("waterui").join("backends").join("apple");
        let real_home = real_space.join("home");
        std::fs::create_dir_all(&project_root).expect("project root");
        std::fs::create_dir_all(&waterui_backend_dir).expect("waterui backend dir");
        std::fs::write(
            waterui_backend_dir.join("Cargo.toml"),
            "[package]\nname = \"waterui-apple\"\n",
        )
        .expect("backend Cargo.toml");
        std::fs::create_dir_all(&real_home).expect("home dir");

        let symlink_space = real_base.join("link");
        std::os::unix::fs::symlink(&real_space, &symlink_space).expect("create symlink");

        // Backend directory crosses the symlink and its leaf directories do
        // not exist yet at scaffold time.
        let backend_project_path = symlink_space
            .join("home")
            .join(".water")
            .join("managed_backends")
            .join("android");
        assert!(!backend_project_path.exists());

        let ctx = ctx(
            Some(PathBuf::from("../waterui")),
            Some(backend_project_path.clone()),
            Some(project_root.clone()),
        );

        let project_rel = ctx.project_root_relative_path();
        assert_eq!(project_rel, "../../../../preview_app");
        assert!(!project_rel.contains("nested"));
        assert!(!project_rel.contains("real_space"));

        let backend_rel = ctx.backend_relative_path(Path::new("../waterui/backends/apple"));
        assert_eq!(backend_rel, "../../../../waterui/backends/apple");
        assert_eq!(
            ctx.compute_member_backend_path(crate::framework::APPLE_BACKEND),
            Some(backend_rel.clone())
        );

        // Once the scaffold creates the backend directory, Cargo resolves the
        // relative paths back to the exact canonical targets.
        std::fs::create_dir_all(&backend_project_path).expect("create backend dir");
        assert_eq!(
            dunce::canonicalize(backend_project_path.join(&project_rel))
                .expect("resolve project_root_relative_path"),
            project_root
        );
        assert_eq!(
            dunce::canonicalize(backend_project_path.join(&backend_rel))
                .expect("resolve backend_relative_path"),
            waterui_backend_dir
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_project_root_with_canonical_backend_path_produces_clean_relative_paths() {
        let temp = tempdir().expect("tempdir");
        let real_base = dunce::canonicalize(temp.path()).expect("canonical tempdir");
        let real_space = real_base.join("nested").join("real_space");
        let real_project_root = real_space.join("app");
        let waterui_backend_dir = real_space.join("waterui").join("backends").join("apple");
        std::fs::create_dir_all(&real_project_root).expect("project root");
        std::fs::create_dir_all(&waterui_backend_dir).expect("waterui backend dir");
        std::fs::write(
            waterui_backend_dir.join("Cargo.toml"),
            "[package]\nname = \"waterui-apple\"\n",
        )
        .expect("backend Cargo.toml");

        let symlink_space = real_base.join("link");
        std::os::unix::fs::symlink(&real_space, &symlink_space).expect("create symlink");

        let symlinked_project_root = symlink_space.join("app");
        let canonical_backend_project_path = real_space
            .join("cache")
            .join("managed_backends")
            .join("apple");
        assert!(!canonical_backend_project_path.exists());

        let ctx = ctx(
            Some(PathBuf::from("../waterui")),
            Some(canonical_backend_project_path.clone()),
            Some(symlinked_project_root),
        );

        let project_rel = ctx.project_root_relative_path();
        assert_eq!(project_rel, "../../../app");

        let backend_rel = ctx.backend_relative_path(Path::new("../waterui/backends/apple"));
        assert_eq!(backend_rel, "../../../waterui/backends/apple");

        std::fs::create_dir_all(&canonical_backend_project_path).expect("create backend dir");
        assert_eq!(
            dunce::canonicalize(canonical_backend_project_path.join(&project_rel))
                .expect("resolve project_root_relative_path"),
            real_project_root
        );
        assert_eq!(
            dunce::canonicalize(canonical_backend_project_path.join(&backend_rel))
                .expect("resolve backend_relative_path"),
            waterui_backend_dir
        );
    }

    /// The Apple backend is a framework workspace member: every channel
    /// resolves `waterui-apple` from the framework's own repository at the
    /// selected revision — dev names the ecosystem branch while the lock
    /// carries that revision, `stable` resolves the certified release's
    /// provenance — never a backend repository, tag or HEAD of its own.
    #[test]
    fn apple_dependency_pins_the_framework_source_on_every_channel() {
        let dependency = |framework: ResolvedFramework| {
            let mut context = project_ctx();
            context.framework = framework;
            context.waterui_apple_dependency().unwrap()
        };
        let repository = framework_repository();
        for (channel, framework) in [
            ("stable", stable_framework()),
            ("dev", dev_framework()),
            ("nightly", nightly_framework()),
        ] {
            let detail = dependency(framework);
            assert_eq!(detail.git.as_deref(), Some(repository), "{channel}");
            if channel == "dev" {
                assert_eq!(detail.branch.as_deref(), Some("main"), "{channel}");
                assert!(detail.rev.is_none(), "{channel}");
            } else {
                assert_eq!(
                    detail.rev.as_deref(),
                    Some('a'.to_string().repeat(40).as_str()),
                    "{channel}"
                );
                assert!(detail.branch.is_none(), "{channel}");
            }
            assert!(detail.tag.is_none() && detail.path.is_none(), "{channel}");
        }
    }

    /// A framework revision from before the backend's return declares no
    /// `apple-backend-path`: the dependency fails clearly rather than falling
    /// back to a repository or pin the framework does not declare.
    #[test]
    fn a_framework_without_apple_backend_path_is_an_error() {
        let mut context = project_ctx();
        let mut persisted: toml::Value =
            toml::from_str(&toml::to_string(&context.framework).unwrap()).unwrap();
        persisted["metadata"]
            .as_table_mut()
            .unwrap()
            .remove("apple-backend-path");
        context.framework = persisted.try_into().unwrap();
        let error = context
            .waterui_apple_dependency()
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("apple-backend-path"), "{error}");
    }

    /// A local checkout declares `apple-backend-path` but has no crate there:
    /// the staged source is missing, and no remote source substitutes for it.
    #[test]
    fn declared_local_apple_backend_missing_its_crate_is_an_error() -> std::io::Result<()> {
        let directory = tempdir().unwrap();
        let root = directory.path().join("waterui");
        write_local_checkout(&root)?;
        let mut context = ctx(
            Some(root.clone()),
            Some(PathBuf::from("managed_backends/apple")),
            None,
        );
        context.framework = smol::block_on(ResolvedFramework::for_local_checkout(
            &crate::toolchain::Host::current(),
            &root,
        ))
        .unwrap();

        let error = context
            .waterui_apple_dependency()
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("backends/apple"), "{error}");
        Ok(())
    }

    /// The scaffolded `gradle-wrapper.properties` renders the framework's
    /// declared `android-gradle-version` — never a template literal — so a
    /// generated project's `./gradlew` downloads the release the in-tree
    /// Hydrolysis host and bench wrappers pin (#2276).
    #[test]
    fn android_shared_wrapper_renders_the_declared_gradle_version() {
        let mut ctx = project_ctx();
        // A sentinel version proves the scaffold renders the resolved
        // framework's `android-gradle-version`, not a template literal.
        let mut persisted: toml::Value =
            toml::from_str(&toml::to_string(&ctx.framework).unwrap()).unwrap();
        persisted["metadata"]["android-gradle-version"] = toml::Value::String("8.8.8".to_owned());
        ctx.framework = persisted.try_into().unwrap();

        let template = embedded::ANDROID_SHARED
            .get_file("gradle/wrapper/gradle-wrapper.properties.tpl")
            .expect("android shared wrapper template must exist")
            .contents_utf8()
            .expect("wrapper template must be utf-8");

        let rendered = render_scaffold_template(
            TemplateNamespace::AndroidShared,
            std::path::Path::new("gradle/wrapper/gradle-wrapper.properties.tpl"),
            template,
            &ctx,
        )
        .expect("wrapper properties render");

        assert!(
            rendered.contains(
                "distributionUrl=https\\://services.gradle.org/distributions/gradle-8.8.8-bin.zip"
            ),
            "the scaffolded wrapper pins the declared Gradle release: {rendered}"
        );
    }

    #[test]
    fn kotlin_string_literal_escapes_quotes_backslashes_and_dollars() {
        // A `$` is a Kotlin string-template opening — `${...}` evaluates
        // arbitrary build-script code — so it must be escaped like `"` and `\`.
        let escaped = super::kotlin_string_literal("a\"b\\c${d}");
        assert_eq!(escaped, "a\\\"b\\\\c\\${d}");
        let config = crate::android::signing::AndroidSigningConfig::new(
            Some(
                crate::android::signing::AndroidKeystoreConfig::new(
                    "keys/$debug.jks",
                    "dbg${evil}",
                )
                .expect("a config without control characters"),
            ),
            Some(
                crate::android::signing::AndroidKeystoreConfig::new("keys/$store.jks", "up${evil}")
                    .expect("a config without control characters"),
            ),
        );
        let entry = super::AndroidSigningTemplateEntry::from(&config);
        let debug = entry.debug.expect("debug entry");
        assert_eq!(debug.keystore, "keys/\\$debug.jks");
        assert_eq!(debug.key_alias, "dbg\\${evil}");
        let release = entry.release.expect("release entry");
        assert_eq!(release.keystore, "keys/\\$store.jks");
        assert_eq!(release.key_alias, "up\\${evil}");
    }

    fn render_hydrolysis_android_build_gradle(
        android_signing: Option<super::AndroidSigningTemplateEntry>,
    ) -> String {
        let template = embedded::HYDROLYSIS_ANDROID
            .get_file("app/build.gradle.kts.tpl")
            .expect("hydrolysis android build.gradle template must exist")
            .contents_utf8()
            .expect("hydrolysis android build.gradle template must be utf-8");
        let mut ctx =
            project_ctx().with_hydrolysis_android(super::HydrolysisAndroidTemplateEntry {
                native_library_name: "waterui_test_hydrolysis".to_string(),
                host_project_dir: "../android-host/rev/android".to_string(),
                project_root: "..".to_string(),
                painter_dependency: "dev.waterui.hydrolysis:gpu".to_string(),
                painter_module: "gpu".to_string(),
                min_api_level: 33,
                painter_band_import: None,
                painter_band_class: None,
                painter_region_band_import: None,
                painter_region_band_class: None,
            });
        ctx.android_signing = android_signing;
        render_scaffold_template(
            TemplateNamespace::HydrolysisAndroid,
            std::path::Path::new("app/build.gradle.kts.tpl"),
            template,
            &ctx,
        )
        .expect("hydrolysis android build.gradle render")
    }

    #[test]
    fn hydrolysis_android_build_gradle_omits_signing_configs_when_unconfigured() {
        let none = render_hydrolysis_android_build_gradle(None);
        assert!(!none.contains("signingConfigs"), "{none}");
        assert!(!none.contains("signingConfig ="), "{none}");

        let empty =
            render_hydrolysis_android_build_gradle(Some(super::AndroidSigningTemplateEntry::from(
                &crate::android::signing::AndroidSigningConfig::default(),
            )));
        assert!(!empty.contains("signingConfigs"), "{empty}");
        assert!(!empty.contains("signingConfig ="), "{empty}");
    }

    #[test]
    fn hydrolysis_android_build_gradle_renders_debug_only_signing_config() {
        let debug_ks = crate::android::signing::AndroidKeystoreConfig::new(
            "debug.keystore",
            "androiddebugkey",
        )
        .expect("valid debug keystore config");
        let debug_only =
            render_hydrolysis_android_build_gradle(Some(super::AndroidSigningTemplateEntry::from(
                &crate::android::signing::AndroidSigningConfig::new(Some(debug_ks), None),
            )));
        assert!(debug_only.contains("signingConfigs {"), "{debug_only}");
        assert!(
            debug_only.contains(r#"getByName("debug") {"#),
            "{debug_only}"
        );
        assert!(!debug_only.contains(r#"create("debug")"#), "{debug_only}");
        assert!(!debug_only.contains(r#"create("release")"#), "{debug_only}");
        assert!(
            debug_only.contains(r#"storeFile = projectRoot.resolve("debug.keystore")"#),
            "{debug_only}"
        );
        assert!(
            debug_only.contains(r#"keyAlias = "androiddebugkey""#),
            "{debug_only}"
        );
        assert!(
            debug_only.contains(
                r#"storePassword = System.getenv("WATERUI_ANDROID_DEBUG_STORE_PASSWORD")"#
            ),
            "{debug_only}"
        );
        assert!(
            debug_only
                .contains(r#"keyPassword = System.getenv("WATERUI_ANDROID_DEBUG_KEY_PASSWORD")"#),
            "{debug_only}"
        );
        assert!(
            debug_only.contains(r#"signingConfig = signingConfigs.getByName("debug")"#),
            "{debug_only}"
        );
        assert!(
            !debug_only.contains(r#"signingConfig = signingConfigs.getByName("release")"#),
            "{debug_only}"
        );
        assert!(
            !debug_only.contains("WATERUI_ANDROID_UNSIGNED"),
            "{debug_only}"
        );
    }

    #[test]
    fn hydrolysis_android_build_gradle_renders_release_only_signing_config() {
        let release_ks =
            crate::android::signing::AndroidKeystoreConfig::new("release.jks", "upload")
                .expect("valid release keystore config");
        let release_only =
            render_hydrolysis_android_build_gradle(Some(super::AndroidSigningTemplateEntry::from(
                &crate::android::signing::AndroidSigningConfig::new(None, Some(release_ks)),
            )));
        assert!(release_only.contains("signingConfigs {"), "{release_only}");
        assert!(
            !release_only.contains(r#"getByName("debug") {"#),
            "{release_only}"
        );
        assert!(
            release_only.contains(r#"create("release") {"#),
            "{release_only}"
        );
        assert!(
            release_only.contains(r#"storeFile = projectRoot.resolve("release.jks")"#),
            "{release_only}"
        );
        assert!(
            release_only.contains(r#"keyAlias = "upload""#),
            "{release_only}"
        );
        assert!(
            release_only
                .contains(r#"storePassword = System.getenv("WATERUI_ANDROID_STORE_PASSWORD")"#),
            "{release_only}"
        );
        assert!(
            release_only.contains(r#"keyPassword = System.getenv("WATERUI_ANDROID_KEY_PASSWORD")"#),
            "{release_only}"
        );
        assert!(
            release_only.contains(r#"System.getenv("WATERUI_ANDROID_UNSIGNED") != "1""#),
            "{release_only}"
        );
        assert!(
            release_only.contains(r#"signingConfig = signingConfigs.getByName("release")"#),
            "{release_only}"
        );
        assert!(
            !release_only.contains(r#"signingConfig = signingConfigs.getByName("debug")"#),
            "{release_only}"
        );
    }

    #[test]
    fn hydrolysis_android_build_gradle_renders_both_debug_and_release_signing_configs() {
        let debug_ks = crate::android::signing::AndroidKeystoreConfig::new(
            "debug.keystore",
            "androiddebugkey",
        )
        .expect("valid debug keystore config");
        let release_ks =
            crate::android::signing::AndroidKeystoreConfig::new("release.jks", "upload")
                .expect("valid release keystore config");
        let both =
            render_hydrolysis_android_build_gradle(Some(super::AndroidSigningTemplateEntry::from(
                &crate::android::signing::AndroidSigningConfig::new(
                    Some(debug_ks),
                    Some(release_ks),
                ),
            )));
        assert!(both.contains("signingConfigs {"), "{both}");
        assert!(both.contains(r#"getByName("debug") {"#), "{both}");
        assert!(!both.contains(r#"create("debug")"#), "{both}");
        assert!(both.contains(r#"create("release") {"#), "{both}");
        assert!(
            both.contains(r#"storeFile = projectRoot.resolve("debug.keystore")"#),
            "{both}"
        );
        assert!(
            both.contains(r#"storeFile = projectRoot.resolve("release.jks")"#),
            "{both}"
        );
        assert!(
            both.contains(
                r#"storePassword = System.getenv("WATERUI_ANDROID_DEBUG_STORE_PASSWORD")"#
            ),
            "{both}"
        );
        assert!(
            both.contains(r#"storePassword = System.getenv("WATERUI_ANDROID_STORE_PASSWORD")"#),
            "{both}"
        );
        assert!(
            both.contains(r#"signingConfig = signingConfigs.getByName("debug")"#),
            "{both}"
        );
        assert!(
            both.contains(r#"signingConfig = signingConfigs.getByName("release")"#),
            "{both}"
        );
        assert!(
            both.contains(r#"System.getenv("WATERUI_ANDROID_UNSIGNED") != "1""#),
            "{both}"
        );
    }

    #[test]
    fn gtk4_scaffold_pins_the_declared_git_source() {
        // `waterui-gtk` is git-pinned in the workspace manifest — `stable`
        // withholds it, so the scaffold follows the dev ecosystem branch
        // whose lock carries the pin.
        let mut ctx = project_ctx();
        ctx.framework = dev_framework();
        let tempdir = tempdir().expect("temporary gtk scaffold dir");

        smol::block_on(crate::templates::gtk4::scaffold(
            tempdir.path(),
            &ctx,
            "waterui-test-gtk",
        ))
        .expect("gtk4 scaffold should succeed");

        let cargo_toml = std::fs::read_to_string(tempdir.path().join("Cargo.toml"))
            .expect("gtk4 Cargo.toml should be written");
        let manifest: toml::Value = toml::from_str(&cargo_toml).unwrap();
        let gtk = &manifest["dependencies"]["waterui-gtk"];
        assert_eq!(
            gtk["git"].as_str(),
            Some(ctx.framework.scaffold_value("waterui-gtk-git"))
        );
        assert_eq!(gtk["branch"].as_str(), Some("main"));
        assert!(gtk.get("rev").is_none());
        assert!(!cargo_toml.contains("webview-default"));
    }

    #[test]
    fn winui_scaffold_pins_the_backend_and_its_vendored_patch_to_one_source() {
        // `waterui-winui` is a git pin — `stable` withholds it —
        // so the scaffold follows the dev ecosystem branch whose lock
        // carries the pin.
        let mut ctx = project_ctx();
        ctx.framework = dev_framework();
        let manifest = crate::templates::winui::rendered_outputs(&ctx, "waterui-test-winui")
            .expect("winui outputs should render")
            .into_iter()
            .find_map(|(path, content)| {
                (path == std::path::Path::new("Cargo.toml"))
                    .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
            })
            .expect("winui Cargo.toml output should exist");
        let manifest: toml::Value = toml::from_str(&manifest).expect("winui manifest must parse");

        let framework = dev_framework();
        let backend = &manifest["dependencies"]["waterui-winui"];
        assert_eq!(
            backend["git"].as_str(),
            Some(framework.scaffold_value("waterui-winui-git")),
            "the backend pins the repository the framework declares"
        );
        assert_eq!(
            backend["branch"].as_str(),
            Some("main"),
            "the backend follows the ecosystem branch; the selection records the exact revision"
        );
        assert!(backend.get("rev").is_none());

        // The vendored `gpu-allocator` member narrows an upstream `windows`
        // range; it must resolve from the same commit `waterui-winui` does.
        let gpu_allocator = &manifest["patch"]["crates-io"]["gpu-allocator"];
        assert_eq!(gpu_allocator["git"].as_str(), backend["git"].as_str());
        assert_eq!(gpu_allocator["branch"].as_str(), backend["branch"].as_str());
        assert!(gpu_allocator.get("rev").is_none());

        // The generated crate is its own workspace root and carries the
        // Windows runtime build tools as build-dependencies.
        assert!(manifest["workspace"].is_table());
        assert_eq!(
            manifest["build-dependencies"]["windows-reactor-setup"].as_str(),
            Some("^0.100")
        );
        assert_eq!(
            manifest["build-dependencies"]["winresource"].as_str(),
            Some("^0.1")
        );
    }

    #[expect(
        clippy::too_many_lines,
        reason = "linear enumeration of per-OS engine asserts reads clearest as one list"
    )]
    #[test]
    fn generated_native_backends_only_bridge_the_platform_engine_when_no_engine_is_linked() {
        // No engine crate in the graph: the backend bridges what the platform
        // gives it. `waterui-gtk` is git-pinned — `stable` withholds it — so
        // the GTK scaffolds render against a `dev` resolution.
        let mut gtk_ctx = all_os_browser(project_ctx(), true, None);
        gtk_ctx.framework = dev_framework();
        let tempdir = tempdir().expect("temporary gtk webview scaffold dir");
        smol::block_on(crate::templates::gtk4::scaffold(
            tempdir.path(),
            &gtk_ctx,
            "waterui-test-gtk",
        ))
        .expect("gtk4 webview scaffold should succeed");
        let gtk_manifest = std::fs::read_to_string(tempdir.path().join("Cargo.toml"))
            .expect("gtk4 Cargo.toml should be written");
        assert!(gtk_manifest.contains("features = [\"webview-system\"]"));

        // An application that linked its own engine draws through that, so the
        // backend compiles no web engine at all.
        let mut gtk_wpe_ctx =
            all_os_browser(project_ctx(), true, Some(ResolvedWebViewBackend::Wpe));
        gtk_wpe_ctx.framework = dev_framework();
        let gtk_wpe_manifest =
            crate::templates::gtk4::rendered_outputs(&gtk_wpe_ctx, "waterui-test-gtk-wpe")
                .expect("GTK WPE outputs should render")
                .into_iter()
                .find_map(|(path, content)| {
                    (path == std::path::Path::new("Cargo.toml"))
                        .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
                })
                .expect("GTK WPE Cargo.toml output should exist");
        assert!(!gtk_wpe_manifest.contains("webview-system"));

        let hydrolysis_ctx = all_os_browser(project_ctx(), true, Some(ResolvedWebViewBackend::Cef));
        let cargo_toml = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &hydrolysis_ctx,
            "waterui-test-hydrolysis",
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("Cargo.toml"))
                .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
        })
        .expect("hydrolysis Cargo.toml output should exist");
        let manifest = cargo_toml
            .parse::<toml::Table>()
            .expect("hydrolysis Cargo.toml should parse");
        let native_dependencies = &manifest["target"]["cfg(all(not(target_arch = \"wasm32\"), not(target_os = \"android\")))"]
            ["dependencies"];
        // The generated crate must not carry `waterui-preview` — the
        // preview runtime module no longer uses the support-app crate.
        assert!(
            native_dependencies.get("waterui-preview").is_none(),
            "the generated crate must not depend on waterui-preview"
        );
        // `waterui-preview-protocol` is a top-level optional dependency:
        // the preview-mode build runs on Android too, so the dep cannot
        // live in the not-Android target table.
        assert_eq!(
            manifest["dependencies"]["waterui-preview-protocol"]["version"].as_str(),
            Some(pinned("waterui-preview-protocol-version").as_str()),
        );
        assert_eq!(
            manifest["dependencies"]["waterui-preview-protocol"]["optional"].as_bool(),
            Some(true),
        );
        for mode in [
            "waterui-preview-mode",
            "waterui-preview-test-mode",
            "waterui-mcp-mode",
        ] {
            let features = manifest["features"][mode]
                .as_array()
                .expect("mode feature should be an array")
                .iter()
                .map(|feature| feature.as_str().expect("feature should be a string"))
                .collect::<Vec<_>>();
            assert!(
                features.contains(&"dep:waterui-preview-protocol"),
                "{mode} must enable the optional protocol dep: {features:?}"
            );
        }
        let preview_mode = manifest["features"]["waterui-preview-mode"]
            .as_array()
            .expect("the preview mode feature should be an array");
        assert!(
            preview_mode
                .iter()
                .any(|feature| feature.as_str() == Some("hydrolysis/preview")),
            "the preview binary runs on `hydrolysis::preview`: {preview_mode:?}"
        );
        // Each of these is a separately versioned package. Borrowing a sibling's
        // pin reads fine while the numbers happen to coincide and emits an
        // unresolvable requirement the moment one of them bumps on its own.
        assert_eq!(
            native_dependencies["waterui-core"]["version"].as_str(),
            Some(pinned("waterui-core-version").as_str()),
        );
        assert_eq!(
            native_dependencies["hydrolysis-m3"]["version"].as_str(),
            Some(pinned("hydrolysis-m3-version").as_str()),
        );
        // The engine-dependent pieces never sit in the shared native table:
        // `webview-system` and `waterui-browser-cef` answer differently per
        // OS and live in the per-OS `cfg` sections.
        let shared_hydrolysis_features = native_dependencies["hydrolysis"]["features"]
            .as_array()
            .expect("hydrolysis declares features")
            .iter()
            .map(|feature| feature.as_str().expect("feature should be a string"))
            .collect::<Vec<_>>();
        assert_eq!(
            shared_hydrolysis_features,
            ["accessibility"],
            "the shared native table carries no engine-dependent feature"
        );
        // The generated crate depends on the engine the application chose —
        // under the OS section whose graph links it, never the shared one.
        assert_eq!(
            manifest["target"]["cfg(target_os = \"macos\")"]["dependencies"]["waterui-browser-cef"]
                ["version"]
                .as_str(),
            Some(pinned("waterui-browser-cef-version").as_str()),
        );
        assert_eq!(manifest["package"]["autobins"].as_bool(), Some(false));
        let bins = manifest["bin"]
            .as_array()
            .expect("CEF Hydrolysis manifest should declare binaries");
        assert!(bins.iter().any(|bin| {
            bin["name"].as_str() == Some("waterui-test-hydrolysis-cef-helper")
                && bin["path"].as_str() == Some("src/bin/waterui-cef-helper.rs")
        }));
    }

    /// The native table's serving set spans three OSes whose graph answers
    /// legitimately differ — `waterui-browser-wpe` enters on Linux — so the
    /// manifest writes one `cfg` section per OS, each carrying that OS's
    /// own answers: Linux's `wpe` engine suppresses the `webview-system`
    /// bridge that macOS and Windows still bridge, and only macOS's `cef`
    /// engine pulls `waterui-browser-cef`.
    #[test]
    fn the_hydrolysis_manifest_splits_engine_dependent_pieces_per_os() {
        let ctx = project_ctx().with_browser(BrowserTemplateContext::desktop(
            super::BrowserAnswers {
                webview_enabled: true,
                engine: Some(ResolvedWebViewBackend::Cef),
                video_gpu: false,
                map_gpu: false,
            },
            super::BrowserAnswers {
                webview_enabled: true,
                engine: Some(ResolvedWebViewBackend::Wpe),
                video_gpu: false,
                map_gpu: false,
            },
            super::BrowserAnswers {
                webview_enabled: true,
                engine: None,
                video_gpu: false,
                map_gpu: false,
            },
            super::BrowserAnswers::default(),
        ));
        let cargo_toml = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &ctx,
            "waterui-test-hydrolysis",
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("Cargo.toml"))
                .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
        })
        .expect("hydrolysis Cargo.toml output should exist");
        let manifest = cargo_toml
            .parse::<toml::Table>()
            .expect("hydrolysis Cargo.toml should parse");
        let target = &manifest["target"];

        let features_of = |cfg: &str| -> Vec<String> {
            target
                .get(cfg)
                .and_then(|section| section.get("dependencies"))
                .and_then(|deps| deps.get("hydrolysis"))
                .and_then(|dep| dep.get("features"))
                .and_then(toml::Value::as_array)
                .map_or_default(|features| {
                    features
                        .iter()
                        .filter_map(|feature| feature.as_str().map(str::to_string))
                        .collect()
                })
        };
        // Shared native table (desktop + iOS): `accessibility` only — the
        // engine pieces live in per-OS tables and the platform host follows
        // the target cfg.
        assert_eq!(
            features_of("cfg(all(not(target_arch = \"wasm32\"), not(target_os = \"android\")))"),
            ["accessibility"],
        );
        assert!(
            target.get("cfg(target_os = \"ios\")").is_none(),
            "iOS shares the native target table with desktop"
        );
        // macOS answers CEF: Hydrolysis selects `webview-cef`, and the helper's
        // crate rides the macOS section with `cef-runtime`.
        assert_eq!(features_of("cfg(target_os = \"macos\")"), ["webview-cef"],);
        let macos_cef = target["cfg(target_os = \"macos\")"]
            .get("dependencies")
            .and_then(|deps| deps.get("waterui-browser-cef"))
            .expect("the macOS section carries the CEF engine crate");
        assert_eq!(macos_cef["default-features"].as_bool(), Some(false));
        assert_eq!(
            macos_cef["features"]
                .as_array()
                .expect("CEF features should be an array")
                .iter()
                .filter_map(toml::Value::as_str)
                .collect::<Vec<_>>(),
            ["cef-runtime"],
        );
        // Linux answers `wpe`: Hydrolysis selects `webview-wpe`.
        assert_eq!(features_of("cfg(target_os = \"linux\")"), ["webview-wpe"]);
        // Windows answers no engine: the system bridge renders.
        assert_eq!(features_of("cfg(windows)"), ["webview-system"],);
        // The subprocess helper bin is declared once for the manifest, and
        // its source gates the Chromium dispatch on the macOS section that
        // provides the crate.
        let helper = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &ctx,
            "waterui-test-hydrolysis",
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("src/bin/waterui-cef-helper.rs"))
                .then(|| String::from_utf8(content).expect("helper source must be UTF-8"))
        })
        .expect("the helper source renders");
        assert!(
            helper.contains("any(target_os = \"macos\")"),
            "the helper compiles its dispatch where the CEF dep exists: {helper}"
        );
    }

    #[test]
    fn the_hydrolysis_manifest_gates_optional_glass_theme_feature() {
        use std::path::Path;

        use tempfile::tempdir;
        use toml::{Table, Value};

        use crate::templates::hydrolysis::rendered_outputs_with_painters;

        let base_ctx = project_ctx();
        let without_glass = rendered_outputs_with_painters(&base_ctx, "waterui-test-hydrolysis")
            .expect("hydrolysis outputs render without glass");
        let base_cargo = without_glass
            .into_iter()
            .find_map(|(path, content)| {
                (path == Path::new("Cargo.toml"))
                    .then(|| String::from_utf8(content).expect("Cargo.toml UTF-8"))
            })
            .expect("Cargo.toml exists");
        let base_manifest = base_cargo.parse::<Table>().expect("manifest parses");
        assert!(
            base_manifest["features"]
                .get("waterui-preview-glass")
                .is_none(),
            "older frameworks without hydrolysis-glass must omit waterui-preview-glass"
        );

        let temp = tempdir().expect("tempdir");
        let glass_crate = write_local_glass_crate(&temp);
        let glass_ctx = base_ctx.with_project_root_path(glass_crate);
        let with_glass = rendered_outputs_with_painters(&glass_ctx, "waterui-test-hydrolysis")
            .expect("hydrolysis outputs render with local glass");
        let glass_cargo = with_glass
            .iter()
            .find_map(|(path, content)| {
                (path == Path::new("Cargo.toml"))
                    .then(|| String::from_utf8(content.clone()).expect("Cargo.toml UTF-8"))
            })
            .expect("Cargo.toml exists");
        let glass_manifest = glass_cargo.parse::<Table>().expect("manifest parses");
        let feature_list = glass_manifest["features"]["waterui-preview-glass"]
            .as_array()
            .expect("waterui-preview-glass feature must be declared");
        assert_eq!(
            feature_list
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>(),
            ["dep:hydrolysis-glass"]
        );
        let native_glass = &glass_manifest["target"]["cfg(all(not(target_arch = \"wasm32\"), not(target_os = \"android\")))"]
            ["dependencies"]["hydrolysis-glass"];
        assert_eq!(native_glass["optional"].as_bool(), Some(true));
        assert_eq!(native_glass["default-features"].as_bool(), Some(false));
        assert!(native_glass["path"].as_str().is_some());

        let preview_runtime = with_glass
            .iter()
            .find_map(|(path, content)| {
                (path == Path::new("src/preview_runtime.rs"))
                    .then(|| String::from_utf8(content.clone()).expect("preview_runtime UTF-8"))
            })
            .expect("preview_runtime.rs exists");
        assert!(preview_runtime.contains("config.color_scheme()"));
        assert!(preview_runtime.contains("hydrolysis::preview::run("));
        assert!(preview_runtime.contains("&config,"));

        let preview_test_runtime = with_glass
            .iter()
            .find_map(|(path, content)| {
                (path == Path::new("src/preview_test_runtime.rs")).then(|| {
                    String::from_utf8(content.clone()).expect("preview_test_runtime UTF-8")
                })
            })
            .expect("preview_test_runtime.rs exists");
        assert!(preview_test_runtime.contains("hydrolysis::preview::run_session("));
        assert!(preview_test_runtime.contains("waterui_testing::preview::drive_semantic("));
    }

    #[test]
    fn hydrolysis_glass_theme_requires_the_scaffold_package() {
        let mut glass_ctx = project_ctx();
        glass_ctx.hydrolysis_theme = crate::backend::HydrolysisTheme::Glass;
        let error = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &glass_ctx,
            "waterui-test-hydrolysis-glass-missing",
        )
        .expect_err("a glass theme without the scaffold package must fail before compilation");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(
            error.to_string().contains("hydrolysis-glass"),
            "the error names the missing package: {error}"
        );
    }

    #[test]
    fn hydrolysis_glass_theme_rewrites_entrypoints_and_links_the_theme() {
        let temp = tempdir().expect("tempdir");
        let glass_crate = write_local_glass_crate(&temp);
        let mut glass_ctx = project_ctx().with_project_root_path(glass_crate);
        glass_ctx.hydrolysis_theme = crate::backend::HydrolysisTheme::Glass;
        let outputs = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &glass_ctx,
            "waterui-test-hydrolysis-glass",
        )
        .expect("hydrolysis outputs render with the glass theme");

        for relative in ["src/main.rs", "src/lib.rs", "src/mcp_runtime.rs"] {
            let source = outputs
                .iter()
                .find_map(|(path, content)| {
                    (path == Path::new(relative))
                        .then(|| String::from_utf8(content.clone()).expect("UTF-8 source"))
                })
                .unwrap_or_else(|| panic!("hydrolysis {relative} output should exist"));
            syn::parse_file(&source).unwrap_or_else(|error| {
                panic!("generated {relative} must parse: {error}\n{source}")
            });
            assert!(
                source.contains("hydrolysis_glass::Glass::from_environment("),
                "generated {relative} constructs the glass theme before moving env:\n{source}"
            );
            assert!(
                !source.contains("hydrolysis_m3::Material3::defaults()"),
                "generated {relative} must not keep the Material 3 style:\n{source}"
            );
        }

        let cargo_toml = outputs
            .iter()
            .find_map(|(path, content)| {
                (path == Path::new("Cargo.toml"))
                    .then(|| String::from_utf8(content.clone()).expect("Cargo.toml UTF-8"))
            })
            .expect("Cargo.toml exists");
        let manifest = cargo_toml.parse::<toml::Table>().expect("manifest parses");
        let native_glass = &manifest["target"]["cfg(all(not(target_arch = \"wasm32\"), not(target_os = \"android\")))"]
            ["dependencies"]["hydrolysis-glass"];
        assert!(
            native_glass.get("optional").is_none(),
            "a selected theme links unconditionally; optional preview linkage is only for Material 3 projects: {native_glass}"
        );
        let preview_feature = manifest["features"]["waterui-preview-glass"]
            .as_array()
            .expect("waterui-preview-glass feature must remain declared for preview builds");
        assert!(
            preview_feature.is_empty(),
            "the preview feature needs no dep edge once the application theme links glass: {preview_feature:?}"
        );
    }

    /// The wasm32 table bridges the browser's `<video>` element and the
    /// `<iframe>` web view exactly when the application uses them: an
    /// application without them compiles neither bridge (principle 5).
    #[test]
    fn hydrolysis_wasm_table_bridges_only_what_the_app_uses() {
        let wasm_features = |web: super::WebAnswers| -> Vec<String> {
            let ctx = all_os_browser(project_ctx(), false, None).with_web(web);
            let cargo_toml = crate::templates::hydrolysis::rendered_outputs_with_painters(
                &ctx,
                "waterui-test-hydrolysis",
            )
            .expect("hydrolysis outputs should render")
            .into_iter()
            .find_map(|(path, content)| {
                (path == std::path::Path::new("Cargo.toml"))
                    .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
            })
            .expect("hydrolysis Cargo.toml output should exist");
            let manifest = cargo_toml
                .parse::<toml::Table>()
                .expect("hydrolysis Cargo.toml should parse");
            manifest["target"]["cfg(target_arch = \"wasm32\")"]["dependencies"]["hydrolysis"]
                ["features"]
                .as_array()
                .expect("the wasm32 hydrolysis dependency lists its features")
                .iter()
                .filter_map(|feature| feature.as_str().map(str::to_string))
                .collect()
        };
        assert_eq!(
            wasm_features(super::WebAnswers {
                video: false,
                webview: false,
                map_gpu: false,
            }),
            ["web"]
        );
        assert_eq!(
            wasm_features(super::WebAnswers {
                video: true,
                webview: false,
                map_gpu: false,
            }),
            ["web", "video"]
        );
        assert_eq!(
            wasm_features(super::WebAnswers {
                video: true,
                webview: true,
                map_gpu: false,
            }),
            ["web", "video", "webview-system"]
        );
        assert_eq!(
            wasm_features(super::WebAnswers {
                video: false,
                webview: false,
                map_gpu: true,
            }),
            ["web", "map-gpu"]
        );
    }

    /// The iOS target table enables `video-gpu` and `map-gpu` strictly when
    /// the application's iOS graph selects them, and omits the table entirely
    /// when neither is enabled so unused capabilities stay tree-shaken.
    #[test]
    fn hydrolysis_ios_table_enables_gpu_capabilities_only_when_used() {
        let render_manifest = |ios: super::IosAnswers| -> toml::Table {
            let ctx = all_os_browser(project_ctx(), false, None).with_ios(ios);
            let cargo_toml = crate::templates::hydrolysis::rendered_outputs_with_painters(
                &ctx,
                "waterui-test-hydrolysis",
            )
            .expect("hydrolysis outputs should render")
            .into_iter()
            .find_map(|(path, content)| {
                (path == std::path::Path::new("Cargo.toml"))
                    .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
            })
            .expect("hydrolysis Cargo.toml output should exist");
            cargo_toml
                .parse::<toml::Table>()
                .expect("hydrolysis Cargo.toml should parse")
        };

        let empty_manifest = render_manifest(super::IosAnswers {
            video_gpu: false,
            map_gpu: false,
        });
        assert!(
            empty_manifest["target"]
                .get("cfg(target_os = \"ios\")")
                .is_none(),
            "iOS must omit cfg(target_os = \"ios\") when neither video-gpu nor map-gpu is used"
        );

        for (video_gpu, map_gpu, expected) in [
            (true, false, vec!["video-gpu"]),
            (false, true, vec!["map-gpu"]),
            (true, true, vec!["video-gpu", "map-gpu"]),
        ] {
            let manifest = render_manifest(super::IosAnswers { video_gpu, map_gpu });
            let ios_dep =
                &manifest["target"]["cfg(target_os = \"ios\")"]["dependencies"]["hydrolysis"];
            assert_eq!(ios_dep["default-features"].as_bool(), Some(false));
            let features = ios_dep["features"]
                .as_array()
                .expect("the iOS hydrolysis dependency lists its features")
                .iter()
                .filter_map(|feature| feature.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                features, expected,
                "video_gpu={video_gpu} map_gpu={map_gpu}"
            );
        }
    }

    /// The generated wasm32 dependencies keep default features disabled on
    /// `hydrolysis` and `hydrolysis-m3` so unused controls are never pulled in
    /// unconditionally, while the launcher `[features]` table exposes `gpu` so
    /// web packaging can enable the browser painter alongside graph-derived
    /// control features.
    #[test]
    fn hydrolysis_wasm_table_keeps_controls_pruned_and_declares_gpu_painter() {
        let ctx = all_os_browser(project_ctx(), false, None).with_web(super::WebAnswers::default());
        let cargo_toml = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &ctx,
            "waterui-test-hydrolysis",
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("Cargo.toml"))
                .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
        })
        .expect("hydrolysis Cargo.toml output should exist");
        let manifest = cargo_toml
            .parse::<toml::Table>()
            .expect("hydrolysis Cargo.toml should parse");
        let wasm_deps = &manifest["target"]["cfg(target_arch = \"wasm32\")"]["dependencies"];
        assert_eq!(
            wasm_deps["hydrolysis"]["default-features"].as_bool(),
            Some(false)
        );
        assert_eq!(
            wasm_deps["hydrolysis-m3"]["default-features"].as_bool(),
            Some(false)
        );
        assert!(
            wasm_deps["hydrolysis-m3"].get("features").is_none(),
            "wasm32 hydrolysis-m3 must not hardcode control features in the manifest"
        );
        let gpu_forwards: Vec<&str> = manifest["features"]["gpu"]
            .as_array()
            .expect("launcher declares gpu feature for web builds")
            .iter()
            .filter_map(|feature| feature.as_str())
            .collect();
        assert_eq!(gpu_forwards, ["waterui/gpu", "hydrolysis/gpu"]);
    }

    /// The generated backend's `[lib]` and main `[[bin]]` never share a name:
    /// same-named targets share an output filename stem in the target
    /// directory (`<name>.pdb`, `<name>.d`), which Cargo reports as an
    /// `output filename collision` on every build.
    #[test]
    fn hydrolysis_manifest_gives_lib_and_bin_targets_distinct_names() {
        let package_name = "e2eapp-hydrolysis-1a2b3c4d";
        let cargo_toml = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &project_ctx(),
            package_name,
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("Cargo.toml"))
                .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
        })
        .expect("hydrolysis Cargo.toml output should exist");
        let manifest = cargo_toml
            .parse::<toml::Table>()
            .expect("hydrolysis Cargo.toml should parse");
        let lib_name = manifest["lib"]["name"]
            .as_str()
            .expect("the lib target is named explicitly");
        assert_eq!(lib_name, "e2eapp_hydrolysis_1a2b3c4d_lib");
        let bins = manifest["bin"]
            .as_array()
            .expect("the manifest declares the backend binary");
        let bin_names: Vec<&str> = bins
            .iter()
            .map(|bin| bin["name"].as_str().expect("bin name"))
            .collect();
        assert_eq!(bin_names, [package_name]);
        // Cargo compares output stems as crate identifiers.
        assert!(
            bin_names
                .iter()
                .all(|bin| bin.replace('-', "_") != lib_name),
            "lib {lib_name} collides with a bin in {bin_names:?}"
        );
    }

    /// The Android launcher's `JNI_OnLoad` switches on
    /// `waterui-preview-mode`: the preview build registers
    /// `preview_runtime::run` for the host instrumentation, and every other
    /// build registers the app factory for `NativeBridge`.
    #[test]
    fn hydrolysis_lib_splits_the_android_entry_on_preview_mode() {
        let lib_rs = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &project_ctx(),
            "waterui-test-hydrolysis",
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("src/lib.rs"))
                .then(|| String::from_utf8(content).expect("lib.rs must be UTF-8"))
        })
        .expect("hydrolysis src/lib.rs output should exist");
        assert!(
            lib_rs.contains(
                "#[cfg(feature = \"waterui-preview-mode\")]\n    hydrolysis::android::register_preview(preview_runtime::run);"
            ),
            "the preview-mode arm must register the preview entry: {lib_rs}"
        );
        assert!(
            lib_rs.contains("#[cfg(not(feature = \"waterui-preview-mode\"))]")
                && lib_rs.contains("register_app("),
            "the default arm must register the app factory: {lib_rs}"
        );
    }

    /// The preview host Gradle project composites the pinned host build and
    /// resolves its `preview` library module through substitution.
    #[test]
    fn hydrolysis_android_preview_host_renders_the_host_composite() {
        let ctx =
            project_ctx().with_hydrolysis_android_preview(HydrolysisAndroidPreviewTemplateEntry {
                host_project_dir: "../hydrolysis-android-host".to_string(),
                min_api_level: 33,
                version_code: 42,
            });
        let outputs = crate::templates::hydrolysis_android_preview::rendered_outputs(&ctx)
            .expect("preview host outputs should render");
        let text = |name: &str| {
            outputs
                .iter()
                .find_map(|(path, content)| {
                    (path == std::path::Path::new(name))
                        .then(|| String::from_utf8(content.clone()).expect("output must be UTF-8"))
                })
                .unwrap_or_else(|| panic!("{name} output should exist"))
        };
        let settings = text("settings.gradle.kts");
        assert!(
            settings.contains("includeBuild(\"../hydrolysis-android-host\")"),
            "the host composite must name the pinned checkout: {settings}"
        );
        assert!(
            settings.contains("name = \"hydrolysis-host\""),
            "the composite must be named hydrolysis-host for lint task paths: {settings}"
        );
        assert!(
            settings.contains(
                "substitute(module(\"dev.waterui.hydrolysis:preview\")).using(project(\":preview\"))"
            ),
            "the preview module must resolve through substitution: {settings}"
        );
        let app_gradle = text("app/build.gradle.kts");
        assert!(
            app_gradle.contains("applicationId = \"dev.waterui.hydrolysis.preview\""),
            "the app id is the preview host's package: {app_gradle}"
        );
        assert!(
            app_gradle.contains("versionCode = 42"),
            "the fingerprint-projected version code must render: {app_gradle}"
        );
        assert!(
            app_gradle.contains("implementation(\"dev.waterui.hydrolysis:preview\")"),
            "the app must depend on the substituted preview module: {app_gradle}"
        );
    }

    /// The Android launcher's `hydrolysis` carries `webview-system` exactly
    /// when the app uses the standard `WebView` with no engine of its own —
    /// the platform-view instance the system `WebView` mounts through is
    /// compiled in, and every other build ships no bridge code at all —
    /// and `video-gpu` exactly when the app links the GPU video player, the
    /// decoder plane the backend realizes for it.
    #[test]
    fn hydrolysis_android_manifest_carries_the_bridge_features_only_when_used() {
        for (webview_enabled, video_gpu, expected) in [
            (true, false, vec!["accessibility", "webview-system"]),
            (false, false, vec!["accessibility"]),
            (false, true, vec!["accessibility", "video-gpu"]),
        ] {
            // `webview_backend_feature` is the one decision: the Gradle
            // flag and the Cargo feature both read it.
            let answers = super::BrowserAnswers {
                webview_enabled,
                engine: None,
                video_gpu,
                map_gpu: false,
            };
            let ctx = project_ctx()
                .with_browser(BrowserTemplateContext::desktop(
                    answers, answers, answers, answers,
                ))
                .with_hydrolysis_android(super::HydrolysisAndroidTemplateEntry {
                    native_library_name: "waterui_test_hydrolysis".to_string(),
                    host_project_dir: "../android-host/rev/android".to_string(),
                    project_root: "..".to_string(),
                    painter_dependency: "dev.waterui.hydrolysis:gpu".to_string(),
                    painter_module: "gpu".to_string(),
                    min_api_level: 33,
                    painter_band_import: None,
                    painter_band_class: None,
                    painter_region_band_import: None,
                    painter_region_band_class: None,
                });
            let cargo_toml = crate::templates::hydrolysis::rendered_outputs_with_painters(
                &ctx,
                "waterui-test-hydrolysis",
            )
            .expect("hydrolysis outputs should render")
            .into_iter()
            .find_map(|(path, content)| {
                (path == std::path::Path::new("Cargo.toml"))
                    .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
            })
            .expect("hydrolysis Cargo.toml output should exist");
            let manifest = cargo_toml
                .parse::<toml::Table>()
                .expect("hydrolysis Cargo.toml should parse");
            let features = manifest["target"]["cfg(target_os = \"android\")"]["dependencies"]
                ["hydrolysis"]["features"]
                .as_array()
                .expect("hydrolysis dependency features should be an array")
                .iter()
                .map(|feature| feature.as_str().expect("feature should be a string"))
                .collect::<Vec<_>>();
            assert_eq!(
                features, expected,
                "webview_enabled={webview_enabled} video_gpu={video_gpu}"
            );
        }
    }

    #[test]
    fn hydrolysis_manifest_enables_wasm_opt_for_the_features_rustc_emits() {
        // wasm-pack invokes `wasm-opt -O` with no feature flags; without the
        // wasm32 default target features enabled, binaryen rejects the
        // bulk-memory ops rustc emits for memcpy/memset and every `--release`
        // web bundle fails validation (#95).
        let cargo_toml = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &project_ctx(),
            "waterui-test-hydrolysis",
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("Cargo.toml"))
                .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
        })
        .expect("hydrolysis Cargo.toml output should exist");
        let manifest = cargo_toml
            .parse::<toml::Table>()
            .expect("hydrolysis Cargo.toml should parse");
        let wasm_opt =
            manifest["package"]["metadata"]["wasm-pack"]["profile"]["release"]["wasm-opt"]
                .as_array()
                .expect("wasm-pack release profile should carry wasm-opt flags")
                .iter()
                .map(|flag| flag.as_str().expect("wasm-opt flag should be a string"))
                .collect::<Vec<_>>();
        for required in [
            "--enable-bulk-memory",
            "--enable-mutable-globals",
            "--enable-sign-ext",
            "--enable-nontrapping-float-to-int",
            "--enable-reference-types",
        ] {
            assert!(
                wasm_opt.contains(&required),
                "wasm-opt flags should include {required}, got {wasm_opt:?}"
            );
        }
    }

    #[test]
    fn path_pinned_hydrolysis_manifest_uses_the_checkouts_own_sources() {
        // A project pinned to a local checkout resolves `hydrolysis` as the
        // checkout's own in-tree member — a `path` into
        // `backends/hydrolysis`, never the independent repository (#1635) —
        // and `hydrolysis-m3` through the checkout's declared source, the
        // `[patch.crates-io]` git pin here.
        let tempdir = tempdir().expect("temporary checkout dir");
        let checkout = tempdir.path().join("waterui");
        std::fs::create_dir_all(checkout.join("backends/hydrolysis")).expect("checkout dirs");
        std::fs::write(
            checkout.join("Cargo.toml"),
            include_str!("../../tests/fixtures/local_checkout_patches.toml"),
        )
        .expect("checkout manifest");
        std::fs::write(
            checkout.join("backends/hydrolysis/Cargo.toml"),
            "[package]\nname = \"hydrolysis\"\n",
        )
        .expect("member manifest");

        let hydrolysis_ctx = ctx(
            Some(checkout.clone()),
            Some(PathBuf::from("managed_backends/hydrolysis")),
            None,
        );
        let cargo_toml = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &hydrolysis_ctx,
            "waterui-test-hydrolysis",
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("Cargo.toml"))
                .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
        })
        .expect("hydrolysis Cargo.toml output should exist");
        let manifest = cargo_toml
            .parse::<toml::Table>()
            .expect("hydrolysis Cargo.toml should parse");

        for cfg in [
            "cfg(all(not(target_arch = \"wasm32\"), not(target_os = \"android\")))",
            "cfg(target_os = \"android\")",
            "cfg(target_arch = \"wasm32\")",
        ] {
            let dependencies = &manifest["target"][cfg]["dependencies"];
            let hydrolysis = &dependencies["hydrolysis"];
            assert!(
                hydrolysis["path"]
                    .as_str()
                    .is_some_and(|path| path.ends_with("backends/hydrolysis")),
                "{cfg} hydrolysis must resolve the checkout's own member by path"
            );
            assert!(hydrolysis.get("git").is_none());
            assert!(hydrolysis.get("version").is_none());
            let m3 = &dependencies["hydrolysis-m3"];
            assert_eq!(
                m3["git"].as_str(),
                Some("https://github.com/water-rs/hydrolysis-m3"),
            );
            assert_eq!(m3["rev"].as_str(), Some("d8872e5"));
            assert!(m3.get("path").is_none());
        }

        // In-tree crates still resolve by path into the checkout.
        let native_dependencies = &manifest["target"]["cfg(all(not(target_arch = \"wasm32\"), not(target_os = \"android\")))"]
            ["dependencies"];
        assert_eq!(
            native_dependencies["waterui-core"]["path"].as_str(),
            Some(normalize_path_for_config(&checkout.join("core")).as_str()),
        );

        // A registry requirement no patch overrides stays a registry dep — the
        // same source the checkout's `[workspace.dependencies]` declares.
        let gtk_ctx = ctx(Some(checkout), Some(PathBuf::from("gtk4")), None);
        let gtk_manifest = crate::templates::gtk4::rendered_outputs(&gtk_ctx, "waterui-test-gtk")
            .expect("GTK outputs should render")
            .into_iter()
            .find_map(|(path, content)| {
                (path == std::path::Path::new("Cargo.toml"))
                    .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
            })
            .expect("GTK Cargo.toml output should exist")
            .parse::<toml::Table>()
            .expect("GTK Cargo.toml should parse");
        let gtk = &gtk_manifest["dependencies"]["waterui-gtk"];
        assert_eq!(gtk["version"].as_str(), Some("^0.1.2"));
        assert!(gtk.get("path").is_none());
        assert!(gtk.get("git").is_none());
    }

    /// The managed hydrolysis crate is its own workspace root inside the
    /// build cache, and Cargo honours `[patch]` only from the root of the
    /// workspace being built — so the tables governing the application's own
    /// `cargo build` are carried into the generated manifest (#178). For a
    /// workspace member that is the root's table, never the member's inert
    /// one.
    #[test]
    fn hydrolysis_manifest_propagates_the_app_workspaces_patch_table() {
        let tempdir = tempdir().expect("temporary workspace dir");
        let workspace = tempdir.path();
        std::fs::create_dir_all(workspace.join("app")).expect("member dir");
        std::fs::write(
            workspace.join("Cargo.toml"),
            "[workspace]\nmembers = [\"app\"]\n\n[patch.crates-io]\n\
             nami-core = { git = \"https://github.com/water-rs/nami\", rev = \"0123abcd\" }\n\
             vendored-fork = { path = \"vendor/fork\" }\n",
        )
        .expect("workspace manifest");
        std::fs::write(
            workspace.join("app/Cargo.toml"),
            "[package]\nname = \"patched-app\"\nversion = \"0.1.0\"\n\n[patch.crates-io]\n\
             inert-member-patch = { git = \"https://example.com/ignored\", rev = \"f\" }\n",
        )
        .expect("member manifest");

        let hydrolysis_ctx = ctx(
            None,
            Some(PathBuf::from("managed_backends/hydrolysis")),
            Some(workspace.join("app")),
        );
        let cargo_toml = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &hydrolysis_ctx,
            "patched-app-hydrolysis",
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("Cargo.toml"))
                .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
        })
        .expect("hydrolysis Cargo.toml output should exist");
        let manifest = cargo_toml
            .parse::<toml::Table>()
            .expect("hydrolysis Cargo.toml should parse");
        let crates_io = &manifest["patch"]["crates-io"];
        assert_eq!(
            crates_io["nami-core"]["git"].as_str(),
            Some("https://github.com/water-rs/nami"),
            "the app's git pin must reach the generated manifest"
        );
        assert_eq!(crates_io["nami-core"]["rev"].as_str(), Some("0123abcd"));
        assert_eq!(
            crates_io["vendored-fork"]["path"].as_str(),
            Some(normalize_path_for_config(&workspace.join("vendor/fork")).as_str()),
            "a path patch is rebased onto the workspace root it was read from"
        );
        assert!(
            crates_io.get("inert-member-patch").is_none(),
            "a member's inert [patch] table is not the governing one"
        );
    }

    /// A downstream split-repo workspace that pins `waterui` and its members
    /// via `[patch.crates-io]` `git = "https://github.com/water-rs/waterui"`
    /// while `waterui_path` resolves to Cargo's checkout directory must not
    /// overwrite the checkout's `path` patches with `git` patches (#5803).
    /// Direct `path` dependencies on the checkout plus `git` `[patch.crates-io]`
    /// entries produce two `waterui-core` packages and a `links = "waterui"`
    /// conflict. Local `path` overrides for the split repo's own crates and
    /// external `git` pins remain intact.
    #[test]
    fn hydrolysis_manifest_keeps_local_checkout_paths_over_project_git_patches() {
        let tempdir = tempdir().expect("temporary workspace dir");
        let checkout = tempdir.path().join("cargo-git-waterui");
        std::fs::create_dir_all(checkout.join("core")).expect("core dir");
        std::fs::create_dir_all(checkout.join("backends/hydrolysis")).expect("hydrolysis dir");
        std::fs::create_dir_all(checkout.join("graphics/cherenkov/shader"))
            .expect("cherenkov-shader dir");
        std::fs::write(
            checkout.join("Cargo.toml"),
            "[workspace]\nmembers = [\"core\", \"backends/hydrolysis\", \"graphics/cherenkov/shader\"]\n\n\
             [package]\nname = \"waterui\"\nversion = \"0.5.2\"\n\n\
             [workspace.dependencies]\n\
             hydrolysis = { version = \"0.3.1\", path = \"backends/hydrolysis\", default-features = false }\n\
             hydrolysis-m3 = \"0.3.1\"\n\n\
             [patch.crates-io]\n\
             waterui = { path = \".\" }\n\
             waterui-core = { path = \"core\" }\n\
             hydrolysis = { path = \"backends/hydrolysis\" }\n\
             hydrolysis-m3 = { git = \"https://github.com/water-rs/hydrolysis-m3\", branch = \"main\" }\n\
             waterui-canvas = { git = \"https://github.com/water-rs/canvas\", branch = \"main\" }\n",
        )
        .expect("checkout manifest");
        std::fs::write(
            checkout.join("core/Cargo.toml"),
            "[package]\nname = \"waterui-core\"\nversion = \"0.5.1\"\n",
        )
        .expect("core manifest");
        std::fs::write(
            checkout.join("backends/hydrolysis/Cargo.toml"),
            "[package]\nname = \"hydrolysis\"\nversion = \"0.3.1\"\n",
        )
        .expect("hydrolysis manifest");
        std::fs::write(
            checkout.join("graphics/cherenkov/shader/Cargo.toml"),
            "[package]\nname = \"cherenkov-shader\"\nversion = \"0.1.0\"\n",
        )
        .expect("cherenkov-shader manifest");

        let split_repo = tempdir.path().join("canvas");
        std::fs::create_dir_all(split_repo.join("examples/canvas")).expect("example dir");
        std::fs::write(
            split_repo.join("Cargo.toml"),
            "[workspace]\nmembers = [\"examples/*\"]\n\n\
             [package]\nname = \"waterui-canvas\"\nversion = \"0.2.0\"\n\n\
             [patch.crates-io]\n\
             waterui-canvas = { path = \".\" }\n\
             waterui = { git = \"https://github.com/water-rs/waterui\", branch = \"main\" }\n\
             waterui-core = { git = \"https://github.com/water-rs/waterui\", branch = \"main\" }\n\
             hydrolysis = { git = \"https://github.com/water-rs/waterui\", branch = \"main\" }\n\
             cherenkov-shader = { git = \"https://github.com/water-rs/waterui\", branch = \"main\" }\n\
             suiteki = { git = \"https://github.com/water-rs/suiteki\", branch = \"main\" }\n",
        )
        .expect("split repo manifest");
        std::fs::write(
            split_repo.join("examples/canvas/Cargo.toml"),
            "[package]\nname = \"canvas-example\"\nversion = \"0.1.0\"\n\n\
             [dependencies]\nwaterui = \"0.5.2\"\nwaterui-canvas = { path = \"../..\" }\n",
        )
        .expect("example manifest");

        let hydrolysis_ctx = ctx(
            Some(checkout.clone()),
            Some(PathBuf::from("managed_backends/hydrolysis")),
            Some(split_repo.join("examples/canvas")),
        );
        let cargo_toml = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &hydrolysis_ctx,
            "canvas-example-hydrolysis",
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("Cargo.toml"))
                .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
        })
        .expect("hydrolysis Cargo.toml output should exist");
        let manifest = cargo_toml
            .parse::<toml::Table>()
            .expect("hydrolysis Cargo.toml should parse");
        let crates_io = &manifest["patch"]["crates-io"];

        assert_eq!(
            crates_io["waterui"]["path"].as_str(),
            Some(normalize_path_for_config(&checkout.join(".")).as_str()),
            "waterui must stay pinned to the local checkout path"
        );
        assert!(crates_io["waterui"].get("git").is_none());
        assert_eq!(
            crates_io["waterui-core"]["path"].as_str(),
            Some(normalize_path_for_config(&checkout.join("core")).as_str()),
            "waterui-core must stay pinned to the local checkout path"
        );
        assert!(crates_io["waterui-core"].get("git").is_none());
        assert_eq!(
            crates_io["hydrolysis"]["path"].as_str(),
            Some(normalize_path_for_config(&checkout.join("backends/hydrolysis")).as_str()),
            "hydrolysis must stay pinned to the local checkout path"
        );
        assert!(crates_io["hydrolysis"].get("git").is_none());
        assert_eq!(
            crates_io["cherenkov-shader"]["path"].as_str(),
            Some(normalize_path_for_config(&checkout.join("graphics/cherenkov/shader")).as_str()),
            "checkout workspace members patched via framework git URL must redirect to checkout path"
        );
        assert!(crates_io["cherenkov-shader"].get("git").is_none());
        assert_eq!(
            crates_io["waterui-canvas"]["path"].as_str(),
            Some(normalize_path_for_config(&split_repo.join(".")).as_str()),
            "the split repo's local path override must win over the framework's git pin"
        );
        assert_eq!(
            crates_io["suiteki"]["git"].as_str(),
            Some("https://github.com/water-rs/suiteki"),
            "external git patches must still propagate"
        );
    }

    #[test]
    fn with_project_patches_preserves_framework_path_over_git_and_allows_local_path_override() {
        let tempdir = tempdir().expect("temporary dir");
        let checkout = tempdir.path().join("waterui");
        std::fs::create_dir_all(checkout.join("core")).expect("core dir");
        std::fs::create_dir_all(checkout.join("graphics/cherenkov/stroke"))
            .expect("cherenkov-stroke dir");
        std::fs::write(
            checkout.join("Cargo.toml"),
            "[workspace]\nmembers = [\"core\", \"graphics/cherenkov/stroke\"]\n\n\
             [package]\nname = \"waterui\"\nversion = \"0.5.2\"\n\n\
             [patch.crates-io]\n\
             waterui = { path = \".\" }\n\
             waterui-core = { path = \"core\" }\n\
             hydrolysis-m3 = { git = \"https://github.com/water-rs/hydrolysis-m3\", branch = \"main\" }\n",
        )
        .expect("checkout manifest");
        std::fs::write(
            checkout.join("core/Cargo.toml"),
            "[package]\nname = \"waterui-core\"\nversion = \"0.5.1\"\n",
        )
        .expect("core manifest");
        std::fs::write(
            checkout.join("graphics/cherenkov/stroke/Cargo.toml"),
            "[package]\nname = \"cherenkov-stroke\"\nversion = \"0.1.0\"\n",
        )
        .expect("stroke manifest");

        let members =
            crate::framework::checkout_member_packages(&checkout).expect("checkout members");
        let framework = super::collect_framework_checkout_patches(&checkout, &members)
            .expect("framework patches");

        let project = tempdir.path().join("theme-repo");
        std::fs::create_dir_all(&project).expect("project dir");
        std::fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"hydrolysis-m3\"\nversion = \"0.3.1\"\n\n\
             [patch.crates-io]\n\
             hydrolysis-m3 = { path = \".\" }\n\
             waterui-core = { git = \"https://github.com/water-rs/waterui.git\", branch = \"main\" }\n\
             cherenkov-stroke = { git = \"https://github.com/water-rs/waterui\", branch = \"main\" }\n",
        )
        .expect("project manifest");

        let merged =
            super::with_project_patches(framework, Some(&project), None).expect("merged patches");
        let crates_io = &merged["crates-io"];

        let cargo_toml::Dependency::Detailed(core) = &crates_io["waterui-core"] else {
            panic!("expected detailed waterui-core patch");
        };
        assert_eq!(
            core.path.as_deref(),
            Some(normalize_path_for_config(&checkout.join("core")).as_str())
        );
        assert!(core.git.is_none());

        let cargo_toml::Dependency::Detailed(stroke) = &crates_io["cherenkov-stroke"] else {
            panic!("expected detailed cherenkov-stroke patch");
        };
        assert_eq!(
            stroke.path.as_deref(),
            Some(normalize_path_for_config(&checkout.join("graphics/cherenkov/stroke")).as_str())
        );
        assert!(stroke.git.is_none());

        let cargo_toml::Dependency::Detailed(m3) = &crates_io["hydrolysis-m3"] else {
            panic!("expected detailed hydrolysis-m3 patch");
        };
        assert_eq!(
            m3.path.as_deref(),
            Some(normalize_path_for_config(&project.join(".")).as_str())
        );
        assert!(m3.git.is_none());
    }

    fn test_facts(base_dir: &Path) -> crate::project_model::facts::Facts {
        let root = base_dir.parent().unwrap_or(base_dir);
        crate::project_model::facts::Facts::new(
            &crate::toolchain::Host::current(),
            root,
            &root.join(".test-facts"),
        )
        .expect("construct test facts")
    }

    #[test]
    fn apple_companion_scaffold_resolves_the_framework_from_the_build_cache_path() {
        let tempdir = tempdir().expect("temporary Apple companion scaffold dir");
        let project_root = tempdir.path().join("app");
        let companion_dir = tempdir
            .path()
            .join("cache")
            .join("managed_backends")
            .join("apple-companion");
        write_fake_framework_checkout(&tempdir.path().join("waterui"), super::FORWARDED_FEATURES);
        // The relative `waterui_path` resolves through the project root, so
        // it must exist for `project/../waterui` to land on the checkout.
        std::fs::create_dir_all(&project_root).expect("project root dir");
        let ctx = ctx(
            Some(PathBuf::from("../waterui")),
            Some(companion_dir.clone()),
            Some(project_root.clone()),
        );

        smol::block_on(crate::templates::apple_companion::scaffold(
            &test_facts(&companion_dir),
            &companion_dir,
            &ctx,
            "app-apple",
        ))
        .expect("Apple companion scaffold should succeed");

        let cargo_toml = std::fs::read_to_string(companion_dir.join("Cargo.toml"))
            .expect("companion Cargo.toml should be written");
        let expected_facade_path =
            pathdiff::diff_paths(project_root.join("../waterui"), &companion_dir)
                .expect("expected waterui facade dependency diff path");
        let expected_facade_path = normalize_path_for_config(&expected_facade_path);

        assert!(cargo_toml.contains(&format!("path = \"{expected_facade_path}\"")));
        assert!(cargo_toml.contains("dev = [\"dep:waterui-dylib\"]"));
        assert!(cargo_toml.contains("[workspace]"));
        let manifest = cargo_toml
            .parse::<toml::Table>()
            .expect("companion Cargo.toml should parse");
        let dylib_dep = manifest["dependencies"]
            .get("waterui-dylib")
            .expect("companion declares optional waterui-dylib");
        assert_eq!(dylib_dep["optional"].as_bool(), Some(true));
        assert_eq!(dylib_dep["default-features"].as_bool(), Some(false));
        // The map capability reaches the Rust backend: the `map` feature
        // enables `waterui-apple/map`, so the `MKMapView` leaf compiles only
        // for apps whose graph holds `waterui-map`.
        let map_forwards = manifest["features"]["map"]
            .as_array()
            .expect("map feature is declared")
            .iter()
            .map(|feature| feature.as_str().expect("feature name"))
            .collect::<Vec<_>>();
        assert_eq!(map_forwards, ["waterui-apple/map"]);
        assert!(manifest["dependencies"].get("waterui-apple").is_none());
        assert!(
            manifest["target"]["cfg(target_vendor = \"apple\")"]["dependencies"]
                .get("waterui-apple")
                .is_some()
        );
        let lib = std::fs::read_to_string(companion_dir.join("src/lib.rs")).unwrap();
        assert!(
            lib.contains("#[cfg(feature = \"dev\")]\nuse waterui_dylib as _;"),
            "companion lib must anchor waterui_dylib under its dev feature:\n{lib}"
        );
        assert!(
            lib.contains("#[cfg(target_vendor = \"apple\")]\nwaterui_apple::export_app!(app);")
        );
        syn::parse_file(&lib).expect("the Apple companion parses");
        assert_eq!(manifest["package"]["autobins"].as_bool(), Some(false));
        let bins = manifest["bin"]
            .as_array()
            .expect("the companion declares its entry-owning Apple binary");
        assert_eq!(bins.len(), 1);
        assert_eq!(
            bins[0]["name"].as_str(),
            Some(crate::apple::platform::APPLE_ENTRY_BINARY_NAME)
        );
        assert_eq!(
            bins[0]["path"].as_str(),
            Some("src/bin/waterui-apple-main.rs")
        );
        let main_bin = std::fs::read_to_string(companion_dir.join("src/bin/waterui-apple-main.rs"))
            .expect("apple main source should be written");
        assert!(!main_bin.contains("waterui_cef_prepare_macos_application"));
    }

    #[test]
    fn apple_preview_scaffold_splits_runner_payload_and_optional_apple_runtime() {
        let tempdir = tempdir().expect("temporary Apple preview scaffold dir");
        let framework = tempdir.path().join("waterui");
        let project_root = tempdir.path().join("app");
        let preview_dir = tempdir.path().join("cache/managed_backends/apple-preview");
        write_fake_framework_checkout(&framework, super::FORWARDED_FEATURES);
        write_fixture_crate(
            &framework.join("components/devtools/preview/protocol"),
            "waterui-preview-protocol",
            &[],
        );
        let mut apple_features: Vec<&str> = super::FORWARDED_FEATURES.to_vec();
        apple_features.push("preview");
        write_fixture_crate(
            &framework.join("backends/apple"),
            "waterui-apple",
            &apple_features,
        );
        std::fs::create_dir_all(&project_root).expect("project root dir");
        let ctx = ctx(
            Some(PathBuf::from("../waterui")),
            Some(preview_dir.clone()),
            Some(project_root.clone()),
        );
        write_fixture_crate(&project_root, ctx.crate_name.as_str(), &[]);
        std::fs::create_dir_all(preview_dir.join("src")).expect("legacy src dir");
        std::fs::write(preview_dir.join("src/main.rs"), "// legacy\n").expect("legacy main");
        let facts = test_facts(&preview_dir);
        let apple = &crate::framework::default_preview_backends()["apple"];
        smol::block_on(crate::templates::apple_preview::scaffold(
            &facts,
            &preview_dir,
            &ctx,
            "test-app-apple-preview",
            "test-app-apple-preview-payload",
            None,
            apple,
            true,
            false,
        ))
        .expect("two-member Apple preview scaffold should succeed");

        assert!(!preview_dir.join("src").exists());
        let parse = |rel: &str| -> toml::Table {
            std::fs::read_to_string(preview_dir.join(rel))
                .expect(rel)
                .parse()
                .expect(rel)
        };
        let members_of = |table: &toml::Table| -> Vec<String> {
            table["workspace"]["members"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_owned())
                .collect()
        };
        let root = parse("Cargo.toml");
        assert!(root.get("package").is_none());
        assert_eq!(root["workspace"]["resolver"].as_str(), Some("2"));
        assert_eq!(members_of(&root), ["runner", "payload"]);

        let runner = parse("runner/Cargo.toml");
        let runner_deps = &runner["dependencies"];
        assert!(runner_deps.get(ctx.crate_name.as_str()).is_none());
        assert!(runner_deps.get("waterui-preview-protocol").is_some());
        assert!(
            runner["target"]["cfg(target_vendor = \"apple\")"]["dependencies"]
                .get("waterui-apple")
                .is_some()
        );
        assert!(preview_dir.join("runner/build.rs").is_file());
        assert!(preview_dir.join("runner/src/main.rs").is_file());

        let payload = parse("payload/Cargo.toml");
        let payload_deps = &payload["dependencies"];
        assert_eq!(payload["lib"]["crate-type"][0].as_str(), Some("cdylib"));
        assert!(payload_deps.get(ctx.crate_name.as_str()).is_some());
        assert!(payload_deps.get("waterui-preview-protocol").is_none());
        assert!(payload.get("target").is_none());
        assert!(preview_dir.join("payload/build.rs").is_file());
        assert!(preview_dir.join("payload/src/lib.rs").is_file());

        smol::block_on(crate::templates::apple_preview::scaffold(
            &facts,
            &preview_dir,
            &ctx,
            "test-app-apple-preview",
            "test-app-apple-preview-payload",
            Some("test-app-apple-preview-runtime"),
            apple,
            true,
            false,
        ))
        .expect("three-member Apple preview scaffold should succeed");

        assert_eq!(
            members_of(&parse("Cargo.toml")),
            ["runner", "payload", "apple-runtime"]
        );
        let runtime = parse("apple-runtime/Cargo.toml");
        assert_eq!(runtime["lib"]["crate-type"][0].as_str(), Some("dylib"));
        assert!(preview_dir.join("apple-runtime/build.rs").is_file());
        assert!(preview_dir.join("apple-runtime/src/lib.rs").is_file());
    }

    /// A generated manifest filters each forward by the feature table of
    /// the package its destination resolves to — a `waterui-apple` without
    /// `inspector` drops that entry, and a feature no destination declares
    /// is not emitted at all.
    #[test]
    fn forwarded_features_follow_each_destination_package() {
        let mut tables = super::FeatureTables::new();
        tables.insert(
            "waterui".to_string(),
            ["camera", "gpu", "image", "video"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        );
        tables.insert(
            "waterui-apple".to_string(),
            ["camera", "map", "video", "webview"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        );

        // `camera` and `video` reach both the facade and the Apple backend;
        // `image` reaches the facade alone.
        assert_eq!(
            super::feature_forwards("camera", &tables),
            vec![
                "waterui/camera".to_string(),
                "waterui-apple/camera".to_string()
            ]
        );
        assert_eq!(
            super::feature_forwards("video", &tables),
            vec![
                "waterui/video".to_string(),
                "waterui-apple/video".to_string()
            ]
        );
        assert_eq!(
            super::feature_forwards("image", &tables),
            vec!["waterui/image".to_string()]
        );
        // `map` is declared only by the Apple package; the facade carries no
        // `map` feature at all, so only the backend entry is emitted.
        assert_eq!(
            super::feature_forwards("map", &tables),
            vec!["waterui-apple/map".to_string()]
        );
        // `gpu` is a facade capability with no backend destination.
        assert_eq!(
            super::feature_forwards("gpu", &tables),
            vec!["waterui/gpu".to_string()]
        );
        // No destination declares `inspector` or `chromium` — `chromium`
        // routes to `waterui-browser-cef`, which this manifest never
        // declares.
        assert_eq!(
            super::feature_forwards("inspector", &tables),
            Vec::<String>::new()
        );
        assert_eq!(
            super::feature_forwards("chromium", &tables),
            Vec::<String>::new()
        );

        // A destination the manifest declares but whose resolved package
        // lacks the feature emits nothing: the forward names the feature
        // verbatim, so an older package would fail the whole resolution.
        let mut older_tables = super::FeatureTables::new();
        older_tables.insert(
            "waterui-apple".to_string(),
            std::collections::BTreeSet::new(),
        );
        assert_eq!(
            super::feature_forwards("video", &older_tables),
            Vec::<String>::new()
        );

        // `webview-cef` must not forward `waterui-apple/webview-cef` unless the
        // manifest also links `waterui-browser-cef`, otherwise Cargo's lockfile
        // resolver pulls the optional CEF dependency tree into non-CEF Apple apps.
        let mut non_cef_tables = super::FeatureTables::new();
        non_cef_tables.insert(
            "waterui-apple".to_string(),
            std::collections::BTreeSet::from(["webview-cef".to_string()]),
        );
        assert_eq!(
            super::feature_forwards("webview-cef", &non_cef_tables),
            Vec::<String>::new()
        );
        non_cef_tables.insert(
            "waterui-browser-cef".to_string(),
            std::collections::BTreeSet::from(["webview".to_string()]),
        );
        assert_eq!(
            super::feature_forwards("webview-cef", &non_cef_tables),
            vec![
                "waterui-browser-cef/webview".to_string(),
                "waterui-apple/webview-cef".to_string(),
            ]
        );
    }

    /// The Hydrolysis launcher's painter features follow the packages the
    /// manifest resolves to: a `hydrolysis` without `gpu`/`hwui` (any
    /// framework revision before the painters landed) gets neither feature,
    /// and a current one gets both with their full forward lists.
    #[test]
    fn hydrolysis_painter_features_follow_the_resolved_packages() {
        let features = |tables: &super::FeatureTables| {
            let ctx = all_os_browser(project_ctx(), true, Some(ResolvedWebViewBackend::Cef));
            let package = "waterui-test-hydrolysis";
            let cargo_toml = crate::templates::hydrolysis::rendered_outputs(&ctx, package, tables)
                .expect("hydrolysis outputs should render")
                .into_iter()
                .find_map(|(path, content)| {
                    (path == std::path::Path::new("Cargo.toml"))
                        .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
                })
                .expect("hydrolysis Cargo.toml output should exist");
            cargo_toml
                .parse::<toml::Table>()
                .expect("hydrolysis Cargo.toml should parse")["features"]
                .as_table()
                .expect("the manifest declares features")
                .clone()
        };
        let declare = |dep: &str, declared: &[&str], tables: &mut super::FeatureTables| {
            tables.insert(
                dep.to_string(),
                declared.iter().map(ToString::to_string).collect(),
            );
        };

        let mut older = super::FeatureTables::new();
        declare("waterui", &["video"], &mut older);
        declare("hydrolysis", &["accessibility"], &mut older);
        let older = features(&older);
        assert!(older.get("gpu").is_none(), "{older:?}");
        assert!(older.get("cpu").is_none(), "{older:?}");
        assert!(older.get("hwui").is_none(), "{older:?}");
        assert!(older.get("erased-dispatch").is_none(), "{older:?}");
        assert!(older.contains_key("waterui-preview-mode"), "{older:?}");

        let mut current = super::FeatureTables::new();
        declare(
            "waterui",
            &["gpu", "cpu", "video", "erased-dispatch"],
            &mut current,
        );
        declare(
            "hydrolysis",
            &["gpu", "cpu", "hwui", "inspector", "inspector-signals"],
            &mut current,
        );
        let current = features(&current);
        let forwards = |name: &str| {
            let mut entries = current[name]
                .as_array()
                .expect("a painter feature is a forward list")
                .iter()
                .map(|entry| entry.as_str().expect("forward entries are strings"))
                .collect::<Vec<_>>();
            entries.sort_unstable();
            entries
        };
        assert_eq!(forwards("gpu"), ["hydrolysis/gpu", "waterui/gpu"]);
        assert_eq!(forwards("cpu"), ["hydrolysis/cpu", "waterui/cpu"]);
        assert_eq!(forwards("hwui"), ["hydrolysis/hwui"]);
        assert_eq!(forwards("inspector"), ["hydrolysis/inspector"]);
        assert_eq!(
            forwards("inspector-signals"),
            ["hydrolysis/inspector-signals"]
        );
        assert_eq!(forwards("erased-dispatch"), ["waterui/erased-dispatch"]);

        // A facade without `gpu` keeps only the `hydrolysis` half.
        let mut partial = super::FeatureTables::new();
        declare("waterui", &[], &mut partial);
        declare("hydrolysis", &["gpu"], &mut partial);
        assert_eq!(features(&partial)["gpu"].as_array().map(Vec::len), Some(1));
    }

    /// The real resolution path reads the feature tables of the checkout's
    /// own `waterui` and `hydrolysis` manifests. The generated manifest it
    /// resolves from carries `[package.metadata.wasm-pack]`, which the
    /// resolution must accept (a unit-metadata parse rejects it).
    #[test]
    fn resolved_painter_tables_accept_the_generated_package_metadata() {
        let tempdir = tempdir().expect("temporary checkout dir");
        let checkout = tempdir.path().join("waterui");
        std::fs::create_dir_all(checkout.join("backends/hydrolysis")).expect("checkout dirs");
        std::fs::write(
            checkout.join("Cargo.toml"),
            format!(
                "{}\n[package]\nname = \"waterui\"\nversion = \"0.0.0\"\n\n\
                 [features]\ngpu = []\n",
                include_str!("../../tests/fixtures/local_checkout_patches.toml"),
            ),
        )
        .expect("checkout manifest");
        std::fs::write(
            checkout.join("backends/hydrolysis/Cargo.toml"),
            "[package]\nname = \"hydrolysis\"\nversion = \"0.0.0\"\n\n\
             [features]\ngpu = []\nhwui = []\n",
        )
        .expect("member manifest");
        let ctx = ctx(
            Some(checkout),
            Some(PathBuf::from("managed_backends/hydrolysis")),
            None,
        );

        let backend_dir = tempdir.path().join("backend");
        let tables = smol::block_on(crate::templates::hydrolysis::resolved_painter_tables(
            &test_facts(&backend_dir),
            &backend_dir,
            &ctx,
            "waterui-test-hydrolysis",
        ))
        .expect("the generated manifest's package metadata must not fail the resolution");
        assert_eq!(
            tables["hydrolysis"],
            ["gpu", "hwui"].map(ToString::to_string).into()
        );
        assert_eq!(tables["waterui"], ["gpu".to_string()].into());
    }

    /// A local checkout answers the forward filter itself: the scaffolded
    /// manifest forwards only what the checkout's `backends/apple/Cargo.toml`
    /// declares — the shape an older framework resolves to, where an
    /// unconditional `inspector` forward failed the whole resolution.
    #[test]
    fn apple_companion_forwards_only_the_features_waterui_apple_declares() {
        let tempdir = tempdir().expect("temporary scaffold dir");
        let waterui = tempdir.path().join("waterui");
        write_fake_framework_checkout(&waterui, &["video"]);
        let companion_dir = tempdir.path().join("managed_backends/apple-companion");
        let ctx = ctx(
            Some(waterui),
            Some(companion_dir.clone()),
            Some(tempdir.path().join("app")),
        );

        smol::block_on(crate::templates::apple_companion::scaffold(
            &test_facts(&companion_dir),
            &companion_dir,
            &ctx,
            "app-apple",
        ))
        .expect("Apple companion scaffold should succeed");

        let manifest: toml::Table = std::fs::read_to_string(companion_dir.join("Cargo.toml"))
            .expect("companion Cargo.toml should be written")
            .parse()
            .expect("companion Cargo.toml should parse");
        let features = manifest["features"].as_table().expect("features table");
        assert_eq!(
            features["video"]
                .as_array()
                .unwrap()
                .iter()
                .map(|forward| forward.as_str())
                .collect::<Vec<_>>(),
            [Some("waterui/video"), Some("waterui-apple/video")]
        );
        assert!(
            !features.contains_key("map"),
            "a waterui-apple without `map` gets no `map` forward"
        );
        assert!(
            !features.contains_key("inspector"),
            "a waterui-apple without `inspector` gets no `inspector` forward"
        );
        let apple_edge =
            manifest["target"]["cfg(target_vendor = \"apple\")"]["dependencies"]["waterui-apple"]
                .as_table()
                .expect("the apple target's waterui-apple edge");
        assert!(
            !apple_edge
                .get("features")
                .and_then(toml::Value::as_array)
                .is_some_and(|features| {
                    features
                        .iter()
                        .any(|feature| feature.as_str() == Some("swiftui"))
                }),
            "a non-embedded companion pays no SwiftUI module cost"
        );
    }

    #[test]
    fn embedded_apple_companion_enables_the_swiftui_feature() {
        let tempdir = tempdir().expect("temporary scaffold dir");
        let waterui = tempdir.path().join("waterui");
        write_fake_framework_checkout(&waterui, &["video", "swiftui"]);
        let companion_dir = tempdir.path().join("managed_backends/apple-companion");
        let mut ctx = ctx(
            Some(waterui),
            Some(companion_dir.clone()),
            Some(tempdir.path().join("app")),
        );
        ctx.embedded = true;

        smol::block_on(crate::templates::apple_companion::scaffold(
            &test_facts(&companion_dir),
            &companion_dir,
            &ctx,
            "app-apple",
        ))
        .expect("Apple companion scaffold should succeed");

        let manifest: toml::Table = std::fs::read_to_string(companion_dir.join("Cargo.toml"))
            .expect("companion Cargo.toml should be written")
            .parse()
            .expect("companion Cargo.toml should parse");
        let features = manifest["target"]["cfg(target_vendor = \"apple\")"]["dependencies"]
            ["waterui-apple"]["features"]
            .as_array()
            .expect("the edge's feature list");
        assert!(
            features
                .iter()
                .any(|feature| feature.as_str() == Some("swiftui")),
            "an embedded companion's waterui-apple edge selects `swiftui`: {features:?}"
        );
    }

    #[test]
    fn leaf_manifests_select_ts_feature_only_when_enabled() {
        for enabled in [false, true] {
            let tempdir = tempdir().expect("temporary scaffold dir");
            let waterui = tempdir.path().join("waterui");
            write_fake_framework_checkout(&waterui, &["ts"]);
            write_fixture_crate(&waterui.join("backends/hydrolysis"), "hydrolysis", &[]);
            std::fs::write(
                waterui.join("Cargo.toml"),
                format!(
                    "{}\n[workspace]\nmembers = [\"backends/apple\", \"backends/cef\", \"backends/hydrolysis\", \"utils/dylib\"]\n\n[workspace.dependencies]\nwaterui-browser-cef = {{ path = \"backends/cef\" }}\nhydrolysis = {{ path = \"backends/hydrolysis\" }}\nhydrolysis-m3 = \"0.2.0\"\n",
                    fixture_manifest("waterui", "0.0.0", &["gpu", "video", "ts"]),
                ),
            )
            .expect("write waterui manifest with hydrolysis workspace deps");

            let companion_dir = tempdir.path().join("managed_backends/apple-companion");
            let hydro_dir = tempdir.path().join("managed_backends/hydrolysis");
            let ctx = ctx(
                Some(waterui),
                Some(companion_dir.clone()),
                Some(tempdir.path().join("app")),
            )
            .with_ts_enabled(enabled);

            smol::block_on(crate::templates::apple_companion::scaffold(
                &test_facts(&companion_dir),
                &companion_dir,
                &ctx,
                "app-apple",
            ))
            .expect("Apple companion scaffold should succeed");

            smol::block_on(crate::templates::hydrolysis::scaffold(
                &test_facts(&hydro_dir),
                &hydro_dir,
                &ctx,
                "app-hydrolysis",
            ))
            .expect("Hydrolysis scaffold should succeed");

            for manifest_path in [
                companion_dir.join("Cargo.toml"),
                hydro_dir.join("Cargo.toml"),
            ] {
                let manifest: toml::Table = std::fs::read_to_string(&manifest_path)
                    .expect("leaf Cargo.toml should exist")
                    .parse()
                    .expect("leaf Cargo.toml should parse");
                let has_ts = manifest["dependencies"]["waterui"]
                    .get("features")
                    .and_then(toml::Value::as_array)
                    .is_some_and(|features| {
                        features
                            .iter()
                            .any(|feature| feature.as_str() == Some("ts"))
                    });
                assert_eq!(
                    has_ts,
                    enabled,
                    "unexpected `ts` feature state in {}: ts_enabled={enabled}",
                    manifest_path.display()
                );
            }
        }
    }

    /// Run `git -C dir args` for a fixture checkout and return its trimmed
    /// stdout.
    fn probe_git(dir: &Path, args: &[&str]) -> std::io::Result<String> {
        let output = crate::toolchain::git::std_command(&crate::toolchain::Host::current())?
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("git runs the fixture commands");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)
            .expect("git stdout is utf-8")
            .trim()
            .to_string())
    }

    /// The channel path answers through real `cargo metadata`: a
    /// `waterui-apple` pinned at a git revision — the dev/nightly channel
    /// shape — resolves through a local `file://` checkout, so the learned
    /// table is the exact resolved package's, matched on the package's own
    /// name while the resolved edge spells it `waterui_apple`. Two distinct
    /// resolved revisions yield their own tables, and an unresolvable probe
    /// fails instead of forwarding the unfiltered set.
    #[test]
    fn resolved_forward_tables_reads_the_resolved_package_from_cargo_metadata()
    -> std::io::Result<()> {
        let tempdir = tempdir().expect("temporary probe fixture dir");

        // A committed `waterui-apple` checkout returns the revision a channel
        // manifest pins on.
        let write_backend = |dir_name: &str,
                             version: &str,
                             features: &[&str]|
         -> std::io::Result<(String, String)> {
            let dir = tempdir.path().join(dir_name);
            write_fixture_crate(&dir, "waterui-apple", features);
            // The pinned revision must carry the declared version.
            let manifest_path = dir.join("Cargo.toml");
            let manifest = std::fs::read_to_string(&manifest_path)
                .expect("fixture manifest")
                .replace("0.0.0", version);
            std::fs::write(&manifest_path, manifest).expect("fixture manifest");
            probe_git(&dir, &["init", "-b", "fixture"])?;
            let rev = crate::framework::test_fixtures::git_commit_all(&dir, "fixture")?;
            Ok((format!("file://{}", dir.display()), rev))
        };

        let manifest_for = |git_url: &str, rev: &str| {
            let mut manifest = cargo_toml::Manifest::<()> {
                package: Some(cargo_toml::Package::new(
                    "probe-app".to_string(),
                    super::cargo_semver("0.1.0"),
                )),
                ..Default::default()
            };
            manifest.dependencies.insert(
                "waterui-apple".to_string(),
                cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                    git: Some(git_url.to_string()),
                    rev: Some(rev.to_string()),
                    ..Default::default()
                })),
            );
            manifest
        };

        // Two distinct resolved revisions — one without `inspector` (the
        // stable shape through 0.5.2), one with — yield their own tables.
        // The probe clones the `file://` fixtures like any `git` source, so
        // it resolves under a per-test `CARGO_HOME` rather than the
        // developer's real one.
        let host = crate::toolchain::Host::current()
            .with_env("CARGO_HOME", tempdir.path().join("cargo-home"));
        let facts = crate::project_model::facts::Facts::new(
            &host,
            tempdir.path(),
            &tempdir.path().join(".test-facts"),
        )
        .expect("construct probe facts");
        for (dir_name, version, features) in [
            ("apple-0.5.2", "0.5.2", vec!["map", "video"]),
            ("apple-0.6.0", "0.6.0", vec!["map", "video", "inspector"]),
        ] {
            let (git_url, rev) = write_backend(dir_name, version, &features)?;
            let manifest = manifest_for(&git_url, &rev);
            let tables = smol::block_on(super::resolved_forward_tables(
                &facts,
                &manifest,
                tempdir.path(),
                &["waterui-apple"],
            ))
            .expect("the probe resolves the pinned fixture");
            let table = &tables["waterui-apple"];
            for feature in &features {
                assert!(table.contains(*feature), "{version} must declare {feature}");
            }
            assert_eq!(
                table.contains("inspector"),
                features.contains(&"inspector"),
                "the learned {version} table must match its fixture"
            );
        }

        // Failure direction: the probe cannot resolve → the error propagates
        // with its context instead of the unfiltered set going out.
        let missing = tempdir.path().join("apple-missing");
        let manifest = manifest_for(
            &format!("file://{}", missing.display()),
            "0000000000000000000000000000000000000000",
        );
        let error = smol::block_on(super::resolved_forward_tables(
            &facts,
            &manifest,
            tempdir.path(),
            &["waterui-apple"],
        ))
        .expect_err("an unresolvable probe must fail, not fall back");
        assert!(
            error.to_string().contains("resolve"),
            "the error must name the resolution that failed: {error}"
        );
        Ok(())
    }

    /// All-features resolution reached the optional dependency and its
    /// declared feature, plus the target- and build-scoped path deps —
    /// with no target filter.
    fn assert_all_features_resolved(metadata: &cargo_metadata::Metadata) {
        let resolve = metadata.resolve.as_ref().unwrap();
        let optdep_node = resolve
            .nodes
            .iter()
            .find(|node| {
                metadata
                    .packages
                    .iter()
                    .any(|package| package.id == node.id && package.name == "optdep")
            })
            .expect("optdep is in the resolved graph");
        assert!(
            optdep_node.features.iter().any(|f| f.as_str() == "feature"),
            "all-features enabled the optional dep's feature"
        );
        for name in ["targetdep", "builddep"] {
            assert!(
                metadata.packages.iter().any(|package| package.name == name),
                "{name} resolved without a target filter"
            );
        }
    }

    /// The manifest the probe-liveness test resolves — an optional dep
    /// and its feature, plus target- and build-scoped path deps.
    fn probe_scoped_manifest() -> cargo_toml::Manifest<()> {
        let mut manifest = cargo_toml::Manifest::<()> {
            package: Some(cargo_toml::Package::new(
                "probe-app".to_string(),
                super::cargo_semver("0.1.0"),
            )),
            ..Default::default()
        };
        manifest.features.insert(
            "all".to_string(),
            vec!["dep:optdep".to_string(), "optdep/feature".to_string()],
        );
        manifest.dependencies.insert(
            "optdep".to_string(),
            cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                path: Some("optdep".to_string()),
                optional: true,
                ..Default::default()
            })),
        );
        manifest
            .target
            .entry("cfg(target_os = \"macos\")".to_string())
            .or_default()
            .dependencies
            .insert(
                "targetdep".to_string(),
                cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                    path: Some("targetdep".to_string()),
                    ..Default::default()
                })),
            );
        manifest.build_dependencies.insert(
            "builddep".to_string(),
            cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                path: Some("builddep".to_string()),
                ..Default::default()
            })),
        );
        manifest
    }

    /// The probe's owned directory keeps its manifest on disk while its
    /// `metadata` is consumed — canonicalizing a resolved package's
    /// manifest path must not find the probe already deleted.
    #[test]
    fn apple_source_patches_probe_directory_outlives_metadata() -> std::io::Result<()> {
        let tempdir = tempdir().expect("temporary probe fixture dir");
        let host = crate::toolchain::Host::current()
            .with_env("CARGO_HOME", tempdir.path().join("cargo-home"))
            .with_env("CARGO_NET_OFFLINE", "true");

        let base_dir = tempdir.path().join("base");
        std::fs::create_dir_all(&base_dir)?;
        write_fixture_crate(&base_dir.join("optdep"), "optdep", &["feature"]);
        write_fixture_crate(&base_dir.join("targetdep"), "targetdep", &[]);
        write_fixture_crate(&base_dir.join("builddep"), "builddep", &[]);

        let manifest = probe_scoped_manifest();

        let probe = smol::block_on(super::resolve_generated_probe(
            &host,
            &manifest,
            &base_dir,
            &[],
            cargo_metadata::CargoOpt::AllFeatures,
        ))?;
        let probe_dir = probe.directory().to_path_buf();
        assert!(
            probe_dir.join("Cargo.toml").is_file(),
            "the probe manifest exists while the probe is alive"
        );
        assert_all_features_resolved(&probe.metadata);
        assert!(
            manifest.features.contains_key("all"),
            "the input manifest's feature table is untouched"
        );
        drop(probe);
        assert!(
            !probe_dir.exists(),
            "the owned probe directory is gone once the probe drops"
        );
        Ok(())
    }

    fn backdate_tree(root: &Path) {
        let past = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let _ = filetime::set_file_mtime(&path, past);
                }
            }
        }
    }

    fn probe_cache_fixture_manifest() -> cargo_toml::Manifest<()> {
        let mut manifest = cargo_toml::Manifest::<()>::default();
        let mut package =
            cargo_toml::Package::new("probe-cache-app".to_string(), super::cargo_semver("0.1.0"));
        package.edition = cargo_toml::Inheritable::Set(cargo_toml::Edition::E2024);
        manifest.package = Some(package);
        manifest.dependencies.insert(
            "useddep".to_string(),
            cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                path: Some("useddep".to_string()),
                ..Default::default()
            })),
        );
        manifest
            .patch
            .entry("crates-io".to_string())
            .or_default()
            .insert(
                "unusedpatch".to_string(),
                cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                    path: Some("unusedpatch".to_string()),
                    ..Default::default()
                })),
            );
        manifest
    }

    #[test]
    fn project_source_patches_reuses_settled_projection_and_invalidates_inputs()
    -> std::io::Result<()> {
        let tempdir = tempdir().expect("temporary probe cache fixture dir");
        let project_root = tempdir.path().join("project");
        let base_dir = tempdir.path().join("managed/apple");
        let records = tempdir.path().join("facts");
        let cargo_home = tempdir.path().join("cargo-home");
        std::fs::create_dir_all(&project_root)?;
        std::fs::create_dir_all(&base_dir)?;

        write_fixture_crate(&base_dir.join("useddep"), "useddep", &[]);
        write_fixture_crate(&base_dir.join("unusedpatch"), "unusedpatch", &[]);
        std::fs::write(base_dir.join("Cargo.lock"), "# initial lock\nversion = 4\n")?;

        let base_manifest = probe_cache_fixture_manifest();
        backdate_tree(tempdir.path());

        let live_host = crate::toolchain::Host::current()
            .with_env("CARGO_HOME", &cargo_home)
            .with_env("CARGO_NET_OFFLINE", "true");
        let run_projection = || -> std::io::Result<cargo_toml::Manifest<()>> {
            let facts =
                crate::project_model::facts::Facts::new(&live_host, &project_root, &records)
                    .expect("construct facts");
            let mut manifest = base_manifest.clone();
            smol::block_on(super::project_source_patches(
                &facts,
                &mut manifest,
                &base_dir,
            ))?;
            Ok(manifest)
        };

        let first_manifest = run_projection()?;
        assert!(
            first_manifest.patch.is_empty(),
            "unused path patch must be projected out on first resolve: {:?}",
            first_manifest.patch
        );

        // A fresh Facts instance on the same inputs replays the recorded
        // projection without creating a new probe directory under `base_dir/target`.
        let target_dir = base_dir.join("target");
        if target_dir.exists() {
            std::fs::remove_dir_all(&target_dir)?;
        }
        let replay_manifest = run_projection()?;
        assert_eq!(replay_manifest.patch, first_manifest.patch);
        assert!(
            !target_dir.exists(),
            "replayed projection must not create a new probe directory under {}",
            target_dir.display()
        );

        // Editing the managed Cargo.lock must invalidate the record and re-run the probe.
        std::fs::write(base_dir.join("Cargo.lock"), "# edited lock\nversion = 4\n")?;
        backdate_tree(&base_dir);
        let _ = run_projection()?;
        assert!(
            target_dir.exists(),
            "editing Cargo.lock must invalidate the cached projection and run the probe"
        );

        // Editing an unused patch target's Cargo.toml must also invalidate.
        std::fs::remove_dir_all(&target_dir)?;
        std::fs::write(
            base_dir.join("unusedpatch/Cargo.toml"),
            "[package]\nname = \"unusedpatch\"\nversion = \"0.2.0\"\nedition = \"2024\"\n",
        )?;
        backdate_tree(&base_dir.join("unusedpatch"));
        let _ = run_projection()?;
        assert!(
            target_dir.exists(),
            "editing a patch target manifest must invalidate the cached projection"
        );

        // Editing Cargo configuration in the project chain must also invalidate.
        std::fs::remove_dir_all(&target_dir)?;
        std::fs::create_dir_all(project_root.join(".cargo"))?;
        std::fs::write(project_root.join(".cargo/config.toml"), "# config change\n")?;
        backdate_tree(&project_root.join(".cargo"));
        let _ = run_projection()?;
        assert!(
            target_dir.exists(),
            "adding .cargo/config.toml must invalidate the cached projection"
        );
        Ok(())
    }

    /// The manifest the probe-preparation test isolates — the same
    /// dependency shapes as the liveness fixture plus every product and a
    /// `patch` row.
    fn probe_isolation_manifest() -> cargo_toml::Manifest<()> {
        let mut manifest = cargo_toml::Manifest::<()> {
            package: Some(cargo_toml::Package::new(
                "probe-app".to_string(),
                super::cargo_semver("0.1.0"),
            )),
            ..Default::default()
        };
        manifest.features.insert(
            "all".to_string(),
            vec!["dep:optdep".to_string(), "optdep/feature".to_string()],
        );
        manifest.dependencies.insert(
            "optdep".to_string(),
            cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                path: Some("deps/optdep".to_string()),
                optional: true,
                ..Default::default()
            })),
        );
        manifest.build_dependencies.insert(
            "builddep".to_string(),
            cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                path: Some("deps/builddep".to_string()),
                ..Default::default()
            })),
        );
        manifest
            .target
            .entry("cfg(target_os = \"macos\")".to_string())
            .or_default()
            .dependencies
            .insert(
                "targetdep".to_string(),
                cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                    path: Some("deps/targetdep".to_string()),
                    ..Default::default()
                })),
            );
        manifest
            .patch
            .entry("crates-io".to_string())
            .or_default()
            .insert(
                "patchdep".to_string(),
                cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                    path: Some("deps/patchdep".to_string()),
                    ..Default::default()
                })),
            );
        for product in [
            ("main.rs", &mut manifest.bin),
            ("tests.rs", &mut manifest.test),
            ("bench.rs", &mut manifest.bench),
            ("ex.rs", &mut manifest.example),
        ] {
            product.1.push(cargo_toml::Product {
                name: Some("probe-app".to_string()),
                path: Some(format!("src/{}", product.0)),
                ..Default::default()
            });
        }
        manifest
    }

    /// The probe crate is an isolated copy: the caller's feature table
    /// survives verbatim, every relative path is absolutized, the stub
    /// library is the only product, and the managed lock seed is copied —
    /// all before any `cargo` run. The input manifest is untouched.
    #[test]
    fn apple_source_patches_probe_preparation_isolates_the_manifest() -> std::io::Result<()> {
        fn detail(dependency: &cargo_toml::Dependency) -> &cargo_toml::DependencyDetail {
            match dependency {
                cargo_toml::Dependency::Detailed(detail) => detail.as_ref(),
                _ => panic!("expected a detailed dependency"),
            }
        }
        let tempdir = tempdir().expect("temporary probe fixture dir");
        let base_dir = tempdir.path().join("base");
        std::fs::create_dir_all(&base_dir)?;

        // A small valid lockfile seed — the probe must copy it
        // byte-for-byte.
        let seed_lock = "version = 4\n\n[[package]]\nname = \"dep\"\nversion = \"0.0.0\"\n";
        std::fs::write(base_dir.join("Cargo.lock"), seed_lock)?;

        let manifest = probe_isolation_manifest();
        let original = manifest.clone();

        let (_, probe_toml) = super::prepare_probe_manifest(&manifest, &base_dir, &["optdep"])?;
        let probe = smol::block_on(super::write_generated_probe(&probe_toml, &base_dir))?;
        let probe_manifest: cargo_toml::Manifest<()> =
            toml::from_str(&std::fs::read_to_string(probe.path().join("Cargo.toml"))?)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;

        assert_eq!(
            probe_manifest.features, manifest.features,
            "feature table verbatim"
        );
        let abs = |path: &Option<String>| {
            assert!(std::path::Path::new(path.as_deref().unwrap()).is_absolute());
        };
        abs(&detail(&probe_manifest.dependencies["optdep"]).path);
        abs(&detail(&probe_manifest.build_dependencies["builddep"]).path);
        abs(&detail(
            &probe_manifest.target["cfg(target_os = \"macos\")"].dependencies["targetdep"],
        )
        .path);
        abs(&detail(&probe_manifest.patch["crates-io"]["patchdep"]).path);
        assert!(
            !detail(&probe_manifest.dependencies["optdep"]).optional,
            "the unresolved target is non-optional in the probe"
        );
        assert!(probe_manifest.lib.is_some(), "the stub library is declared");
        assert!(
            probe_manifest.bin.is_empty()
                && probe_manifest.test.is_empty()
                && probe_manifest.bench.is_empty()
                && probe_manifest.example.is_empty()
        );
        assert_eq!(
            std::fs::read(probe.path().join("Cargo.lock"))?,
            seed_lock.as_bytes(),
            "the managed lock seed is copied byte-for-byte"
        );
        assert_eq!(manifest, original, "the input manifest is untouched");
        assert!(
            !base_dir.join("Cargo.toml").exists(),
            "no Cargo.toml was written to the real crate dir"
        );
        Ok(())
    }

    /// A fake checkout patching `waterui-core` to its own `core/`, and a
    /// project beside it at `app/` with the given `Cargo.toml`, returning the
    /// Apple companion's context and directory.
    fn patched_project_companion(
        directory: &Path,
        project_manifest: &str,
    ) -> (TemplateContext, PathBuf) {
        let checkout = directory.join("waterui");
        write_fake_framework_checkout(&checkout, super::FORWARDED_FEATURES);
        let root_manifest = checkout.join("Cargo.toml");
        let mut text = std::fs::read_to_string(&root_manifest).expect("checkout manifest");
        text.push_str("\n[patch.crates-io]\nwaterui-core = { path = \"core\" }\n");
        std::fs::write(&root_manifest, text).expect("checkout patch table");
        write_fixture_crate(&checkout.join("core"), "waterui-core", &[]);
        let app = directory.join("app");
        std::fs::create_dir_all(&app).expect("project dir");
        let manifest: cargo_toml::Manifest<()> =
            toml::from_str::<cargo_toml::Manifest<()>>(project_manifest).expect("project manifest");
        std::fs::write(
            app.join("Cargo.toml"),
            toml::to_string(&manifest).expect("serialize project manifest"),
        )
        .expect("project manifest");
        std::fs::create_dir_all(app.join("src")).expect("project src");
        std::fs::write(app.join("src/lib.rs"), "// fixture\n").expect("project lib");
        // `patched_project_*` callers declare patch rows into `vendor/` —
        // the probe's `cargo metadata` validates each location is a real
        // crate before the projection decides whether it stays.
        write_fixture_crate(&app.join("vendor/forked"), "forked", &[]);
        write_fixture_crate(&app.join("vendor/own-fork"), "own-fork", &[]);
        write_fixture_crate(&directory.join("elsewhere/core"), "waterui-core", &[]);
        let companion_dir = directory.join("managed_backends/apple-companion");
        let ctx = ctx(Some(checkout), Some(companion_dir.clone()), Some(app));
        (ctx, companion_dir)
    }

    /// The Apple companion roots its own workspace, so the project's `[patch]`
    /// entries reach it only by being copied: every source key, `path`
    /// entries made absolute, merged with the checkout's, and an entry the
    /// project spells differently from the checkout but resolving to the same
    /// directory kept once (#1997).
    #[test]
    fn apple_companion_scaffold_merges_the_projects_patches_with_the_frameworks() {
        // A space-bearing tempdir exercises the URL escaping the git
        // fixture path needs.
        let tempdir = tempfile::Builder::new()
            .prefix("source patches ")
            .tempdir()
            .expect("temporary companion scaffold dir");
        // The git-source patch keeps a real local repo: `cargo metadata`
        // resolves `git` dependencies by cloning the source, so only a
        // `file://` remote stays offline.
        let fork_repo = tempdir.path().join("fork-repo");
        write_fixture_crate(&fork_repo, "forked", &[]);
        probe_git(&fork_repo, &["init", "-b", "fixture"]).expect("init fork repo");
        crate::framework::test_fixtures::git_commit_all(&fork_repo, "fixture")
            .expect("commit fork repo");
        let fork_url = url::Url::from_directory_path(&fork_repo)
            .expect("a tempdir path is a valid directory URL")
            .to_string();
        let mut manifest = toml::toml! {
            [package]
            name = "waterui_test"
            version = "0.1.0"

            [patch.crates-io]
            waterui-core = { path = "../waterui/core" }
            own-fork = { path = "vendor/own-fork" }

            [dependencies]
            waterui-core = "*"
            own-fork = "*"
        };
        manifest["patch"].as_table_mut().unwrap().insert(
            fork_url.clone(),
            toml::Value::Table(toml::toml!(forked = { path = "vendor/forked" })),
        );
        let mut forked = toml::Table::new();
        forked.insert("git".to_string(), toml::Value::String(fork_url.clone()));
        manifest["dependencies"]
            .as_table_mut()
            .unwrap()
            .insert("forked".to_string(), toml::Value::Table(forked));
        let (ctx, companion_dir) = patched_project_companion(
            tempdir.path(),
            &toml::to_string(&manifest).expect("serialize project manifest"),
        );

        smol::block_on(crate::templates::apple_companion::scaffold(
            &test_facts(&companion_dir),
            &companion_dir,
            &ctx,
            "app-apple",
        ))
        .expect("the Apple companion scaffold should succeed");

        let manifest = std::fs::read_to_string(companion_dir.join("Cargo.toml"))
            .expect("companion Cargo.toml should be written")
            .parse::<toml::Table>()
            .expect("companion Cargo.toml should parse");
        let patch = &manifest["patch"];
        let app = tempdir.path().join("app");
        assert_eq!(
            patch["crates-io"]["own-fork"]["path"].as_str(),
            Some(normalize_path_for_config(&app.join("vendor/own-fork")).as_str()),
            "the project's path patch resolves from outside the project"
        );
        assert_eq!(
            patch[fork_url.as_str()]["forked"]["path"].as_str(),
            Some(normalize_path_for_config(&app.join("vendor/forked")).as_str()),
            "a git-source table of the project is carried too"
        );
        assert_eq!(
            patch["crates-io"]["waterui-core"]["path"].as_str(),
            Some(normalize_path_for_config(&tempdir.path().join("waterui").join("core")).as_str()),
            "the entry both name is the framework's"
        );
        assert!(
            patch["crates-io"].get("waterui-apple").is_some(),
            "the checkout's member entries stay"
        );
    }

    /// A project that patches a crate the framework also patches, to another
    /// source, overrides the framework's entry, as the project's own build
    /// does: Cargo takes `[patch]` from the root manifest.
    #[test]
    fn apple_companion_scaffold_takes_the_projects_entry_over_the_frameworks() {
        let tempdir = tempdir().expect("temporary companion scaffold dir");
        let (ctx, companion_dir) = patched_project_companion(
            tempdir.path(),
            "[package]\nname = \"waterui_test\"\nversion = \"0.1.0\"\n\n\
             [patch.crates-io]\nwaterui-core = { path = \"../elsewhere/core\" }\n\n\
             [dependencies]\nwaterui-core = \"*\"\n",
        );

        smol::block_on(crate::templates::apple_companion::scaffold(
            &test_facts(&companion_dir),
            &companion_dir,
            &ctx,
            "app-apple",
        ))
        .expect("the Apple companion scaffold should succeed");

        let manifest = std::fs::read_to_string(companion_dir.join("Cargo.toml"))
            .expect("companion Cargo.toml should be written")
            .parse::<toml::Table>()
            .expect("companion Cargo.toml should parse");
        assert_eq!(
            manifest["patch"]["crates-io"]["waterui-core"]["path"].as_str(),
            Some(
                normalize_path_for_config(&tempdir.path().join("app").join("../elsewhere/core"))
                    .as_str()
            ),
            "the project's entry replaces the framework's"
        );
    }

    /// The `gpu-allocator` entry `waterui-winui` needs is the framework's
    /// side of the merge: a project pinning the crate itself keeps its pin.
    #[test]
    fn winui_scaffold_keeps_a_projects_gpu_allocator_patch() {
        let tempdir = tempdir().expect("temporary project dir");
        std::fs::write(
            tempdir.path().join("Cargo.toml"),
            "[package]\nname = \"waterui_test\"\nversion = \"0.1.0\"\n\n\
             [patch.crates-io]\n\
             gpu-allocator = { git = \"https://github.com/Traverse-Research/gpu-allocator\", rev = \"project-rev\" }\n",
        )
        .expect("project manifest");
        let mut ctx = ctx(None, None, Some(tempdir.path().to_path_buf()));
        ctx.framework = dev_framework();
        let manifest = crate::templates::winui::rendered_outputs(&ctx, "waterui-test-winui")
            .expect("winui outputs should render")
            .into_iter()
            .find_map(|(path, content)| {
                (path == std::path::Path::new("Cargo.toml"))
                    .then(|| String::from_utf8(content).expect("Cargo.toml must be UTF-8"))
            })
            .expect("winui Cargo.toml output should exist");
        let manifest: toml::Value = toml::from_str(&manifest).expect("winui manifest must parse");

        let gpu_allocator = &manifest["patch"]["crates-io"]["gpu-allocator"];
        assert_eq!(
            gpu_allocator["git"].as_str(),
            Some("https://github.com/Traverse-Research/gpu-allocator")
        );
        assert_eq!(gpu_allocator["rev"].as_str(), Some("project-rev"));
    }

    #[test]
    fn apple_companion_declares_minimal_cef_helper_for_chromium() {
        let tempdir = tempdir().expect("temporary companion scaffold dir");
        write_fake_framework_checkout(&tempdir.path().join("waterui"), super::FORWARDED_FEATURES);
        let companion_dir = tempdir.path().join("managed_backends/apple-companion");
        let ctx = ctx(
            Some(tempdir.path().join("waterui")),
            Some(companion_dir.clone()),
            Some(tempdir.path().to_path_buf()),
        )
        .with_browser(BrowserTemplateContext::apple_managed(Some(
            ResolvedWebViewBackend::Cef,
        )));

        smol::block_on(crate::templates::apple_companion::scaffold(
            &test_facts(&companion_dir),
            &companion_dir,
            &ctx,
            "chromium-apple",
        ))
        .expect("the Chromium companion scaffold should succeed");

        let manifest = std::fs::read_to_string(companion_dir.join("Cargo.toml"))
            .expect("companion Cargo.toml should be written")
            .parse::<toml::Table>()
            .expect("companion Cargo.toml should parse");
        let bins = manifest["bin"]
            .as_array()
            .expect("the CEF companion should declare binaries");
        assert_eq!(bins.len(), 2);
        assert_eq!(
            bins[0]["name"].as_str(),
            Some(crate::apple::platform::APPLE_ENTRY_BINARY_NAME)
        );
        assert_eq!(bins[1]["name"].as_str(), Some("chromium-apple-cef-helper"));
        assert_eq!(
            bins[1]["path"].as_str(),
            Some("src/bin/waterui-cef-helper.rs")
        );

        let helper = std::fs::read_to_string(companion_dir.join("src/bin/waterui-cef-helper.rs"))
            .expect("CEF helper source should be written");
        assert!(helper.contains("waterui_browser_cef::run_packaged_subprocess"));

        assert!(helper.contains("#[cfg(target_os = \"macos\")]"));
        assert!(helper.contains(
            "compile_error!(\"The Apple CEF subprocess helper requires a macOS target\")"
        ));

        let main_bin = std::fs::read_to_string(companion_dir.join("src/bin/waterui-apple-main.rs"))
            .expect("apple main source should be written");
        assert!(main_bin.contains("waterui_browser_cef::initialize_macos_application"));
        assert!(main_bin.contains("waterui_browser_cef::initialize_sandbox_early"));
        let browser = &manifest["target"]["cfg(target_os = \"macos\")"]["dependencies"]["waterui-browser-cef"];
        assert_eq!(
            browser["default-features"].as_bool(),
            Some(false),
            "the CEF dependency must not pull the engine's default features"
        );
        let features = browser["features"]
            .as_array()
            .expect("CEF dependency features should be an array");
        assert!(
            features
                .iter()
                .any(|feature| feature.as_str() == Some("cef-runtime")),
            "the CEF dependency must enable the cef-runtime feature: {features:?}"
        );
    }

    #[test]
    fn hydrolysis_main_installs_the_cef_application_only_with_a_cef_engine() {
        // CEF's macOS runtime cannot initialize until the process's
        // `NSApplication` is a `CefAppProtocol` subclass and the sandbox has
        // started; both must happen at entry, before `app(env)` installs the
        // engine. The generated main carries the calls exactly when the
        // application linked `waterui-browser-cef`.
        let main_rs = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &all_os_browser(project_ctx(), false, Some(ResolvedWebViewBackend::Cef)),
            "waterui-test-hydrolysis",
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("src/main.rs"))
                .then(|| String::from_utf8(content).expect("src/main.rs must be UTF-8"))
        })
        .expect("hydrolysis src/main.rs output should exist");
        assert!(main_rs.contains("fn initialize_cef_runtime()"));
        assert!(main_rs.contains("waterui_browser_cef::initialize_sandbox_early"));
        assert!(main_rs.contains("waterui_browser_cef::initialize_macos_application"));
        // Every generated entry — the preview, preview-test, MCP and plain
        // run mains — calls the initializer first, since each mounts the
        // same `app(env)` that installs the engine.
        for (entry, rest) in main_rs.split("fn main()").enumerate() {
            if entry == 0 {
                continue;
            }
            assert!(
                rest.trim_start_matches(char::is_whitespace)
                    .strip_prefix('{')
                    .is_some_and(|body| body
                        .trim_start_matches(char::is_whitespace)
                        .starts_with("initialize_cef_runtime();")),
                "a generated main does not call initialize_cef_runtime first: {rest}"
            );
        }

        let without_cef = crate::templates::hydrolysis::rendered_outputs_with_painters(
            &project_ctx(),
            "waterui-test-hydrolysis-nocef",
        )
        .expect("hydrolysis outputs should render")
        .into_iter()
        .find_map(|(path, content)| {
            (path == std::path::Path::new("src/main.rs"))
                .then(|| String::from_utf8(content).expect("src/main.rs must be UTF-8"))
        })
        .expect("hydrolysis src/main.rs output should exist");
        assert!(!without_cef.contains("initialize_cef_runtime"));
        assert!(!without_cef.contains("waterui_browser_cef::initialize_sandbox_early"));
        assert!(!without_cef.contains("waterui_browser_cef::initialize_macos_application"));
    }

    #[test]
    fn generated_hydrolysis_host_entrypoints_enforce_compile_time_capability_gate() {
        let outputs = super::hydrolysis::rendered_outputs_with_painters(
            &project_ctx(),
            "waterui-test-hydrolysis-gate",
        )
        .expect("hydrolysis outputs should render");
        for relative in ["src/main.rs", "src/lib.rs"] {
            let source = outputs
                .iter()
                .find_map(|(path, content)| {
                    (path == Path::new(relative))
                        .then(|| String::from_utf8(content.clone()).expect("UTF-8 source"))
                })
                .unwrap_or_else(|| panic!("hydrolysis {relative} output should exist"));
            syn::parse_file(&source)
                .unwrap_or_else(|error| panic!("generated {relative} must parse: {error}"));
            assert!(
                source.contains("const _: () = hydrolysis::assert_host_capabilities();"),
                "generated {relative} must invoke the compile-time capability gate:\n{source}"
            );
        }
    }

    /// The companion is rendered on hosts that cannot build for Apple — the
    /// font scan reads its manifest everywhere — so a render without the
    /// Apple pieces names no `waterui-apple` edge and no entry binary.
    #[test]
    fn apple_companion_without_apple_pieces_emits_no_apple_dependency() {
        let tempdir = tempdir().expect("temporary companion scaffold dir");
        write_fake_framework_checkout(&tempdir.path().join("waterui"), super::FORWARDED_FEATURES);
        let companion_dir = tempdir.path().join("managed_backends/apple-companion");
        let ctx = ctx(
            Some(tempdir.path().join("waterui")),
            Some(companion_dir.clone()),
            Some(tempdir.path().to_path_buf()),
        )
        .with_apple_pieces(false);

        smol::block_on(crate::templates::apple_companion::scaffold(
            &test_facts(&companion_dir),
            &companion_dir,
            &ctx,
            "app-apple",
        ))
        .expect("a companion render without the Apple pieces should succeed");

        let manifest = std::fs::read_to_string(companion_dir.join("Cargo.toml"))
            .expect("companion Cargo.toml should be written")
            .parse::<toml::Table>()
            .expect("companion Cargo.toml should parse");
        assert!(
            manifest["dependencies"].get("waterui-apple").is_none(),
            "a companion without the Apple pieces must not depend on waterui-apple"
        );
        assert!(
            manifest
                .get("bin")
                .and_then(toml::Value::as_array)
                .is_none_or(Vec::is_empty),
            "a companion without the Apple pieces declares no entry-owning binary"
        );

        let lib = std::fs::read_to_string(companion_dir.join("src/lib.rs"))
            .expect("companion lib.rs should be written");
        // Parse the generated Rust and inspect its items structurally:
        // comments name these macros legitimately, so a text search cannot
        // tell an invocation from prose.
        let file = syn::parse_file(&lib).expect("the generated companion lib.rs must parse");
        let invoked = |wanted: &[&str]| {
            file.items.iter().any(|item| {
                matches!(item, syn::Item::Macro(item_macro)
                    if item_macro.mac.path.segments.len() == wanted.len()
                        && item_macro
                            .mac
                            .path
                            .segments
                            .iter()
                            .zip(wanted)
                            .all(|(segment, name)| segment.ident == *name))
            })
        };
        assert!(
            invoked(&["waterui_apple", "export_app"]),
            "the companion always carries the waterui_apple::export_app! invocation"
        );
        assert!(
            lib.contains("#[cfg(target_vendor = \"apple\")]\nwaterui_apple::export_app!(app);"),
            "the export is gated on the Apple target, so a non-Apple build of \
             the same source names no waterui-apple symbol:\n{lib}"
        );
        let app_shim = file.items.iter().any(|item| {
            let syn::Item::Fn(item_fn) = item else {
                return false;
            };
            let syn::ReturnType::Type(_, output) = &item_fn.sig.output else {
                return false;
            };
            item_fn.sig.ident == "app"
                && item_fn.sig.inputs.len() == 1
                && matches!(
                    item_fn.sig.inputs.first(),
                    Some(syn::FnArg::Typed(arg)) if matches!(
                        arg.ty.as_ref(),
                        syn::Type::Path(path) if path.path.is_ident("Environment")
                    )
                )
                && matches!(
                    output.as_ref(),
                    syn::Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "App")
                )
        });
        assert!(
            app_shim,
            "the app(env) -> App<impl Windows> shim the export_app!() expansion calls must exist"
        );
    }

    #[test]
    fn companion_lockfile_seed_follows_the_project_lockfile() {
        let tempdir = tempdir().expect("temporary companion seed dir");
        let project_lock = tempdir.path().join("Cargo.lock");
        let companion_dir = tempdir.path().join("managed_backends/apple-companion");
        std::fs::create_dir_all(&companion_dir).expect("companion dir");
        let managed_lock = companion_dir.join("Cargo.lock");
        let seed = || {
            smol::block_on(crate::templates::seed_lockfile(
                &companion_dir,
                &project_lock,
                None,
            ))
            .expect("seeding the managed lockfile should succeed");
        };
        // The seed path parses the recorded resolutions, so the fixtures are
        // real lockfiles. The managed lock is compared as a package set: the
        // seed writes `cargo_lock`'s own emit layout, not the fixture's.
        let lock = |name: &str, version: &str| {
            format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n")
        };
        let packages = |lock: &str| -> std::collections::BTreeSet<(String, String)> {
            lock.parse::<cargo_lock::Lockfile>()
                .expect("fixture lockfile parses")
                .packages
                .into_iter()
                .map(|package| (package.name.to_string(), package.version.to_string()))
                .collect()
        };
        let managed =
            || packages(&std::fs::read_to_string(&managed_lock).expect("managed Cargo.lock"));
        let pins_v1 = lock("pins", "1.0.0");
        let pins_v1_with_companion =
            format!("{pins_v1}\n[[package]]\nname = \"companion-entries\"\nversion = \"0.1.0\"\n");
        let pins_v2 = lock("pins", "2.0.0");

        // No project lockfile: nothing to pin, the managed crate resolves on its own.
        seed();
        assert!(!managed_lock.exists());

        std::fs::write(&project_lock, &pins_v1).expect("project lock");
        seed();
        assert_eq!(managed(), packages(&pins_v1));

        // Cargo rewrote the managed lockfile (pruned the project's unused entries,
        // added the companion crate's own); unchanged seed inputs leave that
        // alone.
        std::fs::write(&managed_lock, &pins_v1_with_companion).expect("managed lock");
        seed();
        assert_eq!(
            std::fs::read_to_string(&managed_lock).expect("managed Cargo.lock"),
            pins_v1_with_companion
        );

        // The project re-resolved: the managed crate follows it — the new
        // `pins` pin takes the `^2` slot, while the previous lock's `^1`
        // entry is a different compatible range and stays beside it — and
        // the entries only the managed crate resolves stay put.
        std::fs::write(&project_lock, &pins_v2).expect("project lock");
        seed();
        assert_eq!(
            managed(),
            std::collections::BTreeSet::from([
                ("companion-entries".to_owned(), "0.1.0".to_owned()),
                ("pins".to_owned(), "1.0.0".to_owned()),
                ("pins".to_owned(), "2.0.0".to_owned()),
            ]),
            "the project's pin fills its range; a previous pin in another range stays seeded beside it"
        );

        // A managed lockfile that went missing is re-seeded from the current pins.
        std::fs::remove_file(&managed_lock).expect("remove managed lock");
        seed();
        assert_eq!(managed(), packages(&pins_v2));
    }

    /// A managed `Cargo.lock` Cargo already pruned into its own layout still
    /// reads as inputs-unchanged: the seed gate is the recorded project lock
    /// and canonical checksum, never the pruned output's equality with the
    /// seed — so a no-change run writes neither the lock nor the stamp
    /// (#2073).
    #[test]
    fn an_unchanged_seed_input_writes_nothing_over_the_pruned_lock() {
        let tempdir = tempdir().expect("temporary companion seed dir");
        let project_lock = tempdir.path().join("Cargo.lock");
        let companion_dir = tempdir.path().join("managed_backends/apple-companion");
        std::fs::create_dir_all(&companion_dir).expect("companion dir");
        let managed_lock = companion_dir.join("Cargo.lock");
        let seed = || {
            smol::block_on(crate::templates::seed_lockfile(
                &companion_dir,
                &project_lock,
                None,
            ))
            .expect("seeding the managed lockfile should succeed");
        };
        let lock = |name: &str, version: &str| {
            format!("[[package]]\nname = \"{name}\"\nversion = \"{version}\"\n")
        };
        std::fs::write(
            &project_lock,
            format!(
                "version = 4\n\n{}{}",
                lock("pins", "1.0.0"),
                lock("unused-dep", "0.4.0")
            ),
        )
        .expect("project lock");
        seed();

        // Cargo resolved the seed into its own layout: the project's unused
        // entries pruned and the managed crate's own package added — a lock
        // no seed-merge equality could recognise.
        let pruned = format!(
            "version = 4\n\n{}\n[[package]]\nname = \"companion-entries\"\nversion = \"0.1.0\"\n",
            lock("pins", "1.0.0")
        );
        std::fs::write(&managed_lock, &pruned).expect("pruned managed lock");
        let epoch =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&managed_lock)
            .expect("open managed lock")
            .set_modified(epoch)
            .expect("stamp managed lock mtime");

        seed();
        assert_eq!(
            std::fs::read_to_string(&managed_lock).expect("managed Cargo.lock"),
            pruned,
            "an unchanged seed input must not rewrite the managed lock"
        );
        assert_eq!(
            std::fs::metadata(&managed_lock)
                .expect("managed lock metadata")
                .modified()
                .expect("managed lock mtime"),
            epoch,
            "an unchanged seed input must leave the managed lock's mtime alone"
        );
    }

    /// An earlier `cargo metadata` run under a narrower feature set (or an
    /// older generated `Cargo.toml`) prunes inactive packages — such as
    /// `hyper-util`, `rustls-platform-verifier`, or `xcb` — from the managed
    /// `Cargo.lock`. Changing the feature selection or managed manifest must
    /// invalidate the seed stamp and restore those canonical `Water.lock` pins
    /// so Cargo never drifts off the channel lock, while repeating the same
    /// inputs still leaves the lockfile untouched (#1648).
    #[test]
    fn changed_features_or_managed_manifest_reseed_pruned_canonical_packages() {
        let tempdir = tempdir().expect("temporary companion seed dir");
        let checkout_dir = tempdir.path().join("checkout");
        let project_lock = tempdir.path().join("Cargo.lock");
        let managed_dir = tempdir.path().join("managed_backends/hydrolysis");
        std::fs::create_dir_all(&checkout_dir).expect("checkout dir");
        std::fs::create_dir_all(&managed_dir).expect("managed dir");

        let extra_canonical_packages = "\
\n[[package]]
name = \"hyper-util\"
version = \"0.1.20\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"

[[package]]
name = \"rustls-platform-verifier\"
version = \"0.7.0\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"

[[package]]
name = \"xcb\"
version = \"1.7.0\"
source = \"registry+https://github.com/rust-lang/crates.io-index\"
";
        write_local_checkout(&checkout_dir).expect("write local checkout");
        let existing_lock = std::fs::read_to_string(checkout_dir.join("Cargo.lock"))
            .expect("read local checkout Cargo.lock");
        std::fs::write(
            checkout_dir.join("Cargo.lock"),
            format!("{existing_lock}{extra_canonical_packages}"),
        )
        .expect("checkout Cargo.lock");
        std::fs::write(
            &project_lock,
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .expect("project Cargo.lock");
        std::fs::write(
            managed_dir.join("Cargo.toml"),
            "[package]\nname = \"managed\"\nversion = \"0.1.0\"\n",
        )
        .expect("managed Cargo.toml");

        let framework = smol::block_on(ResolvedFramework::for_local_checkout(
            &crate::toolchain::Host::current(),
            &checkout_dir,
        ))
        .expect("resolve local checkout framework");
        let canonical = smol::block_on(framework.canonical_lock(tempdir.path()))
            .expect("canonical lock loads")
            .expect("local checkout supplies canonical lock");

        let seed = |features: &[String]| {
            smol::block_on(crate::templates::seed_lockfile_for_features(
                &managed_dir,
                &project_lock,
                Some(&canonical),
                features,
            ))
            .expect("seed managed lockfile");
        };
        let managed_lock = managed_dir.join("Cargo.lock");
        let lock_names = || -> BTreeSet<String> {
            let lock: cargo_lock::Lockfile = std::fs::read_to_string(&managed_lock)
                .expect("read managed lock")
                .parse()
                .expect("parse managed lock");
            lock.packages
                .into_iter()
                .map(|p| p.name.as_str().to_owned())
                .collect()
        };

        // Initial seed with no extra features writes all canonical pins.
        seed(&[]);

        // Simulate Cargo pruning inactive feature packages out of managed Cargo.lock.
        let pruned = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n";
        std::fs::write(&managed_lock, pruned).expect("write pruned lock");

        // Enabling `video` changes the feature selection and restores the pruned canonical pins.
        let video_features = vec!["video".to_owned()];
        seed(&video_features);
        let names = lock_names();
        for expected in ["hyper-util", "rustls-platform-verifier", "xcb"] {
            assert!(
                names.contains(expected),
                "{expected} missing from {names:?}"
            );
        }

        // Repeating the exact same feature set writes nothing over the pruned lock.
        std::fs::write(&managed_lock, pruned).expect("write pruned lock again");
        seed(&video_features);
        assert_eq!(
            std::fs::read_to_string(&managed_lock).expect("lock stays pruned"),
            pruned
        );

        // Updating managed Cargo.toml invalidates the stamp and restores canonical pins again.
        std::fs::write(
            managed_dir.join("Cargo.toml"),
            "[package]\nname = \"managed\"\nversion = \"0.1.0\"\n[features]\nvideo = []\n",
        )
        .expect("update managed Cargo.toml");
        seed(&video_features);
        assert!(lock_names().contains("hyper-util"));
    }

    #[test]
    fn scaffold_seed_lockfile_preserves_feature_qualified_stamp() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let managed_dir = tempdir.path().join("managed");
        let project_lock = tempdir.path().join("project.lock");
        std::fs::create_dir_all(&managed_dir).expect("managed dir");
        std::fs::write(
            &project_lock,
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .expect("project Cargo.lock");
        std::fs::write(
            managed_dir.join("Cargo.toml"),
            "[package]\nname = \"managed\"\nversion = \"0.1.0\"\n[features]\ngpu = []\ndev = []\n",
        )
        .expect("managed Cargo.toml");

        let features = vec!["gpu".to_owned(), "dev".to_owned()];
        smol::block_on(crate::templates::seed_lockfile_for_features(
            &managed_dir,
            &project_lock,
            None,
            &features,
        ))
        .expect("initial feature-qualified seed");

        // Simulate Cargo rewriting `Cargo.lock` in its own layout.
        let managed_lock = managed_dir.join("Cargo.lock");
        let cargo_layout = "# This file is automatically @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n";
        std::fs::write(&managed_lock, cargo_layout).expect("write Cargo layout");

        // Unqualified scaffold seeding must leave both `Cargo.lock` and the
        // feature-qualified stamp intact so repeat runs never ping-pong.
        smol::block_on(crate::templates::seed_lockfile(
            &managed_dir,
            &project_lock,
            None,
        ))
        .expect("scaffold seed");
        assert_eq!(
            std::fs::read_to_string(&managed_lock).expect("lock after scaffold"),
            cargo_layout
        );

        // Repeat build with the same feature set also writes nothing.
        smol::block_on(crate::templates::seed_lockfile_for_features(
            &managed_dir,
            &project_lock,
            None,
            &features,
        ))
        .expect("repeat feature-qualified seed");
        assert_eq!(
            std::fs::read_to_string(&managed_lock).expect("lock after repeat build"),
            cargo_layout
        );
    }

    #[test]
    fn subset_seed_lockfile_for_features_preserves_superset_stamp() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let managed_dir = tempdir.path().join("managed");
        let project_lock = tempdir.path().join("project.lock");
        std::fs::create_dir_all(&managed_dir).expect("managed dir");
        std::fs::write(
            &project_lock,
            "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n",
        )
        .expect("project Cargo.lock");
        std::fs::write(
            managed_dir.join("Cargo.toml"),
            "[package]\nname = \"managed\"\nversion = \"0.1.0\"\n[features]\ngpu = []\ndev = []\nmenu = []\nvideo = []\n",
        )
        .expect("managed Cargo.toml");

        let base_features = ["gpu".to_owned(), "dev".to_owned()];
        let expanded_features = vec!["gpu".to_owned(), "dev".to_owned(), "menu".to_owned()];
        smol::block_on(crate::templates::seed_lockfile_for_features(
            &managed_dir,
            &project_lock,
            None,
            &expanded_features,
        ))
        .expect("initial superset seed");

        let managed_lock = managed_dir.join("Cargo.lock");
        let cargo_layout = "# This file is automatically @generated by Cargo.\nversion = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n";
        std::fs::write(&managed_lock, cargo_layout).expect("write Cargo layout");

        // A narrower feature probe (and an empty feature list) must leave both
        // `Cargo.lock` and the superset stamp intact so multi-pass resolution
        // does not ping-pong `Cargo.lock` on repeat runs (#5555).
        for subset in [&base_features[..], &[][..], &expanded_features[..]] {
            smol::block_on(crate::templates::seed_lockfile_for_features(
                &managed_dir,
                &project_lock,
                None,
                subset,
            ))
            .expect("subset seed");
            assert_eq!(
                std::fs::read_to_string(&managed_lock).expect("lock after subset seed"),
                cargo_layout
            );
        }

        // Requesting a feature not covered by the superset stamp must re-seed.
        let disjoint = vec!["gpu".to_owned(), "video".to_owned()];
        smol::block_on(crate::templates::seed_lockfile_for_features(
            &managed_dir,
            &project_lock,
            None,
            &disjoint,
        ))
        .expect("uncovered feature seed");
        assert_ne!(
            std::fs::read_to_string(&managed_lock).expect("lock after uncovered feature"),
            cargo_layout
        );
    }

    /// A post-seed failure restores the `Cargo.lock`/`Cargo.lock.seed` pair
    /// to the bytes the run found — the stamp included. Restoring the lock
    /// alone would leave the stamp claiming the failed run's inputs already
    /// seeded, and the next prepare's `seed_lockfile` would early-return
    /// over a lock that no longer carries them.
    #[test]
    fn a_failed_post_seed_step_leaves_the_next_seed_to_rerun() {
        let tempdir = tempdir().expect("temporary companion seed dir");
        let project_lock = tempdir.path().join("Cargo.lock");
        let companion_dir = tempdir.path().join("managed_backends/apple-companion");
        std::fs::create_dir_all(&companion_dir).expect("companion dir");
        let managed_lock = companion_dir.join("Cargo.lock");
        let seed = || {
            smol::block_on(crate::templates::seed_lockfile(
                &companion_dir,
                &project_lock,
                None,
            ))
            .expect("seeding the managed lockfile should succeed");
        };
        let lock = |version: &str| {
            format!("version = 4\n\n[[package]]\nname = \"pins\"\nversion = \"{version}\"\n")
        };

        std::fs::write(&project_lock, lock("1.0.0")).expect("project lock");
        seed();
        let found_lock = std::fs::read(&managed_lock).expect("managed Cargo.lock");
        let found_stamp =
            std::fs::read(companion_dir.join(crate::templates::LOCKFILE_SEED)).expect("seed stamp");

        // The project re-pinned, the seed ran — and the post-seed
        // resolution failed, so the error path restores the pair the run
        // found.
        std::fs::write(&project_lock, lock("2.0.0")).expect("project lock");
        seed();
        smol::block_on(crate::templates::restore_seeded_lockfile(
            &companion_dir,
            Some(&found_lock),
            Some(&found_stamp),
        ))
        .expect("restoring the pre-seed pair should succeed");

        // The next prepare re-seeds: the restored stamp names the earlier
        // inputs, so the gate cannot pass for the new ones.
        seed();
        let reseeded: cargo_lock::Lockfile = std::fs::read_to_string(&managed_lock)
            .expect("managed Cargo.lock")
            .parse()
            .expect("the managed lock parses");
        let versions: Vec<String> = reseeded
            .packages
            .iter()
            .map(|package| package.version.to_string())
            .collect();
        assert_eq!(
            versions,
            ["2.0.0", "1.0.0"],
            "a restored stamp must not pass for the new inputs — the re-seed ran, and the restored `^1` pin keeps its own range beside the project's `^2`"
        );
    }

    /// A managed crate reached before the project first resolves — the
    /// create-time font scans build it before the application's own
    /// `Cargo.lock` exists — still receives the canonical lock's pins: a
    /// certified registry identity the index no longer offers, like the
    /// `waterkit-audio` release `waterui-ffi` requires, is a version Cargo
    /// may only keep when a lock records it (#1240).
    #[test]
    fn the_canonical_lock_seeds_a_managed_crate_without_a_project_lockfile() {
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let canonical_bytes = format!(
            "version = 4\n\n\
             [[package]]\nname = \"waterui\"\nversion = \"0.5.2\"\n\n\
             [[package]]\nname = \"waterkit-audio\"\nversion = \"0.1.4\"\nsource = \"{registry}\"\n\n\
             [[package]]\nname = \"project-only\"\nversion = \"3.0.0\"\nsource = \"{registry}\"\n"
        );
        let framework = crate::framework::test_fixtures::stable_framework_certifying(
            canonical_bytes.as_bytes(),
        );
        let canonical = framework
            .canonical_lock_of(canonical_bytes.into_bytes())
            .expect("the certified bytes make the canonical lock");

        smol::block_on(async {
            let dir = tempfile::tempdir().expect("temporary seed dir");
            let project_lock = dir.path().join("Cargo.lock");
            let crate_dir = dir.path().join("managed_backends/apple-companion");
            smol::fs::create_dir_all(&crate_dir)
                .await
                .expect("companion dir");

            crate::templates::seed_lockfile(&crate_dir, &project_lock, Some(&canonical))
                .await
                .expect("seeding the managed lockfile should succeed");
            let seeded: cargo_lock::Lockfile =
                smol::fs::read_to_string(crate_dir.join("Cargo.lock"))
                    .await
                    .expect("the seeded Cargo.lock")
                    .parse()
                    .expect("the seeded lock parses");
            for pin in &canonical
                .lock()
                .expect("the canonical lock parses")
                .packages
            {
                assert!(
                    seeded.packages.contains(pin),
                    "the seed must carry the certified identity of {}",
                    pin.name
                );
            }

            // A project lockfile later appearing re-seeds on top of the
            // canonical pins rather than replacing them.
            smol::fs::write(
                &project_lock,
                format!(
                    "version = 4\n\n[[package]]\nname = \"application-entry\"\nversion = \"1.0.0\"\nsource = \"{registry}\"\n"
                ),
            )
            .await
            .expect("project lock");
            crate::templates::seed_lockfile(&crate_dir, &project_lock, Some(&canonical))
                .await
                .expect("re-seeding should succeed");
            let reseeded: cargo_lock::Lockfile =
                smol::fs::read_to_string(crate_dir.join("Cargo.lock"))
                    .await
                    .expect("the re-seeded Cargo.lock")
                    .parse()
                    .expect("the re-seeded lock parses");
            for pin in &canonical
                .lock()
                .expect("the canonical lock parses")
                .packages
            {
                assert!(
                    reseeded.packages.contains(pin),
                    "the re-seed keeps the certified identity of {}",
                    pin.name
                );
            }
            assert!(
                reseeded
                    .packages
                    .iter()
                    .any(|package| package.name.as_str() == "application-entry"),
                "the project's own pin joins the seed"
            );
        });
    }

    #[test]
    fn generated_companion_manifest_emits_only_linked_crate_types() {
        let temp = tempfile::tempdir().expect("temp dir");
        write_fake_framework_checkout(&temp.path().join("waterui"), super::FORWARDED_FEATURES);
        let project_root = temp.path().join("project");
        // The relative `waterui_path` resolves through the project root, so
        // it must exist for `project/../waterui` to land on the checkout.
        std::fs::create_dir_all(&project_root).expect("project root dir");
        let companion_dir = temp
            .path()
            .join("cache")
            .join("managed_backends")
            .join("apple-companion");
        let ctx = ctx(
            Some(PathBuf::from("../waterui")),
            Some(companion_dir.clone()),
            Some(project_root),
        );

        smol::block_on(crate::templates::apple_companion::scaffold(
            &test_facts(&companion_dir),
            &companion_dir,
            &ctx,
            "app-apple",
        ))
        .expect("the companion scaffold should succeed");

        let manifest = std::fs::read_to_string(companion_dir.join("Cargo.toml"))
            .expect("companion Cargo.toml should be written")
            .parse::<toml::Table>()
            .expect("companion Cargo.toml should parse");
        let crate_types = manifest["lib"]["crate-type"]
            .as_array()
            .expect("crate-type should be an array")
            .iter()
            .map(|value| value.as_str().expect("crate type should be a string"))
            .collect::<Vec<_>>();

        // Apple embedders link the staticlib, Android loads the cdylib, and
        // the entry-owning `waterui-apple-main` bin imports the companion
        // crate through the rlib — the dependency that carries both its
        // exports and its `#[link]` native declarations into the executable.
        assert_eq!(crate_types, ["staticlib", "cdylib", "rlib"]);
    }

    #[test]
    fn apple_scaffold_contains_no_swift_runtime_or_embedded_package() {
        let mut ctx = project_ctx();
        ctx.app_name = "WaterUIApp".to_string();
        let outputs = super::apple::rendered_outputs(&ctx).unwrap();
        let expected_path = PathBuf::from("WaterUIApp/WaterUIApp.entitlements");
        let expected = include_bytes!("../templates/apple/AppName/AppName.entitlements.tpl");
        assert_eq!(outputs, vec![(expected_path.clone(), expected.to_vec())]);
        let directory = tempdir().unwrap();
        smol::block_on(super::apple::scaffold(directory.path(), &ctx)).unwrap();
        assert_eq!(
            std::fs::read(directory.path().join(expected_path)).unwrap(),
            expected
        );
    }

    #[test]
    fn generated_native_build_script_has_no_swift_link_contract() {
        let temp = tempfile::tempdir().expect("temp dir");
        write_fake_framework_checkout(&temp.path().join("waterui"), super::FORWARDED_FEATURES);
        let companion_dir = temp.path().join("managed_backends").join("apple-companion");
        let project_root = temp.path().join("project");
        // The relative `waterui_path` resolves through the project root, so
        // it must exist for `project/../waterui` to land on the checkout.
        std::fs::create_dir_all(&project_root).expect("project root dir");
        let ctx = ctx(
            Some(PathBuf::from("../waterui")),
            Some(companion_dir.clone()),
            Some(project_root),
        );

        smol::block_on(crate::templates::apple_companion::scaffold(
            &test_facts(&companion_dir),
            &companion_dir,
            &ctx,
            "app-apple",
        ))
        .expect("the companion scaffold should succeed");

        let build_script = std::fs::read_to_string(companion_dir.join("build.rs"))
            .expect("companion build.rs should be written");
        assert!(!build_script.contains("waterui_swift_"));
        assert!(!build_script.contains("rustc-link-arg-cdylib"));
    }

    #[test]
    fn generated_manifests_keep_debug_info_off_for_dependencies() {
        let temp = tempfile::tempdir().expect("temp dir");
        write_fake_framework_checkout(&temp.path().join("waterui"), super::FORWARDED_FEATURES);
        let project_root = temp.path().join("project");
        // The relative `waterui_path` resolves through the project root, so
        // it must exist for `project/../waterui` to land on the checkout.
        std::fs::create_dir_all(&project_root).expect("project root dir");
        let companion_dir = temp
            .path()
            .join("cache")
            .join("managed_backends")
            .join("apple-companion");
        let ctx = ctx(
            Some(PathBuf::from("../waterui")),
            Some(companion_dir.clone()),
            Some(project_root),
        );

        smol::block_on(crate::templates::apple_companion::scaffold(
            &test_facts(&companion_dir),
            &companion_dir,
            &ctx,
            "app-apple",
        ))
        .expect("the companion scaffold should succeed");

        let manifest = std::fs::read_to_string(companion_dir.join("Cargo.toml"))
            .expect("companion Cargo.toml should be written")
            .parse::<toml::Table>()
            .expect("companion Cargo.toml should parse");
        let dev = &manifest["profile"]["dev"];

        // Generated crates declare `[workspace]`, so they inherit no profile and have
        // to carry this themselves.
        assert_eq!(dev["debug"].as_integer(), Some(1));
        assert_eq!(dev["package"]["*"]["debug"].as_bool(), Some(false));
        assert_eq!(dev["package"]["*"]["opt-level"].as_integer(), Some(2));
    }

    #[test]
    fn generated_manifests_carry_the_release_profile() {
        let temp = tempfile::tempdir().expect("temp dir");
        write_fake_framework_checkout(&temp.path().join("waterui"), super::FORWARDED_FEATURES);
        let project_root = temp.path().join("project");
        // The relative `waterui_path` resolves through the project root, so
        // it must exist for `project/../waterui` to land on the checkout.
        std::fs::create_dir_all(&project_root).expect("project root dir");
        let companion_dir = temp
            .path()
            .join("cache")
            .join("managed_backends")
            .join("apple-companion");
        let ctx = ctx(
            Some(PathBuf::from("../waterui")),
            Some(companion_dir.clone()),
            Some(project_root),
        );

        smol::block_on(crate::templates::apple_companion::scaffold(
            &test_facts(&companion_dir),
            &companion_dir,
            &ctx,
            "app-apple",
        ))
        .expect("the companion scaffold should succeed");

        let manifest = std::fs::read_to_string(companion_dir.join("Cargo.toml"))
            .expect("companion Cargo.toml should be written")
            .parse::<toml::Table>()
            .expect("companion Cargo.toml should parse");
        let release = &manifest["profile"]["release"];

        // Generated crates are their own workspace roots, so a plain
        // `cargo build --release` used to ship unoptimized, unstripped
        // artifacts — on Android, a libwaterui_app.so roughly 3x the size of
        // the same source built under the workspace release profile.
        assert_eq!(release["lto"].as_bool(), Some(true));
        assert_eq!(release["codegen-units"].as_integer(), Some(1));
        assert_eq!(release["opt-level"].as_integer(), Some(3));
        assert_eq!(release["strip"].as_bool(), Some(true));
        assert_eq!(release["panic"].as_str(), Some("abort"));
    }

    #[test]
    fn root_manifest_control_features_follow_framework_metadata() {
        for (declared, web) in [(false, false), (true, false), (true, true)] {
            let temp = tempfile::tempdir().expect("temp dir");
            let root = temp.path().join("project");
            let mut ctx = ctx(None, None, Some(root.clone()));
            let controls = ["slider", "stepper", "text-field", "toggle"];
            if declared {
                let mut selection: toml::Value =
                    toml::from_str(&toml::to_string(&ctx.framework).unwrap()).unwrap();
                selection["metadata"].as_table_mut().unwrap().insert(
                    "scaffold-features".to_string(),
                    toml::Value::try_from(controls).unwrap(),
                );
                ctx.framework = selection.try_into().unwrap();
            }
            if web {
                ctx.web_frontend_arg = Some("web".to_string());
            }
            smol::block_on(crate::templates::root::scaffold(&root, &ctx, "assets"))
                .expect("root scaffold should succeed");
            let manifest: toml::Table = std::fs::read_to_string(root.join("Cargo.toml"))
                .unwrap()
                .parse()
                .unwrap();
            let features = manifest["dependencies"]["waterui"]
                .get("features")
                .and_then(toml::Value::as_array)
                .map_or_default(|features| {
                    features
                        .iter()
                        .map(|feature| feature.as_str().unwrap())
                        .collect::<Vec<_>>()
                });
            let expected = if declared && !web {
                controls.to_vec()
            } else {
                Vec::new()
            };
            assert_eq!(features, expected);
        }
    }

    /// The scaffold enables the controls used by its form and counter; video
    /// is declared as the crate's own `video` feature and left off, because
    /// a hello-world plays no video.
    #[test]
    fn root_manifest_keeps_video_behind_an_opt_in_feature() {
        let temp = tempfile::tempdir().expect("temp dir");
        let project_root = temp.path().join("project");
        let ctx = ctx(None, None, Some(project_root.clone()));

        smol::block_on(crate::templates::root::scaffold(
            &project_root,
            &ctx,
            "assets",
        ))
        .expect("root scaffold should succeed");

        let rendered = std::fs::read_to_string(project_root.join("Cargo.toml"))
            .expect("root Cargo.toml should be written");
        let manifest = rendered
            .parse::<toml::Table>()
            .expect("root Cargo.toml should parse");

        let native_features =
            manifest["target"]["cfg(not(target_arch = \"wasm32\"))"]["dependencies"]["waterui"]
                .get("features")
                .and_then(toml::Value::as_array)
                .map_or_default(|features| {
                    features
                        .iter()
                        .map(|feature| feature.as_str().expect("feature name"))
                        .collect::<Vec<_>>()
                });
        assert_eq!(native_features, [] as [&str; 0]);
        assert_eq!(
            manifest["dependencies"]["waterui"]["default-features"].as_bool(),
            Some(false)
        );

        let video = manifest["features"][crate::templates::root::VIDEO_FEATURE]
            .as_array()
            .expect("video feature is declared")
            .iter()
            .map(|feature| feature.as_str().expect("feature name"))
            .collect::<Vec<_>>();
        assert_eq!(video, ["waterui/video"]);
        assert!(
            manifest["features"].get("dev").is_none(),
            "user manifests must not carry a dev dynamic_linking feature"
        );

        // The manifest documents the switch where the user will look for it.
        let comment_then_feature = rendered
            .lines()
            .skip_while(|line| !line.starts_with("# Video playback"))
            .find(|line| !line.starts_with('#'));
        assert_eq!(comment_then_feature, Some("video = [\"waterui/video\"]"));
        assert!(
            rendered.contains("--features video"),
            "manifest names the command that turns video on:\n{rendered}"
        );
    }

    /// The user's own packages escape the `\"*\"` override through per-package
    /// entries at the generated crate's own dev profile — unoptimized, with
    /// line tables — while `\"*\"` keeps every other dependency optimized and
    /// stripped.
    #[test]
    fn generated_profiles_override_the_project_packages() {
        let project_packages = BTreeSet::from(["my_app".to_string(), "my_path_dep".to_string()]);
        let profiles = generated_profiles(Some(&project_packages)).expect("a set is provided");
        let dev = profiles.dev.expect("the dev profile exists");

        let star = dev
            .package
            .get("*")
            .and_then(toml::Value::as_table)
            .expect("the wildcard override stays");
        assert_eq!(star["opt-level"], toml::Value::Integer(2));
        assert_eq!(star["debug"], toml::Value::Boolean(false));

        for name in ["my_app", "my_path_dep"] {
            let override_table = dev
                .package
                .get(name)
                .and_then(toml::Value::as_table)
                .unwrap_or_else(|| panic!("package override for {name}"));
            assert_eq!(override_table["opt-level"], toml::Value::Integer(0));
            assert_eq!(
                override_table["debug"],
                toml::Value::String("line-tables-only".to_string())
            );
        }

        // A package outside the project's own set keeps the wildcard's
        // optimized, stripped build.
        assert!(!dev.package.contains_key("waterui-core"));
    }
}

/// Scaffold a directory from embedded templates (non-recursive, uses stack).
async fn scaffold_dir(
    namespace: TemplateNamespace,
    embedded_dir: &Dir<'_>,
    base_dir: &Path,
    ctx: &TemplateContext,
) -> io::Result<()> {
    // Use a stack to avoid async recursion (which requires boxing)
    let mut dirs_to_process = vec![embedded_dir];

    while let Some(current_dir) = dirs_to_process.pop() {
        // Process all files in this directory
        for file in current_dir.files() {
            let relative_path = file.path();

            // The entry-owning Apple binary names a `waterui-apple`
            // dependency only a render carrying the Apple pieces declares;
            // nothing else renders it.
            if namespace == TemplateNamespace::AppleCompanion
                && !ctx.apple_pieces
                && relative_path == Path::new("src/bin/waterui-apple-main.rs.tpl")
            {
                continue;
            }

            // Determine if this is a template file and compute destination path
            let is_template = relative_path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext == "tpl");

            let dest_path = if is_template {
                // Remove .tpl extension and transform path
                let without_tpl = relative_path.with_extension("");
                ctx.transform_path(&without_tpl)
            } else {
                // Binary file - just transform the path
                ctx.transform_path(relative_path)
            };

            let full_dest = base_dir.join(&dest_path);

            // Create parent directories
            if let Some(parent) = full_dest.parent() {
                fs::create_dir_all(parent).await?;
            }

            // Write file content
            if is_template {
                // Template file - render content
                let content = file
                    .contents_utf8()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8"))?;
                let rendered = render_scaffold_template(namespace, relative_path, content, ctx)?;
                write_file_if_changed(&full_dest, rendered.as_bytes()).await?;
            } else {
                // Binary file - copy as-is
                write_file_if_changed(&full_dest, file.contents()).await?;
            }
        }

        // Add subdirectories to the stack
        for subdir in current_dir.dirs() {
            dirs_to_process.push(subdir);
        }
    }

    Ok(())
}

/// Render every file of an embedded scaffold directory to its destination
/// path and content, without touching the filesystem.
///
/// This is the same rendering [`scaffold_dir`] performs, exposed so callers
/// can compare a generated backend against what the current templates would
/// produce (managed backends regenerate exactly when the rendering differs).
fn render_dir_outputs(
    namespace: TemplateNamespace,
    embedded_dir: &Dir<'_>,
    ctx: &TemplateContext,
) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut outputs = Vec::new();
    let mut dirs_to_process = vec![embedded_dir];
    while let Some(current_dir) = dirs_to_process.pop() {
        for file in current_dir.files() {
            let relative_path = file.path();
            if namespace == TemplateNamespace::AppleCompanion
                && !ctx.apple_pieces
                && relative_path == Path::new("src/bin/waterui-apple-main.rs.tpl")
            {
                continue;
            }
            let is_template = relative_path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext == "tpl");
            if is_template {
                let dest_path = ctx.transform_path(&relative_path.with_extension(""));
                let content = file
                    .contents_utf8()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8"))?;
                let rendered = render_scaffold_template(namespace, relative_path, content, ctx)?;
                outputs.push((dest_path, rendered.into_bytes()));
            } else {
                let dest_path = ctx.transform_path(relative_path);
                outputs.push((dest_path, file.contents().to_vec()));
            }
        }
        for subdir in current_dir.dirs() {
            dirs_to_process.push(subdir);
        }
    }
    Ok(outputs)
}

pub async fn write_file_if_changed(path: &Path, contents: &[u8]) -> io::Result<()> {
    match fs::read(path).await {
        Ok(existing) if existing == contents => return Ok(()),
        Ok(_) => {}
        // Only a missing file reads as "to be written" — any other read
        // failure is an error of its own, not permission to overwrite.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    fs::write(path, contents).await
}

/// Write `contents` to `path` atomically: the bytes land in a temporary
/// file in the same directory that [`tempfile::NamedTempFile::persist`]
/// then renames over `path`, so a crash mid-write — or a reader racing
/// it — sees the old file or the new one, never a torn file.
///
/// `NamedTempFile::new_in` creates the temporary `0600`; the managed
/// files this writes are regular project files, so the persisted file
/// keeps the replaced file's mode, or `0644` for a new one.
async fn write_file_atomic(path: &Path, contents: &[u8]) -> io::Result<()> {
    use std::io::Write as _;

    let path = path.to_path_buf();
    let contents = contents.to_vec();
    smol::unblock(move || {
        let directory = path
            .parent()
            .ok_or_else(|| io::Error::other(format!("`{}` has no directory", path.display())))?;
        #[cfg(unix)]
        let permissions = {
            use std::os::unix::fs::PermissionsExt as _;
            match std::fs::metadata(&path) {
                Ok(metadata) => metadata.permissions(),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    std::fs::Permissions::from_mode(0o644)
                }
                Err(error) => return Err(error),
            }
        };
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        temporary.write_all(&contents)?;
        #[cfg(unix)]
        temporary.as_file().set_permissions(permissions)?;
        temporary
            .persist(&path)
            .map(|_| ())
            .map_err(|error| error.error)
    })
    .await
}

#[derive(serde::Serialize)]
struct SupportCargoManifest {
    package: SupportPackageSection,
    lib: SupportLibSection,
    profile: cargo_toml::Profiles,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    features: std::collections::BTreeMap<String, Vec<String>>,
    dependencies: std::collections::BTreeMap<String, SupportDependencyValue>,
    workspace: SupportWorkspaceSection,
    /// `[patch]` inherited from the runtime's own workspace.
    ///
    /// Declaring `[workspace]` makes this crate its own workspace root, and
    /// Cargo only honours `[patch]` from the root of the workspace being built.
    /// A support app that skipped these resolved the unpatched crates.io
    /// version of every forked dependency, so it linked a different runtime
    /// than the module it loads — and the module failed to `dlopen` against
    /// symbols whose crate hashes no longer matched.
    #[serde(skip_serializing_if = "cargo_toml::PatchSet::is_empty")]
    patch: cargo_toml::PatchSet,
}

#[derive(serde::Serialize)]
struct SupportPackageSection {
    name: String,
    version: String,
    edition: String,
}

#[derive(serde::Serialize)]
struct SupportLibSection {
    #[serde(rename = "crate-type")]
    crate_type: Vec<String>,
}

#[derive(serde::Serialize)]
struct SupportWorkspaceSection {}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum SupportDependencyValue {
    Detailed(SupportDependencyDetail),
}

#[derive(serde::Serialize)]
struct SupportDependencyDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    package: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(rename = "default-features", skip_serializing_if = "Option::is_none")]
    default_features: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    features: Vec<String>,
}

impl From<GeneratedDependencyDetail> for SupportDependencyDetail {
    fn from(dependency: GeneratedDependencyDetail) -> Self {
        Self {
            package: None,
            version: dependency.version,
            path: dependency.path,
            git: dependency.git,
            rev: dependency.rev,
            branch: dependency.branch,
            default_features: dependency.default_features,
            features: dependency.features,
        }
    }
}

/// Build the `[profile.*]` sections every generated crate carries.
///
/// Generated crates declare `[workspace]`, which makes each of them its own
/// workspace root: they inherit nothing from the repository or the user's project,
/// so whatever profile they should build under has to be written into them here.
/// Without this they defaulted to full debug info for the entire dependency graph,
/// which is the bulk of both the link time and the artifact size of a debug build,
/// and none of which anyone steps through — the `WaterUI` runtime is a dependency of
/// these crates, not the code under debug.
///
/// Dependencies are also compiled with optimizations: the rendering stack
/// (cherenkov, wgpu, parley) is a dependency of every generated crate and sits on
/// every frame's hot path, and at `opt-level` 0 its per-frame encode-and-submit
/// alone costs several milliseconds — a debug `water run` visibly drops frames
/// while scrolling. The generated crate itself stays unoptimized and fully
/// debuggable.
///
/// The user's own packages are path dependencies of the generated crate, so the
/// `"*"` override would otherwise catch them too. They build under the generated
/// crate's own dev profile instead — `opt-level = 0` and line tables — since
/// they are the code a `water run` rebuilds and steps through
/// (`Project::project_packages`).
///
/// Line tables are kept for the generated crate itself so panics still resolve to
/// file and line.
fn generated_profiles_table(project_packages: &BTreeSet<String>) -> cargo_toml::Profiles {
    let mut dev = cargo_toml::Profile {
        debug: Some(cargo_toml::DebugSetting::Lines),
        ..Default::default()
    };
    let mut dependency_override = toml::value::Table::new();
    dependency_override.insert("debug".to_string(), toml::Value::Boolean(false));
    dependency_override.insert("opt-level".to_string(), toml::Value::Integer(2));
    dev.package
        .insert("*".to_string(), toml::Value::Table(dependency_override));

    let mut project_override = toml::value::Table::new();
    project_override.insert(
        "debug".to_string(),
        toml::Value::String("line-tables-only".to_string()),
    );
    project_override.insert("opt-level".to_string(), toml::Value::Integer(0));
    for package in project_packages {
        dev.package.insert(
            package.clone(),
            toml::Value::Table(project_override.clone()),
        );
    }

    // Generated crates are their own workspace roots, so without this section a
    // `cargo build --release` (what `water package` runs) fell back to Cargo's
    // default release profile: no LTO, no stripping, opt-level 3. On Android
    // that shipped a libwaterui_app.so three times the size of the same source
    // built inside the workspace. These settings mirror the workspace root's
    // [profile.release].
    let release = cargo_toml::Profile {
        lto: Some(cargo_toml::LtoSetting::Fat),
        codegen_units: Some(1),
        opt_level: Some(toml::Value::Integer(3)),
        strip: Some(cargo_toml::StripSetting::Symbols),
        panic: Some("abort".to_string()),
        ..Default::default()
    };

    cargo_toml::Profiles {
        dev: Some(dev),
        release: Some(release),
        ..Default::default()
    }
}

/// [`generated_profiles_table`] for the project's own package set a render
/// site must supply explicitly. `None` is a `TemplateContext` built without
/// `with_project_packages` — or a helper handed nothing — and is an error:
/// writing the `"*"` pin alone would leave the user's own crates optimized
/// and undebuggable while looking complete.
fn generated_profiles(
    project_packages: Option<&BTreeSet<String>>,
) -> io::Result<cargo_toml::Profiles> {
    project_packages
        .ok_or_else(|| {
            io::Error::other(
                "a generated manifest's profiles need the project's own package set — \
                 build the context with `TemplateContext::with_project_packages` first",
            )
        })
        .map(generated_profiles_table)
}

/// Serialized form of [`generated_profiles_table`], hashed into support-app
/// template fingerprints: the scaffold `Cargo.toml` is generated
/// programmatically rather than from an embedded template file, so cached
/// scaffolds (the inspector support app) would otherwise keep a stale
/// profile when the generated section changes.
fn generated_profiles_fingerprint(project_packages: &BTreeSet<String>) -> String {
    toml::to_string(&generated_profiles_table(project_packages))
        .expect("generated profiles must serialize to TOML")
}

/// The support crate's `Cargo.toml` for `ctx`: its patches come from the
/// runtime checkout `ctx.waterui_path` names, or the resolved framework's
/// without one.
async fn write_support_cargo_toml(
    base_dir: &Path,
    ctx: &TemplateContext,
    features: std::collections::BTreeMap<String, Vec<String>>,
    dependencies: std::collections::BTreeMap<String, SupportDependencyValue>,
) -> io::Result<()> {
    let patch = match &ctx.waterui_path {
        Some(root) => {
            let root = root.clone();
            let members = ctx.local_sources.workspace_members().to_vec();
            smol::unblock(move || collect_framework_checkout_patches(&root, &members)).await?
        }
        None => ctx.framework.patches(),
    };
    let manifest = SupportCargoManifest {
        package: SupportPackageSection {
            name: ctx.crate_name.as_str().to_string(),
            version: "0.1.0".to_string(),
            edition: "2024".to_string(),
        },
        lib: SupportLibSection {
            // A support app's own crate is only ever consumed as a Rust dependency of
            // a generated backend crate, and that crate is what the platform links.
            // Emitting `staticlib`/`cdylib` here archived and relinked the entire
            // dependency graph twice more for products nothing ever loads.
            crate_type: vec!["rlib".to_string()],
        },
        profile: generated_profiles(ctx.project_packages.as_ref())?,
        features,
        dependencies,
        workspace: SupportWorkspaceSection {},
        patch,
    };

    let toml_string = toml::to_string_pretty(&manifest)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::create_dir_all(base_dir).await?;
    write_file_if_changed(&base_dir.join("Cargo.toml"), toml_string.as_bytes()).await?;
    Ok(())
}

/// Where a generated backend crate resolves one of its dependencies when the
/// project pins a local `WaterUI` checkout through `waterui_path`.
#[derive(Clone, Copy)]
enum NativeBackendDependencySource<'a> {
    /// The checkout root itself — the `waterui` facade crate.
    WateruiRoot,
    /// A member directory inside the checkout (`core`, `backends/apple`, …).
    WorkspaceSubdir(&'a str),
    /// The source the checkout's own manifest resolves the crate to: its
    /// `[patch.crates-io]` override when the declared `[workspace.dependencies]`
    /// requirement goes to the registry, the declared entry otherwise. For the
    /// crates released from their own repositories — `hydrolysis-m3`,
    /// `waterui-gtk`, `waterui-winui` — which the checkout consumes as
    /// versioned or git dependencies, not directories.
    WorkspaceDependency,
    /// An in-tree framework workspace member resolved through its
    /// `{name}-path` metadata — `hydrolysis` — the same member source on
    /// every channel, a `path` into a `waterui_path` checkout (#1635).
    FrameworkMember(FrameworkMember),
}

#[derive(Clone, Copy)]
struct NativeBackendDependencySpec<'a> {
    crate_name: &'a str,
    features: &'a [&'a str],
    source: NativeBackendDependencySource<'a>,
}

impl<'a> NativeBackendDependencySpec<'a> {
    const fn new(
        crate_name: &'a str,
        features: &'a [&'a str],
        source: NativeBackendDependencySource<'a>,
    ) -> Self {
        Self {
            crate_name,
            features,
            source,
        }
    }
}

/// The path a generated backend manifest writes for a dependency inside the
/// pinned `WaterUI` checkout. An absolute `waterui_path` resolves directly; a
/// relative one goes through the backend's own `../..` chain to the project
/// root so the project stays portable together with its checkout.
fn compute_native_backend_dependency_path(
    ctx: &TemplateContext,
    waterui_path: &Path,
    subdir: Option<&str>,
) -> String {
    if waterui_path.is_absolute() {
        let absolute_path = subdir.map_or_else(
            || waterui_path.to_path_buf(),
            |subdir| waterui_path.join(subdir),
        );
        return normalize_path_for_config(&absolute_path);
    }

    let project_relative_root = PathBuf::from(ctx.project_root_relative_path());
    let relative_path = subdir.map_or_else(
        || project_relative_root.join(waterui_path),
        |subdir| project_relative_root.join(waterui_path).join(subdir),
    );
    normalize_path_for_config(&relative_path)
}

async fn write_native_backend_bin_cargo_toml(
    base_dir: &Path,
    ctx: &TemplateContext,
    package_name: &str,
    dependencies: &[NativeBackendDependencySpec<'_>],
) -> io::Result<()> {
    let toml_string = render_native_backend_bin_cargo_toml(ctx, package_name, dependencies)?;
    fs::create_dir_all(base_dir).await?;
    write_file_if_changed(&base_dir.join("Cargo.toml"), toml_string.as_bytes()).await
}

fn render_native_backend_bin_cargo_toml(
    ctx: &TemplateContext,
    package_name: &str,
    dependencies: &[NativeBackendDependencySpec<'_>],
) -> io::Result<String> {
    use cargo_toml::{Dependency, DependencyDetail, Manifest, Package, Workspace};

    let mut manifest = Manifest::<()>::default();
    let mut package = Package::new(package_name.to_string(), cargo_semver("0.1.0"));
    package.edition = cargo_toml::Inheritable::Set(cargo_toml::Edition::E2024);
    manifest.package = Some(package);
    manifest.profile = generated_profiles(ctx.project_packages.as_ref())?;

    manifest.dependencies.insert(
        ctx.crate_name.to_string(),
        Dependency::Detailed(Box::new(DependencyDetail {
            path: Some(ctx.project_root_relative_path()),
            ..Default::default()
        })),
    );

    for dependency in dependencies {
        manifest.dependencies.insert(
            dependency.crate_name.to_string(),
            Dependency::Detailed(Box::new(
                generated_dependency_from_spec(ctx, *dependency)?.into_cargo(),
            )),
        );
    }

    let waterui_dylib = generated_dependency_from_spec(
        ctx,
        NativeBackendDependencySpec::new(
            "waterui-dylib",
            &[],
            NativeBackendDependencySource::WorkspaceSubdir("utils/dylib"),
        ),
    )?
    .with_default_features(false)
    .with_optional()
    .into_cargo();
    manifest.dependencies.insert(
        "waterui-dylib".to_string(),
        Dependency::Detailed(Box::new(waterui_dylib)),
    );
    manifest
        .features
        .insert("dev".to_string(), vec!["dep:waterui-dylib".to_string()]);

    manifest.workspace = Some(Workspace::default());
    manifest.patch = generated_crate_patches(ctx)?;

    toml::to_string_pretty(&manifest)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn dependency_path(path: &Path) -> SupportDependencyValue {
    SupportDependencyValue::Detailed(SupportDependencyDetail {
        package: None,
        version: None,
        path: Some(normalize_path_for_config(path)),
        git: None,
        rev: None,
        branch: None,
        default_features: None,
        features: Vec::new(),
    })
}

#[derive(serde::Serialize)]
struct GeneratedCargoManifest<T> {
    package: GeneratedPackageSection,
    lib: GeneratedLibSection,
    #[serde(rename = "bin", skip_serializing_if = "Vec::is_empty", default)]
    bins: Vec<GeneratedBinSection>,
    /// Every generated crate declares `[workspace]` and therefore inherits no
    /// profile from the repository or the user's project — see
    /// [`generated_profiles`] for why the dev profile has to be carried
    /// here. Backend scaffolds that omitted this built the entire rendering
    /// stack at `opt-level` 0 with full debug info, which is what made debug
    /// `water run` drop frames.
    profile: cargo_toml::Profiles,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty", default)]
    features: std::collections::BTreeMap<String, Vec<String>>,
    dependencies: std::collections::BTreeMap<String, T>,
    #[serde(
        rename = "build-dependencies",
        skip_serializing_if = "std::collections::BTreeMap::is_empty",
        default
    )]
    build_dependencies: std::collections::BTreeMap<String, T>,
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty", default)]
    target: std::collections::BTreeMap<String, GeneratedTargetSection<T>>,
    workspace: GeneratedWorkspaceSection,
    /// `[patch]` inherited from the runtime's own workspace.
    ///
    /// Declaring `[workspace]` makes a generated backend crate its own
    /// workspace root, and Cargo only honours `[patch]` from the root of the
    /// workspace being built. A backend crate that skips these silently
    /// resolves the unpatched crates.io version of every forked dependency
    /// (`vello_hybrid` above all) and fails to unify types with the
    /// workspace-built crates it links.
    #[serde(skip_serializing_if = "cargo_toml::PatchSet::is_empty", default)]
    patch: cargo_toml::PatchSet,
}

#[derive(serde::Serialize)]
struct GeneratedPackageSection {
    name: String,
    version: String,
    edition: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    autobins: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    authors: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<GeneratedPackageMetadata>,
}

/// `[package.metadata]` — presently only wasm-pack, which only hydrolysis's
/// web bundle needs.
#[derive(serde::Serialize)]
struct GeneratedPackageMetadata {
    #[serde(rename = "wasm-pack")]
    wasm_pack: GeneratedWasmPackMetadata,
}

#[derive(serde::Serialize)]
struct GeneratedWasmPackMetadata {
    profile: GeneratedWasmPackProfiles,
}

#[derive(serde::Serialize)]
struct GeneratedWasmPackProfiles {
    release: GeneratedWasmPackProfile,
}

/// wasm-pack runs `wasm-opt -O` with no feature flags, so binaryen validates
/// the wasm-bindgen output against its conservative default feature set and
/// rejects the bulk-memory ops modern rustc emits for memcpy/memset — every
/// `--release` web bundle fails validation without these. The flags are the
/// wasm32 default target features plus reference-types for wasm-bindgen's
/// externref glue.
#[derive(serde::Serialize)]
struct GeneratedWasmPackProfile {
    #[serde(rename = "wasm-opt")]
    wasm_opt: [&'static str; 6],
}

#[derive(serde::Serialize)]
struct GeneratedLibSection {
    /// The library target's name when it must differ from the package's:
    /// Cargo derives both a `[lib]` and a `[[bin]]` from the package name,
    /// and two same-named targets share one output filename stem (the
    /// `.pdb` on MSVC, the `.d` everywhere), which Cargo warns about as an
    /// `output filename collision` on every build.
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(rename = "crate-type")]
    crate_type: Vec<String>,
}

#[derive(serde::Serialize)]
struct GeneratedBinSection {
    name: String,
    path: String,
}

#[derive(serde::Serialize)]
struct GeneratedTargetSection<T> {
    dependencies: std::collections::BTreeMap<String, T>,
}

#[derive(serde::Serialize)]
struct GeneratedWorkspaceSection {}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum GeneratedDependencyValue {
    Simple(String),
    Detailed(GeneratedDependencyDetail),
}

#[derive(serde::Serialize, Clone, Default)]
struct GeneratedDependencyDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rev: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tag: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    package: Option<String>,
    #[serde(rename = "default-features", skip_serializing_if = "Option::is_none")]
    default_features: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    features: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not", default)]
    optional: bool,
}

impl GeneratedDependencyValue {
    const fn detailed(detail: GeneratedDependencyDetail) -> Self {
        Self::Detailed(detail)
    }

    fn simple(version: &str) -> Self {
        Self::Simple(version.to_string())
    }
}

impl GeneratedDependencyDetail {
    fn into_cargo(self) -> cargo_toml::DependencyDetail {
        cargo_toml::DependencyDetail {
            version: self.version.map(|version| cargo_version_req(&version)),
            path: self.path,
            git: self.git,
            rev: self.rev,
            branch: self.branch,
            tag: self.tag,
            package: self.package,
            default_features: self.default_features.unwrap_or(true),
            features: self.features,
            optional: self.optional,
            ..Default::default()
        }
    }

    /// The dependency `name` — a scaffold package — resolves to on the
    /// selected channel. A package the channel withholds (`stable`'s
    /// git-pinned experimental set) is an error, not a panic: the check must
    /// fire wherever a generated crate is rendered, not only at `create`.
    fn framework(ctx: &TemplateContext, name: &str) -> io::Result<Self> {
        ctx.framework
            .require_distributable(name)
            .map_err(io::Error::other)?;
        let dependency = ctx.framework.dependency(name);
        Ok(Self {
            version: dependency.version.map(|version| version.to_string()),
            path: dependency.path,
            git: dependency.git,
            rev: dependency.rev,
            branch: dependency.branch,
            tag: dependency.tag,
            package: dependency.package,
            default_features: None,
            features: Vec::new(),
            optional: false,
        })
    }

    fn path(path: &Path) -> Self {
        Self {
            path: Some(normalize_path_for_config(path)),
            ..Self::default()
        }
    }

    const fn with_default_features(mut self, default_features: bool) -> Self {
        self.default_features = Some(default_features);
        self
    }

    const fn with_optional(mut self) -> Self {
        self.optional = true;
        self
    }

    fn with_features(mut self, features: &[&str]) -> Self {
        self.features = features
            .iter()
            .map(|feature| (*feature).to_string())
            .collect();
        self
    }
}

fn generated_package(name: &str, authors: Vec<String>) -> GeneratedPackageSection {
    GeneratedPackageSection {
        name: name.to_string(),
        version: "0.1.0".to_string(),
        edition: "2024".to_string(),
        autobins: None,
        authors,
        metadata: None,
    }
}

fn generated_lib(crate_types: &[&str]) -> GeneratedLibSection {
    GeneratedLibSection {
        name: None,
        crate_type: crate_types
            .iter()
            .map(|crate_type| (*crate_type).to_string())
            .collect(),
    }
}

/// The dependency a generated backend manifest declares for `spec`: a `path`
/// into the pinned checkout or the checkout's own resolved source when the
/// project sets `waterui_path`, and the framework's registry/git source
/// otherwise.
fn generated_dependency_from_spec(
    ctx: &TemplateContext,
    spec: NativeBackendDependencySpec<'_>,
) -> io::Result<GeneratedDependencyDetail> {
    let mut detail = match (&ctx.waterui_path, spec.source) {
        // A `*-path` member resolves identically with or without
        // `waterui_path` — `member_dependency` reads the local probe and the
        // channel source itself.
        (_, NativeBackendDependencySource::FrameworkMember(member)) => {
            ctx.member_dependency(member)?
        }
        (Some(_), NativeBackendDependencySource::WorkspaceDependency) => {
            local_checkout_dependency(ctx, spec.crate_name)?
        }
        (Some(waterui_path), NativeBackendDependencySource::WateruiRoot) => {
            GeneratedDependencyDetail {
                path: Some(compute_native_backend_dependency_path(
                    ctx,
                    waterui_path,
                    None,
                )),
                ..GeneratedDependencyDetail::default()
            }
        }
        (Some(waterui_path), NativeBackendDependencySource::WorkspaceSubdir(subdir)) => {
            GeneratedDependencyDetail {
                path: Some(compute_native_backend_dependency_path(
                    ctx,
                    waterui_path,
                    Some(subdir),
                )),
                ..GeneratedDependencyDetail::default()
            }
        }
        (None, _) => GeneratedDependencyDetail::framework(ctx, spec.crate_name)?,
    };

    // Features the checkout's declared entry carries resolve exactly like a
    // member inheriting `dep.workspace = true`, so they merge with — never
    // replace — the features the generated crate selects for itself.
    for feature in spec.features {
        if !detail.features.iter().any(|declared| declared == feature) {
            detail.features.push((*feature).to_string());
        }
    }
    Ok(detail)
}

fn render_generated_cargo_toml<T: serde::Serialize>(
    manifest: &GeneratedCargoManifest<T>,
) -> io::Result<String> {
    toml::to_string_pretty(manifest)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

async fn write_generated_cargo_toml(base_dir: &Path, toml_string: String) -> io::Result<()> {
    fs::create_dir_all(base_dir).await?;
    write_file_if_changed(&base_dir.join("Cargo.toml"), toml_string.as_bytes()).await
}

/// Emit each selectable feature's `dep/feat` forwards, filtered by the
/// feature table of the package its destination actually resolves to.
///
/// Every forward is the plain `dep/feat` form; see `FORWARDED_FEATURES` for
/// why they are manifest-declared at all. An older framework without
/// `inspector` gets no `inspector` forward, while a backend destination
/// keeps its own entry (`map` still reaches `waterui-apple/map`). This runs last in each manifest's generation: the
/// probe that learns the resolved tables runs on the manifest being
/// written, so every dependency and patch must already be in place.
async fn configure_capability_forwards(
    facts: &Facts,
    manifest: &mut cargo_toml::Manifest<()>,
    base_dir: &Path,
) -> io::Result<()> {
    let tables = Box::pin(resolved_forward_tables(
        facts,
        manifest,
        base_dir,
        &forward_targets(manifest),
    ))
    .await?;
    for name in FORWARDED_FEATURES {
        let forwards = feature_forwards(name, &tables);
        if !forwards.is_empty() {
            manifest.features.insert((*name).to_string(), forwards);
        }
    }
    Ok(())
}

/// The dependency, patch and feature-forward tables the generated
/// Apple-target crates share. The Apple companion and the Apple preview
/// package read them through this one function, so the `waterui` facade and
/// `libwaterui_dylib` resolve to the same Cargo units `water run
/// --platform macos` compiles in the shared target directory: two
/// functions listing them would drift, and Cargo folds the resolved
/// feature set into every symbol's `-C metadata` hash.
///
/// `waterui_apple_features` carries the features one manifest's
/// `waterui-apple` edge selects beyond the companion's — the preview
/// package's `preview`, which `water run` deliberately never enables.
///
/// This runs last in each manifest's generation: the probe that learns the
/// resolved feature tables runs on the manifest being written, so every
/// dependency and patch must already be in place.
async fn configure_apple_target_tables(
    facts: &Facts,
    manifest: &mut cargo_toml::Manifest<()>,
    ctx: &TemplateContext,
    base_dir: &Path,
    waterui_apple_features: &[&str],
) -> io::Result<()> {
    manifest.dependencies.insert(
        ctx.crate_name.to_string(),
        cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
            path: Some(ctx.project_root_relative_path()),
            ..Default::default()
        })),
    );

    manifest
        .features
        .insert("dev".to_string(), vec!["dep:waterui-dylib".to_string()]);

    let waterui_features: &[&str] = if ctx.ts_enabled { &["ts"] } else { &[] };
    let waterui = generated_dependency_from_spec(
        ctx,
        NativeBackendDependencySpec::new(
            "waterui",
            waterui_features,
            NativeBackendDependencySource::WateruiRoot,
        ),
    )?
    .with_default_features(false)
    .into_cargo();
    manifest.dependencies.insert(
        "waterui".to_string(),
        cargo_toml::Dependency::Detailed(Box::new(waterui)),
    );

    let waterui_dylib = generated_dependency_from_spec(
        ctx,
        NativeBackendDependencySpec::new(
            "waterui-dylib",
            &[],
            NativeBackendDependencySource::WorkspaceSubdir("utils/dylib"),
        ),
    )?
    .with_default_features(false)
    .with_optional()
    .into_cargo();
    manifest.dependencies.insert(
        "waterui-dylib".to_string(),
        cargo_toml::Dependency::Detailed(Box::new(waterui_dylib)),
    );

    // The Rust backend owns the app's whole startup through
    // `waterui_apple::export_app!`. It does not live in the `WaterUI`
    // workspace, so it resolves against the Apple backend checkout the
    // project already uses — never the framework registry source the
    // `waterui` edge above applies. On a macOS host the Apple pieces
    // render into every generated crate these tables cover: the render is
    // a function of the project, not of the invocation that produced it,
    // and macOS is the only host an Apple build can run from, so the
    // `waterui-apple` pin resolves there whether or not the build being
    // scaffolded is an Apple one.
    if ctx.apple_pieces {
        let mut waterui_apple = ctx.waterui_apple_dependency()?;
        waterui_apple.features.extend(
            waterui_apple_features
                .iter()
                .map(|feature| (*feature).to_string()),
        );
        manifest
            .target
            .entry("cfg(target_vendor = \"apple\")".to_string())
            .or_default()
            .dependencies
            .insert(
                "waterui-apple".to_string(),
                cargo_toml::Dependency::Detailed(Box::new(waterui_apple.into_cargo())),
            );
    }
    if ctx.cef_runtime_enabled() {
        let browser = generated_dependency_from_spec(
            ctx,
            NativeBackendDependencySpec::new(
                "waterui-browser-cef",
                &["cef-runtime"],
                NativeBackendDependencySource::WorkspaceDependency,
            ),
        )?
        .with_default_features(false)
        .into_cargo();
        manifest
            .target
            .entry("cfg(target_os = \"macos\")".to_string())
            .or_default()
            .dependencies
            .insert(
                "waterui-browser-cef".to_string(),
                cargo_toml::Dependency::Detailed(Box::new(browser)),
            );
    }

    manifest.patch = {
        let ctx = TemplateContext::clone(ctx);
        smol::unblock(move || generated_crate_patches(&ctx)).await?
    };

    configure_capability_forwards(facts, manifest, base_dir).await?;

    // The resolved graph decides which source patches Cargo will actually
    // apply — a row whose target never enters it is the `patch ... was
    // not used` warning, so the manifest writes only the rows an
    // all-features resolve of itself selects.
    project_source_patches(facts, manifest, base_dir).await
}

/// Wrapper serializing a [`cargo_toml::PatchSet`] under its TOML `[patch]`
/// table shape so [`ProjectedSourcePatches`] persists exact patch entries
/// without JSON/TOML representation drift.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct PatchSetDocument {
    #[serde(default)]
    patch: cargo_toml::PatchSet,
}

/// Replaces `manifest`'s patch tables with the rows a full resolve of the
/// manifest actually selects — the unused `patch` rows Cargo would warn
/// about. Skipped entirely when the merged set has no `path`/`git` rows
/// to project.
///
/// Reused through [`Facts`] while the generated manifest, managed lockfile,
/// dependency and patch manifests, Cargo configuration chain and toolchain
/// remain unchanged.
///
/// # Errors
///
/// The probe resolve and the selection must succeed.
async fn project_source_patches(
    facts: &Facts,
    manifest: &mut cargo_toml::Manifest<()>,
    base_dir: &Path,
) -> io::Result<()> {
    let has_source_rows = manifest
        .patch
        .values()
        .flat_map(|table| table.values())
        .any(|dependency| {
            matches!(
                dependency,
                cargo_toml::Dependency::Detailed(detail)
                    if detail.path.is_some() || detail.git.is_some()
            )
        });
    if !has_source_rows {
        return Ok(());
    }
    let (probe_manifest, probe_manifest_toml) = prepare_probe_manifest(manifest, base_dir, &[])?;
    let patches_toml = toml::to_string(&PatchSetDocument {
        patch: manifest.patch.clone(),
    })
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let fact = ProjectedSourcePatches {
        question: ProjectedSourcePatchesQuestion {
            manifest_dir: base_dir.to_path_buf(),
            probe_manifest_toml,
            patches_toml,
        },
        probe_manifest,
        patches: manifest.patch.clone(),
    };
    let projected_toml = facts
        .answer(&fact)
        .await
        .map_err(|error| io::Error::other(format!("{error:#}")))?;
    let projected: PatchSetDocument = toml::from_str(projected_toml.as_str())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    manifest.patch = projected.patch;
    Ok(())
}

/// Apple backend templates.
pub mod apple {
    use super::{
        Path, PathBuf, TemplateContext, TemplateNamespace, embedded, io, render_dir_outputs,
        scaffold_dir,
    };

    /// Write all Apple templates to the given directory.
    ///
    /// # Errors
    ///
    /// Returns an error if file operations fail.
    pub async fn scaffold(base_dir: &Path, ctx: &TemplateContext) -> io::Result<()> {
        scaffold_dir(TemplateNamespace::Apple, &embedded::APPLE, base_dir, ctx).await?;
        Ok(())
    }

    /// The `(path, contents)` pairs [`scaffold`] would write for `ctx`, without
    /// touching the filesystem — the comparison set a generated Apple backend
    /// is regenerated against.
    ///
    /// # Errors
    ///
    /// Returns an error if a template fails to render.
    pub fn rendered_outputs(ctx: &TemplateContext) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
        render_dir_outputs(TemplateNamespace::Apple, &embedded::APPLE, ctx)
    }
}

/// GTK4 backend templates.
pub mod gtk4 {
    use super::{
        NativeBackendDependencySource, NativeBackendDependencySpec, Path, TemplateContext,
        TemplateNamespace, embedded, io, scaffold_dir, write_native_backend_bin_cargo_toml,
    };

    /// Write all GTK4 templates to the given directory.
    ///
    /// # Errors
    ///
    /// Returns an error if file operations fail.
    pub async fn scaffold(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<()> {
        // Generate Cargo.toml programmatically
        generate_cargo_toml(base_dir, ctx, package_name).await?;

        // Scaffold remaining template files (main.rs, etc.)
        scaffold_dir(TemplateNamespace::Gtk4, &embedded::GTK4, base_dir, ctx).await
    }

    /// Every file `scaffold` would write, without touching the filesystem.
    ///
    /// # Errors
    ///
    /// Returns an error if template or Cargo manifest rendering fails.
    pub fn rendered_outputs(
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<Vec<(std::path::PathBuf, Vec<u8>)>> {
        let mut outputs = super::render_dir_outputs(TemplateNamespace::Gtk4, &embedded::GTK4, ctx)?;
        let features = super::system_webview_backend_feature(ctx.browser.linux_answers()?)
            .into_iter()
            .collect::<Vec<_>>();
        let dependencies = gtk4_dependencies(&features);
        outputs.push((
            std::path::PathBuf::from("Cargo.toml"),
            super::render_native_backend_bin_cargo_toml(ctx, package_name, &dependencies)?
                .into_bytes(),
        ));
        Ok(outputs)
    }

    /// Generate `GTK4` `Cargo.toml` programmatically using the `cargo_toml` crate.
    async fn generate_cargo_toml(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<()> {
        let features = super::system_webview_backend_feature(ctx.browser.linux_answers()?)
            .into_iter()
            .collect::<Vec<_>>();
        let dependencies = gtk4_dependencies(&features);
        write_native_backend_bin_cargo_toml(base_dir, ctx, package_name, &dependencies).await
    }

    /// The generated crate calls `waterui::configure_environment!` for its
    /// `i18n/` catalog, so it depends on the facade in addition to the backend.
    const fn gtk4_dependencies<'a>(
        features: &'a [&'a str],
    ) -> [NativeBackendDependencySpec<'a>; 2] {
        [
            NativeBackendDependencySpec::new(
                "waterui-gtk",
                features,
                NativeBackendDependencySource::WorkspaceDependency,
            ),
            NativeBackendDependencySpec::new(
                "waterui",
                &[],
                NativeBackendDependencySource::WateruiRoot,
            ),
        ]
    }
}

/// `WinUI` backend templates.
pub mod winui {
    use super::{
        NativeBackendDependencySource, NativeBackendDependencySpec, Path, TemplateContext,
        TemplateNamespace, embedded, io, scaffold_dir,
    };
    use cargo_toml::{Dependency, DependencyDetail};

    /// Write all `WinUI` templates to the given directory.
    ///
    /// # Errors
    ///
    /// Returns an error if file operations fail.
    pub async fn scaffold(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<()> {
        generate_cargo_toml(base_dir, ctx, package_name).await?;
        scaffold_dir(TemplateNamespace::WinUi, &embedded::WINUI, base_dir, ctx).await
    }

    /// Every file `scaffold` would write, as backend-relative path and
    /// content, without touching the filesystem.
    ///
    /// # Errors
    ///
    /// Returns an error if template or Cargo manifest rendering fails.
    pub fn rendered_outputs(
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<Vec<(std::path::PathBuf, Vec<u8>)>> {
        let mut outputs =
            super::render_dir_outputs(TemplateNamespace::WinUi, &embedded::WINUI, ctx)?;
        outputs.push((
            std::path::PathBuf::from("Cargo.toml"),
            render_cargo_toml(ctx, package_name)?.into_bytes(),
        ));
        Ok(outputs)
    }

    async fn generate_cargo_toml(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<()> {
        super::write_generated_cargo_toml(base_dir, render_cargo_toml(ctx, package_name)?).await
    }

    /// Generated `Cargo.toml` for the `WinUI` launcher crate.
    ///
    /// Serialized through `cargo_toml` like the other simple binary backends,
    /// but assembled here because the manifest carries `[build-dependencies]`
    /// (`winresource` embeds the staged icon, `windows-reactor-setup` stages
    /// the self-contained runtime) and the `gpu-allocator` patch that tracks
    /// wherever `waterui-winui` itself resolved from.
    fn render_cargo_toml(ctx: &TemplateContext, package_name: &str) -> io::Result<String> {
        use cargo_toml::{Manifest, Package, Workspace};

        let (backend, gpu_allocator_patch) = winui_backend_dependency(ctx)?;

        let mut manifest = Manifest::<()>::default();
        let mut package = Package::new(package_name.to_string(), super::cargo_semver("0.1.0"));
        package.edition = cargo_toml::Inheritable::Set(cargo_toml::Edition::E2024);
        manifest.package = Some(package);
        manifest.profile = super::generated_profiles(ctx.project_packages.as_ref())?;

        manifest.dependencies.insert(
            ctx.crate_name.to_string(),
            Dependency::Detailed(Box::new(DependencyDetail {
                path: Some(ctx.project_root_relative_path()),
                ..Default::default()
            })),
        );
        manifest.dependencies.insert(
            "waterui".to_string(),
            Dependency::Detailed(Box::new(
                super::generated_dependency_from_spec(
                    ctx,
                    NativeBackendDependencySpec::new(
                        "waterui",
                        &[],
                        NativeBackendDependencySource::WateruiRoot,
                    ),
                )?
                .into_cargo(),
            )),
        );
        manifest
            .dependencies
            .insert("waterui-winui".to_string(), backend);

        // `winresource` embeds the staged `app-icon.ico`; `windows-reactor-setup`
        // stages the Windows App Runtime next to the produced binary and emits
        // the `rustc-link-arg-bins` that embed the marker manifest `bootstrap`
        // reads — both must be build-dependencies of the bin crate itself.
        manifest.build_dependencies.insert(
            "winresource".to_string(),
            Dependency::Simple(super::cargo_version_req("0.1")),
        );
        manifest.build_dependencies.insert(
            "windows-reactor-setup".to_string(),
            Dependency::Simple(super::cargo_version_req("0.100")),
        );

        manifest.workspace = Some(Workspace::default());
        manifest.patch = winui_patch_set(ctx, gpu_allocator_patch)?;

        toml::to_string_pretty(&manifest)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// The `waterui-winui` dependency the launcher resolves, paired with the
    /// `gpu-allocator` patch entry the same source carries:
    /// `WATERUI_WINUI_PATH` when set (the escape hatch for developing the
    /// backend itself), a `water-rs/winui-backend` checkout beside a local
    /// `waterui_path`, and the framework-declared backend coordinate otherwise.
    ///
    /// `waterui-winui` keeps a vendored `gpu-allocator` workspace member that
    /// narrows an upstream `windows` version range; a consumer can only reach
    /// it by patching `gpu-allocator` to the same git revision or checkout the
    /// backend dependency itself resolved to, so both come out of one source.
    fn winui_backend_dependency(ctx: &TemplateContext) -> io::Result<(Dependency, Dependency)> {
        if let Some(path) = ctx.backend_checkouts.winui.as_deref() {
            let path = dunce::canonicalize(path)?;
            return Ok((
                path_dependency(&path),
                path_dependency(&path.join("vendor/gpu-allocator")),
            ));
        }
        if let Some(root) = ctx
            .waterui_workspace_root()
            .and_then(|root| dunce::canonicalize(root).ok())
            && let Some(sibling) = root
                .parent()
                .map(|parent| parent.join("water-rs/winui-backend"))
            && sibling.join("Cargo.toml").is_file()
        {
            return Ok((
                path_dependency(&sibling),
                path_dependency(&sibling.join("vendor/gpu-allocator")),
            ));
        }
        let detail = super::generated_dependency_from_spec(
            ctx,
            NativeBackendDependencySpec::new(
                "waterui-winui",
                &[],
                NativeBackendDependencySource::WorkspaceDependency,
            ),
        )?;
        let patch = gpu_allocator_patch(&detail)?;
        Ok((Dependency::Detailed(Box::new(detail.into_cargo())), patch))
    }

    fn path_dependency(path: &Path) -> Dependency {
        Dependency::Detailed(Box::new(DependencyDetail {
            path: Some(super::normalize_path_for_config(path)),
            ..Default::default()
        }))
    }

    /// The `[patch.crates-io]` entry for the vendored `gpu-allocator` member of
    /// the `waterui-winui` source `detail` resolved to. A registry-sourced
    /// `waterui-winui` has no vendored member to pin — the workspace-member
    /// patch only exists inside the backend's own repository.
    fn gpu_allocator_patch(detail: &super::GeneratedDependencyDetail) -> io::Result<Dependency> {
        if let Some(git) = &detail.git {
            return Ok(Dependency::Detailed(Box::new(DependencyDetail {
                git: Some(git.clone()),
                rev: detail.rev.clone(),
                branch: detail.branch.clone(),
                tag: detail.tag.clone(),
                ..Default::default()
            })));
        }
        if let Some(path) = &detail.path {
            return Ok(Dependency::Detailed(Box::new(DependencyDetail {
                path: Some(super::normalize_path_for_config(
                    &Path::new(path).join("vendor/gpu-allocator"),
                )),
                ..Default::default()
            })));
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "`waterui-winui` resolved to a registry dependency, but its `gpu-allocator` \
             patch can only pin a git revision or a checkout carrying the vendored member",
        ))
    }

    /// The `[patch]` table the launcher needs as its own workspace root: the
    /// checkout's or channel's set every generated crate gets, plus the
    /// `gpu-allocator` entry only `waterui-winui` requires, with the project's
    /// own entries merged over both.
    fn winui_patch_set(
        ctx: &TemplateContext,
        gpu_allocator_patch: Dependency,
    ) -> io::Result<cargo_toml::PatchSet> {
        let mut patch = super::framework_crate_patches(ctx)?;
        patch
            .entry("crates-io".to_string())
            .or_default()
            .insert("gpu-allocator".to_string(), gpu_allocator_patch);
        super::with_project_patches_for_context(ctx, patch)
    }
}

/// Hydrolysis backend templates.
pub mod hydrolysis {
    use super::{
        FeatureTables, GeneratedBinSection, GeneratedCargoManifest, GeneratedDependencyDetail,
        GeneratedDependencyValue, GeneratedTargetSection, GeneratedWorkspaceSection, HYDROLYSIS,
        NativeBackendDependencySource, NativeBackendDependencySpec, Path, TemplateContext,
        TemplateNamespace, embedded, io, scaffold_dir, write_generated_cargo_toml,
    };
    use std::collections::BTreeMap;

    /// Write all hydrolysis templates to the given directory.
    ///
    /// # Errors
    ///
    /// Returns an error if file operations fail.
    pub async fn scaffold(
        facts: &super::Facts,
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<()> {
        let tables = resolved_painter_tables(facts, base_dir, ctx, package_name).await?;
        generate_cargo_toml(base_dir, ctx, package_name, &tables).await?;
        scaffold_dir(
            TemplateNamespace::Hydrolysis,
            &embedded::HYDROLYSIS,
            base_dir,
            ctx,
        )
        .await
    }

    /// Every file `scaffold` would write, as backend-relative path and
    /// content, without touching the filesystem. `painter_tables` is
    /// [`resolved_painter_tables`]' answer.
    ///
    /// # Errors
    ///
    /// Returns an error if template rendering fails.
    pub fn rendered_outputs(
        ctx: &TemplateContext,
        package_name: &str,
        painter_tables: &FeatureTables,
    ) -> io::Result<Vec<(std::path::PathBuf, Vec<u8>)>> {
        let mut outputs =
            super::render_dir_outputs(TemplateNamespace::Hydrolysis, &embedded::HYDROLYSIS, ctx)?;
        let patch = super::generated_crate_patches(ctx)?;
        outputs.push((
            std::path::PathBuf::from("Cargo.toml"),
            manifest_text(&generated_manifest(
                ctx,
                package_name,
                patch,
                painter_tables,
            )?)?
            .into_bytes(),
        ));
        Ok(outputs)
    }

    /// The rendered manifest, ending with the empty managed block the build
    /// fills with one `[[bin]]` per declared service
    /// (`assets::stage_services`).
    fn manifest_text(
        manifest: &GeneratedCargoManifest<GeneratedDependencyValue>,
    ) -> io::Result<String> {
        let mut text = super::render_generated_cargo_toml(manifest)?;
        text.push('\n');
        text.push_str(crate::project_model::assets::services::SERVICES_BEGIN);
        text.push('\n');
        text.push_str(crate::project_model::assets::services::SERVICES_END);
        text.push('\n');
        Ok(text)
    }

    /// Painter and diagnostic capabilities selected on the generated launcher.
    const LAUNCHER_FEATURES: [&str; 5] = ["gpu", "cpu", "hwui", "inspector", "inspector-signals"];

    /// The `[features]` tables of the `waterui` and `hydrolysis` packages the
    /// manifest [`scaffold`] writes into `base_dir` resolves to — what
    /// decides which painter features the manifest can declare. Both
    /// [`scaffold`] and the regeneration check render against the answer.
    ///
    /// # Errors
    ///
    /// Returns an error when a dependency's manifest cannot be read or the
    /// probe resolution fails; there is no fallback table.
    pub async fn resolved_painter_tables(
        facts: &super::Facts,
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<FeatureTables> {
        let patch = {
            let ctx = TemplateContext::clone(ctx);
            smol::unblock(move || super::generated_crate_patches(&ctx)).await?
        };
        let mut probe = generated_manifest(ctx, package_name, patch, &FeatureTables::new())?;
        // The resolution reads dependencies, `[patch]` and `[features]`;
        // `[package.metadata]` is wasm-pack tuning a unit-metadata manifest
        // cannot hold.
        probe.package.metadata = None;
        let rendered = super::render_generated_cargo_toml(&probe)?;
        let manifest = toml::from_str::<cargo_toml::Manifest<()>>(&rendered)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Box::pin(super::resolved_forward_tables(
            facts,
            &manifest,
            base_dir,
            &["waterui", "hydrolysis"],
        ))
        .await
    }

    /// [`rendered_outputs`] against tables declaring both painter features on
    /// both packages — the shape of a current framework.
    #[cfg(test)]
    pub fn rendered_outputs_with_painters(
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<Vec<(std::path::PathBuf, Vec<u8>)>> {
        let declared = |features: &[&str]| features.iter().map(ToString::to_string).collect();
        let tables = FeatureTables::from([
            ("waterui".to_string(), declared(&["gpu", "cpu"])),
            ("hydrolysis".to_string(), declared(&["gpu", "cpu", "hwui"])),
        ]);
        rendered_outputs(ctx, package_name, &tables)
    }

    fn generated_manifest(
        ctx: &TemplateContext,
        package_name: &str,
        patch: cargo_toml::PatchSet,
        painter_tables: &FeatureTables,
    ) -> io::Result<GeneratedCargoManifest<GeneratedDependencyValue>> {
        let mut package = super::generated_package(package_name, Vec::new());
        package.autobins = Some(false);
        package.metadata = Some(super::GeneratedPackageMetadata {
            wasm_pack: super::GeneratedWasmPackMetadata {
                profile: super::GeneratedWasmPackProfiles {
                    release: super::GeneratedWasmPackProfile {
                        wasm_opt: [
                            "-O",
                            "--enable-bulk-memory",
                            "--enable-mutable-globals",
                            "--enable-sign-ext",
                            "--enable-nontrapping-float-to-int",
                            "--enable-reference-types",
                        ],
                    },
                },
            },
        });
        let mut bins = vec![GeneratedBinSection {
            name: package_name.to_string(),
            path: "src/main.rs".to_string(),
        }];
        if requires_cef(ctx) {
            bins.push(GeneratedBinSection {
                name: crate::project_model::project_types::cef_helper_binary_name(package_name),
                path: "src/bin/waterui-cef-helper.rs".to_string(),
            });
        }
        // The backend binary keeps the package's name (`build_binary` and
        // packaging select it by that name); the library target the web
        // bundle compiles takes a distinct one so the two never share an
        // output filename stem in the shared target directory.
        let mut lib = super::generated_lib(&["cdylib", "rlib"]);
        lib.name = Some(hydrolysis_library_target_name(package_name));
        if ctx.hydrolysis_theme_is_glass() && !has_hydrolysis_glass_support(ctx)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "`[hydrolysis] theme` selects `glass`, but the framework this project resolves                  does not distribute the `hydrolysis-glass` scaffold package",
            ));
        }
        let mut features = BTreeMap::from([
            // Shared-runtime linkage for non-Windows development and preview builds.
            ("dev".to_string(), vec!["dep:waterui-dylib".to_string()]),
            // The preview runtime module compiles under the feature
            // alone — it no longer consumes the `waterui-preview`
            // support-app crate.
            (
                "waterui-preview-mode".to_string(),
                vec![
                    "dep:waterui-preview-protocol".to_string(),
                    "hydrolysis/preview".to_string(),
                ],
            ),
            (
                "waterui-preview-test-mode".to_string(),
                vec![
                    "dep:waterui-testing".to_string(),
                    "dep:waterui-preview-protocol".to_string(),
                    "hydrolysis/preview".to_string(),
                ],
            ),
            (
                "waterui-mcp-mode".to_string(),
                vec![
                    "dep:waterui-mcp".to_string(),
                    "dep:waterui-testing".to_string(),
                    "dep:waterui-preview-protocol".to_string(),
                ],
            ),
        ]);
        if has_hydrolysis_glass_support(ctx)? {
            features.insert(
                "waterui-preview-glass".to_string(),
                if ctx.hydrolysis_theme_is_glass() {
                    Vec::new()
                } else {
                    vec!["dep:hydrolysis-glass".to_string()]
                },
            );
        }
        // The painters: an Android build enables the resolved painter's
        // feature on the launcher, mirroring the test-app's wiring — `gpu`
        // links the Cherenkov GPU attachment and the GPU-capable `waterui`,
        // `hwui` the platform `RenderNode` target and no GPU stack. A desktop
        // or offscreen build enables the resolved `[hydrolysis] render`
        // backends, `gpu` and/or `cpu`, and a web build enables `gpu`. Each
        // forward is kept only where the resolved package declares the
        // feature, so a framework revision that predates a painter resolves
        // without it.
        for capability in LAUNCHER_FEATURES {
            let forwards = super::feature_forwards(capability, painter_tables);
            if !forwards.is_empty() {
                features.insert((*capability).to_string(), forwards);
            }
        }
        if super::declares(painter_tables, "waterui", "erased-dispatch") {
            features.insert(
                "erased-dispatch".to_string(),
                vec!["waterui/erased-dispatch".to_string()],
            );
        }
        Ok(GeneratedCargoManifest {
            package,
            lib,
            bins,
            profile: super::generated_profiles(ctx.project_packages.as_ref())?,
            features,
            dependencies: cargo_dependencies(ctx)?,
            // The build script embeds the staged Windows icon resource; the
            // crate is a no-op on every other target.
            build_dependencies: BTreeMap::from([(
                "winresource".to_string(),
                GeneratedDependencyValue::Simple("0.1".to_string()),
            )]),
            target: cargo_target_dependencies(ctx)?,
            workspace: GeneratedWorkspaceSection {},
            patch,
        })
    }

    /// The `[lib]` target name of a generated Hydrolysis backend: the package
    /// name as a crate identifier with a `_lib` suffix, distinct from the
    /// `[[bin]]` that carries the package name itself.
    pub fn hydrolysis_library_target_name(package_name: &str) -> String {
        format!("{}_lib", package_name.replace('-', "_"))
    }

    /// Whether this application's graph links the bundled CEF runtime for
    /// any desktop OS — the helper `[[bin]]` is declared once for the
    /// whole manifest while the dependency lives in each OS's own table.
    ///
    /// A packaged CEF application needs a subprocess helper binary, and the
    /// helper needs the engine crate; both follow the application's own
    /// dependencies, never a manifest setting.
    fn requires_cef(ctx: &TemplateContext) -> bool {
        ctx.declares_cef_helper()
    }

    async fn generate_cargo_toml(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
        painter_tables: &FeatureTables,
    ) -> io::Result<()> {
        let patch = {
            let ctx = TemplateContext::clone(ctx);
            smol::unblock(move || super::generated_crate_patches(&ctx)).await?
        };
        let manifest = generated_manifest(ctx, package_name, patch, painter_tables)?;
        write_generated_cargo_toml(base_dir, manifest_text(&manifest)?).await
    }

    fn cargo_dependencies(
        ctx: &TemplateContext,
    ) -> io::Result<BTreeMap<String, GeneratedDependencyValue>> {
        Ok(BTreeMap::from([
            (
                ctx.crate_name.to_string(),
                GeneratedDependencyValue::detailed(GeneratedDependencyDetail {
                    path: Some(ctx.project_root_relative_path()),
                    ..GeneratedDependencyDetail::default()
                }),
            ),
            (
                "waterui".to_string(),
                GeneratedDependencyValue::detailed(
                    super::generated_dependency_from_spec(
                        ctx,
                        NativeBackendDependencySpec::new(
                            "waterui",
                            // Hydrolysis draws every pixel itself, so it has no
                            // native player to bridge — but whether the
                            // self-drawn realization is linked is the
                            // application's call: it declares `video-gpu` on
                            // its own `waterui` dependency, and feature
                            // unification carries that choice into this graph.
                            // Forcing it here would push the decoder stack
                            // into applications that never render video.
                            if ctx.ts_enabled { &["ts"] } else { &[] },
                            NativeBackendDependencySource::WateruiRoot,
                        ),
                    )?
                    .with_default_features(false),
                ),
            ),
            (
                // Optional so static, Windows, and wasm32 builds never compile
                // it; the launcher's `dev` feature selects it on non-Windows
                // targets alongside resolved `waterui-dylib/<feature>` forwards.
                "waterui-dylib".to_string(),
                GeneratedDependencyValue::detailed(
                    super::generated_dependency_from_spec(
                        ctx,
                        NativeBackendDependencySpec::new(
                            "waterui-dylib",
                            &[],
                            NativeBackendDependencySource::WorkspaceSubdir("utils/dylib"),
                        ),
                    )?
                    .with_default_features(false)
                    .with_optional(),
                ),
            ),
            (
                // Optional so a normal build on any target does not compile
                // it; the preview and MCP mode features select it
                // explicitly. Top-level rather than a target table: the
                // preview-mode build runs on Android too.
                "waterui-preview-protocol".to_string(),
                GeneratedDependencyValue::detailed(
                    super::generated_dependency_from_spec(
                        ctx,
                        NativeBackendDependencySpec::new(
                            "waterui-preview-protocol",
                            &[],
                            NativeBackendDependencySource::WorkspaceSubdir(
                                "components/devtools/preview/protocol",
                            ),
                        ),
                    )?
                    .with_default_features(false)
                    .with_optional(),
                ),
            ),
        ]))
    }

    fn cargo_target_dependencies(
        ctx: &TemplateContext,
    ) -> io::Result<BTreeMap<String, GeneratedTargetSection<GeneratedDependencyValue>>> {
        let mut target = BTreeMap::from([
            (
                "cfg(all(not(target_arch = \"wasm32\"), not(target_os = \"android\")))".to_string(),
                GeneratedTargetSection {
                    dependencies: native_target_dependencies(ctx, &["accessibility"])?,
                },
            ),
            (
                "cfg(target_os = \"android\")".to_string(),
                GeneratedTargetSection {
                    dependencies: android_target_dependencies(ctx)?,
                },
            ),
            (
                "cfg(target_arch = \"wasm32\")".to_string(),
                GeneratedTargetSection {
                    dependencies: wasm_target_dependencies(ctx)?,
                },
            ),
        ]);
        target.extend(native_os_target_dependencies(ctx)?);
        if let Some(ios) = ios_target_dependencies(ctx)? {
            target.insert(
                "cfg(target_os = \"ios\")".to_string(),
                GeneratedTargetSection { dependencies: ios },
            );
        }
        Ok(target)
    }

    fn hydrolysis_dependency_value(
        ctx: &TemplateContext,
        features: &[&str],
    ) -> io::Result<GeneratedDependencyValue> {
        Ok(GeneratedDependencyValue::detailed(
            super::generated_dependency_from_spec(
                ctx,
                NativeBackendDependencySpec::new(
                    "hydrolysis",
                    features,
                    NativeBackendDependencySource::FrameworkMember(HYDROLYSIS),
                ),
            )?
            .with_default_features(false),
        ))
    }

    /// The GPU capabilities the shared native table cannot hold for iOS:
    /// `video-gpu` and `map-gpu` are resolved from the application's iOS
    /// dependency graph so an iOS app without `Video` or `Map` links neither.
    fn ios_target_dependencies(
        ctx: &TemplateContext,
    ) -> io::Result<Option<BTreeMap<String, GeneratedDependencyValue>>> {
        let features = ctx.ios.hydrolysis_features();
        if features.is_empty() {
            return Ok(None);
        }
        Ok(Some(BTreeMap::from([(
            "hydrolysis".to_string(),
            hydrolysis_dependency_value(ctx, &features)?,
        )])))
    }

    /// The engine-dependent pieces the shared native table cannot hold:
    /// the `webview-system` and `video-gpu` Hydrolysis features and the
    /// `waterui-browser-cef` dependency legitimately differ per OS —
    /// `waterui-browser-wpe` enters the application's graph on Linux only —
    /// so each OS's section renders from that OS's own answers while
    /// everything engine-independent stays in the shared native table.
    fn native_os_target_dependencies(
        ctx: &TemplateContext,
    ) -> io::Result<BTreeMap<String, GeneratedTargetSection<GeneratedDependencyValue>>> {
        let browser = ctx.browser.desktop_answers()?;
        let mut tables = BTreeMap::new();
        for os in crate::platform::NativeOs::ALL {
            let mut dependencies = BTreeMap::new();
            // Hydrolysis bridges no native player, so an application linking
            // the GPU video player has Hydrolysis realize `Video` with it.
            let hydrolysis_features: Vec<&str> = browser
                .webview_backend_feature(os)
                .into_iter()
                .chain(browser.for_os(os).video_gpu.then_some("video-gpu"))
                .chain(browser.for_os(os).map_gpu.then_some("map-gpu"))
                .collect();
            if !hydrolysis_features.is_empty() {
                dependencies.insert(
                    "hydrolysis".to_string(),
                    hydrolysis_dependency_value(ctx, &hydrolysis_features)?,
                );
            }
            // The CEF subprocess helper is a second binary in this crate,
            // and it is the one process that must not start WaterUI at
            // all: it dispatches straight into Chromium. The engine crate
            // is the application's choice, so this dependency appears only
            // in the OS section whose graph links it — the helper source
            // gates its dispatch on the same set.
            if crate::project_model::project_types::declares_cef_helper(browser.for_os(os).engine) {
                dependencies.insert(
                    "waterui-browser-cef".to_string(),
                    GeneratedDependencyValue::detailed(
                        super::generated_dependency_from_spec(
                            ctx,
                            NativeBackendDependencySpec::new(
                                "waterui-browser-cef",
                                &["cef-runtime"],
                                NativeBackendDependencySource::WorkspaceDependency,
                            ),
                        )?
                        .with_default_features(false),
                    ),
                );
            }
            if !dependencies.is_empty() {
                tables.insert(
                    os.cfg().to_string(),
                    GeneratedTargetSection { dependencies },
                );
            }
        }
        Ok(tables)
    }

    /// The dependencies only the Android launcher compiles: the Hydrolysis
    /// runner's Android host, the JNI declarations `JNI_OnLoad` needs, and
    /// the GPU-capable `waterui` the registered app builds with. The
    /// desktop-only stack (winit, pollster, the MCP runtime) stays out; the
    /// preview pieces Android does need — `preview_runtime` and its
    /// `waterui-preview-protocol` dep — are top-level and optional, selected
    /// by `waterui-preview-mode`.
    fn android_target_dependencies(
        ctx: &TemplateContext,
    ) -> io::Result<BTreeMap<String, GeneratedDependencyValue>> {
        let mut hydrolysis_features = vec!["accessibility"];
        // One predicate drives both surfaces: the Gradle `webview/` module
        // substitution reads this same `webview_backend_feature` answer
        // through `hydrolysis_android_has_system_webview`.
        hydrolysis_features.extend(ctx.webview_backend_feature()?);
        hydrolysis_features.extend(ctx.video_gpu_backend_feature()?);
        hydrolysis_features.extend(ctx.map_gpu_backend_feature()?);
        let mut dependencies = BTreeMap::from([
            (
                "hydrolysis".to_string(),
                hydrolysis_dependency_value(ctx, &hydrolysis_features)?,
            ),
            // No `gpu` here: the GPU stack reaches `waterui` through the
            // launcher's `gpu` feature, so a `hwui` painter build links a
            // `waterui` without it.
            (
                "waterui".to_string(),
                GeneratedDependencyValue::detailed(
                    super::generated_dependency_from_spec(
                        ctx,
                        NativeBackendDependencySpec::new(
                            "waterui",
                            &[],
                            NativeBackendDependencySource::WateruiRoot,
                        ),
                    )?
                    .with_default_features(false),
                ),
            ),
            (
                "waterui-core".to_string(),
                GeneratedDependencyValue::detailed(
                    super::generated_dependency_from_spec(
                        ctx,
                        NativeBackendDependencySpec::new(
                            "waterui-core",
                            &[],
                            NativeBackendDependencySource::WorkspaceSubdir("core"),
                        ),
                    )?
                    .with_default_features(false),
                ),
            ),
            (
                "hydrolysis-m3".to_string(),
                hydrolysis_m3_dependency_value(ctx)?,
            ),
            (
                "jni".to_string(),
                GeneratedDependencyValue::simple("0.21.1"),
            ),
        ]);
        if let Some(glass) = hydrolysis_glass_dependency_value(ctx)? {
            dependencies.insert("hydrolysis-glass".to_string(), glass);
        }
        Ok(dependencies)
    }

    /// The dependencies of the native (non-Android, non-web) launcher.
    /// The platform host follows the target `cfg`; `hydrolysis_features` carries
    /// the shared host capabilities (such as `accessibility`).
    fn native_target_dependencies(
        ctx: &TemplateContext,
        hydrolysis_features: &[&str],
    ) -> io::Result<BTreeMap<String, GeneratedDependencyValue>> {
        let dependencies: BTreeMap<String, GeneratedDependencyValue> = BTreeMap::from([
            (
                "hydrolysis".to_string(),
                hydrolysis_dependency_value(ctx, hydrolysis_features)?,
            ),
            (
                "pollster".to_string(),
                GeneratedDependencyValue::simple("0.4"),
            ),
            (
                "waterui-core".to_string(),
                GeneratedDependencyValue::detailed(
                    super::generated_dependency_from_spec(
                        ctx,
                        NativeBackendDependencySpec::new(
                            "waterui-core",
                            &[],
                            NativeBackendDependencySource::WorkspaceSubdir("core"),
                        ),
                    )?
                    .with_default_features(false),
                ),
            ),
            ("serde".to_string(), GeneratedDependencyValue::simple("1")),
            (
                "serde_json".to_string(),
                GeneratedDependencyValue::simple("1"),
            ),
            (
                "waterui-mcp".to_string(),
                GeneratedDependencyValue::detailed(
                    super::generated_dependency_from_spec(
                        ctx,
                        NativeBackendDependencySpec::new(
                            "waterui-mcp",
                            &[],
                            NativeBackendDependencySource::WorkspaceSubdir(
                                "components/devtools/mcp/server",
                            ),
                        ),
                    )?
                    .with_default_features(false)
                    .with_optional(),
                ),
            ),
            (
                "waterui-testing".to_string(),
                GeneratedDependencyValue::detailed(
                    super::generated_dependency_from_spec(
                        ctx,
                        NativeBackendDependencySpec::new(
                            "waterui-testing",
                            &["session"],
                            NativeBackendDependencySource::WorkspaceSubdir("testing"),
                        ),
                    )?
                    .with_default_features(false)
                    .with_optional(),
                ),
            ),
            (
                "hydrolysis-m3".to_string(),
                hydrolysis_m3_dependency_value(ctx)?,
            ),
        ]);
        let mut dependencies = dependencies;
        if let Some(glass) = hydrolysis_glass_dependency_value(ctx)? {
            dependencies.insert("hydrolysis-glass".to_string(), glass);
        }
        Ok(dependencies)
    }

    fn hydrolysis_m3_dependency_value(
        ctx: &TemplateContext,
    ) -> io::Result<GeneratedDependencyValue> {
        if let Some(project_root) = ctx.project_root_path.as_deref()
            && let Some(local_path) =
                super::local_project_crate_path(project_root, "hydrolysis-m3")?
        {
            return Ok(GeneratedDependencyValue::detailed(
                GeneratedDependencyDetail::path(&local_path).with_default_features(false),
            ));
        }
        Ok(GeneratedDependencyValue::detailed(
            super::generated_dependency_from_spec(
                ctx,
                NativeBackendDependencySpec::new(
                    "hydrolysis-m3",
                    &[],
                    NativeBackendDependencySource::WorkspaceDependency,
                ),
            )?
            .with_default_features(false),
        ))
    }

    fn hydrolysis_glass_dependency_value(
        ctx: &TemplateContext,
    ) -> io::Result<Option<GeneratedDependencyValue>> {
        optional_hydrolysis_glass_dependency(ctx).map(|glass| {
            glass.map(|glass| {
                GeneratedDependencyValue::detailed(if ctx.hydrolysis_theme_is_glass() {
                    glass.with_default_features(false)
                } else {
                    glass.with_default_features(false).with_optional()
                })
            })
        })
    }

    fn has_hydrolysis_glass_support(ctx: &TemplateContext) -> io::Result<bool> {
        Ok(optional_hydrolysis_glass_dependency(ctx)?.is_some())
    }

    fn optional_hydrolysis_glass_dependency(
        ctx: &TemplateContext,
    ) -> io::Result<Option<GeneratedDependencyDetail>> {
        if let Some(project_root) = ctx.project_root_path.as_deref()
            && let Some(local_path) =
                super::local_project_crate_path(project_root, "hydrolysis-glass")?
        {
            return Ok(Some(GeneratedDependencyDetail::path(&local_path)));
        }
        if !ctx.framework.has_scaffold("hydrolysis-glass")
            || ctx
                .framework
                .require_distributable("hydrolysis-glass")
                .is_err()
        {
            return Ok(None);
        }
        super::generated_dependency_from_spec(
            ctx,
            NativeBackendDependencySpec::new(
                "hydrolysis-glass",
                &[],
                NativeBackendDependencySource::WorkspaceDependency,
            ),
        )
        .map(Some)
    }

    fn wasm_target_dependencies(
        ctx: &TemplateContext,
    ) -> io::Result<BTreeMap<String, GeneratedDependencyValue>> {
        let mut dependencies = BTreeMap::from([
            (
                "hydrolysis".to_string(),
                hydrolysis_dependency_value(ctx, &ctx.web.hydrolysis_features())?,
            ),
            (
                "wasm-bindgen".to_string(),
                GeneratedDependencyValue::simple("0.2"),
            ),
            (
                "hydrolysis-m3".to_string(),
                hydrolysis_m3_dependency_value(ctx)?,
            ),
        ]);
        if let Some(glass) = hydrolysis_glass_dependency_value(ctx)? {
            dependencies.insert("hydrolysis-glass".to_string(), glass);
        }
        Ok(dependencies)
    }
}

/// The shared embedded trees every Hydrolysis Android composite writes
/// alongside its own module tree — the Gradle root files and the generic
/// Android wrapper set — so `scaffold` and `rendered_outputs` for both the
/// app and the preview host walk one list.
const HYDROLYSIS_ANDROID_SHARED_DIRS: &[(TemplateNamespace, &Dir<'_>)] = &[
    (
        TemplateNamespace::HydrolysisAndroidShared,
        &embedded::HYDROLYSIS_ANDROID_SHARED,
    ),
    (TemplateNamespace::AndroidShared, &embedded::ANDROID_SHARED),
];

/// The rendered file set for one Hydrolysis Android composite: its own
/// module tree plus the shared trees.
fn hydrolysis_android_rendered_outputs(
    namespace: TemplateNamespace,
    module: &Dir<'_>,
    ctx: &TemplateContext,
) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut outputs = render_dir_outputs(namespace, module, ctx)?;
    for (shared_namespace, shared_dir) in HYDROLYSIS_ANDROID_SHARED_DIRS {
        outputs.extend(render_dir_outputs(*shared_namespace, shared_dir, ctx)?);
    }
    if matches!(namespace, TemplateNamespace::HydrolysisAndroid)
        && let Some(xml) = ctx.network.render_android_network_security_config()?
    {
        outputs.push((
            PathBuf::from(crate::network::ANDROID_NETWORK_SECURITY_CONFIG_PATH),
            xml.into_bytes(),
        ));
    }
    if matches!(namespace, TemplateNamespace::HydrolysisAndroid)
        && let Some(xml) = ctx.links.render_android_asset_statements()?
    {
        outputs.push((
            PathBuf::from(crate::links::ANDROID_ASSET_STATEMENTS_PATH),
            xml.into_bytes(),
        ));
    }
    Ok(outputs)
}

/// Write a Hydrolysis Android composite — the module tree plus the shared
/// trees — through `write_file_if_changed`, so a re-scaffold that produced
/// nothing new dirties no Gradle input, then finish with `gradlew`'s
/// executable bit and `local.properties`.
async fn scaffold_hydrolysis_android_project(
    host: &crate::toolchain::Host,
    base_dir: &Path,
    namespace: TemplateNamespace,
    module: &Dir<'static>,
    ctx: &TemplateContext,
) -> io::Result<()> {
    for (relative, contents) in hydrolysis_android_rendered_outputs(namespace, module, ctx)? {
        let path = base_dir.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).await?;
        }
        write_file_if_changed(&path, &contents).await?;
    }
    if matches!(namespace, TemplateNamespace::HydrolysisAndroid)
        && !ctx.android_has_network_security_config()
    {
        let stale = base_dir.join(crate::network::ANDROID_NETWORK_SECURITY_CONFIG_PATH);
        match fs::remove_file(&stale).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    if matches!(namespace, TemplateNamespace::HydrolysisAndroid)
        && !ctx.android_has_asset_statements()
    {
        let stale = base_dir.join(crate::links::ANDROID_ASSET_STATEMENTS_PATH);
        match fs::remove_file(&stale).await {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    finish_hydrolysis_android_scaffold(host, base_dir).await
}

/// The generated Gradle app that runs a `WaterUI` application through the
/// Hydrolysis Android host: a Kotlin `HydrolysisActivity` subclass, the
/// painter band, and the Rust cdylib wiring — rendered under
/// `<backend>/android` beside the launcher crate `templates::hydrolysis`
/// scaffolds.
pub mod hydrolysis_android {
    use super::{Path, PathBuf, TemplateContext, TemplateNamespace, embedded, io};

    /// Write all Hydrolysis Android app templates to the given directory.
    ///
    /// # Errors
    ///
    /// Returns an error if file operations fail.
    pub async fn scaffold(
        host: &crate::toolchain::Host,
        base_dir: &Path,
        ctx: &TemplateContext,
    ) -> io::Result<()> {
        super::scaffold_hydrolysis_android_project(
            host,
            base_dir,
            TemplateNamespace::HydrolysisAndroid,
            &embedded::HYDROLYSIS_ANDROID,
            ctx,
        )
        .await
    }

    /// Every file `scaffold` would write, as backend-relative path and
    /// content, without touching the filesystem.
    ///
    /// # Errors
    ///
    /// Returns an error if template rendering fails.
    pub fn rendered_outputs(ctx: &TemplateContext) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
        super::hydrolysis_android_rendered_outputs(
            TemplateNamespace::HydrolysisAndroid,
            &embedded::HYDROLYSIS_ANDROID,
            ctx,
        )
    }
}

/// Hydrolysis Android embedded-library (`waterui` AAR) templates.
pub mod hydrolysis_android_embedded {
    use super::{Path, TemplateContext, TemplateNamespace, embedded, io};

    #[cfg(test)]
    use super::PathBuf;

    /// Write the embedded-library Gradle project (the shared root files plus
    /// the `waterui` AAR module) to the given directory.
    ///
    /// # Errors
    ///
    /// Returns an error if file operations fail.
    pub async fn scaffold(
        host: &crate::toolchain::Host,
        base_dir: &Path,
        ctx: &TemplateContext,
    ) -> io::Result<()> {
        super::scaffold_hydrolysis_android_project(
            host,
            base_dir,
            TemplateNamespace::HydrolysisAndroidEmbedded,
            &embedded::HYDROLYSIS_ANDROID_EMBEDDED,
            ctx,
        )
        .await
    }

    /// Every file `scaffold` would write, as backend-relative path and
    /// content, without touching the filesystem.
    ///
    /// # Errors
    ///
    /// Returns an error if template rendering fails.
    #[cfg(test)]
    pub fn rendered_outputs(ctx: &TemplateContext) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
        super::hydrolysis_android_rendered_outputs(
            TemplateNamespace::HydrolysisAndroidEmbedded,
            &embedded::HYDROLYSIS_ANDROID_EMBEDDED,
            ctx,
        )
    }
}

/// The generated `water preview --platform android` host: a thin
/// `dev.waterui.hydrolysis.preview` app module whose APK carries the pinned
/// Hydrolysis host's `preview` library — the instrumentation and JNI bridge —
/// rendered under `<backend>/android-preview-host/` beside the launcher crate
/// `templates::hydrolysis` scaffolds.
pub mod hydrolysis_android_preview {
    use super::{Path, PathBuf, TemplateContext, TemplateNamespace, embedded, io};

    /// Write all preview host templates to the given directory.
    ///
    /// Renders through [`rendered_outputs`] and writes with
    /// `write_file_if_changed`, so a re-scaffold that produced nothing new
    /// dirties no Gradle input.
    ///
    /// # Errors
    ///
    /// Returns an error if template rendering or file writing fails.
    pub async fn scaffold(
        host: &crate::toolchain::Host,
        base_dir: &Path,
        ctx: &TemplateContext,
    ) -> io::Result<()> {
        super::scaffold_hydrolysis_android_project(
            host,
            base_dir,
            TemplateNamespace::HydrolysisAndroidPreview,
            &embedded::HYDROLYSIS_ANDROID_PREVIEW,
            ctx,
        )
        .await
    }

    /// Every file `scaffold` would write, as host-relative path and content,
    /// without touching the filesystem.
    ///
    /// # Errors
    ///
    /// Returns an error if template rendering fails.
    pub fn rendered_outputs(ctx: &TemplateContext) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
        super::hydrolysis_android_rendered_outputs(
            TemplateNamespace::HydrolysisAndroidPreview,
            &embedded::HYDROLYSIS_ANDROID_PREVIEW,
            ctx,
        )
    }
}

/// The `gradlew` executable bit and `local.properties` that end a Hydrolysis
/// Android scaffold — the shared trees carry only their files.
///
/// `gradle-wrapper.jar` materializes at first Gradle run, so no binary lands
/// in the worktree.
async fn finish_hydrolysis_android_scaffold(
    host: &crate::toolchain::Host,
    base_dir: &Path,
) -> io::Result<()> {
    // Make gradlew executable
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let gradlew_path = base_dir.join("gradlew");
        if gradlew_path.exists() {
            let mut perms = fs::metadata(&gradlew_path).await?.permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&gradlew_path, perms).await?;
        }
    }

    // Generate local.properties with Android SDK path
    if let Some(sdk_path) = crate::android::toolchain::AndroidSdk::detect_path(host) {
        let local_props = base_dir.join("local.properties");
        let content = format!("sdk.dir={}\n", normalize_path_for_config(&sdk_path));
        write_file_if_changed(&local_props, content.as_bytes()).await?;
    }

    Ok(())
}

/// Experimental terminal (TUI) backend templates.
///
/// `water run --tui` generates a thin launcher crate into the project's managed
/// build cache. The crate depends on the pinned `waterui-tui` backend and calls
/// its `run_app` entry point with the application's composed `App`.
pub mod tui {
    use cargo_toml::{Dependency, DependencyDetail, Manifest, Package, Workspace};

    use super::{
        NativeBackendDependencySource, NativeBackendDependencySpec, Path, PathBuf, TemplateContext,
        TemplateNamespace, embedded, io, normalize_path_for_config, scaffold_dir,
        write_file_if_changed,
    };
    use crate::build_info::TUI_BACKEND;

    /// `waterui-*` crates `waterui-tui` names directly that the framework's own
    /// `[patch.crates-io]` table never lists — the workspace only patches crates
    /// an extracted backend depends on, and none names these two. Without
    /// entries here they resolve from the registry beside the checkout- or
    /// channel-sourced graph, so `App` becomes a different type on either side
    /// of the launcher's `run_app` call. Values are in-checkout directories.
    const EXTRA_PATCHES: &[(&str, &str)] = &[
        ("waterui-internal", "src"),
        ("waterui-navigation", "components/foundation/navigation"),
    ];

    /// Write all TUI launcher templates to the given directory.
    ///
    /// # Errors
    ///
    /// Returns an error if file operations or manifest rendering fail.
    pub async fn scaffold(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<()> {
        generate_cargo_toml(base_dir, ctx, package_name).await?;
        scaffold_dir(TemplateNamespace::Tui, &embedded::TUI, base_dir, ctx).await
    }

    /// Every file `scaffold` would write, as launcher-relative path and
    /// content, without touching the filesystem.
    ///
    /// # Errors
    ///
    /// Returns an error if template or manifest rendering fails.
    pub fn rendered_outputs(
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
        let mut outputs = super::render_dir_outputs(TemplateNamespace::Tui, &embedded::TUI, ctx)?;
        outputs.push((
            PathBuf::from("Cargo.toml"),
            render_cargo_toml(ctx, package_name)?.into_bytes(),
        ));
        Ok(outputs)
    }

    async fn generate_cargo_toml(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<()> {
        let toml_string = render_cargo_toml(ctx, package_name)?;
        super::fs::create_dir_all(base_dir).await?;
        write_file_if_changed(&base_dir.join("Cargo.toml"), toml_string.as_bytes()).await
    }

    fn render_cargo_toml(ctx: &TemplateContext, package_name: &str) -> io::Result<String> {
        let mut manifest = Manifest::<()>::default();
        let mut package = Package::new(package_name.to_string(), super::cargo_semver("0.1.0"));
        package.edition = cargo_toml::Inheritable::Set(cargo_toml::Edition::E2024);
        manifest.package = Some(package);
        // The launcher is its own workspace root and therefore inherits no
        // profile — a TUI built at opt-level 0 cannot push frames, so the dev
        // profile has to be carried here like every other generated crate.
        manifest.profile = super::generated_profiles(ctx.project_packages.as_ref())?;

        manifest.dependencies.insert(
            ctx.crate_name.to_string(),
            Dependency::Detailed(Box::new(DependencyDetail {
                path: Some(ctx.project_root_relative_path()),
                ..Default::default()
            })),
        );
        manifest.dependencies.insert(
            "waterui".to_string(),
            Dependency::Detailed(Box::new(
                super::generated_dependency_from_spec(
                    ctx,
                    NativeBackendDependencySpec::new(
                        "waterui",
                        &[],
                        NativeBackendDependencySource::WateruiRoot,
                    ),
                )?
                .with_default_features(false)
                .into_cargo(),
            )),
        );
        manifest
            .dependencies
            .insert("waterui-tui".to_string(), tui_backend_dependency(ctx)?);

        manifest.workspace = Some(Workspace::default());
        manifest.patch = tui_patch_set(ctx)?;

        toml::to_string_pretty(&manifest)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }

    /// The `waterui-tui` dependency the launcher resolves:
    /// `WATERUI_TUI_PATH` when set (the escape hatch for developing the backend
    /// itself), a `water-rs/tui-backend` checkout beside a local `waterui_path`, and
    /// the pinned backend revision otherwise.
    fn tui_backend_dependency(ctx: &TemplateContext) -> io::Result<Dependency> {
        if let Some(path) = ctx.backend_checkouts.tui.as_deref() {
            return Ok(path_dependency(&dunce::canonicalize(path)?));
        }
        if let Some(root) = ctx
            .waterui_workspace_root()
            .and_then(|root| dunce::canonicalize(root).ok())
            && let Some(sibling) = root
                .parent()
                .map(|parent| parent.join("water-rs/tui-backend"))
            && sibling.join("Cargo.toml").is_file()
        {
            return Ok(path_dependency(&sibling));
        }
        Ok(Dependency::Detailed(Box::new(DependencyDetail {
            git: Some(TUI_BACKEND.repository_url.to_string()),
            rev: Some(TUI_BACKEND.revision.to_string()),
            ..Default::default()
        })))
    }

    fn path_dependency(path: &Path) -> Dependency {
        Dependency::Detailed(Box::new(DependencyDetail {
            path: Some(normalize_path_for_config(path)),
            ..Default::default()
        }))
    }

    /// The `[patch]` table the launcher needs as its own workspace root: the
    /// checkout's or channel's set every other generated crate gets, plus the
    /// [`EXTRA_PATCHES`] entries `waterui-tui` alone requires, with the
    /// project's own entries merged over both.
    fn tui_patch_set(ctx: &TemplateContext) -> io::Result<cargo_toml::PatchSet> {
        let waterui_root = ctx.waterui_workspace_root();
        let mut patch = super::framework_crate_patches(ctx)?;
        let crates_io = patch.entry("crates-io".to_string()).or_default();
        if let Some(root) = &waterui_root {
            for &(name, subdir) in EXTRA_PATCHES {
                crates_io
                    .entry(name.to_string())
                    .or_insert_with(|| path_dependency_patch(&root.join(subdir)));
            }
        } else if let Some((repository, revision)) = ctx.framework.git_source() {
            for &(name, _) in EXTRA_PATCHES {
                crates_io.entry(name.to_string()).or_insert_with(|| {
                    Dependency::Detailed(Box::new(
                        ctx.framework.generated_git_dependency(repository, revision),
                    ))
                });
            }
        }
        super::with_project_patches_for_context(ctx, patch)
    }

    fn path_dependency_patch(path: &Path) -> Dependency {
        Dependency::Detailed(Box::new(DependencyDetail {
            path: Some(normalize_path_for_config(path)),
            ..Default::default()
        }))
    }
}

/// The manifest at `path` exactly as written — no workspace inheritance
/// completed and no targets discovered from the package's sources, the
/// filesystem walks `cargo_toml::Manifest::from_path` performs. Every
/// reader here takes tables Cargo never inherits (`[workspace]`,
/// `[patch]`, `[features]`, `[package] name`).
fn parse_cargo_manifest(path: &Path) -> Result<cargo_toml::Manifest, cargo_toml::Error> {
    cargo_toml::Manifest::from_slice(&std::fs::read(path)?)
}

/// Reads the `[patch]` tables from the workspace root that governs a build
/// rooted at `project_root`, with path patches made absolute and normalized
/// for config files the same way every other path the crate renders is.
pub fn collect_workspace_patches(project_root: &Path) -> io::Result<cargo_toml::PatchSet> {
    let Some((workspace_dir, source)) = find_workspace_manifest(project_root)? else {
        return Ok(cargo_toml::PatchSet::default());
    };

    let mut patches = source.patch;
    for deps in patches.values_mut() {
        for dependency in deps.values_mut() {
            if let cargo_toml::Dependency::Detailed(detail) = dependency
                && let Some(path) = detail.path.take()
            {
                detail.path = Some(normalize_path_for_config(&workspace_dir.join(path)));
            }
        }
    }
    patch_framework_git_source(&mut patches);
    Ok(patches)
}

/// The canonical repository extracted `WaterUI` crates declare their
/// `waterui-*` dependencies against — the source a `[patch]` table must name
/// to redirect those dependencies.
fn framework_git_source() -> String {
    env!("WATERUI_FRAMEWORK_REPOSITORY")
        .trim_end_matches(".git")
        .to_string()
}

/// Mirror a patch set's `crates-io` path entries onto the framework's
/// repository source.
///
/// Extracted backend/component crates declare their `waterui-*` dependencies
/// as `git = "<repo>"`, which a `[patch.crates-io]` table cannot redirect —
/// Cargo only patches the source a dependency actually names. Without the
/// repository-source table the graph carries a second copy of every framework
/// crate and `View` splits across the two (#758). Only path entries are
/// mirrored — they name crates living in the checkout the table was read
/// from, so a dependency on that name from the framework's repository must
/// resolve to the same tree; entries patched to another source (a fork's git
/// pin) are left alone.
fn patch_framework_git_source(patches: &mut cargo_toml::PatchSet) {
    let path_entries: Vec<(String, String)> = patches
        .get("crates-io")
        .into_iter()
        .flatten()
        .filter_map(|(name, dependency)| match dependency {
            cargo_toml::Dependency::Detailed(detail) => detail
                .path
                .as_ref()
                .map(|path| (name.clone(), path.clone())),
            _ => None,
        })
        .collect();
    if path_entries.is_empty() {
        return;
    }
    let repository_source = patches.entry(framework_git_source()).or_default();
    for (name, path) in path_entries {
        repository_source.insert(
            name,
            cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                path: Some(path),
                ..cargo_toml::DependencyDetail::default()
            })),
        );
    }
}

/// Whether a checkout member package is part of the framework a generated
/// crate pins: a `waterui*` crate or a framework member such as
/// `hydrolysis`.
fn is_framework_package(name: &str) -> bool {
    name.starts_with("waterui")
        || FRAMEWORK_MEMBERS
            .iter()
            .any(|member| member.package == name)
}

/// [`collect_workspace_patches`] plus a `{ path }` entry for every framework
/// member package the checkout's own patch table leaves out — the workspace's
/// glob members (`waterui-testing`, …) and the `*-path` members
/// (`hydrolysis`) carry no entry of their own, and without one a generated
/// crate resolves their registry copies beside the patched siblings (#197,
/// #1635). The member set is read off the checkout's workspace globs, the
/// same source of truth channel resolution reads from the framework
/// lockfile. Additions ride every table the set already carries, `crates-io`
/// and the repository-source mirror alike.
pub fn collect_framework_checkout_patches(
    workspace_root: &Path,
    members: &[crate::framework::CheckoutMember],
) -> io::Result<cargo_toml::PatchSet> {
    let mut patches = collect_workspace_patches(workspace_root)?;
    for member in members {
        if !is_framework_package(&member.name) {
            continue;
        }
        let path = normalize_path_for_config(&workspace_root.join(&member.dir));
        for table in patches.values_mut() {
            table.entry(member.name.clone()).or_insert_with(|| {
                cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                    path: Some(path.clone()),
                    ..cargo_toml::DependencyDetail::default()
                }))
            });
        }
    }
    Ok(patches)
}

/// The `[patch]` tables a generated crate resolves with: the framework's
/// ([`framework_crate_patches`]) with the project's own merged over them
/// through [`with_project_patches`].
fn local_project_crate_path(project_root: &Path, crate_name: &str) -> io::Result<Option<PathBuf>> {
    use cargo_toml::Dependency;

    let manifest_path = project_root.join("Cargo.toml");
    if !manifest_path.is_file() {
        return Ok(None);
    }
    let manifest = parse_cargo_manifest(&manifest_path)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if manifest
        .package
        .as_ref()
        .is_some_and(|package| package.name == crate_name)
    {
        return Ok(Some(project_root.to_path_buf()));
    }
    if let Some(Dependency::Detailed(detail)) = manifest.dependencies.get(crate_name)
        && let Some(path) = detail.path.as_deref()
    {
        return Ok(Some(project_root.join(path)));
    }
    Ok(None)
}

fn generated_crate_patches(ctx: &TemplateContext) -> io::Result<cargo_toml::PatchSet> {
    let mut patches = with_project_patches_for_context(ctx, framework_crate_patches(ctx)?)?;
    if let Some(project_root) = ctx.project_root_path.as_deref() {
        for crate_name in ["hydrolysis-m3", "hydrolysis-glass"] {
            if let Some(local_path) = local_project_crate_path(project_root, crate_name)? {
                let resolved = dunce::canonicalize(&local_path).unwrap_or(local_path);
                let crates_io = patches.entry("crates-io".to_string()).or_default();
                let detail = cargo_toml::DependencyDetail {
                    path: Some(normalize_path_for_config(&resolved)),
                    ..Default::default()
                };
                crates_io.insert(
                    crate_name.to_string(),
                    cargo_toml::Dependency::Detailed(Box::new(detail)),
                );
            }
        }
    }
    Ok(patches)
}

/// The framework's `[patch]` tables for a generated crate: the checkout's own
/// when `waterui_path` names a checkout — carrying the repository-source
/// mirror [`collect_workspace_patches`] synthesizes — and the resolved
/// channel's otherwise, whose resolution rebases the same table onto the
/// channel's revision.
fn framework_crate_patches(ctx: &TemplateContext) -> io::Result<cargo_toml::PatchSet> {
    ctx.waterui_workspace_root().map_or_else(
        || Ok(ctx.framework.patches()),
        |root| collect_framework_checkout_patches(&root, ctx.local_sources.workspace_members()),
    )
}

/// `framework` merged with the `[patch]` tables governing the project's own
/// build at `project_root`.
///
/// A generated crate is its own workspace root inside the build cache, and
/// Cargo honours `[patch]` only from the root of the workspace being built.
/// Without the project's tables an application that pins a crate — an
/// unreleased component through a git revision, a fork carrying a fix — links
/// the unpatched source into everything the CLI builds, or two copies of it
/// when the project also depends on the pinned crate directly (#178, #1997).
/// Every source key the project patches is carried, and its `path` entries
/// are made absolute, since the generated crate lives outside the project.
/// A crate both sides patch takes the project's entry, as the project's own
/// build does (see [`crate::patch_tables::merge`]), except when `framework`
/// already resolves that crate to a local checkout `path` and the project's
/// entry is non-`path` (for instance a downstream workspace's
/// `[patch.crates-io]` pinning `waterui-*` to `git = "https://github.com/water-rs/waterui"`):
/// generated manifests link the checkout by `path` directly, so replacing a
/// checkout `path` patch with a `git` patch splits the graph into two copies
/// and trips `links = "waterui"` (#5803). Any remaining project `git` patch
/// targeting the framework repository for another member of that local
/// checkout is redirected to the checkout member's `path` as well.
///
/// # Errors
///
/// Returns an error when the project's manifest cannot be read.
pub fn with_project_patches(
    framework: cargo_toml::PatchSet,
    project_root: Option<&Path>,
    checkout: Option<(&Path, &[crate::framework::CheckoutMember])>,
) -> io::Result<cargo_toml::PatchSet> {
    let Some(project_root) = project_root else {
        return Ok(framework);
    };
    let project = collect_workspace_patches(project_root)?;
    let reconciled = reconcile_project_patches(&framework, project, checkout);
    Ok(crate::patch_tables::merge(framework, reconciled))
}

fn with_project_patches_for_context(
    ctx: &TemplateContext,
    framework: cargo_toml::PatchSet,
) -> io::Result<cargo_toml::PatchSet> {
    let checkout_root = ctx.waterui_workspace_root();
    let checkout = checkout_root
        .as_deref()
        .map(|root| (root, ctx.local_sources.workspace_members()));
    with_project_patches(framework, ctx.project_root_path.as_deref(), checkout)
}

fn is_path_patch(dependency: &cargo_toml::Dependency) -> bool {
    matches!(
        dependency,
        cargo_toml::Dependency::Detailed(detail) if detail.path.is_some()
    )
}

fn framework_checkout_root(framework: &cargo_toml::PatchSet) -> Option<PathBuf> {
    let dependency = framework.get("crates-io")?.get("waterui")?;
    let cargo_toml::Dependency::Detailed(detail) = dependency else {
        return None;
    };
    detail
        .path
        .as_deref()
        .map(|path| collapse_dotdot(Path::new(path)))
}

fn reconcile_project_patches(
    framework: &cargo_toml::PatchSet,
    project: cargo_toml::PatchSet,
    checkout: Option<(&Path, &[crate::framework::CheckoutMember])>,
) -> cargo_toml::PatchSet {
    let framework_repo = framework_git_source();
    let framework_repo_canonical =
        crate::project_model::framework::canonical_git_url(&framework_repo);
    let inferred_root = checkout
        .map(|(root, _)| root.to_path_buf())
        .or_else(|| framework_checkout_root(framework));
    let mut loaded_members: Option<Vec<crate::framework::CheckoutMember>> = None;

    let mut reconciled = cargo_toml::PatchSet::new();
    for (registry, dependencies) in project {
        let mut table = std::collections::BTreeMap::new();
        for (name, dependency) in dependencies {
            if !is_path_patch(&dependency)
                && framework
                    .get(&registry)
                    .and_then(|existing| existing.get(&name))
                    .is_some_and(is_path_patch)
            {
                tracing::debug!(
                    source = %registry,
                    package = %name,
                    "keeping local framework path patch over non-path project patch"
                );
                continue;
            }

            let redirected = if !is_path_patch(&dependency)
                && let cargo_toml::Dependency::Detailed(detail) = &dependency
                && let Some(git) = detail.git.as_deref()
                && crate::project_model::framework::canonical_git_url(git)
                    == framework_repo_canonical
                && let Some(root) = inferred_root.as_deref()
            {
                let members: &[crate::framework::CheckoutMember] =
                    if let Some((_, members)) = checkout {
                        members
                    } else {
                        loaded_members.get_or_insert_with(|| {
                            crate::framework::checkout_member_packages(root).unwrap_or_default()
                        })
                    };
                let package_name = detail.package.as_deref().unwrap_or(&name);
                members
                    .iter()
                    .find(|member| member.name == package_name)
                    .map(|member| {
                        tracing::debug!(
                            source = %registry,
                            package = %name,
                            checkout_member = %member.name,
                            "redirecting framework git patch to local checkout member path"
                        );
                        cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                            package: detail.package.clone(),
                            path: Some(normalize_path_for_config(&root.join(&member.dir))),
                            ..cargo_toml::DependencyDetail::default()
                        }))
                    })
            } else {
                None
            };

            table.insert(name, redirected.unwrap_or(dependency));
        }
        if !table.is_empty() {
            reconciled.insert(registry, table);
        }
    }
    reconciled
}

/// The stamp recording what a managed crate's `Cargo.lock` was last seeded
/// from — the project's lockfile plus the canonical lock's checksum — kept
/// beside the crate's own `Cargo.lock`.
pub const LOCKFILE_SEED: &str = "Cargo.lock.seed";

/// The seed-merge format a [`LOCKFILE_SEED`] stamp was written under,
/// recorded in the stamp itself. The merge rules in
/// [`crate::framework::seed_packages`] are an input to the seed the same
/// way the project lock is: a CLI whose rules differ must re-seed once
/// rather than trust a stamp an older merge wrote. Bump this when the
/// merge — or the stamp's own layout — changes.
const LOCKFILE_SEED_FORMAT: u32 = 4;

/// Seed a managed crate's `Cargo.lock` from the application's lockfile.
///
/// A managed crate is its own Cargo workspace, so left alone it resolves its
/// dependency graph fresh from the registry the first time it is built, and
/// the application ships with versions nothing in the project pins or tests
/// (#312). Copying the project's lockfile in before Cargo resolves keeps
/// every version the project already pins; Cargo then only adds the entries
/// the managed crate needs on top and prunes the ones it does not use.
///
/// When `canonical` carries the channel's certified `Water.lock`, the seed is
/// the same merge `prepare_build` writes — certified identities for every
/// name the canonical lock records — so a managed crate resolved outside the
/// build (the create-time and `water fetch` font scans) cannot pin a
/// generation the channel contradicts (#203).
///
/// The write is gated on the seed's inputs, never on the managed
/// `Cargo.lock` itself: Cargo rewrites the lock on every resolution — the
/// `cargo_lock` serialisation this writes is not the layout Cargo re-emits —
/// so the file on disk holds Cargo's merge of the seed, which a comparison
/// against the seed reads as a change on every run and re-seeds forever
/// (#2073). The stamp at [`LOCKFILE_SEED`] records the inputs instead, and
/// the crate is re-seeded only when the project's lockfile or the canonical
/// lock changed since the last seed, or when the crate has no `Cargo.lock`
/// at all. A project without a lockfile has nothing of its own to pin yet;
/// the canonical lock still seeds when the channel carries one — the
/// create-time font scans reach the managed crate before the project first
/// resolves, and the certified pins the channel locks — a yanked registry
/// release among them (#1240) — are the versions Cargo may keep.
///
/// # Errors
///
/// Returns an error when the lockfiles cannot be read or written.
pub async fn seed_lockfile(
    base_dir: &Path,
    project_lockfile: &Path,
    canonical: Option<&crate::framework::CanonicalLock<'_>>,
) -> io::Result<()> {
    seed_lockfile_for_features(base_dir, project_lockfile, canonical, &[]).await
}

/// Seed a managed crate's `Cargo.lock` for a specific `features` selection.
///
/// The stamp records the managed crate's own `Cargo.toml` digest and the
/// sorted feature selection alongside the project and canonical locks: an
/// earlier `cargo metadata` pass under a narrower feature set (or an earlier
/// scaffold manifest) prunes inactive packages — such as `hyper-util`,
/// `rustls-platform-verifier`, or `xcb` — out of the managed `Cargo.lock`.
/// Recording both in the stamp ensures a subsequent build that enables
/// additional features or updates the manifest re-seeds those canonical pins
/// before Cargo resolves. Conversely, when an earlier pass already seeded a
/// superset of `features` for the same lockfiles and managed manifest — for
/// example an unqualified scaffold seed or an initial feature probe followed
/// by a wider build — both `Cargo.lock` and the superset stamp stay untouched
/// so repeat runs never ping-pong `Cargo.lock` (#2073, #1648, #5555).
///
/// # Errors
///
/// Returns an error when the lockfiles or managed manifest cannot be read or written.
pub async fn seed_lockfile_for_features(
    base_dir: &Path,
    project_lockfile: &Path,
    canonical: Option<&crate::framework::CanonicalLock<'_>>,
    features: &[String],
) -> io::Result<()> {
    let seed = match fs::read(project_lockfile).await {
        Ok(seed) => seed,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if canonical.is_none() {
                tracing::debug!(
                    lockfile = %project_lockfile.display(),
                    "project has no lockfile; the managed crate resolves on its own"
                );
                return Ok(());
            }
            tracing::debug!(
                lockfile = %project_lockfile.display(),
                "project has no lockfile; the managed crate seeds from the canonical lock alone"
            );
            // An empty lockfile carries no project pins: the merge below
            // fills it with the canonical entries alone.
            b"version = 4\n".to_vec()
        }
        Err(error) => return Err(error),
    };

    let managed_manifest = match fs::read(base_dir.join("Cargo.toml")).await {
        Ok(bytes) => Some(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };

    let seed_copy = base_dir.join(LOCKFILE_SEED);
    let managed_lockfile = base_dir.join("Cargo.lock");
    let base_prefix = seed_stamp_base(&seed, canonical, managed_manifest.as_deref());
    let stamp = seed_stamp_with_features(&base_prefix, features);
    let seeded_from = match fs::read(&seed_copy).await {
        Ok(previous) => seed_stamp_covers_features(&previous, &base_prefix, features),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    if seeded_from && managed_lockfile.exists() {
        return Ok(());
    }

    let previous: Option<cargo_lock::Lockfile> = match fs::read(&managed_lockfile).await {
        Ok(contents) => Some(parse_lockfile(&contents)?),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    // The project's pins do not name the packages only the managed crate
    // resolves; without the channel's certified pins Cargo takes whatever
    // the registry holds newest — an `accesskit` generation `Water.lock`
    // contradicts (#203). `previous` fills what neither lock names so
    // packages only the managed crate adds stay put.
    let canonical = canonical
        .map(crate::framework::CanonicalLock::lock)
        .transpose()
        .map_err(io::Error::other)?;
    let mut merged = parse_lockfile(&seed)?;
    merged.packages =
        crate::framework::seed_packages(canonical.as_ref(), &merged, previous.as_ref());

    tracing::debug!(
        lockfile = %project_lockfile.display(),
        "seeding the managed crate's Cargo.lock from the project lockfile"
    );
    // Both writes are atomic: a torn lock or stamp is worse than an absent
    // one — a reader racing the write sees the old pair or the new one,
    // and an interrupted seed restores what it found.
    write_file_atomic(&managed_lockfile, merged.to_string().as_bytes()).await?;
    write_file_atomic(&seed_copy, &stamp).await
}

/// Restore a managed crate's `Cargo.lock` and its [`LOCKFILE_SEED`] stamp
/// to the bytes a failed post-seed step found — or remove each file when
/// the run found none.
///
/// The stamp comes down first and goes back only once the lock is whole:
/// [`seed_lockfile`] writes the pair together, so any failure — a lock
/// that will not write, a stamp that will not — must leave the stamp
/// absent, never claiming the failed run's inputs already seeded while
/// the restored lock no longer carries them.
///
/// # Errors
///
/// Returns an error when a file cannot be written or removed.
pub async fn restore_seeded_lockfile(
    base_dir: &Path,
    previous_lock: Option<&[u8]>,
    previous_stamp: Option<&[u8]>,
) -> io::Result<()> {
    let stamp_path = base_dir.join(LOCKFILE_SEED);
    restore_seeded_file(&stamp_path, None).await?;
    restore_seeded_file(&base_dir.join("Cargo.lock"), previous_lock).await?;
    if let Some(stamp) = previous_stamp {
        write_file_if_changed(&stamp_path, stamp).await?;
    }
    Ok(())
}

/// The per-file half of [`restore_seeded_lockfile`]: the recorded bytes
/// back through [`write_file_atomic`] — a file already carrying them is
/// left untouched, while a plain write could tear the lock under a
/// mid-restore crash and fail every later build's parse — or the file
/// removed when the run recorded none.
async fn restore_seeded_file(path: &Path, previous: Option<&[u8]>) -> io::Result<()> {
    match previous {
        Some(bytes) => match fs::read(path).await {
            Ok(existing) if existing == bytes => Ok(()),
            Ok(_) => write_file_atomic(path, bytes).await,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                write_file_atomic(path, bytes).await
            }
            Err(error) => Err(error),
        },
        None => match fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        },
    }
}

/// The [`LOCKFILE_SEED`] stamp recording the last seed's inputs: the
/// project's lock bytes followed by comments naming the seed-merge format
/// and the canonical lock's checksum, so the stamp still parses as the
/// lockfile it copies. A changed project lock, canonical checksum or merge
/// format fails the byte comparison and re-seeds.
fn seed_stamp_base(
    project_lock: &[u8],
    canonical: Option<&crate::framework::CanonicalLock<'_>>,
    managed_manifest: Option<&[u8]>,
) -> Vec<u8> {
    use sha2::Digest as _;

    let mut stamp = project_lock.to_vec();
    if !stamp.ends_with(b"\n") {
        stamp.push(b'\n');
    }
    stamp.extend_from_slice(format!("# seed-format: {LOCKFILE_SEED_FORMAT}\n").as_bytes());
    stamp.extend_from_slice(b"# canonical-lock: ");
    match canonical {
        Some(canonical) => stamp.extend_from_slice(canonical.digest().as_bytes()),
        None => stamp.extend_from_slice(b"none"),
    }
    stamp.push(b'\n');
    stamp.extend_from_slice(b"# managed-manifest: ");
    match managed_manifest {
        Some(bytes) => {
            let digest = hex::encode(sha2::Sha256::digest(bytes));
            stamp.extend_from_slice(digest.as_bytes());
        }
        None => stamp.extend_from_slice(b"none"),
    }
    stamp.push(b'\n');
    stamp
}

fn seed_stamp_with_features(base_prefix: &[u8], features: &[String]) -> Vec<u8> {
    let mut stamp = base_prefix.to_vec();
    let normalized_features: BTreeSet<&str> = features
        .iter()
        .map(String::as_str)
        .filter(|feature| !feature.is_empty())
        .collect();
    stamp.extend_from_slice(b"# features: ");
    let joined: Vec<&str> = normalized_features.into_iter().collect();
    stamp.extend_from_slice(joined.join(",").as_bytes());
    stamp.push(b'\n');
    stamp
}

fn seed_stamp_covers_features(previous: &[u8], base_prefix: &[u8], requested: &[String]) -> bool {
    let Some(suffix) = previous.strip_prefix(base_prefix) else {
        return false;
    };
    let Ok(suffix) = std::str::from_utf8(suffix) else {
        return false;
    };
    let Some(line) = suffix
        .strip_prefix("# features: ")
        .and_then(|rest| rest.strip_suffix('\n'))
    else {
        return false;
    };
    let covered: BTreeSet<&str> = line
        .split(',')
        .filter(|feature| !feature.is_empty())
        .collect();
    requested
        .iter()
        .map(String::as_str)
        .filter(|feature| !feature.is_empty())
        .all(|feature| covered.contains(feature))
}

/// Parse `contents` as a `Cargo.lock` — the format both Cargo and the CLI
/// emit.
fn parse_lockfile(contents: &[u8]) -> io::Result<cargo_lock::Lockfile> {
    std::str::from_utf8(contents)
        .map_err(io::Error::other)?
        .parse()
        .map_err(io::Error::other)
}

/// The `[patch]` tables of the `WaterUI` checkout at `waterui_path`, rebased
/// onto that path so they resolve from the project root that names it.
///
/// A project built against a checkout takes `waterui` by path, but any
/// component it pulls from the registry — `waterui-image`, `waterui-chart` —
/// still names the registry `waterui-core`, and Cargo only honours `[patch]`
/// from the root of the workspace being built. Without the checkout's own
/// table the graph carries two copies of every foundation crate and `View` is
/// a different type on either side (#498). A relative `waterui_path` stays
/// relative, so the project remains portable together with its checkout.
pub fn local_framework_patches(
    project_root: &Path,
    waterui_path: &Path,
    members: &[crate::framework::CheckoutMember],
) -> io::Result<cargo_toml::PatchSet> {
    let manifest = parse_cargo_manifest(&project_root.join(waterui_path).join("Cargo.toml"))
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let mut patches = manifest.patch;
    for deps in patches.values_mut() {
        for dependency in deps.values_mut() {
            if let cargo_toml::Dependency::Detailed(detail) = dependency
                && let Some(path) = detail.path.take()
            {
                detail.path = Some(normalize_path_for_config(&waterui_path.join(path)));
            }
        }
    }
    patch_framework_git_source(&mut patches);
    // The checkout's glob members carry no patch entry of their own; pin each
    // framework member's directory the same relative way (#197) — the `*-path`
    // members included, so an independent dependent's crates.io requirement
    // (`hydrolysis-m3`'s `hydrolysis` edge) resolves into the checkout too.
    for member in members {
        // A member outside the checkout has no path relative to it.
        if !is_framework_package(&member.name) || member.dir.is_absolute() {
            continue;
        }
        let path = normalize_path_for_config(&waterui_path.join(&member.dir));
        for table in patches.values_mut() {
            table.entry(member.name.clone()).or_insert_with(|| {
                cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                    path: Some(path.clone()),
                    ..cargo_toml::DependencyDetail::default()
                }))
            });
        }
    }
    Ok(patches)
}

/// The dependency a pinned `WaterUI` checkout declares for `crate_name`,
/// resolved exactly as a member of that checkout's workspace resolves it: the
/// `[patch.crates-io]` override when the `[workspace.dependencies]` requirement
/// goes to the registry, the declared entry itself otherwise.
///
/// Crates released from their own repositories — `hydrolysis-m3`,
/// `waterui-gtk`, `waterui-winui` — are consumed by the checkout as versioned
/// or git dependencies, so a generated backend manifest names that same source
/// rather than a directory the tree does not carry. In-tree members like
/// `hydrolysis` resolve through their `{name}-path` member source instead.
fn local_checkout_dependency(
    ctx: &TemplateContext,
    crate_name: &str,
) -> io::Result<GeneratedDependencyDetail> {
    let waterui_path = ctx
        .waterui_path
        .as_ref()
        .expect("local_checkout_dependency requires a pinned waterui_path");
    let root = ctx.waterui_workspace_root().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "relative waterui_path `{}` has no project root to read the checkout manifest from",
                waterui_path.display()
            ),
        )
    })?;
    let manifest_path = root.join("Cargo.toml");
    let manifest = parse_cargo_manifest(&manifest_path)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    // A package no member links is declared as a `scaffold-pins` entry of the
    // framework metadata instead of a `[workspace.dependencies]` one.
    let pinned = manifest
        .package
        .as_ref()
        .and_then(|package| package.metadata.as_ref())
        .and_then(|metadata| metadata.get("waterui"))
        .and_then(|metadata| metadata.get("scaffold-pins"))
        .and_then(|pins| pins.get(crate_name))
        .map(|pin| {
            pin.clone()
                .try_into::<cargo_toml::Dependency>()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        })
        .transpose()?;
    let declared = pinned.as_ref().or_else(|| {
        manifest
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.dependencies.get(crate_name))
    });
    let patch = manifest
        .patch
        .get("crates-io")
        .and_then(|deps| deps.get(crate_name));
    let resolved = match declared {
        // A crates.io requirement is the only kind `[patch.crates-io]`
        // rewrites; git and path sources are used as declared.
        Some(dependency) if registry_sourced(dependency) => patch.unwrap_or(dependency),
        Some(dependency) => dependency,
        None => patch.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "`{crate_name}` is declared in neither [workspace.dependencies] nor \
                     [patch.crates-io] of {}",
                    manifest_path.display()
                ),
            )
        })?,
    };
    checkout_dependency_detail(ctx, waterui_path, crate_name, resolved)
}

/// Whether a declared dependency resolves from the default registry — the
/// only requirement a `[patch.crates-io]` entry rewrites.
fn registry_sourced(dependency: &cargo_toml::Dependency) -> bool {
    match dependency {
        cargo_toml::Dependency::Simple(_) => true,
        cargo_toml::Dependency::Detailed(_) => dependency.is_crates_io(),
        // `workspace = true` at the checkout's own root manifest resolves
        // nowhere; `checkout_dependency_detail` reports it.
        cargo_toml::Dependency::Inherited(_) => false,
    }
}

/// A dependency entry read from the checkout's root manifest, re-expressed
/// for a generated backend manifest. `path` sources are relative to the
/// checkout root and rebase onto `waterui_path` like every other generated
/// checkout path.
fn checkout_dependency_detail(
    ctx: &TemplateContext,
    waterui_path: &Path,
    crate_name: &str,
    dependency: &cargo_toml::Dependency,
) -> io::Result<GeneratedDependencyDetail> {
    match dependency {
        cargo_toml::Dependency::Simple(version) => Ok(GeneratedDependencyDetail {
            version: Some(version.to_string()),
            ..GeneratedDependencyDetail::default()
        }),
        cargo_toml::Dependency::Detailed(detail) => {
            if detail.registry.is_some()
                || detail.registry_index.is_some()
                || !detail.unstable.is_empty()
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "`{crate_name}` in the `WaterUI` checkout manifest uses a dependency \
                         source generated manifests cannot express"
                    ),
                ));
            }
            Ok(GeneratedDependencyDetail {
                version: detail.version.as_ref().map(ToString::to_string),
                path: detail.path.as_ref().map(|path| {
                    compute_native_backend_dependency_path(ctx, waterui_path, Some(path))
                }),
                git: detail.git.clone(),
                rev: detail.rev.clone(),
                branch: detail.branch.clone(),
                tag: detail.tag.clone(),
                package: detail.package.clone(),
                default_features: (!detail.default_features).then_some(false),
                features: detail.features.clone(),
                optional: detail.optional,
            })
        }
        cargo_toml::Dependency::Inherited(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "`{crate_name}` is a `workspace = true` dependency in the `WaterUI` checkout's \
                 root manifest, which has no parent workspace to inherit from"
            ),
        )),
    }
}

/// The `[patch]` tables a project's root `Cargo.toml` carries for the mode its
/// `Water.toml` selects: the framework revision's on a channel, the checkout's
/// when built against a local `waterui_path`, none on the registry.
pub fn project_patches(
    project_root: &Path,
    manifest: &crate::project::Manifest,
) -> io::Result<cargo_toml::PatchSet> {
    match (&manifest.framework(), &manifest.waterui_path()) {
        (Some(framework), _) => Ok(framework.patches()),
        (None, Some(waterui_path)) => {
            let members =
                crate::framework::checkout_member_packages(&project_root.join(waterui_path))
                    .map_err(io::Error::other)?;
            local_framework_patches(project_root, Path::new(waterui_path), &members)
        }
        (None, None) => Ok(cargo_toml::PatchSet::default()),
    }
}

/// The directory whose `Cargo.toml` Cargo reads `[patch]` tables from when it
/// builds the package at `project_root`.
///
/// That is the root of the governing workspace, and the package's own directory
/// when it is standalone. A `[patch]` table anywhere else is inert: Cargo
/// ignores it and warns on every build.
///
/// # Errors
/// Returns an error if an ancestor manifest cannot be read or parsed.
pub fn patch_manifest_dir(project_root: &Path) -> io::Result<PathBuf> {
    Ok(find_workspace_manifest(project_root)?
        .map_or_else(|| project_root.to_path_buf(), |(dir, _)| dir))
}

/// Finds the manifest Cargo would treat as the workspace root for a package at
/// `project_root`: the nearest ancestor manifest with a `[workspace]` section,
/// or the package's own manifest when it is standalone.
fn find_workspace_manifest(
    project_root: &Path,
) -> io::Result<Option<(PathBuf, cargo_toml::Manifest)>> {
    let mut fallback = None;
    for dir in project_root.ancestors() {
        let manifest_path = dir.join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let manifest = parse_cargo_manifest(&manifest_path)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        if manifest.workspace.is_some() {
            return Ok(Some((dir.to_path_buf(), manifest)));
        }
        if fallback.is_none() && dir == project_root {
            fallback = Some((dir.to_path_buf(), manifest));
        }
    }
    Ok(fallback)
}

/// The features the generated Apple manifests re-export under their own
/// names, so builds select them as features of the generated crate.
///
/// Cargo only honours the seeded lockfile for dependency subtrees it reaches
/// through manifest-declared features: `dep/feature` passed to `--features`
/// resolves outside the lockfile's coverage — the reported resolve is free to
/// drift off `Water.lock`, and the lockfile Cargo writes back omits that
/// subtree entirely (#197: `hyper-util` drifted under `waterui/media` →
/// `waterkit-audio` → `zenwave` and the generated-build gate then rejected
/// its own resolution). Declaring each selectable feature in the manifest
/// keeps every one of them inside the locked graph.
const FORWARDED_FEATURES: &[&str] = &[
    "camera",
    "chromium",
    "erased-dispatch",
    "gpu",
    "image",
    "inspector",
    "inspector-signals",
    "map",
    "video",
    "webview",
    "webview-cef",
];

/// Additional `dep/feature` forwards a selectable feature emits beyond the
/// `waterui` facade: (feature name, destination dependency, the feature it
/// turns on there). `map` also turns on `waterui-apple/map` so the native
/// `MKMapView` leaf compiles only when the app's graph opted in; the `video`,
/// `camera`, and `webview` capabilities forward the same way, so the `AVKit`,
/// camera, and `WebKit` leaves — and the framework links they carry through
/// `cocoa-ui` — compile only for apps whose graph holds `waterui-video` /
/// `waterui-media/camera` / `waterui-webview`. The CEF runtime listens under
/// its own feature names — `webview-cef` turns on
/// `waterui-browser-cef/webview`. The Hydrolysis launcher's painter features
/// (`gpu`, `cpu`, `hwui`) forward to `hydrolysis` the same way.
const BACKEND_FEATURE_FORWARDS: &[(&str, &str, &str)] = &[
    ("gpu", "hydrolysis", "gpu"),
    ("cpu", "hydrolysis", "cpu"),
    ("hwui", "hydrolysis", "hwui"),
    ("inspector", "hydrolysis", "inspector"),
    ("inspector-signals", "hydrolysis", "inspector-signals"),
    ("inspector", "waterui-apple", "inspector"),
    ("camera", "waterui-apple", "camera"),
    ("map", "waterui-apple", "map"),
    ("video", "waterui-apple", "video"),
    ("webview", "waterui-apple", "webview"),
    ("chromium", "waterui-browser-cef", "chromium"),
    ("webview-cef", "waterui-browser-cef", "webview"),
    ("webview-cef", "waterui-apple", "webview-cef"),
];

/// The selectable features that also reach the `waterui` facade crate — the
/// gpu/image/video/camera/webview capability surface the native Apple entry
/// compiles; the Hydrolysis launcher's `gpu` and `cpu` painter features
/// reach the facade through the same entry.
const APPLE_RUNTIME_FEATURE_FORWARDS: &[&str] = &[
    "erased-dispatch",
    "gpu",
    "cpu",
    "image",
    "camera",
    "video",
    "webview",
];

/// The declaration `name` carries in `manifest`, wherever it lives:
/// `[dependencies]` or a `[target.*.dependencies]` table. A generated
/// manifest names a package in exactly one table — `waterui` top-level,
/// `waterui-apple` behind `cfg(target_vendor = "apple")`,
/// `waterui-browser-cef` behind `cfg(target_os = "macos")` — so the first
/// match is the declaration.
fn declared_dependency<'m>(
    manifest: &'m cargo_toml::Manifest<()>,
    name: &str,
) -> Option<&'m cargo_toml::Dependency> {
    manifest.dependencies.get(name).or_else(|| {
        manifest
            .target
            .values()
            .find_map(|target| target.dependencies.get(name))
    })
}

/// The `[features]` tables of the packages a generated manifest forwards
/// features into, keyed by the dependency's name in that manifest.
pub type FeatureTables = std::collections::BTreeMap<String, std::collections::BTreeSet<String>>;

/// Whether `tables` records `dep` as declaring `feature`.
fn declares(tables: &FeatureTables, dep: &str, feature: &str) -> bool {
    tables.get(dep).is_some_and(|table| table.contains(feature))
}

/// The `dep/feature` entries a selectable feature forwards to: the `waterui`
/// facade and each backend destination, each kept only when that
/// destination's resolved package declares the feature. Empty when no
/// destination declares it — the feature is not emitted at all.
///
/// `tables` holds an entry for exactly the destinations the manifest
/// declares (`resolved_forward_tables` rejects an undeclared target), so a
/// destination absent from it is a dependency the manifest does not have.
///
/// A forward names a feature of the dependency verbatim
/// (`name = ["waterui/name"]`), so a package that lacks the feature fails the
/// whole resolution: every released framework through 0.5.2 carries no
/// `inspector`, and a manifest that declared it unconditionally could not
/// resolve against the stable channel at all. Filtering per destination by
/// the resolved package's own `[features]` table keeps an older framework
/// behaving exactly as before — what it enables it enables through its own
/// dependencies — while a backend destination keeps its own entry even when
/// the facade side never declared the feature: `map` still reaches
/// `waterui-apple/map` when an older facade drops out of the forward.
fn feature_forwards(name: &str, tables: &FeatureTables) -> Vec<String> {
    // `webview-cef` activates `waterui-apple/webview-cef`, which pulls the
    // optional `waterui-browser-cef` crate into Cargo's lockfile resolution
    // whenever the generated manifest declares the feature at all. Forward it
    // only when the manifest itself declares `waterui-browser-cef` (i.e. CEF
    // runtime is enabled for the project).
    if name == "webview-cef" && !declares(tables, "waterui-browser-cef", "webview") {
        return Vec::new();
    }
    let mut forwards = Vec::new();
    // The `waterui` facade forwards ride with the native runtime the
    // generated crate links — Apple's, or the Hydrolysis launcher's `gpu`
    // — and only for the capability surface the entry compiles.
    if APPLE_RUNTIME_FEATURE_FORWARDS.contains(&name) && declares(tables, "waterui", name) {
        forwards.push(format!("waterui/{name}"));
    }
    for (dep, dep_feature) in BACKEND_FEATURE_FORWARDS
        .iter()
        .filter(|(feature, _, _)| feature == &name)
        .map(|(_, dep, dep_feature)| (dep, dep_feature))
    {
        if declares(tables, dep, dep_feature) {
            forwards.push(format!("{dep}/{dep_feature}"));
        }
    }
    forwards
}

/// The dependency names a generated manifest's forwards can target: the
/// `waterui` facade and each `BACKEND_FEATURE_FORWARDS` destination the
/// manifest declares — a backend forward references the backend crate, so it
/// only exists where that backend is a dependency.
fn forward_targets(manifest: &cargo_toml::Manifest<()>) -> Vec<&'static str> {
    let mut targets = Vec::new();
    for dep in
        std::iter::once("waterui").chain(BACKEND_FEATURE_FORWARDS.iter().map(|(_, dep, _)| *dep))
    {
        if declared_dependency(manifest, dep).is_some() && !targets.contains(&dep) {
            targets.push(dep);
        }
    }
    targets
}

/// `path` with `..` segments resolved textually rather than through the
/// filesystem: a generated manifest's relative dependency paths chain `..`
/// through directories the scaffold has not written yet, and the OS form
/// only resolves once every intermediate directory exists.
pub fn collapse_dotdot(path: &Path) -> PathBuf {
    let mut collapsed = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => {
                if !collapsed.pop() {
                    collapsed.push("..");
                }
            }
            component => collapsed.push(component.as_os_str()),
        }
    }
    collapsed
}

/// The `[features]` table of every package `targets` names, learned from the
/// manifest that is being written so the answer describes the exact packages
/// the generated build resolves.
///
/// A `path` dependency answers from the manifest the path names — the same
/// file Cargo resolves it from. Any other form — a channel's git pin, a
/// registry version — resolves through `cargo metadata` on a probe of the
/// manifest itself: the same dependency declarations and `[patch]` tables,
/// but as its own `[workspace]` root (a sibling member's manifest is still
/// the previous generation's while a re-scaffold runs) and with an empty
/// `[features]` table, since a forward the package cannot satisfy is exactly
/// what fails the resolve. The probe is written into a temporary directory —
/// never into the generated project — with every relative `path` absolutized
/// against `manifest_dir` and each probed dependency held non-optional, since
/// an optional edge only enters the resolved graph under a feature that
/// enables it.
///
/// # Errors
///
/// Every failure propagates immediately with its resolution context — an
/// undeclared target, a dep manifest that cannot be read, a `cargo metadata`
/// that cannot resolve the probe, or a target absent from the resolved
/// graph. Emitting the forwards unfiltered would break resolution against
/// packages that lack the feature, so there is no fallback table.
async fn resolved_forward_tables(
    facts: &Facts,
    manifest: &cargo_toml::Manifest<()>,
    manifest_dir: &Path,
    targets: &[&str],
) -> io::Result<FeatureTables> {
    let generated_manifest = manifest_dir.join("Cargo.toml");
    let mut tables = FeatureTables::new();
    let mut unresolved = Vec::new();
    for &target in targets {
        let dep_path =
            declared_dependency(manifest, target).and_then(|dependency| match dependency {
                cargo_toml::Dependency::Detailed(detail) => detail.path.as_deref(),
                _ => None,
            });
        match dep_path {
            Some(path) => {
                let dep_manifest_path =
                    collapse_dotdot(&manifest_dir.join(path)).join("Cargo.toml");
                let dep_manifest = parse_cargo_manifest(&dep_manifest_path).map_err(|error| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "cannot load the manifest of `{target}` at {} \
                                 (dependency of {}): {error}",
                            dep_manifest_path.display(),
                            generated_manifest.display(),
                        ),
                    )
                })?;
                tables.insert(
                    target.to_string(),
                    dep_manifest.features.keys().cloned().collect(),
                );
            }
            None if declared_dependency(manifest, target).is_some() => {
                unresolved.push(target);
            }
            None => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "`{target}` is not a dependency of the generated manifest at {}",
                        generated_manifest.display(),
                    ),
                ));
            }
        }
    }
    if unresolved.is_empty() {
        return Ok(tables);
    }
    let probed = Box::pin(probe_forward_tables(
        facts,
        manifest,
        manifest_dir,
        &unresolved,
    ))
    .await?;
    tables.extend(probed);
    Ok(tables)
}

/// `cargo metadata` on a probe of `manifest` answering the feature tables of
/// the `unresolved` targets — the dependencies whose source is not a `path`
/// (a channel's git pin, a registry version).
///
/// Each target is identified by the resolved package, not the edge name —
/// `resolve.nodes[].deps[].name` may carry a normalized spelling
/// (`waterui_apple`), so the dep edge's `pkg` id is looked up in
/// `metadata.packages` and matched on the package's own name.
///
/// # Errors
///
/// Fails when `cargo metadata` cannot resolve the probe, when the probe
/// produces no resolution graph or no root, or when a target names no
/// resolved package of the probe's root node.
/// `probe`'s own copy of `manifest`'s dependency declarations: every
/// relative `path` absolutized against `manifest_dir` — the probe resolves
/// from a temporary directory — and each `unresolved` target held
/// non-optional, since an optional edge only enters the resolved graph under
/// a feature that enables it.
fn absolutize_probe_paths(
    probe: &mut cargo_toml::Manifest<()>,
    manifest_dir: &Path,
    unresolved: &[&str],
) {
    let absolutize = |path: &mut Option<String>| {
        let Some(path_str) = path else { return };
        let dir = Path::new(path_str.as_str());
        if !dir.is_absolute() {
            *path_str = collapse_dotdot(&manifest_dir.join(dir))
                .to_string_lossy()
                .into_owned();
        }
    };
    for (name, dependency) in &mut probe.dependencies {
        if let cargo_toml::Dependency::Detailed(detail) = dependency {
            absolutize(&mut detail.path);
            if unresolved.iter().any(|target| *target == name) {
                detail.optional = false;
            }
        }
    }
    for (name, dependency) in [&mut probe.dev_dependencies, &mut probe.build_dependencies]
        .into_iter()
        .chain(probe.target.values_mut().flat_map(|target| {
            [
                &mut target.dependencies,
                &mut target.dev_dependencies,
                &mut target.build_dependencies,
            ]
        }))
        .flat_map(|dependencies| dependencies.iter_mut())
    {
        if let cargo_toml::Dependency::Detailed(detail) = dependency {
            absolutize(&mut detail.path);
            if unresolved.iter().any(|target| *target == name) {
                detail.optional = false;
            }
        }
    }
    for table in probe.patch.values_mut() {
        for dependency in table.values_mut() {
            if let cargo_toml::Dependency::Detailed(detail) = dependency {
                absolutize(&mut detail.path);
            }
        }
    }
}

/// Builds the isolated probe manifest and its canonical TOML rendering —
/// the manifest clone with its own `[workspace]`, a stub library and no other
/// products, every relative `path` absolutized against `manifest_dir`, and
/// each `unresolved` target held non-optional.
fn prepare_probe_manifest(
    manifest: &cargo_toml::Manifest<()>,
    manifest_dir: &Path,
    unresolved: &[&str],
) -> io::Result<(cargo_toml::Manifest<()>, String)> {
    let mut probe = manifest.clone();
    probe.workspace = Some(cargo_toml::Workspace::default());
    // The probe resolves before the template sources land, so it declares
    // no products — their files are not on disk — and gets the single
    // target Cargo insists on, a stub `src/lib.rs` written beside it
    // below.
    probe.lib = Some(cargo_toml::Product {
        path: Some("src/lib.rs".to_string()),
        ..cargo_toml::Product::default()
    });
    probe.bin.clear();
    probe.test.clear();
    probe.bench.clear();
    probe.example.clear();
    absolutize_probe_paths(&mut probe, manifest_dir, unresolved);
    let toml_string = toml::to_string_pretty(&probe)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok((probe, toml_string))
}

/// Every manifest behind a `path` dependency or `[patch]` entry declared by
/// `probe` (whose paths are already absolutized). Including even currently
/// unused path patches ensures an edit that makes one newly match invalidates
/// any cached probe projection.
fn probe_declared_manifests(probe: &cargo_toml::Manifest<()>) -> Vec<PathBuf> {
    let mut manifests = Vec::new();
    let mut push_dep = |dependency: &cargo_toml::Dependency| {
        if let cargo_toml::Dependency::Detailed(detail) = dependency
            && let Some(path) = detail.path.as_deref()
        {
            manifests.push(PathBuf::from(path).join("Cargo.toml"));
        }
    };
    for dependency in probe
        .dependencies
        .values()
        .chain(probe.dev_dependencies.values())
        .chain(probe.build_dependencies.values())
        .chain(probe.target.values().flat_map(|target| {
            target
                .dependencies
                .values()
                .chain(target.dev_dependencies.values())
                .chain(target.build_dependencies.values())
        }))
    {
        push_dep(dependency);
    }
    for table in probe.patch.values() {
        for dependency in table.values() {
            push_dep(dependency);
        }
    }
    manifests
}

/// Reports every filesystem, Cargo configuration and toolchain input that a
/// generated-manifest probe depends on, excluding the ephemeral temporary
/// probe directory (whose manifest text is already part of the fact's
/// question).
fn record_probe_inputs(
    scope: &Scope<'_>,
    manifest_dir: &Path,
    probe_manifest: &cargo_toml::Manifest<()>,
    probe: &GeneratedProbe,
) {
    scope.toolchain(manifest_dir);
    scope.file(&manifest_dir.join("Cargo.lock"));
    scope.manifests(probe_declared_manifests(probe_manifest));
    let probe_dir = probe.directory();
    let canonical_probe_dir = dunce::canonicalize(probe_dir).ok();
    let is_probe_path = |path: &Path| {
        path.starts_with(probe_dir)
            || canonical_probe_dir
                .as_deref()
                .is_some_and(|canon| path.starts_with(canon))
    };
    for package in probe
        .metadata
        .packages
        .iter()
        .filter(|package| package.source.is_none())
    {
        let manifest_path = package.manifest_path.as_std_path();
        if !is_probe_path(manifest_path) {
            scope.manifests(std::iter::once(manifest_path.to_path_buf()));
        }
        scope.manifests(
            package
                .dependencies
                .iter()
                .filter_map(|dependency| dependency.path.as_ref())
                .map(|path| path.as_std_path().join("Cargo.toml"))
                .filter(|path| !is_probe_path(path)),
        );
    }
}

/// Resolves a generated manifest's dependency graph in an owned probe
/// copy — a temporary crate inside `manifest_dir`'s `target` directory
/// (never `/tmp`) declaring a stub library, the caller's feature
/// selection, and a copy of the managed `Cargo.lock` seed when one is
/// already in place. The input's feature table is used as given — the
/// forward caller clears its copy first, the patch-projection caller
/// passes the final manifest verbatim.
///
/// # Errors
///
/// The probe directory, manifest, stub, or `cargo metadata` run must
/// succeed.
#[cfg(test)]
async fn resolve_generated_probe(
    host: &crate::toolchain::Host,
    manifest: &cargo_toml::Manifest<()>,
    manifest_dir: &Path,
    unresolved: &[&str],
    features: cargo_metadata::CargoOpt,
) -> io::Result<GeneratedProbe> {
    let (_, probe_toml) = prepare_probe_manifest(manifest, manifest_dir, unresolved)?;
    resolve_prepared_probe(host, &probe_toml, manifest_dir, features).await
}

async fn resolve_prepared_probe(
    host: &crate::toolchain::Host,
    probe_toml: &str,
    manifest_dir: &Path,
    features: cargo_metadata::CargoOpt,
) -> io::Result<GeneratedProbe> {
    let probe_dir = write_generated_probe(probe_toml, manifest_dir).await?;
    let manifest_path = probe_dir.path().join("Cargo.toml");
    let mut command = cargo_metadata::MetadataCommand::new();
    command.manifest_path(&manifest_path);
    command.current_dir(manifest_dir);
    command.features(features);
    let metadata = host.cargo_metadata(&command).await.map_err(|error| {
        io::Error::other(format!(
            "cannot resolve the dependency graph of the generated manifest at {} \
             (probe {}): {error}",
            manifest_dir.join("Cargo.toml").display(),
            manifest_path.display(),
        ))
    })?;
    Ok(GeneratedProbe {
        metadata,
        directory: probe_dir,
    })
}

/// Writes the isolated probe crate [`resolve_prepared_probe`] resolves and
/// copies the managed `Cargo.lock` seed into it when one exists. The
/// returned directory keeps the probe manifest on disk until the caller
/// drops it.
///
/// # Errors
///
/// The probe directory, lock copy, manifest write, or stub write must
/// succeed.
async fn write_generated_probe(
    probe_toml: &str,
    manifest_dir: &Path,
) -> io::Result<tempfile::TempDir> {
    let probe_root = manifest_dir.join("target");
    fs::create_dir_all(&probe_root).await?;
    let probe_dir = smol::unblock(move || tempfile::tempdir_in(&probe_root)).await?;
    let lock = manifest_dir.join("Cargo.lock");
    // The managed lock seed rides into the probe so it resolves the same
    // graph the build will, pins and all. A missing seed is valid on a
    // first resolve; every other copy failure propagates.
    match fs::copy(&lock, probe_dir.path().join("Cargo.lock")).await {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
        _ => {}
    }
    let manifest_path = probe_dir.path().join("Cargo.toml");
    fs::create_dir_all(probe_dir.path().join("src")).await?;
    let write_manifest = fs::write(&manifest_path, probe_toml.as_bytes());
    let write_stub = fs::write(probe_dir.path().join("src/lib.rs"), "// probe target\n");
    smol::future::try_zip(write_manifest, write_stub).await?;
    Ok(probe_dir)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ProjectedSourcePatchesQuestion {
    manifest_dir: PathBuf,
    probe_manifest_toml: String,
    patches_toml: String,
}

struct ProjectedSourcePatches {
    question: ProjectedSourcePatchesQuestion,
    probe_manifest: cargo_toml::Manifest<()>,
    patches: cargo_toml::PatchSet,
}

impl Fact for ProjectedSourcePatches {
    const KIND: &'static str = "projected-source-patches";
    type Question = ProjectedSourcePatchesQuestion;
    type Value = String;

    fn question(&self) -> Self::Question {
        self.question.clone()
    }

    async fn resolve(&self, scope: &Scope<'_>) -> eyre::Result<Self::Value> {
        let probe = resolve_prepared_probe(
            scope.host(),
            &self.question.probe_manifest_toml,
            &self.question.manifest_dir,
            cargo_metadata::CargoOpt::AllFeatures,
        )
        .await?;
        record_probe_inputs(
            scope,
            &self.question.manifest_dir,
            &self.probe_manifest,
            &probe,
        );
        let projected = crate::patch_tables::resolved_source_patches(
            &self.patches,
            &probe.metadata,
            &self.question.manifest_dir,
        )
        .await?;
        Ok(toml::to_string(&PatchSetDocument { patch: projected })?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ProbedForwardTablesQuestion {
    manifest_dir: PathBuf,
    probe_manifest_toml: String,
    unresolved: Vec<String>,
}

struct ProbedForwardTables {
    question: ProbedForwardTablesQuestion,
    probe_manifest: cargo_toml::Manifest<()>,
}

impl Fact for ProbedForwardTables {
    const KIND: &'static str = "probed-forward-tables";
    type Question = ProbedForwardTablesQuestion;
    type Value = FeatureTables;

    fn question(&self) -> Self::Question {
        self.question.clone()
    }

    async fn resolve(&self, scope: &Scope<'_>) -> eyre::Result<Self::Value> {
        let generated_manifest = self.question.manifest_dir.join("Cargo.toml");
        let probe = resolve_prepared_probe(
            scope.host(),
            &self.question.probe_manifest_toml,
            &self.question.manifest_dir,
            cargo_metadata::CargoOpt::SomeFeatures(vec![]),
        )
        .await?;
        record_probe_inputs(
            scope,
            &self.question.manifest_dir,
            &self.probe_manifest,
            &probe,
        );
        let metadata = &probe.metadata;
        let resolve = metadata.resolve.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "the generated manifest at {} resolved no dependency graph",
                    generated_manifest.display(),
                ),
            )
        })?;
        let root = resolve
            .root
            .as_ref()
            .and_then(|root_id| resolve.nodes.iter().find(|node| &node.id == root_id))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "the generated manifest at {} resolved without a root node",
                        generated_manifest.display(),
                    ),
                )
            })?;
        let mut tables = FeatureTables::new();
        for target in &self.question.unresolved {
            let package =
                root.deps
                    .iter()
                    .find_map(|dep| {
                        metadata.packages.iter().find(|package| {
                            package.id == dep.pkg && package.name == target.as_str()
                        })
                    })
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "`{target}` is a dependency of the generated manifest at {} \
                             but resolved no package named `{target}`",
                                generated_manifest.display(),
                            ),
                        )
                    })?;
            tables.insert(target.clone(), package.features.keys().cloned().collect());
        }
        Ok(tables)
    }
}

/// A probe's resolved metadata alongside the owned directory that keeps
/// its manifest alive — canonicalizing the resolved packages' manifest
/// paths touches it, so the directory outlives every consumer's read.
struct GeneratedProbe {
    metadata: cargo_metadata::Metadata,
    // Held for its `Drop`: the probe's manifest paths stay on disk while
    // any consumer of `metadata` may canonicalize them.
    directory: tempfile::TempDir,
}

impl GeneratedProbe {
    /// The probe's owned directory, alive for as long as `self` is.
    fn directory(&self) -> &Path {
        self.directory.path()
    }
}

async fn probe_forward_tables(
    facts: &Facts,
    manifest: &cargo_toml::Manifest<()>,
    manifest_dir: &Path,
    unresolved: &[&str],
) -> io::Result<FeatureTables> {
    let mut probe_manifest = manifest.clone();
    probe_manifest.features.clear();
    let (prepared, probe_manifest_toml) =
        prepare_probe_manifest(&probe_manifest, manifest_dir, unresolved)?;
    let fact = ProbedForwardTables {
        question: ProbedForwardTablesQuestion {
            manifest_dir: manifest_dir.to_path_buf(),
            probe_manifest_toml,
            unresolved: unresolved
                .iter()
                .map(|target| (*target).to_string())
                .collect(),
        },
        probe_manifest: prepared,
    };
    let tables = facts
        .answer(&fact)
        .await
        .map_err(|error| io::Error::other(format!("{error:#}")))?;
    Ok(tables.as_ref().clone())
}

/// Whether the generated manifest at `manifest_path` declares `feature` —
/// and so whether a build may pass it in `--features`. The scaffold filters
/// the forwarded set by the resolved dependency's own feature table, so a
/// feature the package does not declare is absent here too.
///
/// # Errors
/// Returns an error when the manifest cannot be read or parsed.
pub fn generated_manifest_declares(manifest_path: &Path, feature: &str) -> io::Result<bool> {
    let manifest = parse_cargo_manifest(manifest_path)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(manifest.features.contains_key(feature))
}

/// Native Apple companion crate templates.
pub mod apple_companion {
    use cargo_toml::{Manifest, Package, Product, Workspace};

    use super::{
        Path, TemplateContext, TemplateNamespace, cargo_semver, embedded, fs, generated_profiles,
        io, scaffold_dir, write_file_if_changed,
    };

    /// Write all Apple companion templates to the given directory.
    ///
    /// # Errors
    ///
    /// Returns an error if file operations fail.
    pub async fn scaffold(
        facts: &super::Facts,
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<()> {
        generate_cargo_toml(facts, base_dir, ctx, package_name).await?;
        scaffold_dir(
            TemplateNamespace::AppleCompanion,
            &embedded::APPLE_COMPANION,
            base_dir,
            ctx,
        )
        .await?;
        // A previous render carrying the Apple pieces leaves the entry
        // binary behind; a render without them must not ship a file naming
        // an undeclared dependency.
        if !ctx.apple_pieces {
            let stale = base_dir.join("src/bin/waterui-apple-main.rs");
            match fs::remove_file(&stale).await {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    async fn generate_cargo_toml(
        facts: &super::Facts,
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
    ) -> io::Result<()> {
        let mut manifest = Manifest::<()>::default();
        let mut package = Package::new(package_name.to_string(), cargo_semver("0.1.0"));
        package.edition = cargo_toml::Inheritable::Set(cargo_toml::Edition::E2024);
        package.autobins = false;
        manifest.package = Some(package);
        manifest.profile = generated_profiles(ctx.project_packages.as_ref())?;

        // A packaged Apple build links `lib<crate>.a` and a shared-runtime
        // development build loads the `cdylib`; `rlib` is required for the
        // entry-owning binary's dependency emission: the bin must link the
        // crate statically so `_waterui_init`/`_waterui_app` live inside the
        // executable image rather than in a second dylib carrying duplicate
        // ObjC classes.
        // Each build picks the artifact it links out of Cargo's report, or
        // narrows to it via `RustBuild::with_crate_type_override`.
        manifest.lib = Some(Product {
            crate_type: vec![
                "staticlib".to_string(),
                "cdylib".to_string(),
                "rlib".to_string(),
            ],
            ..Default::default()
        });
        // Entry-owning Apple packaging installs this binary as the
        // application executable: it calls the `waterui_apple_main` export
        // `waterui_apple::export_app!` placed in the companion library, so
        // every `waterui_*` symbol reaches the image from that one artifact
        // rather than from both the staticlib and the bin's own codegen.
        // The companion is rendered on hosts that cannot build for Apple
        // too, so the bin only exists when the Apple pieces render.
        if ctx.apple_pieces {
            manifest.bin.push(Product {
                name: Some(crate::apple::platform::APPLE_ENTRY_BINARY_NAME.to_string()),
                path: Some("src/bin/waterui-apple-main.rs".to_string()),
                ..Default::default()
            });
        }
        if ctx.cef_runtime_enabled() {
            manifest.bin.push(Product {
                name: Some(crate::project_model::project_types::cef_helper_binary_name(
                    package_name,
                )),
                path: Some("src/bin/waterui-cef-helper.rs".to_string()),
                ..Default::default()
            });
        }

        super::configure_apple_target_tables(
            facts,
            &mut manifest,
            ctx,
            base_dir,
            if ctx.embedded { &["swiftui"] } else { &[] },
        )
        .await?;

        // The companion and the generated preview binary beside it must come
        // out of one Cargo resolution: Cargo derives `-C metadata` — which it
        // mangles into every symbol — per workspace, and two workspaces
        // produce runtimes whose symbols cannot resolve against each other
        // even when their dependency graphs are byte-for-byte identical.
        manifest.workspace = Some(Workspace::default());

        let toml_string = toml::to_string_pretty(&manifest)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        fs::create_dir_all(base_dir).await?;
        write_file_if_changed(&base_dir.join("Cargo.toml"), toml_string.as_bytes()).await?;
        Ok(())
    }
}

/// Unified `main.rs` template for standalone generated preview binaries
/// (`gtk4`, `winui`, `tui`, and any metadata-declared backend).
#[derive(askama::Template)]
#[template(path = "src/templates/preview_main.rs.tpl", escape = "none")]
struct PreviewMainTemplate<'a> {
    backend_label: &'a str,
    crate_name_ident: &'a str,
    has_app: bool,
    preamble: Option<&'a str>,
    entry: &'a str,
    semantic_session_entry: Option<&'a str>,
}

/// The managed Apple in-process preview workspace's templates.
///
/// `water preview --platform macos` and `--platform ios` build a single virtual
/// workspace in one Cargo invocation with two members:
///
/// - `runner` (`[[bin]]`): links `waterui-apple` (`features = ["preview"]`),
///   `waterui-preview-protocol`, `waterui`, and `waterui-dylib` — never the
///   user crate — so incremental user edits keep `runner` 100% fresh and its
///   staged Mach-O executable preserves its warm validated inode.
/// - `payload` (`[lib] crate-type = ["cdylib"]`): links only the user crate,
///   `waterui`, and `waterui-dylib`, exporting the `extern "C"` entry thunks
///   (`waterui_preview_compose_env`, `waterui_preview_load_view`, and
///   `waterui_preview_run_semantic` in semantic test mode) that `runner` loads
///   with `dlopen`.
///
/// When the application crate itself depends directly on `waterui-apple` (for
/// example `AppleView` / `SfSymbol`), or when semantic preview tests link
/// `PreviewSession` across `runner` and `payload`, a third member
/// `apple-runtime` (`dylib`) anchors `waterui-apple` once for both `runner` and
/// `payload` so static state and Objective-C class registrations are never
/// duplicated across the `dlopen` boundary.
pub mod apple_preview {
    use askama::Template;
    use cargo_toml::{
        Dependency, DependencyDetail, Manifest, Package, Product, Resolver, Workspace,
    };

    use crate::framework::PreviewBackendCoordinates;

    use super::{
        NativeBackendDependencySource, NativeBackendDependencySpec, Path, TemplateContext,
        cargo_semver, fs, generated_dependency_from_spec, generated_profiles, io,
        write_file_if_changed,
    };

    /// `runner/src/main.rs` template: opens the staged payload dylib and hands
    /// its thunks to the metadata-declared Apple preview entry.
    #[derive(Template)]
    #[template(path = "src/templates/apple_preview_main.rs.tpl", escape = "none")]
    struct ApplePreviewMainTemplate<'a> {
        apple_runtime_ident: Option<&'a str>,
        preamble: Option<&'a str>,
        entry: &'a str,
        semantic_session_entry: Option<&'a str>,
    }

    /// `payload/src/lib.rs` template: exports `waterui_preview_compose_env`,
    /// `waterui_preview_load_view`, and optionally `waterui_preview_run_semantic`.
    #[derive(Template)]
    #[template(
        path = "src/templates/apple_preview_payload_lib.rs.tpl",
        escape = "none"
    )]
    struct ApplePreviewPayloadLibTemplate<'a> {
        crate_name_ident: &'a str,
        has_app: bool,
        apple_runtime_ident: Option<&'a str>,
        semantic_test: bool,
    }

    /// `build.rs` template for `runner`, `payload`, and optional
    /// `apple-runtime`: adds `-Wl,-rpath,@loader_path` without disturbing
    /// dependency fingerprints.
    #[derive(Template)]
    #[template(path = "src/templates/apple_preview_build.rs.tpl", escape = "none")]
    struct ApplePreviewBuildTemplate<'a> {
        link_arg_directive: &'a str,
    }

    /// `apple-runtime/src/lib.rs` template: re-exports `waterui_apple` from a
    /// shared dynamic library when `runner` and `payload` share it.
    #[derive(Template)]
    #[template(
        path = "src/templates/apple_preview_runtime_lib.rs.tpl",
        escape = "none"
    )]
    struct ApplePreviewRuntimeLibTemplate;

    /// Write the preview workspace's root manifest and member crates
    /// (`runner`, `payload`, and optional `apple-runtime`) to `base_dir`.
    ///
    /// Every generated file goes through `write_file_if_changed`, so a
    /// re-scaffold that produced nothing new dirties no Cargo unit. Any legacy
    /// single-crate `src/` directory left by an earlier layout is removed.
    ///
    /// # Errors
    ///
    /// Returns an error if file or probe operations fail.
    #[expect(
        clippy::too_many_arguments,
        reason = "scaffolds the multi-member Apple preview workspace with coordinates and mode flags"
    )]
    pub async fn scaffold(
        facts: &super::Facts,
        base_dir: &Path,
        ctx: &TemplateContext,
        runner_package_name: &str,
        payload_package_name: &str,
        apple_runtime_package_name: Option<&str>,
        coordinates: &PreviewBackendCoordinates,
        has_app: bool,
        semantic_test: bool,
    ) -> io::Result<()> {
        remove_dir_if_exists(&base_dir.join("src")).await?;
        if apple_runtime_package_name.is_none() {
            remove_dir_if_exists(&base_dir.join("apple-runtime")).await?;
        }
        let semantic_session_entry = if semantic_test {
            let entry = coordinates.session_entry.as_deref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "preview backend `{}` declares no `session-entry` for semantic preview tests",
                        coordinates.name
                    ),
                )
            })?;
            Some(entry)
        } else {
            None
        };
        // Probe the combined dependency graph once to derive the filtered
        // capability forwards and projected `[patch]` rows for the workspace.
        let mut probe = Manifest::<()>::default();
        let mut probe_pkg = Package::new(runner_package_name.to_string(), cargo_semver("0.1.0"));
        probe_pkg.edition = cargo_toml::Inheritable::Set(cargo_toml::Edition::E2024);
        probe.package = Some(probe_pkg);
        probe.dependencies.insert(
            "waterui-preview-protocol".to_string(),
            Dependency::Detailed(Box::new(preview_protocol_dependency(ctx)?)),
        );
        if semantic_test {
            probe.dependencies.insert(
                "waterui-testing".to_string(),
                Dependency::Detailed(Box::new(testing_dependency(ctx)?)),
            );
        }
        let feature = coordinates.feature.as_str();
        super::configure_apple_target_tables(facts, &mut probe, ctx, base_dir, &[feature]).await?;

        let runtime_ident = apple_runtime_package_name.map(|name| name.replace('-', "_"));

        write_workspace_root_manifest(
            base_dir,
            ctx,
            probe.patch,
            apple_runtime_package_name.is_some(),
        )
        .await?;
        write_runner_member(
            base_dir,
            ctx,
            runner_package_name,
            probe.features,
            apple_runtime_package_name,
            runtime_ident.as_deref(),
            coordinates,
            semantic_session_entry,
        )
        .await?;
        write_payload_member(
            base_dir,
            ctx,
            payload_package_name,
            apple_runtime_package_name,
            runtime_ident.as_deref(),
            has_app,
            semantic_test,
        )
        .await?;
        if let Some(runtime_pkg) = apple_runtime_package_name {
            write_apple_runtime_member(base_dir, ctx, runtime_pkg, feature).await?;
        }
        Ok(())
    }

    async fn remove_dir_if_exists(path: &Path) -> io::Result<()> {
        match fs::remove_dir_all(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn preview_protocol_dependency(
        ctx: &TemplateContext,
    ) -> io::Result<cargo_toml::DependencyDetail> {
        Ok(generated_dependency_from_spec(
            ctx,
            NativeBackendDependencySpec::new(
                "waterui-preview-protocol",
                &[],
                NativeBackendDependencySource::WorkspaceSubdir(
                    "components/devtools/preview/protocol",
                ),
            ),
        )?
        .with_default_features(false)
        .into_cargo())
    }

    fn testing_dependency(ctx: &TemplateContext) -> io::Result<cargo_toml::DependencyDetail> {
        Ok(generated_dependency_from_spec(
            ctx,
            NativeBackendDependencySpec::new(
                "waterui-testing",
                &["session"],
                NativeBackendDependencySource::WorkspaceSubdir("testing"),
            ),
        )?
        .with_default_features(false)
        .into_cargo())
    }

    fn waterui_dependency(ctx: &TemplateContext) -> io::Result<cargo_toml::DependencyDetail> {
        Ok(generated_dependency_from_spec(
            ctx,
            NativeBackendDependencySpec::new(
                "waterui",
                &[],
                NativeBackendDependencySource::WateruiRoot,
            ),
        )?
        .with_default_features(false)
        .into_cargo())
    }

    fn waterui_dylib_dependency(ctx: &TemplateContext) -> io::Result<cargo_toml::DependencyDetail> {
        Ok(generated_dependency_from_spec(
            ctx,
            NativeBackendDependencySpec::new(
                "waterui-dylib",
                &[],
                NativeBackendDependencySource::WorkspaceSubdir("utils/dylib"),
            ),
        )?
        .with_default_features(false)
        .with_optional()
        .into_cargo())
    }

    async fn write_workspace_root_manifest(
        base_dir: &Path,
        ctx: &TemplateContext,
        patch: cargo_toml::PatchSet,
        has_apple_runtime: bool,
    ) -> io::Result<()> {
        let mut members = vec!["runner".to_string(), "payload".to_string()];
        if has_apple_runtime {
            members.push("apple-runtime".to_string());
        }
        let manifest = Manifest::<()> {
            workspace: Some(Workspace {
                members,
                resolver: Some(Resolver::V2),
                ..Workspace::default()
            }),
            profile: generated_profiles(ctx.project_packages.as_ref())?,
            patch,
            ..Manifest::default()
        };

        let toml_string = toml::to_string_pretty(&manifest)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        fs::create_dir_all(base_dir).await?;
        write_file_if_changed(&base_dir.join("Cargo.toml"), toml_string.as_bytes()).await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "runner member scaffolding threads coordinates, features, and optional runtime anchor"
    )]
    async fn write_runner_member(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
        mut features: cargo_toml::FeatureSet,
        apple_runtime_package_name: Option<&str>,
        apple_runtime_ident: Option<&str>,
        coordinates: &PreviewBackendCoordinates,
        semantic_session_entry: Option<&str>,
    ) -> io::Result<()> {
        let runner_dir = base_dir.join("runner");
        let runner_ctx = ctx.clone().with_backend_project_path(runner_dir.clone());

        let mut manifest = Manifest::<()>::default();
        let mut package = Package::new(package_name.to_string(), cargo_semver("0.1.0"));
        package.edition = cargo_toml::Inheritable::Set(cargo_toml::Edition::E2024);
        manifest.package = Some(package);

        manifest.dependencies.insert(
            "waterui".to_string(),
            Dependency::Detailed(Box::new(waterui_dependency(&runner_ctx)?)),
        );
        manifest.dependencies.insert(
            "waterui-dylib".to_string(),
            Dependency::Detailed(Box::new(waterui_dylib_dependency(&runner_ctx)?)),
        );
        manifest.dependencies.insert(
            "waterui-preview-protocol".to_string(),
            Dependency::Detailed(Box::new(preview_protocol_dependency(&runner_ctx)?)),
        );
        if semantic_session_entry.is_some() {
            manifest.dependencies.insert(
                "waterui-testing".to_string(),
                Dependency::Detailed(Box::new(testing_dependency(&runner_ctx)?)),
            );
        }
        if let Some(runtime_pkg) = apple_runtime_package_name {
            manifest.dependencies.insert(
                runtime_pkg.to_string(),
                Dependency::Detailed(Box::new(DependencyDetail {
                    path: Some("../apple-runtime".to_string()),
                    ..Default::default()
                })),
            );
            features
                .entry("dev".to_string())
                .or_default()
                .push(format!("{runtime_pkg}/dev"));
        }
        if runner_ctx.apple_pieces {
            let mut waterui_apple = runner_ctx.waterui_apple_dependency()?;
            waterui_apple.features.push(coordinates.feature.clone());
            manifest
                .target
                .entry("cfg(target_vendor = \"apple\")".to_string())
                .or_default()
                .dependencies
                .insert(
                    "waterui-apple".to_string(),
                    Dependency::Detailed(Box::new(waterui_apple.into_cargo())),
                );
        }
        if runner_ctx.cef_runtime_enabled() {
            let browser = generated_dependency_from_spec(
                &runner_ctx,
                NativeBackendDependencySpec::new(
                    "waterui-browser-cef",
                    &["cef-runtime"],
                    NativeBackendDependencySource::WorkspaceDependency,
                ),
            )?
            .with_default_features(false)
            .into_cargo();
            manifest
                .target
                .entry("cfg(target_os = \"macos\")".to_string())
                .or_default()
                .dependencies
                .insert(
                    "waterui-browser-cef".to_string(),
                    Dependency::Detailed(Box::new(browser)),
                );
        }
        manifest.features = features;

        let toml_string = toml::to_string_pretty(&manifest)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        fs::create_dir_all(runner_dir.join("src")).await?;
        write_file_if_changed(&runner_dir.join("Cargo.toml"), toml_string.as_bytes()).await?;

        let build_rs = ApplePreviewBuildTemplate {
            link_arg_directive: "rustc-link-arg-bins",
        }
        .render()
        .map_err(io::Error::other)?;
        write_file_if_changed(&runner_dir.join("build.rs"), build_rs.as_bytes()).await?;

        let main_rs = ApplePreviewMainTemplate {
            apple_runtime_ident,
            preamble: coordinates.preamble.as_deref(),
            entry: coordinates.entry.as_str(),
            semantic_session_entry,
        }
        .render()
        .map_err(io::Error::other)?;
        write_file_if_changed(&runner_dir.join("src/main.rs"), main_rs.as_bytes()).await
    }

    async fn write_payload_member(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
        apple_runtime_package_name: Option<&str>,
        apple_runtime_ident: Option<&str>,
        has_app: bool,
        semantic_test: bool,
    ) -> io::Result<()> {
        let payload_dir = base_dir.join("payload");
        let payload_ctx = ctx.clone().with_backend_project_path(payload_dir.clone());

        let mut manifest = Manifest::<()>::default();
        let mut package = Package::new(package_name.to_string(), cargo_semver("0.1.0"));
        package.edition = cargo_toml::Inheritable::Set(cargo_toml::Edition::E2024);
        manifest.package = Some(package);
        manifest.lib = Some(Product {
            crate_type: vec!["cdylib".to_string()],
            ..Default::default()
        });

        manifest.dependencies.insert(
            payload_ctx.crate_name.to_string(),
            Dependency::Detailed(Box::new(DependencyDetail {
                path: Some(payload_ctx.project_root_relative_path()),
                ..Default::default()
            })),
        );
        manifest.dependencies.insert(
            "waterui".to_string(),
            Dependency::Detailed(Box::new(waterui_dependency(&payload_ctx)?)),
        );
        manifest.dependencies.insert(
            "waterui-dylib".to_string(),
            Dependency::Detailed(Box::new(waterui_dylib_dependency(&payload_ctx)?)),
        );
        if semantic_test {
            manifest.dependencies.insert(
                "waterui-testing".to_string(),
                Dependency::Detailed(Box::new(testing_dependency(&payload_ctx)?)),
            );
        }
        let mut dev_features = vec!["dep:waterui-dylib".to_string()];
        if let Some(runtime_pkg) = apple_runtime_package_name {
            manifest.dependencies.insert(
                runtime_pkg.to_string(),
                Dependency::Detailed(Box::new(DependencyDetail {
                    path: Some("../apple-runtime".to_string()),
                    ..Default::default()
                })),
            );
            dev_features.push(format!("{runtime_pkg}/dev"));
        }
        manifest.features.insert("dev".to_string(), dev_features);

        let toml_string = toml::to_string_pretty(&manifest)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        fs::create_dir_all(payload_dir.join("src")).await?;
        write_file_if_changed(&payload_dir.join("Cargo.toml"), toml_string.as_bytes()).await?;

        let build_rs = ApplePreviewBuildTemplate {
            link_arg_directive: "rustc-link-arg-cdylib",
        }
        .render()
        .map_err(io::Error::other)?;
        write_file_if_changed(&payload_dir.join("build.rs"), build_rs.as_bytes()).await?;

        let crate_name_ident = ctx.crate_name.rust_ident();
        let lib_rs = ApplePreviewPayloadLibTemplate {
            crate_name_ident: crate_name_ident.as_str(),
            has_app,
            apple_runtime_ident,
            semantic_test,
        }
        .render()
        .map_err(io::Error::other)?;
        write_file_if_changed(&payload_dir.join("src/lib.rs"), lib_rs.as_bytes()).await
    }

    async fn write_apple_runtime_member(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
        feature: &str,
    ) -> io::Result<()> {
        let runtime_dir = base_dir.join("apple-runtime");
        let runtime_ctx = ctx.clone().with_backend_project_path(runtime_dir.clone());

        let mut manifest = Manifest::<()>::default();
        let mut package = Package::new(package_name.to_string(), cargo_semver("0.1.0"));
        package.edition = cargo_toml::Inheritable::Set(cargo_toml::Edition::E2024);
        manifest.package = Some(package);
        manifest.lib = Some(Product {
            crate_type: vec!["dylib".to_string()],
            ..Default::default()
        });

        manifest.dependencies.insert(
            "waterui-dylib".to_string(),
            Dependency::Detailed(Box::new(waterui_dylib_dependency(&runtime_ctx)?)),
        );
        if runtime_ctx.apple_pieces {
            let mut waterui_apple = runtime_ctx.waterui_apple_dependency()?;
            waterui_apple.features.push(feature.to_string());
            manifest
                .target
                .entry("cfg(target_vendor = \"apple\")".to_string())
                .or_default()
                .dependencies
                .insert(
                    "waterui-apple".to_string(),
                    Dependency::Detailed(Box::new(waterui_apple.into_cargo())),
                );
        }
        manifest
            .features
            .insert("dev".to_string(), vec!["dep:waterui-dylib".to_string()]);

        let toml_string = toml::to_string_pretty(&manifest)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        fs::create_dir_all(runtime_dir.join("src")).await?;
        write_file_if_changed(&runtime_dir.join("Cargo.toml"), toml_string.as_bytes()).await?;

        let build_rs = ApplePreviewBuildTemplate {
            link_arg_directive: "rustc-link-arg",
        }
        .render()
        .map_err(io::Error::other)?;
        write_file_if_changed(&runtime_dir.join("build.rs"), build_rs.as_bytes()).await?;

        let lib_rs = ApplePreviewRuntimeLibTemplate
            .render()
            .map_err(io::Error::other)?;
        write_file_if_changed(&runtime_dir.join("src/lib.rs"), lib_rs.as_bytes()).await
    }

    #[cfg(test)]
    mod tests {
        use askama::Template as _;

        use crate::framework::default_preview_backends;

        use super::super::PreviewMainTemplate;
        use super::{
            ApplePreviewBuildTemplate, ApplePreviewMainTemplate, ApplePreviewPayloadLibTemplate,
        };

        #[test]
        fn apple_preview_payload_template_extracts_env_via_into_parts() {
            let rendered = ApplePreviewPayloadLibTemplate {
                crate_name_ident: "demo_app",
                has_app: true,
                apple_runtime_ident: None,
                semantic_test: false,
            }
            .render()
            .expect("render Apple preview payload template");
            assert!(
                rendered.contains(
                    "demo_app::app(waterui::configure_environment!(*env))\n        .into_parts()\n        .into_env()"
                ),
                "{rendered}"
            );
            assert!(
                rendered.contains("pub unsafe extern \"C\" fn waterui_preview_compose_env"),
                "{rendered}"
            );
            assert!(
                rendered.contains("pub extern \"C\" fn waterui_preview_load_view"),
                "{rendered}"
            );
            assert!(!rendered.contains("waterui_preview_run_semantic"));

            let semantic_payload = ApplePreviewPayloadLibTemplate {
                crate_name_ident: "demo_app",
                has_app: true,
                apple_runtime_ident: Some("demo_app_apple_preview_runtime"),
                semantic_test: true,
            }
            .render()
            .expect("render Apple semantic preview payload template");
            assert!(
                semantic_payload
                    .contains("pub unsafe extern \"C\" fn waterui_preview_run_semantic"),
                "{semantic_payload}"
            );

            let library_payload = ApplePreviewPayloadLibTemplate {
                crate_name_ident: "component_lib",
                has_app: false,
                apple_runtime_ident: None,
                semantic_test: false,
            }
            .render()
            .expect("render Apple library preview payload template");
            assert!(
                !library_payload.contains("component_lib::app("),
                "{library_payload}"
            );
        }

        #[test]
        fn apple_preview_runner_template_loads_payload_via_dlopen_without_user_crate() {
            let apple = &default_preview_backends()["apple"];
            let rendered = ApplePreviewMainTemplate {
                apple_runtime_ident: None,
                preamble: apple.preamble.as_deref(),
                entry: apple.entry.as_str(),
                semantic_session_entry: None,
            }
            .render()
            .expect("render Apple preview runner template");
            assert!(
                rendered.contains("WATERUI_PREVIEW_PAYLOAD_LIB"),
                "{rendered}"
            );
            assert!(rendered.contains("dlopen("), "{rendered}");
            assert!(
                rendered.contains("waterui_preview_compose_env"),
                "{rendered}"
            );
            assert!(rendered.contains("waterui_preview_load_view"), "{rendered}");
            assert!(
                rendered.contains("waterui_apple::preview_info_plist!();"),
                "{rendered}"
            );
            assert!(
                rendered.contains("waterui_apple::preview::run("),
                "{rendered}"
            );
            assert!(!rendered.contains("mod preview_target;"), "{rendered}");

            let apple_semantic = ApplePreviewMainTemplate {
                apple_runtime_ident: None,
                preamble: apple.preamble.as_deref(),
                entry: apple.entry.as_str(),
                semantic_session_entry: Some("waterui_apple::preview::run_session"),
            }
            .render()
            .expect("render Apple semantic preview runner");
            let compact: String = apple_semantic.split_whitespace().collect();
            assert!(
                compact.contains("waterui_testing::preview::drive_semantic(session,&config,|app|"),
                "{apple_semantic}"
            );

            let semantic = PreviewMainTemplate {
                backend_label: "tui",
                crate_name_ident: "demo_app",
                has_app: false,
                preamble: None,
                entry: "waterui_tui::preview::run",
                semantic_session_entry: Some("waterui_tui::preview::run_session"),
            }
            .render()
            .expect("render generic semantic preview main template");
            assert!(!semantic.contains("demo_app::app("), "{semantic}");
            assert!(
                semantic.contains("waterui_tui::preview::run_session("),
                "{semantic}"
            );
            assert!(
                semantic.contains("waterui_testing::preview::drive_semantic("),
                "{semantic}"
            );
        }

        #[test]
        fn apple_preview_build_script_sets_loader_path_rpath_and_rerun() {
            let bins = ApplePreviewBuildTemplate {
                link_arg_directive: "rustc-link-arg-bins",
            }
            .render()
            .expect("render runner build.rs");
            assert!(bins.contains("cargo::rerun-if-changed=build.rs"), "{bins}");
            assert!(
                bins.contains("cargo::rustc-link-arg-bins=-Wl,-rpath,@loader_path"),
                "{bins}"
            );

            let cdylib = ApplePreviewBuildTemplate {
                link_arg_directive: "rustc-link-arg-cdylib",
            }
            .render()
            .expect("render payload build.rs");
            assert!(
                cdylib.contains("cargo::rustc-link-arg-cdylib=-Wl,-rpath,@loader_path"),
                "{cdylib}"
            );
        }
    }
}

/// Scaffolding for any standalone preview binary driven purely from its
/// `[package.metadata.waterui.preview-backends]` coordinates.
pub mod generic_preview {
    use askama::Template;
    use cargo_toml::{Dependency, DependencyDetail, Manifest, Package};

    use crate::framework::PreviewBackendCoordinates;

    use super::{
        NativeBackendDependencySource, NativeBackendDependencySpec, Path, PreviewMainTemplate,
        TemplateContext, cargo_semver, fs, generated_dependency_from_spec, generated_profiles, io,
        write_file_if_changed,
    };

    /// Write a standalone preview binary crate for `coordinates` to `base_dir`.
    ///
    /// # Errors
    /// Returns an error if the backend dependency cannot be resolved or file
    /// operations fail.
    pub async fn scaffold(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
        coordinates: &PreviewBackendCoordinates,
        has_app: bool,
        semantic_test: bool,
    ) -> io::Result<()> {
        generate_cargo_toml(base_dir, ctx, package_name, coordinates, semantic_test).await?;
        let crate_name_ident = ctx.crate_name.rust_ident();
        let semantic_session_entry = if semantic_test {
            let entry = coordinates.session_entry.as_deref().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "preview backend `{}` declares no `session-entry` for semantic preview tests",
                        coordinates.name
                    ),
                )
            })?;
            Some(entry)
        } else {
            None
        };
        let rendered = PreviewMainTemplate {
            backend_label: coordinates.name.as_str(),
            crate_name_ident: crate_name_ident.as_str(),
            has_app,
            preamble: coordinates.preamble.as_deref(),
            entry: coordinates.entry.as_str(),
            semantic_session_entry,
        }
        .render()
        .map_err(io::Error::other)?;
        fs::create_dir_all(base_dir.join("src")).await?;
        write_file_if_changed(&base_dir.join("src/main.rs"), rendered.as_bytes()).await
    }

    async fn generate_cargo_toml(
        base_dir: &Path,
        ctx: &TemplateContext,
        package_name: &str,
        coordinates: &PreviewBackendCoordinates,
        semantic_test: bool,
    ) -> io::Result<()> {
        let mut manifest = Manifest::<()>::default();
        let mut package = Package::new(package_name.to_string(), cargo_semver("0.1.0"));
        package.edition = cargo_toml::Inheritable::Set(cargo_toml::Edition::E2024);
        manifest.package = Some(package);
        manifest.profile = generated_profiles(ctx.project_packages.as_ref())?;

        manifest.dependencies.insert(
            ctx.crate_name.to_string(),
            Dependency::Detailed(Box::new(DependencyDetail {
                path: Some(ctx.project_root_relative_path()),
                ..Default::default()
            })),
        );

        let waterui = generated_dependency_from_spec(
            ctx,
            NativeBackendDependencySpec::new(
                "waterui",
                &[],
                NativeBackendDependencySource::WateruiRoot,
            ),
        )?
        .with_default_features(false)
        .into_cargo();
        manifest.dependencies.insert(
            "waterui".to_string(),
            Dependency::Detailed(Box::new(waterui)),
        );

        let preview_protocol = generated_dependency_from_spec(
            ctx,
            NativeBackendDependencySpec::new(
                "waterui-preview-protocol",
                &[],
                NativeBackendDependencySource::WorkspaceSubdir(
                    "components/devtools/preview/protocol",
                ),
            ),
        )?
        .with_default_features(false)
        .into_cargo();
        manifest.dependencies.insert(
            "waterui-preview-protocol".to_string(),
            Dependency::Detailed(Box::new(preview_protocol)),
        );

        if semantic_test {
            let testing = generated_dependency_from_spec(
                ctx,
                NativeBackendDependencySpec::new(
                    "waterui-testing",
                    &["session"],
                    NativeBackendDependencySource::WorkspaceSubdir("testing"),
                ),
            )?
            .with_default_features(false)
            .into_cargo();
            manifest.dependencies.insert(
                "waterui-testing".to_string(),
                Dependency::Detailed(Box::new(testing)),
            );
        }

        let backend_dep = resolve_backend_crate_dependency(ctx, coordinates)?;
        manifest.dependencies.insert(
            coordinates.crate_name.clone(),
            Dependency::Detailed(Box::new(backend_dep)),
        );

        manifest.workspace = Some(cargo_toml::Workspace::default());
        let mut patch =
            super::with_project_patches_for_context(ctx, super::framework_crate_patches(ctx)?)?;
        if let Some(project_root) = ctx.project_root_path.as_deref()
            && let Some(local_path) =
                super::local_project_crate_path(project_root, coordinates.crate_name.as_str())?
        {
            let resolved = dunce::canonicalize(&local_path).unwrap_or(local_path);
            let crates_io = patch.entry("crates-io".to_string()).or_default();
            crates_io.insert(
                coordinates.crate_name.clone(),
                Dependency::Detailed(Box::new(DependencyDetail {
                    path: Some(super::normalize_path_for_config(&resolved)),
                    ..Default::default()
                })),
            );
        }
        manifest.patch = patch;

        let toml_string = toml::to_string_pretty(&manifest)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        fs::create_dir_all(base_dir).await?;
        write_file_if_changed(&base_dir.join("Cargo.toml"), toml_string.as_bytes()).await?;
        Ok(())
    }

    fn resolve_backend_crate_dependency(
        ctx: &TemplateContext,
        coordinates: &PreviewBackendCoordinates,
    ) -> io::Result<DependencyDetail> {
        let pkg = coordinates.crate_name.as_str();
        let feature = coordinates.feature.as_str();
        if let Some(project_root) = ctx.project_root_path.as_deref()
            && let Some(local_path) = super::local_project_crate_path(project_root, pkg)?
        {
            let resolved = dunce::canonicalize(&local_path).unwrap_or(local_path);
            return Ok(DependencyDetail {
                path: Some(super::normalize_path_for_config(&resolved)),
                features: vec![feature.to_string()],
                ..Default::default()
            });
        }
        if let Some(member) = ctx
            .local_sources
            .workspace_members()
            .iter()
            .find(|member| member.name == pkg)
        {
            return Ok(DependencyDetail {
                path: Some(super::normalize_path_for_config(&member.dir)),
                features: vec![feature.to_string()],
                ..Default::default()
            });
        }
        Ok(generated_dependency_from_spec(
            ctx,
            NativeBackendDependencySpec::new(
                pkg,
                &[feature],
                NativeBackendDependencySource::WorkspaceDependency,
            ),
        )?
        .into_cargo())
    }
}

/// Root-level templates (Cargo.toml, lib.rs, .gitignore).
pub mod root {
    use super::{
        GeneratedCargoManifest, GeneratedDependencyDetail, GeneratedTargetSection,
        GeneratedWorkspaceSection, Path, TemplateContext, TemplateNamespace, embedded, fs, io,
        render_scaffold_template, write_file_if_changed, write_generated_cargo_toml,
    };
    use std::collections::BTreeMap;

    /// Cargo feature of the generated crate that turns on video playback.
    ///
    /// `waterui/video` enables the framework's video views (`Video`,
    /// `VideoPlayer`) and native Apple/web playback. A first app plays no
    /// video, so the scaffold declares the feature and leaves it off; the
    /// manifest comment on the declaration tells the user where to turn it on
    /// and notes `waterui/video-gpu` for Hydrolysis playback (whose codec stack
    /// on Linux needs VA-API 1.19+ and `PipeWire` 0.3.65+ at build time).
    pub const VIDEO_FEATURE: &str = "video";

    const VIDEO_FEATURE_COMMENT: &str = "\
# Video playback (`Video`, `VideoPlayer`). Off by default; enable it when the\n\
# app uses video: `cargo build --features video`, or add it to `default`.\n\
# Desktop and Android (Hydrolysis) also need `waterui/video-gpu` to link the\n\
# GPU player, which on Linux needs VA-API 1.19+ and PipeWire 0.3.65+ to build.\n";

    /// Root template files, paired with their destination relative to the
    /// project root. The assets README is what makes the documented `assets!`
    /// workflow work out of the box: the planner walks the assets root
    /// recursively, so the directory has to exist before the first `assets!`
    /// call, and a tracked file is what keeps it present in git.
    static ROOT_TEMPLATES: &[(&str, &str)] = &[(".gitignore.tpl", ".gitignore")];

    /// Write root templates to the given directory.
    ///
    /// `assets_dir` is the project's assets root, relative to `base_dir`, and
    /// comes from the manifest so the scaffold and `Water.toml` cannot disagree.
    ///
    /// # Errors
    ///
    /// Returns an error if file operations fail.
    pub async fn scaffold(
        base_dir: &Path,
        ctx: &TemplateContext,
        assets_dir: &str,
    ) -> io::Result<()> {
        // Generate Cargo.toml programmatically using toml_edit
        generate_cargo_toml(base_dir, ctx).await?;

        let assets_readme = format!("{assets_dir}/README.md");
        // A web-frontend project gets the `include_web!` root view
        // instead of the demo form.
        let lib_template = if ctx.web_frontend_arg.is_some() {
            "web_lib.rs.tpl"
        } else {
            "lib.rs.tpl"
        };
        let templates: Vec<(&str, String)> =
            core::iter::once((lib_template, "src/lib.rs".to_string()))
                .chain(
                    ROOT_TEMPLATES
                        .iter()
                        .map(|(template, dest)| (*template, (*dest).to_string())),
                )
                .chain(core::iter::once(("assets_readme.md.tpl", assets_readme)))
                .collect();
        // The WaterUI logo is the starting app icon; the planner picks up any
        // root-level `Icon.*` asset, so replacing the file rebrands the app.
        // Builds without SVG support scaffold a rendered PNG instead.
        #[cfg(feature = "svg-icons")]
        let templates = {
            let mut templates = templates;
            templates.push(("icon.svg", format!("{assets_dir}/Icon.svg")));
            templates
        };

        // Process remaining templates
        for (template_name, dest) in templates {
            if let Some(file) = embedded::ROOT.get_file(template_name) {
                let dest_path = base_dir.join(&dest);

                // Create parent directories
                if let Some(parent) = dest_path.parent() {
                    fs::create_dir_all(parent).await?;
                }

                let content = file
                    .contents_utf8()
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Invalid UTF-8"))?;
                let rendered = render_scaffold_template(
                    TemplateNamespace::Root,
                    Path::new(template_name),
                    content,
                    ctx,
                )?;
                write_file_if_changed(&dest_path, rendered.as_bytes()).await?;
            }
        }

        #[cfg(not(feature = "svg-icons"))]
        {
            use crate::project_model::assets::icon::{IconSource, encode_png};
            let icon = encode_png(
                &IconSource::default_logo()
                    .render(1024)
                    .map_err(io::Error::other)?,
            )
            .map_err(io::Error::other)?;
            let dest = base_dir.join(format!("{assets_dir}/Icon.png"));
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).await?;
            }
            fs::write(dest, icon).await?;
        }
        Ok(())
    }

    /// Generate Cargo.toml programmatically using serde-compatible structs for type safety.
    async fn generate_cargo_toml(base_dir: &Path, ctx: &TemplateContext) -> io::Result<()> {
        let waterui_dependency = waterui_dependency(ctx)?;
        let manifest = GeneratedCargoManifest {
            package: super::generated_package(ctx.crate_name.as_str(), vec![ctx.author.clone()]),
            lib: super::generated_lib(&["lib"]),
            bins: Vec::new(),
            // The project's own root manifest keeps the `"*"` pin alone:
            // workspace members are never matched by `package."*"`, so a
            // self-override would be noise in a file the user owns.
            profile: super::generated_profiles_table(&std::collections::BTreeSet::new()),
            features: BTreeMap::from([(
                VIDEO_FEATURE.to_string(),
                vec!["waterui/video".to_string()],
            )]),
            dependencies: BTreeMap::from([("waterui".to_string(), waterui_dependency.clone())]),
            build_dependencies: BTreeMap::new(),
            target: native_target_section(waterui_dependency, ctx.web_frontend_arg.is_some()),
            workspace: GeneratedWorkspaceSection {},
            patch: match &ctx.waterui_path {
                Some(waterui_path) => {
                    let (project_root, waterui_path) =
                        (base_dir.to_path_buf(), waterui_path.clone());
                    let members = ctx.local_sources.workspace_members().to_vec();
                    smol::unblock(move || {
                        super::local_framework_patches(&project_root, &waterui_path, &members)
                    })
                    .await?
                }
                None => ctx.framework.patches(),
            },
        };

        let rendered = annotate_video_feature(&super::render_generated_cargo_toml(&manifest)?)?;
        write_generated_cargo_toml(base_dir, rendered).await
    }

    /// Places [`VIDEO_FEATURE_COMMENT`] above the `video` entry of
    /// `[features]`, so the generated manifest itself says how video is
    /// turned on. Serialization cannot carry comments, hence the second pass.
    fn annotate_video_feature(rendered: &str) -> io::Result<String> {
        let mut document: toml_edit::DocumentMut = rendered
            .parse()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        let features = document
            .get_mut("features")
            .and_then(toml_edit::Item::as_table_mut)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "generated Cargo.toml has no [features] table",
                )
            })?;
        let mut video = features.key_mut(VIDEO_FEATURE).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("generated Cargo.toml declares no `{VIDEO_FEATURE}` feature"),
            )
        })?;
        video.leaf_decor_mut().set_prefix(VIDEO_FEATURE_COMMENT);
        Ok(document.to_string())
    }

    fn waterui_dependency(ctx: &TemplateContext) -> io::Result<GeneratedDependencyDetail> {
        let detail = ctx.waterui_path.as_ref().map_or_else(
            || GeneratedDependencyDetail::framework(ctx, "waterui"),
            |waterui_path| Ok(GeneratedDependencyDetail::path(waterui_path)),
        )?;
        let detail = detail.with_default_features(false);
        Ok(if ctx.web_frontend_arg.is_some() {
            detail
        } else {
            detail.with_features(
                &ctx.framework
                    .scaffold_features()
                    .map_err(io::Error::other)?,
            )
        })
    }

    fn native_target_section(
        waterui_dependency: GeneratedDependencyDetail,
        web_frontend: bool,
    ) -> BTreeMap<String, GeneratedTargetSection<GeneratedDependencyDetail>> {
        // A web frontend needs `assets` for the `include_web!` bundle API
        // plus `webview` for the surface. The plain demo's control features
        // are already declared on the shared dependency. The
        // `assets`/`media` codec stack and `flow-markdown` are heavy —
        // they enter the manifest only when the author enables them, which
        // is what keeps the built dylib at the app's own feature set.
        let mut waterui_features = Vec::new();
        if web_frontend {
            waterui_features.push("assets");
            waterui_features.push("webview");
        }
        BTreeMap::from([(
            "cfg(not(target_arch = \"wasm32\"))".to_string(),
            GeneratedTargetSection {
                dependencies: BTreeMap::from([(
                    "waterui".to_string(),
                    waterui_dependency.with_features(&waterui_features),
                )]),
            },
        )])
    }
}

/// Preview app templates.
/// Inspector app templates.
pub mod inspector {
    use super::{
        BTreeSet, Path, TemplateContext, TemplateNamespace, dependency_path, embedded, io,
        scaffold_dir, write_support_cargo_toml,
    };

    /// Hash of embedded inspector template files and the programmatically
    /// generated scaffold inputs (see `generated_profiles_fingerprint`).
    /// `project_packages` is the set the inspector support manifest writes —
    /// its own crate is the only project package in its graph.
    #[must_use]
    pub fn template_fingerprint(project_packages: &BTreeSet<String>) -> String {
        use sha2::Digest as _;

        let mut hasher = sha2::Sha256::new();
        let mut dirs_to_process = vec![&embedded::INSPECTOR];
        while let Some(current_dir) = dirs_to_process.pop() {
            for file in current_dir.files() {
                hasher.update(file.path().to_string_lossy().as_bytes());
                hasher.update(file.contents());
            }
            for subdir in current_dir.dirs() {
                dirs_to_process.push(subdir);
            }
        }
        hasher.update(super::generated_profiles_fingerprint(project_packages).as_bytes());
        hex::encode(hasher.finalize())
    }

    /// Write inspector app templates to the given directory.
    ///
    /// # Errors
    ///
    /// Returns an error if file operations fail.
    pub async fn scaffold(base_dir: &Path, ctx: &TemplateContext) -> io::Result<()> {
        generate_cargo_toml(base_dir, ctx).await?;
        scaffold_dir(
            TemplateNamespace::Inspector,
            &embedded::INSPECTOR,
            base_dir,
            ctx,
        )
        .await
    }

    /// Path of the Inspector application crate inside a `WaterUI` checkout.
    ///
    /// The Inspector's user interface is a real crate rather than template
    /// text, so it is compiled, linted, and tested with the rest of the
    /// workspace. The scaffolded app is a shim that depends on it.
    const INSPECTOR_APP_CRATE: &str = "components/devtools/inspector/app";

    async fn generate_cargo_toml(base_dir: &Path, ctx: &TemplateContext) -> io::Result<()> {
        use std::collections::BTreeMap;

        let waterui_path = ctx.waterui_path.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Inspector support app requires a local waterui_path",
            )
        })?;

        let inspector_app_path = waterui_path.join(INSPECTOR_APP_CRATE);
        if !inspector_app_path.exists() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "Inspector support app requires {} (missing {INSPECTOR_APP_CRATE})",
                    waterui_path.display()
                ),
            ));
        }

        let mut dependencies = BTreeMap::new();
        dependencies.insert("waterui".to_string(), dependency_path(waterui_path));
        dependencies.insert(
            "waterui-inspector-app".to_string(),
            dependency_path(&inspector_app_path),
        );

        // Shared-runtime linkage lives on the generated host crates rather than
        // a `dev` feature on the application crate, so the support app carries
        // no feature table of its own.
        let features = BTreeMap::new();

        write_support_cargo_toml(base_dir, ctx, features, dependencies).await
    }

    #[cfg(test)]
    mod tests {
        /// The scaffolder resolves the Inspector crate by path inside a
        /// `waterui_path` checkout, so a move that nobody updates here breaks
        /// `water inspector` silently — which is exactly what happened when the
        /// crate moved under `devtools/`. The checkout is the enclosing
        /// workspace root, so the probe is a path check — but it still
        /// asserts the framework tree layout, so it stays nightly-only.
        #[test]
        #[ignore = "reads the enclosing workspace checkout"]
        fn the_inspector_app_crate_path_exists() {
            let checkout = crate::pinned_framework::checkout();
            let crate_path = checkout.join(super::INSPECTOR_APP_CRATE);
            assert!(
                crate_path.join("Cargo.toml").is_file(),
                "inspector app crate is not at {}",
                crate_path.display()
            );
        }

        /// The support crate is a plain Rust library: the generated backend
        /// crate is what each platform links, so the support crate declares
        /// no backend dependency of its own and exports no entry point —
        /// under Hydrolysis on Android such an export would collide with the
        /// launcher's `JNI_OnLoad`.
        #[test]
        fn the_support_crate_declares_no_backend_dependency() {
            smol::block_on(async {
                let temporary = tempfile::tempdir().expect("tempdir");
                let checkout = temporary.path().join("waterui");
                std::fs::create_dir_all(checkout.join(super::INSPECTOR_APP_CRATE))
                    .expect("inspector app crate dir");
                let app = temporary.path().join("app");
                let ctx = crate::templates::TemplateContext::for_support_app(
                    &crate::toolchain::Host::current(),
                    crate::templates::SupportAppIdentity {
                        display_name: "WaterUI Inspector".to_string(),
                        crate_name: crate::project_types::CrateName::try_from("waterui_inspector")
                            .expect("crate name"),
                        bundle_identifier: crate::project_types::BundleIdentifier::try_from(
                            "dev.waterui.inspector",
                        )
                        .expect("bundle identifier"),
                    },
                    Some(checkout),
                    &crate::framework::test_fixtures::stable_framework(),
                    false,
                    &crate::templates::LocalBackendSources::default(),
                )
                .with_project_packages(std::collections::BTreeSet::from([
                    "waterui_inspector".to_string()
                ]));

                super::scaffold(&app, &ctx)
                    .await
                    .expect("the inspector support crate scaffolds");

                let cargo_toml =
                    std::fs::read_to_string(app.join("Cargo.toml")).expect("Cargo.toml");
                let manifest = cargo_toml
                    .parse::<toml::Table>()
                    .expect("Cargo.toml parses");
                assert!(
                    manifest["dependencies"]
                        .get("waterui-inspector-app")
                        .is_some(),
                    "{cargo_toml}"
                );
                assert!(!cargo_toml.contains("waterui-apple"), "{cargo_toml}");
                assert!(manifest.get("target").is_none(), "{cargo_toml}");

                let lib = std::fs::read_to_string(app.join("src/lib.rs")).expect("lib.rs");
                assert!(lib.contains("waterui_inspector_app::app(env)"), "{lib}");
                assert!(!lib.contains("export_app!"), "{lib}");
            });
        }

        /// Generated host crates own shared-runtime linkage directly, so the
        /// inspector support app does not declare a `dev` feature.
        #[test]
        fn the_generated_app_does_not_declare_a_dev_feature() {
            use std::collections::BTreeSet;
            use std::fs;

            use crate::framework::test_fixtures::stable_framework;
            use crate::project_types::{BundleIdentifier, CrateName};
            use crate::templates::{LocalBackendSources, SupportAppIdentity, TemplateContext};
            use crate::toolchain::Host;

            smol::block_on(async {
                let temporary = tempfile::tempdir().expect("tempdir");
                let checkout = temporary.path().join("waterui");
                fs::create_dir_all(checkout.join(super::INSPECTOR_APP_CRATE))
                    .expect("inspector app crate dir");
                let app = temporary.path().join("app");
                let ctx = TemplateContext::for_support_app(
                    &Host::current(),
                    SupportAppIdentity {
                        display_name: "WaterUI Inspector".to_string(),
                        crate_name: CrateName::try_from("waterui_inspector").expect("crate name"),
                        bundle_identifier: BundleIdentifier::try_from("dev.waterui.inspector")
                            .expect("bundle identifier"),
                    },
                    Some(checkout),
                    &stable_framework(),
                    false,
                    &LocalBackendSources::default(),
                )
                .with_project_packages(BTreeSet::from(["waterui_inspector".to_string()]));

                super::scaffold(&app, &ctx)
                    .await
                    .expect("the inspector support crate scaffolds");

                let cargo_toml = fs::read_to_string(app.join("Cargo.toml")).expect("Cargo.toml");
                let manifest = cargo_toml
                    .parse::<toml::Table>()
                    .expect("Cargo.toml parses");
                assert!(
                    manifest
                        .get("features")
                        .and_then(|features| features.get("dev"))
                        .is_none(),
                    "inspector support app should not declare a `dev` feature:\n{cargo_toml}"
                );
            });
        }
    }
}

#[cfg(test)]
mod template_digest_tests {
    /// The digest must be stable across calls, or every invocation would
    /// invalidate the generated-crate cache and force a full rebuild.
    #[test]
    fn scaffold_template_digest_is_stable() {
        assert_eq!(
            super::scaffold_template_digest(),
            super::scaffold_template_digest()
        );
    }

    /// It must actually depend on template contents. A digest that ignored them
    /// would let a stale generated crate survive a CLI upgrade — the rot this
    /// exists to prevent.
    #[test]
    fn scaffold_template_digest_covers_template_contents() {
        let digest = super::scaffold_template_digest();
        assert_eq!(digest.len(), 16, "digest must be a 16-char hex prefix");

        let hydrolysis_preview = super::embedded::HYDROLYSIS
            .get_file("src/preview_runtime.rs.tpl")
            .expect("the hydrolysis preview runtime template must be embedded");
        assert!(
            !hydrolysis_preview.contents().is_empty(),
            "the template the digest is meant to track must be non-empty"
        );
    }
}

#[cfg(test)]
mod write_file_if_changed_tests {
    /// A rewrite with identical bytes must not touch the file: build scripts
    /// watch generated files as `rerun-if-changed` inputs, so every rewrite
    /// is a rebuild trigger whether or not the bytes moved (#2073).
    #[test]
    fn identical_bytes_leave_the_file_untouched() {
        let temporary = tempfile::tempdir().expect("tempdir");
        let path = temporary.path().join("generated.rs");
        smol::block_on(async {
            super::write_file_if_changed(&path, b"same bytes")
                .await
                .expect("the first write lands");
            // Pin mtime to a fixed past value so a rewrite — which always
            // bumps mtime, whatever the filesystem granularity — is caught
            // by the assertion below.
            let past = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
            std::fs::File::options()
                .write(true)
                .open(&path)
                .expect("open for set_modified")
                .set_modified(past)
                .expect("set mtime");
            super::write_file_if_changed(&path, b"same bytes")
                .await
                .expect("the second write is a no-op");
            assert_eq!(
                std::fs::metadata(&path)
                    .expect("metadata")
                    .modified()
                    .expect("mtime"),
                past,
                "unchanged bytes must not rewrite the file — a rewrite bumps mtime"
            );
        });
    }

    /// Different bytes do land: the helper is a write gate, not a no-op, and
    /// a missing file is written rather than reported.
    #[test]
    fn changed_and_missing_files_are_written() {
        let temporary = tempfile::tempdir().expect("tempdir");
        let path = temporary.path().join("generated.rs");
        smol::block_on(async {
            super::write_file_if_changed(&path, b"first")
                .await
                .expect("a missing file is written");
            assert_eq!(std::fs::read(&path).expect("contents"), b"first");
            super::write_file_if_changed(&path, b"second")
                .await
                .expect("changed bytes are written");
            assert_eq!(std::fs::read(&path).expect("contents"), b"second");
        });
    }
}

#[cfg(test)]
mod normalize_path_for_config_tests {
    use std::path::Path;

    #[test]
    fn strips_windows_verbatim_drive_and_unc_prefixes() {
        assert_eq!(
            super::normalize_path_for_config(Path::new(r"\\?\D:\a\winui-backend\winui-backend")),
            "D:/a/winui-backend/winui-backend"
        );
        assert_eq!(
            super::normalize_path_for_config(Path::new(r"\\?\UNC\server\share\crate")),
            "//server/share/crate"
        );
        assert_eq!(
            super::normalize_path_for_config(Path::new("/Users/dev/project")),
            "/Users/dev/project"
        );
    }
}
