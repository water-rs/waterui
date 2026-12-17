//! Inspection of prebuilt packaged application artifacts for `water run --artifact`.

use std::{
    fs,
    io::Read as _,
    path::{Path, PathBuf},
};

use eyre::{Context as _, Result, bail};
use semver::Version;

use crate::{device::Artifact, platform::TargetPlatform, utils::parse_semver_version};

/// Whether an iOS `.app` bundle explicitly targets the iOS Simulator or a
/// physical iOS device, when its `Info.plist` records that metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "Apple iOS targets are strictly simulator or physical device"
)]
pub enum IosArtifactTarget {
    /// Built for `iphonesimulator` / `iPhoneSimulator`.
    Simulator,
    /// Built for `iphoneos` / `iPhoneOS`.
    Device,
}

/// Metadata extracted from a packaged application artifact so `water run` can
/// install, launch, and monitor it without a source checkout or build step.
#[derive(Debug)]
pub struct PackagedArtifact {
    artifact: Artifact,
    platform: TargetPlatform,
    app_name: Option<String>,
    executable_name: Option<String>,
    ios_min_os: Option<Version>,
    ios_target: Option<IosArtifactTarget>,
}

impl PackagedArtifact {
    /// Inspect a packaged application artifact at `path`.
    ///
    /// When `requested_platform` is `Some`, validates that the artifact is
    /// compatible with that platform; when `None`, infers the target platform
    /// from the artifact's structure and the current host OS.
    ///
    /// # Errors
    /// Returns an error if `path` does not exist, has an unsupported package
    /// format, lacks required bundle/manifest metadata, or does not match
    /// `requested_platform`.
    pub fn inspect(path: &Path, requested_platform: Option<TargetPlatform>) -> Result<Self> {
        let metadata = fs::symlink_metadata(path).wrap_err_with(|| {
            format!(
                "Packaged artifact does not exist or cannot be read: {}",
                path.display()
            )
        })?;
        let canonical_path = dunce::canonicalize(path)
            .wrap_err_with(|| format!("Failed to resolve artifact path {}", path.display()))?;

        if requested_platform == Some(TargetPlatform::Web) {
            bail!("`--artifact` is not supported with `--platform web`");
        }

        let extension = canonical_path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase);

        if metadata.is_dir() {
            return inspect_directory_artifact(
                &canonical_path,
                extension.as_deref(),
                requested_platform,
            );
        }

        match extension.as_deref() {
            Some("apk") => inspect_android_apk(canonical_path, requested_platform),
            Some("aab") => {
                bail!(
                    "Android App Bundle (`.aab`) artifacts cannot be installed directly via `adb`; pass an `.apk` instead: {}",
                    canonical_path.display()
                )
            }
            Some(archive @ ("deb" | "rpm" | "msix")) => {
                bail!(
                    "Package archive `.{archive}` cannot be launched directly via `water run --artifact`: {}",
                    canonical_path.display()
                )
            }
            _ => inspect_desktop_executable(canonical_path, requested_platform),
        }
    }

    /// The runnable [`Artifact`] holding the resolved bundle identifier and path.
    #[must_use]
    pub const fn artifact(&self) -> &Artifact {
        &self.artifact
    }

    /// Consume this inspected artifact and return its [`Artifact`].
    #[must_use]
    pub fn into_artifact(self) -> Artifact {
        self.artifact
    }

    /// The target platform this artifact runs on.
    #[must_use]
    pub const fn platform(&self) -> TargetPlatform {
        self.platform
    }

    /// Human-readable application name extracted from the artifact, if available.
    #[must_use]
    pub fn app_name(&self) -> Option<&str> {
        self.app_name.as_deref()
    }

    /// Executable binary name inside the artifact, if known.
    #[must_use]
    pub fn executable_name(&self) -> Option<&str> {
        self.executable_name.as_deref()
    }

    /// Minimum iOS version declared in an iOS bundle's `Info.plist`, if present.
    #[must_use]
    pub const fn ios_min_os(&self) -> Option<&Version> {
        self.ios_min_os.as_ref()
    }

    /// Whether an iOS bundle explicitly targets simulator or physical hardware.
    #[must_use]
    pub const fn ios_target(&self) -> Option<IosArtifactTarget> {
        self.ios_target
    }
}

/// Read `CFBundleExecutable` from an iOS (`<app>/Info.plist`) or macOS
/// (`<app>/Contents/Info.plist`) bundle if that `Info.plist` exists.
///
/// Returns `Ok(None)` when neither `Info.plist` exists (for example, synthetic
/// test paths).
///
/// # Errors
/// Returns an error if an existing `Info.plist` cannot be parsed or is not a
/// dictionary.
pub(crate) fn read_apple_bundle_executable(app_path: &Path) -> Result<Option<String>> {
    let macos_plist = app_path.join("Contents").join("Info.plist");
    let ios_plist = app_path.join("Info.plist");
    let plist_path = if macos_plist.is_file() {
        macos_plist
    } else if ios_plist.is_file() {
        ios_plist
    } else {
        return Ok(None);
    };

    let dict = parse_plist_dictionary(&plist_path)?;
    Ok(non_empty_plist_string(&dict, "CFBundleExecutable").map(ToOwned::to_owned))
}

fn inspect_directory_artifact(
    path: &Path,
    extension: Option<&str>,
    requested_platform: Option<TargetPlatform>,
) -> Result<PackagedArtifact> {
    if extension != Some("app") {
        bail!(
            "Unsupported artifact directory `{}`: expected a `.app` bundle",
            path.display()
        );
    }

    let macos_plist = path.join("Contents").join("Info.plist");
    let ios_plist = path.join("Info.plist");
    if macos_plist.is_file() {
        return inspect_macos_app_bundle(path, &macos_plist, requested_platform);
    }
    if ios_plist.is_file() {
        return inspect_ios_app_bundle(path, &ios_plist, requested_platform);
    }

    bail!(
        "Apple bundle `{}` is missing `Info.plist` (expected `{}` for iOS or `{}` for macOS)",
        path.display(),
        ios_plist.display(),
        macos_plist.display()
    );
}

fn inspect_macos_app_bundle(
    app_path: &Path,
    plist_path: &Path,
    requested_platform: Option<TargetPlatform>,
) -> Result<PackagedArtifact> {
    if let Some(requested) = requested_platform
        && requested != TargetPlatform::MacOS
    {
        bail!(
            "Artifact `{}` is a macOS `.app` bundle, which does not match `--platform` {}",
            app_path.display(),
            platform_label(requested)
        );
    }

    let dict = parse_plist_dictionary(plist_path)?;
    let bundle_id = required_plist_string(&dict, "CFBundleIdentifier", plist_path)?;
    let executable = required_plist_string(&dict, "CFBundleExecutable", plist_path)?;
    let executable_path = app_path.join("Contents").join("MacOS").join(&executable);
    if !executable_path.is_file() {
        bail!(
            "macOS bundle `{}` is missing executable `{}` declared by `CFBundleExecutable`",
            app_path.display(),
            executable_path.display()
        );
    }

    let app_name = apple_display_name(&dict, &executable);
    Ok(PackagedArtifact {
        artifact: Artifact::new(bundle_id, app_path.to_path_buf()),
        platform: TargetPlatform::MacOS,
        app_name: Some(app_name),
        executable_name: Some(executable),
        ios_min_os: None,
        ios_target: None,
    })
}

fn inspect_ios_app_bundle(
    app_path: &Path,
    plist_path: &Path,
    requested_platform: Option<TargetPlatform>,
) -> Result<PackagedArtifact> {
    if let Some(requested) = requested_platform
        && !matches!(
            requested,
            TargetPlatform::IOS | TargetPlatform::IOSSimulator
        )
    {
        bail!(
            "Artifact `{}` is an iOS `.app` bundle, which does not match `--platform` {}",
            app_path.display(),
            platform_label(requested)
        );
    }

    let dict = parse_plist_dictionary(plist_path)?;
    let bundle_id = required_plist_string(&dict, "CFBundleIdentifier", plist_path)?;
    let executable = required_plist_string(&dict, "CFBundleExecutable", plist_path)?;
    let ios_min_os = match non_empty_plist_string(&dict, "MinimumOSVersion") {
        Some(raw) => Some(parse_semver_version(raw).wrap_err_with(|| {
            format!(
                "Invalid `MinimumOSVersion` `{raw}` in `{}`",
                plist_path.display()
            )
        })?),
        None => None,
    };
    let ios_target = detect_ios_target(&dict);
    let app_name = apple_display_name(&dict, &executable);

    Ok(PackagedArtifact {
        artifact: Artifact::new(bundle_id, app_path.to_path_buf()),
        platform: TargetPlatform::IOS,
        app_name: Some(app_name),
        executable_name: Some(executable),
        ios_min_os,
        ios_target,
    })
}

fn inspect_android_apk(
    apk_path: PathBuf,
    requested_platform: Option<TargetPlatform>,
) -> Result<PackagedArtifact> {
    if let Some(requested) = requested_platform
        && requested != TargetPlatform::Android
    {
        bail!(
            "Artifact `{}` is an Android `.apk`, which does not match `--platform` {}",
            apk_path.display(),
            platform_label(requested)
        );
    }

    let file = fs::File::open(&apk_path)
        .wrap_err_with(|| format!("Failed to open APK `{}`", apk_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .wrap_err_with(|| format!("Failed to read APK archive `{}`", apk_path.display()))?;
    let mut manifest_entry = archive.by_name("AndroidManifest.xml").wrap_err_with(|| {
        format!(
            "APK `{}` does not contain `AndroidManifest.xml`",
            apk_path.display()
        )
    })?;
    let mut manifest_bytes = Vec::new();
    manifest_entry
        .read_to_end(&mut manifest_bytes)
        .wrap_err_with(|| {
            format!(
                "Failed to read `AndroidManifest.xml` from `{}`",
                apk_path.display()
            )
        })?;

    let package_name = parse_apk_package_name(&manifest_bytes).wrap_err_with(|| {
        format!(
            "Failed to read Android application package name from `{}`",
            apk_path.display()
        )
    })?;
    let app_name = apk_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map_or_else(|| package_name.clone(), ToOwned::to_owned);

    Ok(PackagedArtifact {
        artifact: Artifact::new(package_name, apk_path),
        platform: TargetPlatform::Android,
        app_name: Some(app_name),
        executable_name: None,
        ios_min_os: None,
        ios_target: None,
    })
}

fn inspect_desktop_executable(
    binary_path: PathBuf,
    requested_platform: Option<TargetPlatform>,
) -> Result<PackagedArtifact> {
    let host_platform = host_desktop_platform()?;
    let platform = match requested_platform {
        Some(requested) => {
            if !matches!(
                requested,
                TargetPlatform::MacOS | TargetPlatform::Linux | TargetPlatform::Windows
            ) {
                bail!(
                    "Artifact `{}` is a standalone executable, which cannot run on `--platform` {}",
                    binary_path.display(),
                    platform_label(requested)
                );
            }
            requested
        }
        None => host_platform,
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&binary_path)
            .wrap_err_with(|| format!("Failed to inspect `{}`", binary_path.display()))?
            .permissions()
            .mode();
        if mode & 0o111 == 0 {
            bail!(
                "Artifact `{}` is not executable and has no recognized package extension (`.app`, `.apk`)",
                binary_path.display()
            );
        }
    }

    let file_name = binary_path
        .file_name()
        .and_then(|name| name.to_str())
        .map(ToOwned::to_owned);
    let stem = binary_path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| !stem.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| file_name.clone())
        .ok_or_else(|| {
            eyre::eyre!(
                "Artifact path has no UTF-8 filename: {}",
                binary_path.display()
            )
        })?;

    Ok(PackagedArtifact {
        artifact: Artifact::new(stem.clone(), binary_path),
        platform,
        app_name: Some(stem),
        executable_name: file_name,
        ios_min_os: None,
        ios_target: None,
    })
}

fn host_desktop_platform() -> Result<TargetPlatform> {
    match std::env::consts::OS {
        "macos" => Ok(TargetPlatform::MacOS),
        "linux" => Ok(TargetPlatform::Linux),
        "windows" => Ok(TargetPlatform::Windows),
        other => bail!("Unsupported host OS `{other}` for standalone executable artifact"),
    }
}

const fn platform_label(platform: TargetPlatform) -> &'static str {
    match platform {
        TargetPlatform::IOS | TargetPlatform::IOSSimulator => "ios",
        TargetPlatform::MacOS => "macos",
        TargetPlatform::MacCatalyst => "maccatalyst",
        TargetPlatform::TvOS | TargetPlatform::TvOSSimulator => "tvos",
        TargetPlatform::WatchOS | TargetPlatform::WatchOSSimulator => "watchos",
        TargetPlatform::VisionOS | TargetPlatform::VisionOSSimulator => "visionos",
        TargetPlatform::Android => "android",
        TargetPlatform::Linux => "linux",
        TargetPlatform::Windows => "windows",
        TargetPlatform::Web => "web",
    }
}

fn parse_plist_dictionary(plist_path: &Path) -> Result<plist::Dictionary> {
    plist::Value::from_file(plist_path)
        .wrap_err_with(|| format!("Failed to read Info.plist at `{}`", plist_path.display()))?
        .into_dictionary()
        .ok_or_else(|| {
            eyre::eyre!(
                "Info.plist at `{}` must contain a dictionary root",
                plist_path.display()
            )
        })
}

fn non_empty_plist_string<'a>(dict: &'a plist::Dictionary, key: &str) -> Option<&'a str> {
    dict.get(key)
        .and_then(plist::Value::as_string)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn required_plist_string(dict: &plist::Dictionary, key: &str, plist_path: &Path) -> Result<String> {
    non_empty_plist_string(dict, key)
        .map(ToOwned::to_owned)
        .ok_or_else(|| {
            eyre::eyre!(
                "Info.plist at `{}` is missing required string `{key}`",
                plist_path.display()
            )
        })
}

fn apple_display_name(dict: &plist::Dictionary, executable: &str) -> String {
    non_empty_plist_string(dict, "CFBundleDisplayName")
        .or_else(|| non_empty_plist_string(dict, "CFBundleName"))
        .unwrap_or(executable)
        .to_owned()
}

fn detect_ios_target(dict: &plist::Dictionary) -> Option<IosArtifactTarget> {
    if let Some(platform_name) = non_empty_plist_string(dict, "DTPlatformName") {
        if platform_name.eq_ignore_ascii_case("iphonesimulator") {
            return Some(IosArtifactTarget::Simulator);
        }
        if platform_name.eq_ignore_ascii_case("iphoneos") {
            return Some(IosArtifactTarget::Device);
        }
    }

    if let Some(platforms) = dict
        .get("CFBundleSupportedPlatforms")
        .and_then(plist::Value::as_array)
    {
        let mut has_sim = false;
        let mut has_device = false;
        for entry in platforms {
            let Some(name) = entry.as_string() else {
                continue;
            };
            if name.eq_ignore_ascii_case("iPhoneSimulator") {
                has_sim = true;
            } else if name.eq_ignore_ascii_case("iPhoneOS") {
                has_device = true;
            }
        }
        return match (has_sim, has_device) {
            (true, false) => Some(IosArtifactTarget::Simulator),
            (false, true) => Some(IosArtifactTarget::Device),
            _ => None,
        };
    }

    None
}

/// Extract `<manifest package="...">` from an Android binary XML (`AndroidManifest.xml`).
fn parse_apk_package_name(bytes: &[u8]) -> Result<String> {
    const RES_STRING_POOL_TYPE: u16 = 0x0001;
    const RES_XML_TYPE: u16 = 0x0003;
    const RES_XML_START_ELEMENT_TYPE: u16 = 0x0102;

    let (chunk_type, header_size, total_size) = read_chunk_header(bytes, 0)?;
    if chunk_type != RES_XML_TYPE {
        bail!("AndroidManifest.xml is not Android binary XML (chunk type 0x{chunk_type:04x})");
    }
    let end = total_size.min(bytes.len());
    let mut offset = header_size;
    let mut strings: Vec<String> = Vec::new();

    while offset + 8 <= end {
        let (kind, chunk_header_size, chunk_size) = read_chunk_header(bytes, offset)?;
        if chunk_size < 8 || offset + chunk_size > end {
            bail!("Malformed AndroidManifest.xml chunk at offset {offset}");
        }
        let chunk = &bytes[offset..offset + chunk_size];
        match kind {
            RES_STRING_POOL_TYPE => {
                strings = parse_axml_string_pool(chunk, chunk_header_size)?;
            }
            RES_XML_START_ELEMENT_TYPE => {
                if let Some(package) =
                    parse_manifest_start_element(chunk, chunk_header_size, &strings)?
                {
                    return Ok(package);
                }
            }
            _ => {}
        }
        offset += chunk_size;
    }

    bail!("`AndroidManifest.xml` does not declare a `<manifest package=\"...\">` attribute")
}

fn read_chunk_header(bytes: &[u8], offset: usize) -> Result<(u16, usize, usize)> {
    if offset + 8 > bytes.len() {
        bail!("Truncated Android binary XML chunk header at offset {offset}");
    }
    let chunk_type = read_u16_le(bytes, offset)?;
    let header_size = usize::from(read_u16_le(bytes, offset + 2)?);
    let chunk_size = read_u32_le(bytes, offset + 4)? as usize;
    if header_size < 8 || chunk_size < header_size {
        bail!("Invalid Android binary XML chunk header sizes at offset {offset}");
    }
    Ok((chunk_type, header_size, chunk_size))
}

fn parse_axml_string_pool(chunk: &[u8], header_size: usize) -> Result<Vec<String>> {
    const UTF8_FLAG: u32 = 1 << 8;

    if header_size < 28 || chunk.len() < header_size {
        bail!("Truncated Android binary XML string pool header");
    }
    let string_count = read_u32_le(chunk, 8)? as usize;
    let flags = read_u32_le(chunk, 16)?;
    let strings_start = read_u32_le(chunk, 20)? as usize;
    if strings_start > chunk.len() {
        bail!("Android binary XML string pool data offset exceeds chunk size");
    }
    let offsets_end = header_size
        .checked_add(string_count.saturating_mul(4))
        .ok_or_else(|| eyre::eyre!("Android binary XML string count overflow"))?;
    if offsets_end > chunk.len() {
        bail!("Truncated Android binary XML string pool offset table");
    }

    let is_utf8 = (flags & UTF8_FLAG) != 0;
    let mut strings = Vec::with_capacity(string_count);
    for index in 0..string_count {
        let rel = read_u32_le(chunk, header_size + index * 4)? as usize;
        let pos = strings_start
            .checked_add(rel)
            .ok_or_else(|| eyre::eyre!("Android binary XML string offset overflow"))?;
        if pos >= chunk.len() {
            bail!("Android binary XML string index {index} out of bounds");
        }
        let decoded = if is_utf8 {
            decode_axml_utf8(chunk, pos)?
        } else {
            decode_axml_utf16(chunk, pos)?
        };
        strings.push(decoded);
    }
    Ok(strings)
}

fn decode_axml_utf8(chunk: &[u8], mut pos: usize) -> Result<String> {
    let (_char_len, next) = read_utf8_len(chunk, pos)?;
    pos = next;
    let (byte_len, next) = read_utf8_len(chunk, pos)?;
    pos = next;
    let end = pos
        .checked_add(byte_len)
        .ok_or_else(|| eyre::eyre!("Android binary XML UTF-8 length overflow"))?;
    if end > chunk.len() {
        bail!("Truncated Android binary XML UTF-8 string");
    }
    let text = std::str::from_utf8(&chunk[pos..end])
        .wrap_err("Invalid UTF-8 in Android binary XML string pool")?;
    Ok(text.to_owned())
}

fn read_utf8_len(bytes: &[u8], pos: usize) -> Result<(usize, usize)> {
    let first = *bytes
        .get(pos)
        .ok_or_else(|| eyre::eyre!("Truncated Android binary XML UTF-8 length"))?;
    if first & 0x80 == 0 {
        return Ok((usize::from(first), pos + 1));
    }
    let second = *bytes
        .get(pos + 1)
        .ok_or_else(|| eyre::eyre!("Truncated Android binary XML 2-byte UTF-8 length"))?;
    let len = (usize::from(first & 0x7f) << 8) | usize::from(second);
    Ok((len, pos + 2))
}

fn decode_axml_utf16(chunk: &[u8], mut pos: usize) -> Result<String> {
    let first = read_u16_le(chunk, pos)?;
    pos += 2;
    let char_len = if first & 0x8000 == 0 {
        usize::from(first)
    } else {
        let second = read_u16_le(chunk, pos)?;
        pos += 2;
        ((usize::from(first & 0x7fff)) << 16) | usize::from(second)
    };
    let byte_len = char_len
        .checked_mul(2)
        .ok_or_else(|| eyre::eyre!("Android binary XML UTF-16 length overflow"))?;
    let end = pos
        .checked_add(byte_len)
        .ok_or_else(|| eyre::eyre!("Android binary XML UTF-16 end overflow"))?;
    if end > chunk.len() {
        bail!("Truncated Android binary XML UTF-16 string");
    }
    let units = chunk[pos..end]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect::<Vec<_>>();
    String::from_utf16(&units).wrap_err("Invalid UTF-16 in Android binary XML string pool")
}

fn parse_manifest_start_element(
    chunk: &[u8],
    header_size: usize,
    strings: &[String],
) -> Result<Option<String>> {
    const RES_TYPE_STRING: u8 = 0x03;

    // Start-element extension starts at `header_size` and carries 20 bytes
    // before the attributes table.
    let ext = header_size;
    if chunk.len() < ext + 20 {
        bail!("Truncated Android binary XML start-element chunk");
    }
    let name_idx = read_i32_le(chunk, ext + 4)?;
    let Ok(name_idx) = usize::try_from(name_idx) else {
        return Ok(None);
    };
    if strings.get(name_idx).map(String::as_str) != Some("manifest") {
        return Ok(None);
    }

    let attr_start = usize::from(read_u16_le(chunk, ext + 8)?);
    let attr_size = usize::from(read_u16_le(chunk, ext + 10)?);
    let attr_count = usize::from(read_u16_le(chunk, ext + 12)?);
    if attr_size < 20 {
        bail!("Invalid Android binary XML attribute stride {attr_size}");
    }
    let attrs_base = ext + attr_start;
    for index in 0..attr_count {
        let attr_offset = attrs_base + index * attr_size;
        if attr_offset + 20 > chunk.len() {
            bail!("Truncated Android binary XML attribute at index {index}");
        }
        let attr_ns = read_i32_le(chunk, attr_offset)?;
        let attr_name_idx = read_i32_le(chunk, attr_offset + 4)?;
        let raw_value_idx = read_i32_le(chunk, attr_offset + 8)?;
        let data_type = chunk[attr_offset + 15];
        let data = read_u32_le(chunk, attr_offset + 16)?;

        let Ok(attr_name_idx) = usize::try_from(attr_name_idx) else {
            continue;
        };
        if attr_ns != -1 || strings.get(attr_name_idx).map(String::as_str) != Some("package") {
            continue;
        }

        let value_idx = if raw_value_idx >= 0 {
            usize::try_from(raw_value_idx).ok()
        } else if data_type == RES_TYPE_STRING {
            Some(data as usize)
        } else {
            None
        };
        let package = value_idx
            .and_then(|idx| strings.get(idx))
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                eyre::eyre!("`<manifest package=\"...\">` attribute in AndroidManifest.xml is empty or not a string")
            })?;
        return Ok(Some(package));
    }

    Ok(None)
}

fn read_u16_le(bytes: &[u8], offset: usize) -> Result<u16> {
    let slice: [u8; 2] = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| eyre::eyre!("Unexpected EOF reading u16 at offset {offset}"))?
        .try_into()?;
    Ok(u16::from_le_bytes(slice))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> Result<u32> {
    let slice: [u8; 4] = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| eyre::eyre!("Unexpected EOF reading u32 at offset {offset}"))?
        .try_into()?;
    Ok(u32::from_le_bytes(slice))
}

fn read_i32_le(bytes: &[u8], offset: usize) -> Result<i32> {
    let slice: [u8; 4] = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| eyre::eyre!("Unexpected EOF reading i32 at offset {offset}"))?
        .try_into()?;
    Ok(i32::from_le_bytes(slice))
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::{IosArtifactTarget, PackagedArtifact, read_apple_bundle_executable};
    use crate::platform::TargetPlatform;

    fn write_xml_plist(path: &std::path::Path, entries: &[(&str, plist::Value)]) {
        let mut dict = plist::Dictionary::new();
        for (key, value) in entries {
            dict.insert((*key).to_owned(), value.clone());
        }
        std::fs::create_dir_all(path.parent().expect("plist parent")).expect("create parent");
        plist::Value::Dictionary(dict)
            .to_file_xml(path)
            .expect("write xml plist");
    }

    fn write_binary_plist(path: &std::path::Path, entries: &[(&str, plist::Value)]) {
        let mut dict = plist::Dictionary::new();
        for (key, value) in entries {
            dict.insert((*key).to_owned(), value.clone());
        }
        std::fs::create_dir_all(path.parent().expect("plist parent")).expect("create parent");
        plist::Value::Dictionary(dict)
            .to_file_binary(path)
            .expect("write binary plist");
    }

    fn build_axml_manifest(strings: &[&str], utf8: bool, package_attr_idx: Option<u32>) -> Vec<u8> {
        let mut pool_data = Vec::new();
        let mut offsets = Vec::new();
        for s in strings {
            offsets.push(u32::try_from(pool_data.len()).expect("offset fits u32"));
            if utf8 {
                let char_len = u8::try_from(s.chars().count()).expect("short test string");
                let byte_len = u8::try_from(s.len()).expect("short test string");
                pool_data.push(char_len);
                pool_data.push(byte_len);
                pool_data.extend_from_slice(s.as_bytes());
                pool_data.push(0);
            } else {
                let units: Vec<u16> = s.encode_utf16().collect();
                let char_len = u16::try_from(units.len()).expect("short test string");
                pool_data.extend_from_slice(&char_len.to_le_bytes());
                for unit in units {
                    pool_data.extend_from_slice(&unit.to_le_bytes());
                }
                pool_data.extend_from_slice(&0u16.to_le_bytes());
            }
        }
        while pool_data.len() % 4 != 0 {
            pool_data.push(0);
        }

        let pool_header_size: u16 = 28;
        let offsets_size = strings.len() * 4;
        let strings_start = u32::from(pool_header_size) + u32::try_from(offsets_size).unwrap();
        let pool_size = strings_start + u32::try_from(pool_data.len()).unwrap();
        let flags: u32 = if utf8 { 1 << 8 } else { 0 };

        let mut pool_chunk = Vec::new();
        pool_chunk.extend_from_slice(&0x0001u16.to_le_bytes());
        pool_chunk.extend_from_slice(&pool_header_size.to_le_bytes());
        pool_chunk.extend_from_slice(&pool_size.to_le_bytes());
        pool_chunk.extend_from_slice(&u32::try_from(strings.len()).unwrap().to_le_bytes());
        pool_chunk.extend_from_slice(&0u32.to_le_bytes()); // style_count
        pool_chunk.extend_from_slice(&flags.to_le_bytes());
        pool_chunk.extend_from_slice(&strings_start.to_le_bytes());
        pool_chunk.extend_from_slice(&0u32.to_le_bytes()); // styles_start
        for offset in offsets {
            pool_chunk.extend_from_slice(&offset.to_le_bytes());
        }
        pool_chunk.extend_from_slice(&pool_data);

        let manifest_name_idx = i32::try_from(
            strings
                .iter()
                .position(|s| *s == "manifest")
                .expect("manifest string"),
        )
        .expect("manifest index fits i32");
        let package_name_idx = i32::try_from(
            strings
                .iter()
                .position(|s| *s == "package")
                .expect("package string"),
        )
        .expect("package index fits i32");

        let attr_count: u16 = u16::from(package_attr_idx.is_some());
        let elem_size: u32 = 16 + 20 + u32::from(attr_count) * 20;
        let mut elem_chunk = Vec::new();
        elem_chunk.extend_from_slice(&0x0102u16.to_le_bytes());
        elem_chunk.extend_from_slice(&16u16.to_le_bytes());
        elem_chunk.extend_from_slice(&elem_size.to_le_bytes());
        elem_chunk.extend_from_slice(&1u32.to_le_bytes()); // line
        elem_chunk.extend_from_slice(&(-1i32).to_le_bytes()); // comment
        elem_chunk.extend_from_slice(&(-1i32).to_le_bytes()); // ns
        elem_chunk.extend_from_slice(&manifest_name_idx.to_le_bytes());
        elem_chunk.extend_from_slice(&20u16.to_le_bytes()); // attr_start
        elem_chunk.extend_from_slice(&20u16.to_le_bytes()); // attr_size
        elem_chunk.extend_from_slice(&attr_count.to_le_bytes());
        elem_chunk.extend_from_slice(&0u16.to_le_bytes());
        elem_chunk.extend_from_slice(&0u16.to_le_bytes());
        elem_chunk.extend_from_slice(&0u16.to_le_bytes());
        if let Some(value_idx) = package_attr_idx {
            elem_chunk.extend_from_slice(&(-1i32).to_le_bytes()); // attr_ns
            elem_chunk.extend_from_slice(&package_name_idx.to_le_bytes());
            elem_chunk.extend_from_slice(&value_idx.cast_signed().to_le_bytes());
            elem_chunk.extend_from_slice(&8u16.to_le_bytes()); // typed_value_size
            elem_chunk.push(0); // res0
            elem_chunk.push(0x03); // TYPE_STRING
            elem_chunk.extend_from_slice(&value_idx.to_le_bytes());
        }

        let total_size = 8u32 + u32::try_from(pool_chunk.len() + elem_chunk.len()).unwrap();
        let mut axml = Vec::new();
        axml.extend_from_slice(&0x0003u16.to_le_bytes());
        axml.extend_from_slice(&8u16.to_le_bytes());
        axml.extend_from_slice(&total_size.to_le_bytes());
        axml.extend_from_slice(&pool_chunk);
        axml.extend_from_slice(&elem_chunk);
        axml
    }

    fn write_apk(path: &std::path::Path, manifest_bytes: Option<&[u8]>) {
        let file = std::fs::File::create(path).expect("create apk");
        let mut zip = zip::ZipWriter::new(file);
        if let Some(bytes) = manifest_bytes {
            zip.start_file(
                "AndroidManifest.xml",
                zip::write::SimpleFileOptions::default(),
            )
            .expect("start AndroidManifest.xml");
            zip.write_all(bytes).expect("write manifest bytes");
        }
        zip.finish().expect("finish apk");
    }

    #[test]
    fn inspects_ios_simulator_app_bundle_from_binary_plist() {
        let temp = tempfile::tempdir().expect("tempdir");
        let app = temp.path().join("Reminders-staging.app");
        write_binary_plist(
            &app.join("Info.plist"),
            &[
                (
                    "CFBundleIdentifier",
                    plist::Value::String("dev.waterui.reminders".to_owned()),
                ),
                (
                    "CFBundleExecutable",
                    plist::Value::String("Reminders".to_owned()),
                ),
                (
                    "CFBundleDisplayName",
                    plist::Value::String("Reminders App".to_owned()),
                ),
                ("MinimumOSVersion", plist::Value::String("17.4".to_owned())),
                (
                    "DTPlatformName",
                    plist::Value::String("iphonesimulator".to_owned()),
                ),
            ],
        );

        let inspected = PackagedArtifact::inspect(&app, None).expect("inspect iOS simulator .app");
        assert_eq!(inspected.platform(), TargetPlatform::IOS);
        assert_eq!(inspected.artifact().bundle_id(), "dev.waterui.reminders");
        assert_eq!(inspected.executable_name(), Some("Reminders"));
        assert_eq!(inspected.app_name(), Some("Reminders App"));
        assert_eq!(
            inspected.ios_min_os(),
            Some(&semver::Version::new(17, 4, 0))
        );
        assert_eq!(inspected.ios_target(), Some(IosArtifactTarget::Simulator));
        assert_eq!(
            read_apple_bundle_executable(&app).expect("read executable"),
            Some("Reminders".to_owned())
        );
    }

    #[test]
    fn inspects_macos_app_bundle_and_rejects_mismatched_platform() {
        let temp = tempfile::tempdir().expect("tempdir");
        let app = temp.path().join("Demo.app");
        write_xml_plist(
            &app.join("Contents/Info.plist"),
            &[
                (
                    "CFBundleIdentifier",
                    plist::Value::String("dev.waterui.demo".to_owned()),
                ),
                (
                    "CFBundleExecutable",
                    plist::Value::String("demo-bin".to_owned()),
                ),
            ],
        );
        let exe = app.join("Contents/MacOS/demo-bin");
        std::fs::create_dir_all(exe.parent().unwrap()).expect("create MacOS dir");
        std::fs::write(&exe, b"#!/bin/sh\n").expect("write exe");

        let inspected = PackagedArtifact::inspect(&app, None).expect("inspect macOS .app");
        assert_eq!(inspected.platform(), TargetPlatform::MacOS);
        assert_eq!(inspected.artifact().bundle_id(), "dev.waterui.demo");
        assert_eq!(inspected.executable_name(), Some("demo-bin"));

        let err = PackagedArtifact::inspect(&app, Some(TargetPlatform::IOS))
            .expect_err("macOS .app must reject --platform ios");
        assert!(err.to_string().contains("macOS `.app`"), "{err}");
    }

    #[test]
    fn inspects_android_apk_with_utf8_and_utf16_binary_manifests() {
        let temp = tempfile::tempdir().expect("tempdir");
        for (idx, utf8) in [(0, true), (1, false)] {
            let apk = temp.path().join(format!("app-{idx}.apk"));
            let axml =
                build_axml_manifest(&["manifest", "package", "dev.waterui.notes"], utf8, Some(2));
            write_apk(&apk, Some(&axml));

            let inspected = PackagedArtifact::inspect(&apk, None).expect("inspect APK");
            assert_eq!(inspected.platform(), TargetPlatform::Android);
            assert_eq!(inspected.artifact().bundle_id(), "dev.waterui.notes");
        }
    }

    #[test]
    fn rejects_android_aab_missing_manifest_and_non_app_directories() {
        let temp = tempfile::tempdir().expect("tempdir");
        let aab = temp.path().join("app.aab");
        std::fs::write(&aab, b"bundle").expect("write aab");
        let err = PackagedArtifact::inspect(&aab, None).expect_err("aab must fail");
        assert!(err.to_string().contains(".aab"), "{err}");

        let bad_apk = temp.path().join("missing-manifest.apk");
        write_apk(&bad_apk, None);
        let err =
            PackagedArtifact::inspect(&bad_apk, None).expect_err("apk without manifest fails");
        assert!(err.to_string().contains("AndroidManifest.xml"), "{err}");

        let dir = temp.path().join("dist");
        std::fs::create_dir_all(&dir).expect("create dir");
        let err = PackagedArtifact::inspect(&dir, None).expect_err("plain dir must fail");
        assert!(err.to_string().contains(".app"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn inspects_executable_binary_and_rejects_non_executable_file() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().expect("tempdir");
        let bin = temp.path().join("my-desktop-app");
        std::fs::write(&bin, b"#!/bin/sh\nexit 0\n").expect("write bin");

        let err = PackagedArtifact::inspect(&bin, None).expect_err("non-executable file must fail");
        assert!(err.to_string().contains("not executable"), "{err}");

        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).expect("chmod +x");
        let inspected = PackagedArtifact::inspect(&bin, None).expect("inspect executable");
        assert_eq!(inspected.artifact().bundle_id(), "my-desktop-app");
        assert_eq!(inspected.executable_name(), Some("my-desktop-app"));
    }
}
