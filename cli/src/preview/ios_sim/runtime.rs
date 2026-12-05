//! Discovery and host-validated caching of installed Xcode iOS Simulator
//! runtimes and SDK paths for headless preview.

use std::path::{Path, PathBuf};
use std::process;

use eyre::{Context as _, Result, bail, eyre};
use futures_util::try_join;
use serde::{Deserialize, Serialize};
use serde_json::from_str;
use smol::fs;

use crate::project_model::facts::FileStamp;
use crate::toolchain::Host;
use crate::water_dir;

const TOOLCHAIN_CACHE_VERSION: u32 = 1;
const XCODE_SELECT_LINK: &str = "/var/db/xcode_select_link";
const DEFAULT_DEVELOPER_DIR: &str = "/Applications/Xcode.app/Contents/Developer";
const CORESIM_IMAGES_PLIST: &str = "/Library/Developer/CoreSimulator/Images/images.plist";
const CORESIM_PROFILES_RUNTIMES: &str = "/Library/Developer/CoreSimulator/Profiles/Runtimes";

/// Metadata for an available arm64 Xcode iOS Simulator runtime.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IosSimRuntime {
    /// Runtime version string (e.g. `"27.0"`).
    pub version: String,
    /// Runtime build identifier (e.g. `"24A434"`).
    pub build_version: String,
    /// Path to `.../Contents/Resources/RuntimeRoot`.
    pub runtime_root: PathBuf,
}

/// Discovered iOS Simulator runtime and Xcode SDK paths for headless preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IosSimToolchain {
    /// Selected arm64 iOS Simulator runtime.
    pub runtime: IosSimRuntime,
    /// Resolved `macosx` Xcode SDK path.
    pub macos_sdk: PathBuf,
    /// Resolved `iphonesimulator` Xcode SDK path.
    pub sim_sdk: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ToolchainObservation {
    xcrun_path: PathBuf,
    xcrun_stamp: FileStamp,
    developer_dir_env: Option<String>,
    sdkroot_env: Option<String>,
    xcode_select_target: Option<PathBuf>,
    watched_paths: Vec<(PathBuf, Option<FileStamp>)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CachedOutputStamps {
    runtime_root: FileStamp,
    macos_sdk: FileStamp,
    sim_sdk: FileStamp,
}

#[derive(Debug, Serialize, Deserialize)]
struct ToolchainCacheRecord {
    version: u32,
    observation: ToolchainObservation,
    outputs: CachedOutputStamps,
    toolchain: IosSimToolchain,
}

#[derive(Debug, Deserialize)]
struct SimctlRuntimesOutput {
    runtimes: Vec<SimctlRuntimeEntry>,
}

#[derive(Debug, Deserialize)]
struct SimctlRuntimeEntry {
    #[serde(rename = "isAvailable")]
    is_available: bool,
    platform: Option<String>,
    version: String,
    #[serde(rename = "buildversion")]
    build_version: String,
    #[serde(rename = "runtimeRoot")]
    runtime_root: Option<String>,
    #[serde(rename = "supportedArchitectures", default)]
    supported_architectures: Vec<String>,
}

/// Discover the newest installed arm64 iOS Simulator runtime and matching Xcode
/// SDK paths, reusing the on-disk record under
/// `~/.water/build_cache/ios-sim-preview/toolchain.json` while `xcrun`, Xcode,
/// `CoreSimulator` state, and the resolved runtime/SDK directories are unchanged.
///
/// # Errors
///
/// Returns an error if `xcrun` cannot be resolved, probing fails, no arm64 iOS
/// Simulator runtime is installed, or an existing cache record is unreadable.
pub async fn discover_ios_sim_toolchain(host: &Host) -> Result<IosSimToolchain> {
    let cache_root = water_dir::build_cache_root(host).await?;
    let cache_path = cache_root.join("ios-sim-preview").join("toolchain.json");
    discover_ios_sim_toolchain_with_cache(host, &cache_path).await
}

async fn discover_ios_sim_toolchain_with_cache(
    host: &Host,
    cache_path: &Path,
) -> Result<IosSimToolchain> {
    let observation = observe_host_toolchain(host).await?;
    if let Some(cached) = try_load_cached_toolchain(cache_path, &observation).await? {
        return Ok(cached);
    }

    let (runtime, macos_sdk, sim_sdk) = try_join!(
        probe_ios_sim_runtime(host),
        sdk_path(host, "macosx"),
        sdk_path(host, "iphonesimulator"),
    )?;
    let toolchain = IosSimToolchain {
        runtime,
        macos_sdk,
        sim_sdk,
    };

    // Re-observe after probing: `simctl` can refresh `images.plist` metadata on
    // first query, so recording the post-probe observation ensures the next run
    // hits the cache immediately.
    let post_observation = observe_host_toolchain(host).await?;
    let outputs = observe_outputs(&toolchain).await?;
    save_cached_toolchain(
        cache_path,
        &ToolchainCacheRecord {
            version: TOOLCHAIN_CACHE_VERSION,
            observation: post_observation,
            outputs,
            toolchain: toolchain.clone(),
        },
    )
    .await?;

    Ok(toolchain)
}

async fn observe_host_toolchain(host: &Host) -> Result<ToolchainObservation> {
    let xcrun_path = host
        .which_blocking("xcrun")
        .wrap_err("Failed to locate `xcrun` on PATH")?;
    let developer_dir_env = host.env_string("DEVELOPER_DIR");
    let sdkroot_env = host.env_string("SDKROOT");
    smol::unblock(move || {
        let xcrun_stamp = FileStamp::of(&xcrun_path)?.ok_or_else(|| {
            eyre!(
                "Resolved `xcrun` path does not exist: {}",
                xcrun_path.display()
            )
        })?;
        let xcode_select_target = if developer_dir_env.is_none() {
            std::fs::read_link(XCODE_SELECT_LINK).ok()
        } else {
            None
        };
        let developer_dir = developer_dir_env
            .as_deref()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| xcode_select_target.clone())
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DEVELOPER_DIR));

        let mut candidate_paths = vec![
            developer_dir.clone(),
            developer_dir.join("../Info.plist"),
            developer_dir.join(
                "Platforms/iPhoneOS.platform/Library/Developer/CoreSimulator/Profiles/Runtimes",
            ),
            developer_dir.join("Platforms/MacOSX.platform/Developer/SDKs"),
            developer_dir.join("Platforms/iPhoneSimulator.platform/Developer/SDKs"),
            PathBuf::from(CORESIM_IMAGES_PLIST),
            PathBuf::from(CORESIM_PROFILES_RUNTIMES),
        ];
        if let Some(sdkroot) = sdkroot_env.as_deref().filter(|value| !value.is_empty()) {
            candidate_paths.push(PathBuf::from(sdkroot));
        }

        let mut watched_paths = Vec::with_capacity(candidate_paths.len());
        for path in candidate_paths {
            let stamp = FileStamp::of(&path)?;
            watched_paths.push((path, stamp));
        }

        Ok(ToolchainObservation {
            xcrun_path,
            xcrun_stamp,
            developer_dir_env,
            sdkroot_env,
            xcode_select_target,
            watched_paths,
        })
    })
    .await
}

async fn observe_outputs(toolchain: &IosSimToolchain) -> Result<CachedOutputStamps> {
    let runtime_root = toolchain.runtime.runtime_root.clone();
    let macos_sdk = toolchain.macos_sdk.clone();
    let sim_sdk = toolchain.sim_sdk.clone();
    smol::unblock(move || {
        let runtime_root = FileStamp::of(&runtime_root)?.ok_or_else(|| {
            eyre!(
                "Resolved iOS Simulator RuntimeRoot disappeared: {}",
                runtime_root.display()
            )
        })?;
        let macos_sdk = FileStamp::of(&macos_sdk)?.ok_or_else(|| {
            eyre!(
                "Resolved macosx SDK path disappeared: {}",
                macos_sdk.display()
            )
        })?;
        let sim_sdk = FileStamp::of(&sim_sdk)?.ok_or_else(|| {
            eyre!(
                "Resolved iphonesimulator SDK path disappeared: {}",
                sim_sdk.display()
            )
        })?;
        Ok(CachedOutputStamps {
            runtime_root,
            macos_sdk,
            sim_sdk,
        })
    })
    .await
}

async fn try_load_cached_toolchain(
    cache_path: &Path,
    current_observation: &ToolchainObservation,
) -> Result<Option<IosSimToolchain>> {
    let bytes = match fs::read(cache_path).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let record: ToolchainCacheRecord = serde_json::from_slice(&bytes).wrap_err_with(|| {
        format!(
            "Failed to parse iOS Simulator toolchain cache {}",
            cache_path.display()
        )
    })?;
    if record.version != TOOLCHAIN_CACHE_VERSION || record.observation != *current_observation {
        return Ok(None);
    }
    let toolchain = record.toolchain;
    let expected = record.outputs;
    let valid = smol::unblock({
        let runtime_root = toolchain.runtime.runtime_root.clone();
        let macos_sdk = toolchain.macos_sdk.clone();
        let sim_sdk = toolchain.sim_sdk.clone();
        move || -> std::io::Result<bool> {
            Ok(runtime_root.is_dir()
                && macos_sdk.is_dir()
                && sim_sdk.is_dir()
                && FileStamp::of(&runtime_root)? == Some(expected.runtime_root)
                && FileStamp::of(&macos_sdk)? == Some(expected.macos_sdk)
                && FileStamp::of(&sim_sdk)? == Some(expected.sim_sdk))
        }
    })
    .await?;
    Ok(valid.then_some(toolchain))
}

async fn save_cached_toolchain(cache_path: &Path, record: &ToolchainCacheRecord) -> Result<()> {
    if let Some(parent) = cache_path.parent() {
        fs::create_dir_all(parent)
            .await
            .wrap_err_with(|| format!("Failed to create {}", parent.display()))?;
    }
    let bytes = serde_json::to_vec(record)?;
    let pending = cache_path.with_extension(format!("json.pending-{}", process::id()));
    fs::write(&pending, bytes)
        .await
        .wrap_err_with(|| format!("Failed to write {}", pending.display()))?;
    fs::rename(&pending, cache_path)
        .await
        .wrap_err_with(|| format!("Failed to install {}", cache_path.display()))?;
    Ok(())
}

/// Discover the newest installed arm64 iOS Simulator runtime via `xcrun simctl`.
///
/// # Errors
///
/// Returns an error if `xcrun simctl list runtimes --json` fails, produces
/// invalid JSON, or reports no available arm64 iOS Simulator runtime with an
/// existing `RuntimeRoot` directory.
async fn probe_ios_sim_runtime(host: &Host) -> Result<IosSimRuntime> {
    let output = host
        .run("xcrun", ["simctl", "list", "runtimes", "--json"])
        .await
        .wrap_err(
            "Failed to query installed iOS Simulator runtimes via `xcrun simctl list runtimes --json`",
        )?;
    let selected = select_ios_sim_runtime(&output)?;
    let exists = fs::metadata(&selected.runtime_root)
        .await
        .is_ok_and(|metadata| metadata.is_dir());
    if !exists {
        bail!(
            "Installed iOS Simulator runtime {} ({}) points to missing RuntimeRoot {}",
            selected.version,
            selected.build_version,
            selected.runtime_root.display()
        );
    }
    Ok(selected)
}

/// Select the newest available arm64 iOS runtime from `xcrun simctl list runtimes --json`.
pub fn select_ios_sim_runtime(json: &str) -> Result<IosSimRuntime> {
    let parsed: SimctlRuntimesOutput =
        from_str(json).wrap_err("Failed to parse `xcrun simctl list runtimes --json` output")?;
    let mut candidates = parsed
        .runtimes
        .into_iter()
        .filter(|entry| {
            entry.is_available
                && entry
                    .platform
                    .as_deref()
                    .is_some_and(|platform| platform.eq_ignore_ascii_case("iOS"))
                && entry
                    .supported_architectures
                    .iter()
                    .any(|arch| arch == "arm64")
        })
        .filter_map(|entry| {
            let root = entry.runtime_root?;
            Some(IosSimRuntime {
                version: entry.version,
                build_version: entry.build_version,
                runtime_root: PathBuf::from(root),
            })
        })
        .collect::<Vec<_>>();

    candidates.sort_by(|left, right| {
        parse_version_tuple(&right.version)
            .cmp(&parse_version_tuple(&left.version))
            .then_with(|| right.build_version.cmp(&left.build_version))
    });

    candidates.into_iter().next().ok_or_else(|| {
        eyre!(
            "No available arm64 iOS Simulator runtime is installed. \
             Install an iOS Simulator runtime in Xcode (`xcodebuild -downloadPlatform iOS`)."
        )
    })
}

fn parse_version_tuple(version: &str) -> Vec<u32> {
    version
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0))
        .collect()
}

/// Query the Xcode SDK path for `sdk` (`macosx` or `iphonesimulator`).
pub async fn sdk_path(host: &Host, sdk: &str) -> Result<PathBuf> {
    let raw = host
        .run("xcrun", ["--sdk", sdk, "--show-sdk-path"])
        .await
        .wrap_err_with(|| format!("Failed to resolve Xcode SDK path for `{sdk}`"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("`xcrun --sdk {sdk} --show-sdk-path` returned an empty path");
    }
    let path = PathBuf::from(trimmed);
    if !Path::new(&path).is_dir() {
        bail!(
            "Resolved `{sdk}` SDK path does not exist: {}",
            path.display()
        );
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;

    use super::{discover_ios_sim_toolchain_with_cache, select_ios_sim_runtime};
    use crate::toolchain::Host;

    #[test]
    fn selects_newest_available_arm64_ios_runtime() {
        let json = r#"{
            "runtimes": [
                {
                    "isAvailable": true,
                    "platform": "watchOS",
                    "version": "27.0",
                    "buildversion": "24R362",
                    "supportedArchitectures": ["arm64"],
                    "runtimeRoot": "/watchos/RuntimeRoot"
                },
                {
                    "isAvailable": false,
                    "platform": "iOS",
                    "version": "28.0",
                    "buildversion": "25A100",
                    "supportedArchitectures": ["arm64"],
                    "runtimeRoot": "/ios28/RuntimeRoot"
                },
                {
                    "isAvailable": true,
                    "platform": "iOS",
                    "version": "26.2",
                    "buildversion": "23C55",
                    "supportedArchitectures": ["arm64"],
                    "runtimeRoot": "/ios26/RuntimeRoot"
                },
                {
                    "isAvailable": true,
                    "platform": "iOS",
                    "version": "27.0",
                    "buildversion": "24A434",
                    "supportedArchitectures": ["arm64"],
                    "runtimeRoot": "/ios27/RuntimeRoot"
                }
            ]
        }"#;

        let runtime = select_ios_sim_runtime(json).expect("select runtime");
        assert_eq!(runtime.version, "27.0");
        assert_eq!(runtime.build_version, "24A434");
        assert_eq!(runtime.runtime_root.to_string_lossy(), "/ios27/RuntimeRoot");
    }

    #[test]
    fn errors_when_no_arm64_ios_runtime_exists() {
        let json = r#"{
            "runtimes": [
                {
                    "isAvailable": true,
                    "platform": "iOS",
                    "version": "18.0",
                    "buildversion": "22A1",
                    "supportedArchitectures": ["x86_64"],
                    "runtimeRoot": "/ios-intel/RuntimeRoot"
                }
            ]
        }"#;

        let err = select_ios_sim_runtime(json).expect_err("must reject non-arm64 runtime");
        assert!(err.to_string().contains("arm64 iOS Simulator runtime"));
    }

    #[test]
    #[cfg(unix)]
    fn caches_and_invalidates_toolchain_discovery() {
        smol::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let bin_dir = dir.path().join("bin");
            let dev_dir = dir.path().join("Developer");
            let runtime_root = dir.path().join("RuntimeRoot");
            let macos_sdk = dir.path().join("MacOSX.sdk");
            let sim_sdk = dir.path().join("iPhoneSimulator.sdk");
            for path in [&bin_dir, &dev_dir, &runtime_root, &macos_sdk, &sim_sdk] {
                fs::create_dir_all(path).unwrap();
            }
            let log_path = dir.path().join("xcrun.log");
            let xcrun = bin_dir.join("xcrun");
            fs::write(
                &xcrun,
                format!(
                    "#!/bin/sh\necho \"$*\" >> \"{}\"\nif [ \"$1\" = \"simctl\" ]; then\n  printf '{{\"runtimes\":[{{\"isAvailable\":true,\"platform\":\"iOS\",\"version\":\"27.0\",\"buildversion\":\"24A434\",\"supportedArchitectures\":[\"arm64\"],\"runtimeRoot\":\"{}\"}}]}}'\nelif [ \"$2\" = \"macosx\" ]; then\n  printf '%s\\n' \"{}\"\nelif [ \"$2\" = \"iphonesimulator\" ]; then\n  printf '%s\\n' \"{}\"\nelse\n  exit 1\nfi\n",
                    log_path.display(),
                    runtime_root.display(),
                    macos_sdk.display(),
                    sim_sdk.display(),
                ),
            )
            .unwrap();
            fs::set_permissions(&xcrun, fs::Permissions::from_mode(0o755)).unwrap();

            let host = Host::new(
                dir.path(),
                [
                    ("PATH", bin_dir.as_os_str()),
                    ("DEVELOPER_DIR", dev_dir.as_os_str()),
                ],
            );
            let cache_path = dir.path().join("toolchain.json");

            // Cold discovery invokes xcrun three times (simctl + 2 SDKs).
            let first = discover_ios_sim_toolchain_with_cache(&host, &cache_path)
                .await
                .unwrap();
            assert_eq!(first.runtime.version, "27.0");
            assert_eq!(first.macos_sdk, macos_sdk);
            assert_eq!(first.sim_sdk, sim_sdk);
            assert_eq!(fs::read_to_string(&log_path).unwrap().lines().count(), 3);

            // Warm repeat hits the cache with zero xcrun invocations.
            let second = discover_ios_sim_toolchain_with_cache(&host, &cache_path)
                .await
                .unwrap();
            assert_eq!(second, first);
            assert_eq!(fs::read_to_string(&log_path).unwrap().lines().count(), 3);

            // Changing DEVELOPER_DIR invalidates the cached observation and re-probes.
            let dev_dir_2 = dir.path().join("Developer2");
            fs::create_dir_all(&dev_dir_2).unwrap();
            let host_2 = Host::new(
                dir.path(),
                [
                    ("PATH", bin_dir.as_os_str()),
                    ("DEVELOPER_DIR", dev_dir_2.as_os_str()),
                ],
            );
            let third = discover_ios_sim_toolchain_with_cache(&host_2, &cache_path)
                .await
                .unwrap();
            assert_eq!(third, first);
            assert_eq!(fs::read_to_string(&log_path).unwrap().lines().count(), 6);

            // Removing the cached RuntimeRoot invalidates the cache and fails fast.
            fs::remove_dir_all(&runtime_root).unwrap();
            let err = discover_ios_sim_toolchain_with_cache(&host_2, &cache_path)
                .await
                .expect_err("missing RuntimeRoot must invalidate cache and fail");
            assert!(err.to_string().contains("missing RuntimeRoot"));
        });
    }
}
