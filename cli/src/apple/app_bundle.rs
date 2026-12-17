//! `.app` bundle assembly with no Xcode project.
//!
//! The CLI lays out the bundle itself — executable, resources,
//! `actool`-compiled asset catalog, `Info.plist`, `codesign`.

use std::path::{Path, PathBuf};

use eyre::{Context, bail};
use smol::fs;
#[cfg(target_os = "macos")]
use tracing::info;
use waterui_assets_planner::ColorScheme;

use crate::{
    platform::{DeviceSigning, PackageOptions, TargetPlatform},
    project::Project,
    project_model::assets::{AppleDeclarations, SigningEnvironment},
    project_model::templates::{LaunchTemplateEntry, TemplateContext},
    project_types::AppleBundleIdentifier,
    utils::copy_file,
};

#[cfg(target_os = "macos")]
use crate::apple::provisioning;

/// The on-disk layout of an assembled application bundle.
///
/// macOS uses the `Contents/` layout (`Contents/MacOS`, `Contents/Resources`,
/// `Contents/Frameworks`); every other Apple platform uses the flat layout —
/// executable, resources and `Frameworks/` all at the bundle root.
#[derive(Debug)]
pub struct AppleAppLayout {
    /// The `<name>.app` directory itself.
    app_path: PathBuf,
    /// Directory the executable is copied into.
    executable_dir: PathBuf,
    /// Directory resources are copied into.
    resources_dir: PathBuf,
    /// Directory dynamic libraries are staged into.
    frameworks_dir: PathBuf,
    /// `Info.plist` location.
    info_plist_path: PathBuf,
}

impl AppleAppLayout {
    /// Compute the layout for `app_path` under the given SDK name.
    #[must_use]
    pub fn for_app(app_path: &Path, sdk_name: &str) -> Self {
        if sdk_name == "macosx" {
            let contents = app_path.join("Contents");
            Self {
                app_path: app_path.to_path_buf(),
                executable_dir: contents.join("MacOS"),
                resources_dir: contents.join("Resources"),
                frameworks_dir: contents.join("Frameworks"),
                info_plist_path: contents.join("Info.plist"),
            }
        } else {
            Self {
                app_path: app_path.to_path_buf(),
                executable_dir: app_path.to_path_buf(),
                resources_dir: app_path.to_path_buf(),
                frameworks_dir: app_path.join("Frameworks"),
                info_plist_path: app_path.join("Info.plist"),
            }
        }
    }

    /// The `<name>.app` directory itself.
    #[must_use]
    pub fn app_path(&self) -> &Path {
        &self.app_path
    }

    /// Directory the executable is copied into.
    #[must_use]
    pub fn executable_dir(&self) -> &Path {
        &self.executable_dir
    }

    /// Directory resources are copied into.
    #[must_use]
    pub fn resources_dir(&self) -> &Path {
        &self.resources_dir
    }

    /// Directory dynamic libraries are staged into.
    #[must_use]
    pub fn frameworks_dir(&self) -> &Path {
        &self.frameworks_dir
    }

    /// `Info.plist` location.
    #[must_use]
    pub fn info_plist_path(&self) -> &Path {
        &self.info_plist_path
    }

    /// The shipped executable path for the given product name.
    #[must_use]
    pub fn executable_file(&self, product_name: &str) -> PathBuf {
        self.executable_dir.join(product_name)
    }
}

/// What an application's `Info.plist` says about the application itself,
/// independent of which backend hosts it.
#[derive(Debug, Clone, Copy)]
pub struct PlistApp<'a> {
    /// The name the system displays for the application.
    pub display_name: &'a str,
    /// The launch screen assets the asset catalog holds.
    pub launch: LaunchTemplateEntry,
    /// Whether the macOS application is an accessory (no Dock icon).
    pub accessory: bool,
    /// Whether the mobile bundle's `UIScene` manifest allows more than one
    /// scene. Every host launches through `cocoa_ui`'s `SceneDelegate`; a
    /// host that mounts a single scene declares it single.
    pub multiple_scenes: bool,
}

impl<'a> PlistApp<'a> {
    /// The application the Apple backend's generated project describes: it
    /// hosts every mobile bundle through its `SceneDelegate`, one scene per
    /// window.
    #[must_use]
    pub fn apple_backend(ctx: &'a TemplateContext) -> Self {
        Self {
            display_name: &ctx.app_display_name,
            launch: ctx.launch,
            accessory: ctx.accessory,
            multiple_scenes: true,
        }
    }
}

/// The scene delegate class of every Apple host (`cocoa_ui`'s
/// `SceneDelegate`).
const COCOA_UI_SCENE_DELEGATE: &str = "SceneDelegate";

/// The launch screen assets the project stages into its asset catalog, as
/// the templates and the `Info.plist` name them.
///
/// # Errors
/// Returns an error when the project's launch screen cannot be resolved.
pub fn launch_template_entry(project: &Project) -> eyre::Result<LaunchTemplateEntry> {
    let launch = crate::assets::project_launch_plan(project)?;
    Ok(LaunchTemplateEntry {
        has_background: launch.background(ColorScheme::Light).is_some(),
        has_image: launch.image().is_some(),
    })
}

/// The plist entries every Apple platform carries.
fn common_info_plist_entries(
    app: &PlistApp<'_>,
    deployment_target: &str,
    product_name: &str,
    bundle_id: &AppleBundleIdentifier,
) -> plist::Dictionary {
    let mut dict = plist::Dictionary::new();
    dict.insert(
        "CFBundleDisplayName".to_string(),
        plist::Value::String(app.display_name.to_string()),
    );
    dict.insert(
        "CFBundleExecutable".to_string(),
        plist::Value::String(product_name.to_string()),
    );
    dict.insert(
        "CFBundleIdentifier".to_string(),
        plist::Value::String(bundle_id.to_string()),
    );
    dict.insert(
        "CFBundleInfoDictionaryVersion".to_string(),
        plist::Value::String("6.0".to_string()),
    );
    dict.insert(
        "CFBundleName".to_string(),
        plist::Value::String(product_name.to_string()),
    );
    dict.insert(
        "CFBundlePackageType".to_string(),
        plist::Value::String("APPL".to_string()),
    );
    dict.insert(
        "CFBundleShortVersionString".to_string(),
        plist::Value::String("1.0".to_string()),
    );
    dict.insert(
        "CFBundleVersion".to_string(),
        plist::Value::String("1".to_string()),
    );
    dict.insert(
        "LSMinimumSystemVersion".to_string(),
        plist::Value::String(deployment_target.to_string()),
    );
    dict
}

/// Build the `Info.plist` dictionary the Xcode build settings used to produce
/// (`GENERATE_INFOPLIST_FILE` plus the `INFOPLIST_KEY_*` entries the generated
/// project set), for one platform.
#[must_use]
pub fn apple_info_plist(
    app: &PlistApp<'_>,
    project: &Project,
    platform: TargetPlatform,
    deployment_target: &str,
    product_name: &str,
    bundle_id: &AppleBundleIdentifier,
) -> plist::Dictionary {
    let mut dict = common_info_plist_entries(app, deployment_target, product_name, bundle_id);
    dict.insert(
        "CFBundleDevelopmentRegion".to_string(),
        plist::Value::String("en".to_string()),
    );
    if platform == TargetPlatform::MacOS {
        apply_macos_plist_entries(&mut dict, app, project);
    } else {
        apply_mobile_plist_entries(&mut dict, app, project, platform, deployment_target);
    }
    if let Some(ats) = project.manifest().network().apple_ats_dictionary() {
        dict.insert(
            "NSAppTransportSecurity".to_string(),
            plist::Value::Dictionary(ats),
        );
    }
    dict
}

/// The plist entries an enabled manifest permission produces for `platform`.
fn permission_plist_entries(
    project: &Project,
    macos: bool,
) -> impl Iterator<Item = (String, String)> + '_ {
    project
        .manifest()
        .permissions()
        .iter()
        .filter(|(_, entry)| entry.is_enabled())
        .flat_map(move |(key, entry)| {
            let description = entry.description().to_string();
            let keys: Vec<String> = if macos {
                key.macos_usage_description_keys()
                    .iter()
                    .map(ToString::to_string)
                    .collect()
            } else {
                key.ios_plist_key()
                    .and_then(|plist_key| plist_key.strip_prefix("INFOPLIST_KEY_"))
                    .map_or_else(Vec::new, |key| vec![key.to_string()])
            };
            keys.into_iter()
                .map(move |plist_key| (plist_key, description.clone()))
        })
}

/// The macOS-only entries: principal class, menu-bar-agent flag, usage
/// descriptions.
fn apply_macos_plist_entries(dict: &mut plist::Dictionary, app: &PlistApp<'_>, project: &Project) {
    dict.insert(
        "NSPrincipalClass".to_string(),
        plist::Value::String("NSApplication".to_string()),
    );
    dict.insert(
        "LSUIElement".to_string(),
        plist::Value::Boolean(app.accessory),
    );
    for (key, description) in permission_plist_entries(project, true) {
        dict.insert(key, plist::Value::String(description));
    }
}

/// The `UIApplicationSceneManifest` naming `cocoa_ui`'s `SceneDelegate` as
/// the delegate of the default window scene, exactly as the generated Xcode
/// project declared it. `multiple_scenes` is the manifest's
/// `UIApplicationSupportsMultipleScenes`.
fn scene_manifest(multiple_scenes: bool) -> plist::Dictionary {
    let mut scene_configuration = plist::Dictionary::new();
    scene_configuration.insert(
        "UISceneConfigurationName".to_string(),
        plist::Value::String("Default".to_string()),
    );
    scene_configuration.insert(
        "UISceneDelegateClassName".to_string(),
        plist::Value::String(COCOA_UI_SCENE_DELEGATE.to_string()),
    );
    let mut scene_configurations = plist::Dictionary::new();
    scene_configurations.insert(
        "UIWindowSceneSessionRoleApplication".to_string(),
        plist::Value::Array(vec![plist::Value::Dictionary(scene_configuration)]),
    );
    let mut scene_manifest = plist::Dictionary::new();
    scene_manifest.insert(
        "UIApplicationSupportsMultipleScenes".to_string(),
        plist::Value::Boolean(multiple_scenes),
    );
    scene_manifest.insert(
        "UISceneConfigurations".to_string(),
        plist::Value::Dictionary(scene_configurations),
    );
    scene_manifest
}

/// The entries every non-macOS Apple bundle declares.
fn apply_mobile_plist_entries(
    dict: &mut plist::Dictionary,
    app: &PlistApp<'_>,
    project: &Project,
    platform: TargetPlatform,
    deployment_target: &str,
) {
    let mut insert = |key: &str, value: plist::Value| {
        dict.insert(key.to_string(), value);
    };
    // iOS caps `CADisplayLink` and `CAMetalLayer` presentation at 60 Hz on
    // ProMotion iPhones unless the app declares this key; WaterUI owns frame
    // pacing per view, so generated apps opt out of the cap. iPad ProMotion
    // and the other mobile platforms are not capped this way.
    if matches!(platform, TargetPlatform::IOS | TargetPlatform::IOSSimulator) {
        insert(
            "CADisableMinimumFrameDurationOnPhone",
            plist::Value::Boolean(true),
        );
    }
    // `MinimumOSVersion` is the floor `installd` enforces; it must not exceed
    // the simulator runtime the bundle installs onto.
    insert(
        "MinimumOSVersion",
        plist::Value::String(deployment_target.to_string()),
    );
    insert(
        "UIDeviceFamily",
        plist::Value::Array(vec![
            plist::Value::Integer(1u64.into()),
            plist::Value::Integer(2u64.into()),
            plist::Value::Integer(4u64.into()),
            plist::Value::Integer(7u64.into()),
        ]),
    );
    insert(
        "UIApplicationSupportsIndirectInputEvents",
        plist::Value::Boolean(true),
    );
    insert(
        "UIBackgroundModes",
        plist::Value::Array(vec![plist::Value::String("audio".to_string())]),
    );
    insert(
        "UIStatusBarStyle",
        plist::Value::String("UIStatusBarStyleDefault".to_string()),
    );
    insert(
        "UISupportedInterfaceOrientations",
        plist::Value::Array(vec![
            plist::Value::String("UIInterfaceOrientationPortrait".to_string()),
            plist::Value::String("UIInterfaceOrientationLandscapeLeft".to_string()),
            plist::Value::String("UIInterfaceOrientationLandscapeRight".to_string()),
        ]),
    );
    insert(
        "UISupportedInterfaceOrientations~ipad",
        plist::Value::Array(vec![
            plist::Value::String("UIInterfaceOrientationPortrait".to_string()),
            plist::Value::String("UIInterfaceOrientationPortraitUpsideDown".to_string()),
            plist::Value::String("UIInterfaceOrientationLandscapeLeft".to_string()),
            plist::Value::String("UIInterfaceOrientationLandscapeRight".to_string()),
        ]),
    );

    // `cocoa_ui`'s `SceneDelegate` hosts every mobile bundle: UIKit launches
    // it only through the scene manifest.
    insert(
        "UIApplicationSceneManifest",
        plist::Value::Dictionary(scene_manifest(app.multiple_scenes)),
    );

    let mut launch_screen = plist::Dictionary::new();
    if app.launch.has_background {
        launch_screen.insert(
            "UIColorName".to_string(),
            plist::Value::String("LaunchBackground".to_string()),
        );
    }
    if app.launch.has_image {
        launch_screen.insert(
            "UIImageName".to_string(),
            plist::Value::String("LaunchImage".to_string()),
        );
        launch_screen.insert(
            "UIImageRespectsSafeAreaInsets".to_string(),
            plist::Value::Boolean(true),
        );
    }
    insert("UILaunchScreen", plist::Value::Dictionary(launch_screen));

    for (key, description) in permission_plist_entries(project, false) {
        dict.insert(key, plist::Value::String(description));
    }
}

/// The SDK an Apple artifact is built and signed for: which SDK plus the
/// deployment target the produced binary may run on.
#[derive(Debug)]
pub struct AppleSdkSpec<'a> {
    /// SDK name (`iphoneos`, `iphonesimulator`, `macosx`, `xros`).
    sdk_name: &'a str,
    /// Minimum OS version the binary supports.
    deployment_target: &'a str,
}

impl<'a> AppleSdkSpec<'a> {
    /// The SDK `sdk_name` plus the `deployment_target` the produced binary
    /// may run on.
    #[must_use]
    pub const fn new(sdk_name: &'a str, deployment_target: &'a str) -> Self {
        Self {
            sdk_name,
            deployment_target,
        }
    }

    /// SDK name (`iphoneos`, `iphonesimulator`, `macosx`, `xros`).
    #[must_use]
    pub const fn sdk_name(&self) -> &'a str {
        self.sdk_name
    }

    /// Minimum OS version the binary supports.
    #[must_use]
    pub const fn deployment_target(&self) -> &'a str {
        self.deployment_target
    }
}

/// Assemble the `.app` directory for `sdk`: executable, copied resources,
/// the `actool`-compiled asset catalog, `Info.plist`, `PkgInfo`.
///
/// `staging_dir` is what `copy_assets_and_fonts` populated (`waterui_assets/`,
/// `WaterUIAssets.xcassets/`, `fonts/`).
///
/// # Errors
/// Returns an error when the executable is missing, a copy fails, or `actool`
/// fails to compile the asset catalog.
pub async fn assemble_app_bundle(
    host: &crate::toolchain::Host,
    layout: &AppleAppLayout,
    executable: &Path,
    product_name: &str,
    staging_dir: &Path,
    info_plist: &plist::Dictionary,
    sdk: &AppleSdkSpec<'_>,
) -> eyre::Result<()> {
    if !executable.is_file() {
        bail!(
            "Application executable not found at {}. Build must succeed before packaging.",
            executable.display()
        );
    }
    if layout.app_path.exists() {
        fs::remove_dir_all(&layout.app_path).await?;
    }
    fs::create_dir_all(&layout.executable_dir).await?;
    fs::create_dir_all(&layout.resources_dir).await?;

    let executable_dest = layout.executable_file(product_name);
    copy_file(executable, &executable_dest).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&executable_dest).await?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&executable_dest, perms).await?;
    }

    // `waterui_assets` and `fonts` are ordinary bundle resources.
    for name in ["waterui_assets", "fonts"] {
        let source = staging_dir.join(name);
        if source.is_dir() {
            copy_dir_contents(&source, &layout.resources_dir.join(name)).await?;
        }
    }

    let mut plist = info_plist.clone();
    compile_asset_catalog(
        host,
        layout,
        &staging_dir.join("WaterUIAssets.xcassets"),
        sdk,
        &mut plist,
    )
    .await?;

    let mut plist_file = Vec::new();
    plist::Value::Dictionary(plist)
        .to_writer_xml(&mut plist_file)
        .wrap_err("failed to serialize Info.plist")?;
    fs::write(&layout.info_plist_path, plist_file).await?;

    if sdk.sdk_name == "macosx" {
        fs::write(
            layout.app_path.join("Contents").join("PkgInfo"),
            b"APPL????",
        )
        .await?;
    }

    Ok(())
}

/// Compile the staged asset catalog into the bundle's resources directory
/// with `actool`, then merge the `--output-partial-info-plist` keys
/// (`CFBundleIconFile`, `CFBundleIconName`, …) into `info_plist`.
#[cfg(target_os = "macos")]
async fn compile_asset_catalog(
    host: &crate::toolchain::Host,
    layout: &AppleAppLayout,
    xcassets: &Path,
    sdk: &AppleSdkSpec<'_>,
    info_plist: &mut plist::Dictionary,
) -> eyre::Result<()> {
    if !xcassets.is_dir() {
        return Ok(());
    }
    let partial_plist = layout.resources_dir.join(".waterui-actool-partial.plist");
    host.run(
        "xcrun",
        [
            "actool".into(),
            "--compile".into(),
            layout.resources_dir.as_os_str().to_os_string(),
            "--platform".into(),
            sdk.sdk_name.into(),
            "--minimum-deployment-target".into(),
            sdk.deployment_target.into(),
            "--app-icon".into(),
            "AppIcon".into(),
            "--accent-color".into(),
            "AccentColor".into(),
            "--output-partial-info-plist".into(),
            partial_plist.as_os_str().to_os_string(),
            xcassets.as_os_str().to_os_string(),
        ],
    )
    .await
    .wrap_err("actool failed to compile the asset catalog")?;

    if partial_plist.is_file() {
        let partial = plist::Value::from_file(&partial_plist)
            .wrap_err("failed to read actool's partial Info.plist")?;
        if let plist::Value::Dictionary(entries) = partial {
            for (key, value) in entries {
                info_plist.insert(key, value);
            }
        }
        fs::remove_file(&partial_plist).await?;
    }
    Ok(())
}

/// Non-macOS hosts cannot run `actool`; Apple packaging only ever ran on
/// macOS (it drove `xcodebuild` before), so the check is a plain error.
#[cfg(not(target_os = "macos"))]
#[expect(
    clippy::unused_async,
    reason = "keeps the signature of the macOS implementation, which awaits"
)]
async fn compile_asset_catalog(
    _host: &crate::toolchain::Host,
    _layout: &AppleAppLayout,
    _xcassets: &Path,
    _sdk: &AppleSdkSpec<'_>,
    _info_plist: &mut plist::Dictionary,
) -> eyre::Result<()> {
    bail!("Apple packaging requires macOS (actool is part of the Xcode toolchain)")
}

pub(crate) async fn copy_dir_contents(from: &Path, to: &Path) -> eyre::Result<()> {
    let source = from.to_path_buf();
    let destination = to.to_path_buf();
    smol::unblock(move || {
        let mut options = fs_extra::dir::CopyOptions::new();
        options.copy_inside = true;
        options.overwrite = true;
        fs_extra::dir::copy(&source, &destination, &options)
            .map(|_| ())
            .map_err(|error| {
                eyre::eyre!(
                    "Failed to copy resources from {} to {}: {error}",
                    source.display(),
                    destination.display()
                )
            })
    })
    .await
}

/// Writes the merged signing entitlements plist when non-empty and returns its path.
#[cfg(target_os = "macos")]
async fn write_signing_entitlements_file(
    files: &SigningFiles<'_>,
    declarations: &AppleDeclarations,
    platform: TargetPlatform,
    environment: SigningEnvironment,
) -> eyre::Result<Option<PathBuf>> {
    let entitlements = signing_entitlements(
        files.project_entitlements,
        declarations,
        platform,
        environment,
    )
    .await?;
    if entitlements.is_empty() {
        return Ok(None);
    }
    let path = files
        .scratch_root
        .join("DerivedData/Signing")
        .join(format!("{}.entitlements", files.name));
    write_entitlements(&path, entitlements).await?;
    Ok(Some(path))
}

/// Sign a macOS bundle (application or extension) for development or
/// distribution.
///
/// For development builds whose `entitlements` carry any restricted macOS
/// entitlement, resolves the development team (from `[signing.apple].team_id`
/// or host defaults) and the host Mac's Provisioning UDID, selects or
/// provisions a `.provisionprofile`, embeds it at
/// `Contents/embedded.provisionprofile`, concretizes the entitlements, and
/// signs inside out with the profile's paired identity.
///
/// For development builds without restricted entitlements, signs via
/// [`crate::macos_bundle::sign_macos_app`] (honoring `[signing.apple].team_id`
/// when configured, preferring a usable development identity when
/// `requires_stable_identity` is set, or ad hoc otherwise).
///
/// For distribution builds, signs and notarizes via
/// [`crate::macos_bundle::DistributionSigning::from_manifest`] (resolving
/// `team_id` from `[signing.macos]` with inheritance from `[signing.apple]`).
///
/// # Errors
/// Returns an error when team/identity resolution, provisioning, signing, or
/// notarization fails.
#[cfg(target_os = "macos")]
#[expect(
    clippy::too_many_arguments,
    reason = "each argument is a distinct signing input shared by macOS apps and extensions"
)]
pub(crate) async fn sign_macos_bundle(
    project: &Project,
    layout: &AppleAppLayout,
    bundle_id: &AppleBundleIdentifier,
    options: &PackageOptions,
    entitlements: plist::Dictionary,
    requires_stable_identity: bool,
    scratch_root: &Path,
    entitlements_name: &str,
    deployment_target: &str,
) -> eyre::Result<()> {
    use crate::macos_bundle::{DistributionSigning, MacOsSigning, sign_macos_app};
    use crate::platform::PackageAudience;

    let host = project.host();
    match options.audience() {
        PackageAudience::Development => {
            if provisioning::requires_macos_provisioning_profile(&entitlements) {
                if options.device_signing() == DeviceSigning::Unsigned {
                    return Ok(());
                }
                let team = crate::apple::toolchain::resolve_development_team_id(
                    host,
                    project.manifest().signing().apple_team_id(),
                )
                .await?;
                let device_udid = match options.device_udid() {
                    Some(udid) => udid.to_owned(),
                    None => provisioning::macos_provisioning_udid(host).await?,
                };
                let request = provisioning::SigningRequest::new(
                    &team,
                    bundle_id.as_str(),
                    Some(&device_udid),
                    &entitlements,
                    TargetPlatform::MacOS,
                );
                return sign_development_bundle(
                    host,
                    layout,
                    &request,
                    &scratch_root.join("DerivedData/Provisioning"),
                    deployment_target,
                )
                .await;
            }
            let entitlements_path = if entitlements.is_empty() {
                None
            } else {
                let path = scratch_root
                    .join("DerivedData/Signing")
                    .join(format!("{entitlements_name}.entitlements"));
                write_entitlements(&path, entitlements).await?;
                Some(path)
            };
            let signing = MacOsSigning::Development {
                team_id: project
                    .manifest()
                    .signing()
                    .apple_team_id()
                    .map(str::to_owned),
                requires_stable_identity: requires_stable_identity || entitlements_path.is_some(),
                entitlements: entitlements_path,
            };
            sign_macos_app(host, &layout.app_path, bundle_id, &signing).await
        }
        PackageAudience::Distribution => {
            let entitlements_path = if entitlements.is_empty() {
                None
            } else {
                let path = scratch_root
                    .join("DerivedData/Signing")
                    .join(format!("{entitlements_name}.entitlements"));
                write_entitlements(&path, entitlements).await?;
                Some(path)
            };
            let signing = MacOsSigning::Distribution(DistributionSigning::from_manifest(
                project.manifest().signing(),
                entitlements_path,
            )?);
            sign_macos_app(host, &layout.app_path, bundle_id, &signing).await
        }
    }
}

/// Sign the assembled Apple app bundle for `platform`.
///
/// Simulators and unrestricted macOS development builds sign ad hoc (or with
/// the configured/installed development identity on macOS); physical devices
/// and macOS bundles carrying restricted entitlements provision and sign with
/// their development profile; unsigned device packages skip signing.
///
/// A signature that carries entitlements — a device build, a macOS build —
/// claims the project's `.entitlements` file merged with the entitlements the
/// dependency graph `declarations` carry, their environment entitlements set
/// from the signing kind.
///
/// # Errors
/// Returns an error when signing fails, when a declared entitlement
/// conflicts with the project's, or when a provisioned build's identity or
/// provisioning profile cannot be resolved — including a profile that does
/// not grant a declared entitlement.
pub async fn sign_apple_app(
    layout: &AppleAppLayout,
    platform: TargetPlatform,
    options: &PackageOptions,
    files: &SigningFiles<'_>,
    project: &Project,
    deployment_target: &str,
    declarations: &AppleDeclarations,
) -> eyre::Result<()> {
    let bundle_id = project
        .bundle_identifier()
        .apple_bundle_identifier()
        .map_err(|error| eyre::eyre!("{error}"))?;
    if platform == TargetPlatform::MacOS {
        #[cfg(target_os = "macos")]
        {
            use crate::platform::PackageAudience;

            let requires_stable_identity =
                project.manifest().permissions().iter().any(|(key, entry)| {
                    entry.is_enabled() && !key.macos_usage_description_keys().is_empty()
                });
            let environment = match options.audience() {
                PackageAudience::Development => SigningEnvironment::Development,
                PackageAudience::Distribution => SigningEnvironment::Production,
            };
            let entitlements = signing_entitlements(
                files.project_entitlements,
                declarations,
                platform,
                environment,
            )
            .await?;
            return sign_macos_bundle(
                project,
                layout,
                &bundle_id,
                options,
                entitlements,
                requires_stable_identity,
                files.scratch_root,
                files.name,
                deployment_target,
            )
            .await;
        }
        #[cfg(not(target_os = "macos"))]
        {
            bail!("Apple packaging requires macOS (codesign is part of the Xcode toolchain)");
        }
    }

    if platform.is_simulator() {
        #[cfg(target_os = "macos")]
        let entitlements = write_signing_entitlements_file(
            files,
            declarations,
            platform,
            SigningEnvironment::Development,
        )
        .await?;
        #[cfg(not(target_os = "macos"))]
        let entitlements: Option<PathBuf> = None;
        codesign_bundle(
            project.host(),
            &layout.app_path,
            &layout.frameworks_dir,
            "-",
            entitlements.as_deref(),
            None,
        )
        .await?;
        return Ok(());
    }

    // A physical Apple OS refuses unsigned code; only an explicitly unsigned
    // package leaves the bundle unsigned (it is signed before install).
    if options.device_signing() == DeviceSigning::Unsigned {
        return Ok(());
    }

    // Device signing selects development provisioning profiles only, so the
    // signature claims the development environments.
    let entitlements = signing_entitlements(
        files.project_entitlements,
        declarations,
        platform,
        SigningEnvironment::Development,
    )
    .await?;
    sign_device_app(
        project.host(),
        layout,
        &DeviceSigningSpec {
            bundle_id: &bundle_id,
            configured_team: project.manifest().signing().apple_team_id(),
            options,
            platform,
            project_entitlements: entitlements,
        },
        files.scratch_root,
        deployment_target,
    )
    .await
}

/// The files a signature reads and writes beside the bundle it signs.
#[derive(Debug, Clone, Copy)]
pub struct SigningFiles<'a> {
    /// The project's own `.entitlements` file, when its backend generates
    /// one. Without it the signature claims only the graph's declarations;
    /// a file that does not exist claims nothing of its own either.
    pub project_entitlements: Option<&'a Path>,
    /// The directory the signature keeps its generated entitlements and
    /// provisioning state under (`DerivedData/Signing`,
    /// `DerivedData/Provisioning`).
    pub scratch_root: &'a Path,
    /// What the generated entitlements file is called.
    pub name: &'a str,
}

/// The Apple backend's generated `<scheme>.entitlements` file under
/// `backend_root`.
#[must_use]
pub fn apple_project_entitlements_path(scheme: &str, backend_root: &Path) -> PathBuf {
    backend_root
        .join(scheme)
        .join(format!("{scheme}.entitlements"))
}

/// The entitlements a signature of kind `environment` for `platform` claims:
/// the project's entitlements file — empty when it does not exist — merged
/// with the graph's `declarations`.
async fn signing_entitlements(
    project_entitlements: Option<&Path>,
    declarations: &AppleDeclarations,
    platform: TargetPlatform,
    environment: SigningEnvironment,
) -> eyre::Result<plist::Dictionary> {
    let mut entitlements = match project_entitlements {
        None => plist::Dictionary::new(),
        Some(project_entitlements) => read_project_entitlements(project_entitlements).await?,
    };
    declarations.merge_into_entitlements(&mut entitlements, platform, environment)?;
    Ok(entitlements)
}

/// The project's `.entitlements` file as a dictionary — empty when it does
/// not exist.
async fn read_project_entitlements(project_entitlements: &Path) -> eyre::Result<plist::Dictionary> {
    let entitlements = match fs::read(project_entitlements).await {
        Ok(bytes) => {
            match plist::Value::from_reader(std::io::Cursor::new(bytes)).wrap_err_with(|| {
                format!(
                    "Failed to read entitlements {}",
                    project_entitlements.display()
                )
            })? {
                plist::Value::Dictionary(dict) => dict,
                _ => bail!(
                    "entitlements {} is not a plist dictionary",
                    project_entitlements.display()
                ),
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => plist::Dictionary::new(),
        Err(error) => {
            return Err(error).wrap_err_with(|| {
                format!(
                    "Failed to read entitlements {}",
                    project_entitlements.display()
                )
            });
        }
    };
    Ok(entitlements)
}

/// Serializes `entitlements` as an XML plist at `path`.
#[cfg(target_os = "macos")]
pub(crate) async fn write_entitlements(
    path: &Path,
    entitlements: plist::Dictionary,
) -> eyre::Result<()> {
    let mut serialized = Vec::new();
    plist::Value::Dictionary(entitlements)
        .to_writer_xml(&mut serialized)
        .wrap_err("failed to serialize signing entitlements")?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    fs::write(path, serialized).await?;
    Ok(())
}

/// Run `codesign` over every member of `frameworks_dir`, then the bundle
/// itself, inside-out the way `xcodebuild` signs.
async fn codesign_bundle(
    host: &crate::toolchain::Host,
    app_path: &Path,
    frameworks_dir: &Path,
    identity: &str,
    entitlements: Option<&Path>,
    identifier: Option<&str>,
) -> eyre::Result<()> {
    use smol::stream::StreamExt as _;

    if frameworks_dir.is_dir() {
        let mut members = Vec::new();
        let mut entries = fs::read_dir(frameworks_dir).await?;
        while let Some(entry) = entries.next().await {
            let path = entry?.path();
            if path.is_file()
                || matches!(
                    path.extension().and_then(std::ffi::OsStr::to_str),
                    Some("app" | "framework")
                )
            {
                members.push(path);
            }
        }
        members.sort();
        for member in members {
            codesign_path(host, &member, identity, None, None).await?;
        }
    }
    codesign_path(host, app_path, identity, entitlements, identifier).await
}

pub(crate) async fn codesign_path(
    host: &crate::toolchain::Host,
    path: &Path,
    identity: &str,
    entitlements: Option<&Path>,
    identifier: Option<&str>,
) -> eyre::Result<()> {
    let mut arguments = vec![
        std::ffi::OsString::from("--force"),
        std::ffi::OsString::from("--sign"),
        std::ffi::OsString::from(identity),
        std::ffi::OsString::from("--timestamp=none"),
    ];
    if let Some(entitlements) = entitlements {
        arguments.push(std::ffi::OsString::from("--entitlements"));
        arguments.push(entitlements.as_os_str().to_owned());
    }
    if let Some(identifier) = identifier {
        arguments.push(std::ffi::OsString::from("--identifier"));
        arguments.push(std::ffi::OsString::from(identifier));
    }
    arguments.push(path.as_os_str().to_owned());
    host.run("codesign", arguments).await?;
    Ok(())
}

/// The inputs a device signature is computed from. Its fields are read only
/// by the macOS implementation — the stub signature holds them for parity.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct DeviceSigningSpec<'a> {
    bundle_id: &'a AppleBundleIdentifier,
    configured_team: Option<&'a str>,
    options: &'a PackageOptions,
    platform: TargetPlatform,
    project_entitlements: plist::Dictionary,
}

/// Sign a device build with the resolved development identity.
///
/// The provisioning profile supplies the entitlements (application
/// identifier, team identifier, `get-task-allow`) the signature must claim;
/// the generated project's `.entitlements` file is merged over them. When no
/// installed profile validates for the request, `xcodebuild
/// -allowProvisioningUpdates` mints one first; selection is re-run and a
/// second failure reports every candidate's rejection.
///
/// The entitlement dictionary the signature claims is built from the
/// selected profile's grants — concretized per TN2415 so no wildcard value
/// reaches `codesign` — not copied from it verbatim.
#[cfg(target_os = "macos")]
async fn sign_device_app(
    host: &crate::toolchain::Host,
    layout: &AppleAppLayout,
    spec: &DeviceSigningSpec<'_>,
    backend_root: &Path,
    deployment_target: &str,
) -> eyre::Result<()> {
    let team =
        crate::apple::toolchain::resolve_development_team_id(host, spec.configured_team).await?;

    let request = provisioning::SigningRequest::new(
        &team,
        spec.bundle_id.as_str(),
        spec.options.device_udid(),
        &spec.project_entitlements,
        spec.platform,
    );
    sign_development_bundle(
        host,
        layout,
        &request,
        &backend_root.join("DerivedData/Provisioning"),
        deployment_target,
    )
    .await
}

/// The shared development-signature sequence for a device build: select an
/// installed development profile, provision one through `xcodebuild` when
/// none matches, then embed it and `codesign`.
///
/// # Errors
/// Returns an error when no profile can be selected or provisioned, or
/// `codesign` fails.
#[cfg(target_os = "macos")]
pub(crate) async fn sign_development_bundle(
    host: &crate::toolchain::Host,
    layout: &AppleAppLayout,
    request: &provisioning::SigningRequest<'_>,
    provisioning_staging: &Path,
    deployment_target: &str,
) -> eyre::Result<()> {
    let selection = match provisioning::select_development_profile(host, request).await {
        Ok(selection) => selection,
        Err(provisioning::SelectError::NoMatch(first)) => {
            info!("{first}; asking xcodebuild to provision one");
            provisioning::provision_via_xcodebuild(
                host,
                request,
                provisioning_staging,
                deployment_target,
            )
            .await?;
            match provisioning::select_development_profile(host, request).await {
                Ok(selection) => selection,
                Err(provisioning::SelectError::NoMatch(still)) => {
                    bail!(
                        "xcodebuild installed a profile but no installed profile qualifies: {still}"
                    )
                }
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    apply_development_signature(host, layout, request, &selection).await
}

/// Embed `selection`'s profile in the bundle and `codesign` it: copy the
/// profile to `Contents/embedded.provisionprofile` on macOS or
/// `embedded.mobileprovision` on mobile platforms, write the
/// TN2415-concretized entitlements to a scratch `.xcent` file, then sign
/// inside out with the profile's paired identity.
///
/// # Errors
/// Returns an error when the profile cannot be embedded or `codesign`
/// fails.
#[cfg(target_os = "macos")]
pub(crate) async fn apply_development_signature(
    host: &crate::toolchain::Host,
    layout: &AppleAppLayout,
    request: &provisioning::SigningRequest<'_>,
    selection: &provisioning::ProfileSelection,
) -> eyre::Result<()> {
    let is_macos = request.platform() == TargetPlatform::MacOS;
    let embedded_profile = if is_macos {
        let contents = layout.app_path.join("Contents");
        fs::create_dir_all(&contents).await?;
        contents.join("embedded.provisionprofile")
    } else {
        layout.app_path.join("embedded.mobileprovision")
    };
    copy_file(selection.path(), &embedded_profile).await?;

    let entitlements =
        provisioning::signing_entitlements(selection.data(), request, selection.app_id_prefix())?;
    let app_name = layout
        .app_path
        .file_stem()
        .map_or_default(|name| name.to_string_lossy().into_owned());
    let scratch = tempfile::tempdir_in(host.temp_dir())
        .wrap_err("a scratch directory for signing entitlements must be writable")?;
    let merged = scratch.path().join(format!("{app_name}.xcent"));
    write_entitlements(&merged, entitlements).await?;

    if is_macos {
        crate::macos_bundle::codesign_macos_bundle_with_identity(
            host,
            &layout.app_path,
            request.bundle_id(),
            selection.identity(),
            Some(&merged),
        )
        .await?;
    } else {
        codesign_bundle(
            host,
            &layout.app_path,
            &layout.frameworks_dir,
            selection.identity(),
            Some(&merged),
            Some(request.bundle_id()),
        )
        .await?;
    }
    drop(scratch);
    info!(
        "Signed {} with {}/{}",
        layout.app_path.display(),
        request.team(),
        selection.identity()
    );
    Ok(())
}

/// A physical device cannot be provisioned from a non-macOS host.
#[cfg(not(target_os = "macos"))]
#[expect(
    clippy::unused_async,
    reason = "keeps the signature of the macOS implementation, which awaits"
)]
async fn sign_device_app(
    _host: &crate::toolchain::Host,
    _layout: &AppleAppLayout,
    _spec: &DeviceSigningSpec<'_>,
    _backend_root: &Path,
    _deployment_target: &str,
) -> eyre::Result<()> {
    bail!("Apple device signing requires macOS (codesign and the provisioning profiles live there)")
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    const MACH_O_64: [u8; 4] = [0xcf, 0xfa, 0xed, 0xfe];

    #[test]
    fn apply_development_signature_embeds_macos_profile_and_signs_inside_out() {
        smol::block_on(async {
            let machine = crate::toolchain::testing::TestMachine::new();
            machine.install("codesign");
            let log = machine.root().join("codesign.log");
            let host = machine.host([
                ("WATERUI_FAKE_LOG", log.as_os_str()),
                ("TMPDIR", machine.root().as_os_str()),
            ]);

            let app = machine.root().join("Demo.app");
            let layout = AppleAppLayout::for_app(&app, "macosx");
            std::fs::create_dir_all(layout.frameworks_dir()).expect("frameworks dir");
            std::fs::write(layout.frameworks_dir().join("libfoo.dylib"), MACH_O_64)
                .expect("write dylib");
            // An already-provisioned nested `.appex` must not be re-signed by the outer app.
            let nested_appex = app.join("Contents/PlugIns/DemoWidgets.appex");
            std::fs::create_dir_all(nested_appex.join("Contents")).expect("appex dir");
            std::fs::write(
                nested_appex.join("Contents/embedded.provisionprofile"),
                b"widget-profile",
            )
            .expect("write widget profile");

            let profile_src = machine.root().join("mac.provisionprofile");
            std::fs::write(&profile_src, b"macos-profile-bytes").expect("write source profile");

            let mut grants = plist::Dictionary::new();
            grants.insert(
                "com.apple.application-identifier".to_owned(),
                plist::Value::String("TEAMID1234.*".to_owned()),
            );
            grants.insert(
                "com.apple.security.get-task-allow".to_owned(),
                plist::Value::Boolean(true),
            );
            let mut profile_data = plist::Dictionary::new();
            profile_data.insert("Entitlements".to_owned(), plist::Value::Dictionary(grants));

            let requested = plist::Dictionary::new();
            let request = provisioning::SigningRequest::new(
                "TEAMID1234",
                "dev.waterui.demo",
                Some("00006021-000A315E2EEBC01E"),
                &requested,
                TargetPlatform::MacOS,
            );
            let selection = provisioning::ProfileSelection::new(
                profile_src,
                profile_data,
                "AABBCCDDEEFF00112233445566778899AABBCCDD".to_owned(),
                "TEAMID1234".to_owned(),
            );

            apply_development_signature(&host, &layout, &request, &selection)
                .await
                .expect("macOS development signature succeeds");

            assert_eq!(
                std::fs::read(app.join("Contents/embedded.provisionprofile"))
                    .expect("macOS profile embedded under Contents/"),
                b"macos-profile-bytes"
            );
            assert!(
                !app.join("embedded.mobileprovision").exists(),
                "macOS bundles must not embed embedded.mobileprovision at the root"
            );

            let commands = std::fs::read_to_string(&log).expect("codesign log");
            let lines: Vec<&str> = commands.lines().collect();
            assert_eq!(lines.len(), 2, "expected dylib + outer app only: {lines:?}");
            assert!(lines[0].contains("libfoo.dylib"), "{}", lines[0]);
            assert!(
                lines[0].contains("--sign AABBCCDDEEFF00112233445566778899AABBCCDD"),
                "{}",
                lines[0]
            );
            assert!(lines[1].contains("--entitlements"), "{}", lines[1]);
            assert!(
                lines[1].contains("--identifier dev.waterui.demo"),
                "{}",
                lines[1]
            );
            assert!(
                !commands.contains("DemoWidgets.appex"),
                "already-provisioned nested appex must not be re-signed: {commands}"
            );
        });
    }

    #[test]
    fn apply_development_signature_embeds_ios_mobileprovision_at_bundle_root() {
        smol::block_on(async {
            let machine = crate::toolchain::testing::TestMachine::new();
            machine.install("codesign");
            let log = machine.root().join("codesign.log");
            let host = machine.host([
                ("WATERUI_FAKE_LOG", log.as_os_str()),
                ("TMPDIR", machine.root().as_os_str()),
            ]);

            let app = machine.root().join("Demo.app");
            let layout = AppleAppLayout::for_app(&app, "iphoneos");
            std::fs::create_dir_all(layout.frameworks_dir()).expect("frameworks dir");
            std::fs::write(layout.frameworks_dir().join("libfoo.dylib"), MACH_O_64)
                .expect("write dylib");

            let profile_src = machine.root().join("ios.mobileprovision");
            std::fs::write(&profile_src, b"ios-profile-bytes").expect("write source profile");

            let mut grants = plist::Dictionary::new();
            grants.insert(
                "application-identifier".to_owned(),
                plist::Value::String("TEAMID1234.*".to_owned()),
            );
            grants.insert("get-task-allow".to_owned(), plist::Value::Boolean(true));
            let mut profile_data = plist::Dictionary::new();
            profile_data.insert("Entitlements".to_owned(), plist::Value::Dictionary(grants));

            let requested = plist::Dictionary::new();
            let request = provisioning::SigningRequest::new(
                "TEAMID1234",
                "dev.waterui.demo",
                Some("00008140-0000ABCD00112233"),
                &requested,
                TargetPlatform::IOS,
            );
            let selection = provisioning::ProfileSelection::new(
                profile_src,
                profile_data,
                "AABBCCDDEEFF00112233445566778899AABBCCDD".to_owned(),
                "TEAMID1234".to_owned(),
            );

            apply_development_signature(&host, &layout, &request, &selection)
                .await
                .expect("iOS development signature succeeds");

            assert_eq!(
                std::fs::read(app.join("embedded.mobileprovision"))
                    .expect("iOS profile embedded at bundle root"),
                b"ios-profile-bytes"
            );
            assert!(
                !app.join("Contents/embedded.provisionprofile").exists(),
                "iOS bundles must not create Contents/embedded.provisionprofile"
            );

            let commands = std::fs::read_to_string(&log).expect("codesign log");
            let lines: Vec<&str> = commands.lines().collect();
            assert_eq!(lines.len(), 2, "expected dylib + outer app: {lines:?}");
            assert!(lines[0].contains("libfoo.dylib"), "{}", lines[0]);
            assert!(lines[1].contains("--entitlements"), "{}", lines[1]);
            assert!(
                lines[1].contains("--identifier dev.waterui.demo"),
                "{}",
                lines[1]
            );
        });
    }
}
