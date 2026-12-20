//! Over-the-air TypeScript bundle key management and signed publishing.
//!
//! Matches `waterui-ts`'s runtime verification contract (`OTA.md` /
//! `waterui-ts-schema::SignedManifest`):
//! - Private keys are 32-byte Ed25519 seeds stored as lowercase hex with
//!   owner-only permissions (`0600` on Unix) under `~/.water/ota/` (or supplied
//!   via `WATERUI_OTA_SIGNING_KEY` in CI).
//! - Public keys live under `[ota]` in `Water.toml` and are embedded into the
//!   generated leaf crate via `src/ts_requirement.rs`.
//! - `publish` validates the bundle's `BundleManifest` against the compiled
//!   binary's `TsRequirementManifest` before signing `&manifest.signed_bytes()`
//!   strictly with `ed25519-dalek` and writing the verified bundle +
//!   `manifest.json` to `--out`.

use std::{
    fs::OpenOptions,
    io::Write as _,
    path::{Component, Path, PathBuf},
};

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use eyre::{Result, WrapErr as _, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use smol::fs;
use waterui_ts_schema::{BundleManifest, ContractHash, HexBytes, Sha256Digest, SignedManifest};

use super::project::{Manifest, Project};
use super::ts::TsRequirementManifest;
use super::water_dir::water_home_dir;
use crate::toolchain::Host;

/// Default environment variable holding a 64-hex-digit Ed25519 seed for CI signing.
pub const DEFAULT_SIGNING_KEY_ENV: &str = "WATERUI_OTA_SIGNING_KEY";

const OTA_KEYS_DIR_NAME: &str = "ota";
const PUBLISHED_MANIFEST_NAME: &str = "manifest.json";

/// `[ota]` configuration stored in `Water.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OtaConfig {
    /// Hex-encoded 32-byte Ed25519 verifying key embedded into binary builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_key: Option<String>,
    /// Optional URL the runtime client polls for signed OTA manifests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    manifest_url: Option<String>,
}

impl OtaConfig {
    /// Whether no OTA configuration fields are set.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.public_key.is_none() && self.manifest_url.is_none()
    }

    /// Hex-encoded Ed25519 public key configured for this project.
    #[must_use]
    pub fn public_key(&self) -> Option<&str> {
        self.public_key.as_deref()
    }

    /// Optional manifest URL configured for this project.
    #[must_use]
    pub fn manifest_url(&self) -> Option<&str> {
        self.manifest_url.as_deref()
    }

    /// Sets the hex-encoded public key.
    pub fn set_public_key(&mut self, public_key: Option<String>) {
        self.public_key = public_key;
    }

    /// Sets the optional manifest URL.
    pub fn set_manifest_url(&mut self, manifest_url: Option<String>) {
        self.manifest_url = manifest_url;
    }

    /// Decodes and validates the configured 32-byte Ed25519 public key.
    ///
    /// # Errors
    /// Returns an error if `public_key` is present but not valid 32-byte
    /// hex or not a valid Ed25519 verifying key.
    pub fn public_key_bytes(&self) -> Result<Option<[u8; 32]>> {
        self.public_key
            .as_deref()
            .map(parse_public_key_hex)
            .transpose()
    }
}

/// Output produced by [`keygen`] / [`keygen_in`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct OtaKeygenOutcome {
    /// Discriminator (`"ota_keygen"`).
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// Lowercase 64-hex-digit Ed25519 public key.
    pub public_key: String,
    /// Path where the owner-only private signing key was saved.
    pub key_path: PathBuf,
    /// Path to the updated `Water.toml`.
    pub water_toml_path: PathBuf,
    /// Optional manifest URL persisted in `Water.toml`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_url: Option<String>,
}

/// Output produced by [`publish_ota_bundle`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[non_exhaustive]
pub struct OtaPublishOutcome {
    /// Discriminator (`"ota_publish"`).
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// Monotonic bundle version.
    pub version: u64,
    /// Runtime fingerprint validated against the compiled binary requirement.
    pub runtime: String,
    /// Destination path of the published bundle file.
    pub bundle_path: PathBuf,
    /// Destination path of the signed `manifest.json`.
    pub manifest_path: PathBuf,
    /// SHA-256 digest of the published bundle bytes (lowercase hex).
    pub sha256: String,
    /// Byte length of the published bundle file.
    pub size: u64,
    /// Ed25519 signature over `BundleManifest::signed_bytes` (lowercase hex).
    pub signature: String,
}

/// Directory holding CLI-managed OTA private keys (`~/.water/ota`).
///
/// # Errors
/// Returns an error if the user's home directory cannot be determined.
pub fn ota_keys_dir(host: &Host) -> Result<PathBuf> {
    Ok(water_home_dir(host)?.join(OTA_KEYS_DIR_NAME))
}

/// Expected key file path inside `ota_dir` for `public_key_hex`.
#[must_use]
pub fn ota_key_path(ota_dir: &Path, public_key_hex: &str) -> PathBuf {
    ota_dir.join(format!("{public_key_hex}.key"))
}

/// Generates a fresh Ed25519 signing key using OS entropy.
///
/// # Errors
/// Returns an error if OS entropy is unavailable.
pub fn generate_signing_key() -> Result<SigningKey> {
    let mut seed = [0_u8; 32];
    getrandom::fill(&mut seed)
        .map_err(|error| eyre::eyre!("failed to read OS entropy: {error}"))?;
    Ok(SigningKey::from_bytes(&seed))
}

/// Parses a 64-hex-digit Ed25519 verifying key and checks curve validity.
///
/// # Errors
/// Returns an error if `text` is not 32 hex bytes or not a valid Ed25519 point.
pub fn parse_public_key_hex(text: &str) -> Result<[u8; 32]> {
    let bytes = decode_hex_32(text.trim(), "OTA public key")?;
    VerifyingKey::from_bytes(&bytes)
        .map_err(|error| eyre::eyre!("invalid Ed25519 OTA public key: {error}"))?;
    Ok(bytes)
}

/// Parses a 64-hex-digit Ed25519 signing key seed.
///
/// # Errors
/// Returns an error if `text` is not 32 hex bytes.
pub fn parse_signing_key_hex(text: &str) -> Result<SigningKey> {
    let seed = decode_hex_32(text.trim(), "OTA signing key")?;
    Ok(SigningKey::from_bytes(&seed))
}

fn decode_hex_32(text: &str, label: &str) -> Result<[u8; 32]> {
    let raw = hex::decode(text).with_context(|| format!("{label} must be hexadecimal text"))?;
    let bytes: [u8; 32] = raw.try_into().map_err(|vec: Vec<u8>| {
        eyre::eyre!(
            "{label} must be 32 bytes (64 hex digits), found {} bytes",
            vec.len()
        )
    })?;
    Ok(bytes)
}

/// Generates a new Ed25519 key pair for `project_root`, storing the private key
/// under `host`'s `~/.water/ota/` with owner-only permissions and recording the
/// public key in `Water.toml`.
///
/// # Errors
/// Returns an error if `Water.toml` already defines a public key without
/// `force`, if OS entropy fails, or if the key or manifest cannot be written.
pub async fn keygen(
    host: &Host,
    project_root: &Path,
    manifest_url: Option<String>,
    force: bool,
) -> Result<OtaKeygenOutcome> {
    let ota_dir = ota_keys_dir(host)?;
    keygen_in(project_root, &ota_dir, manifest_url, force).await
}

/// Testable core of [`keygen`] operating against an explicit key directory.
///
/// # Errors
/// Returns an error if `Water.toml` cannot be opened/saved, a key already
/// exists without `force`, or key generation/writing fails.
pub async fn keygen_in(
    project_root: &Path,
    ota_dir: &Path,
    manifest_url: Option<String>,
    force: bool,
) -> Result<OtaKeygenOutcome> {
    let mut manifest = Manifest::open(project_root.join("Water.toml")).await?;
    if !force
        && manifest
            .ota()
            .and_then(OtaConfig::public_key)
            .is_some_and(|key| !key.trim().is_empty())
    {
        bail!(
            "Water.toml already declares [ota].public_key; pass --force to rotate the OTA signing key"
        );
    }

    let signing_key = generate_signing_key()?;
    let public_key_hex = hex::encode(signing_key.verifying_key().to_bytes());
    let key_path = ota_key_path(ota_dir, &public_key_hex);
    let seed_hex = format!("{}\n", hex::encode(signing_key.to_bytes()));

    let ota_dir_owned = ota_dir.to_path_buf();
    let key_path_owned = key_path.clone();
    smol::unblock(move || {
        write_private_key_file(&ota_dir_owned, &key_path_owned, &seed_hex, force)
    })
    .await?;

    let mut ota = manifest.ota().cloned().unwrap_or_default();
    ota.set_public_key(Some(public_key_hex.clone()));
    if let Some(url) = manifest_url.as_ref() {
        ota.set_manifest_url(Some(url.clone()));
    }
    let resolved_url = ota.manifest_url().map(ToOwned::to_owned);
    manifest.set_ota(Some(ota));
    manifest.save(project_root).await?;

    Ok(OtaKeygenOutcome {
        kind: "ota_keygen",
        public_key: public_key_hex,
        key_path,
        water_toml_path: project_root.join("Water.toml"),
        manifest_url: resolved_url,
    })
}

fn write_private_key_file(
    ota_dir: &Path,
    key_path: &Path,
    contents: &str,
    force: bool,
) -> Result<()> {
    std::fs::create_dir_all(ota_dir)
        .with_context(|| format!("failed to create OTA key directory {}", ota_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(ota_dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to restrict permissions on {}", ota_dir.display()))?;
    }

    let mut options = OpenOptions::new();
    options.write(true);
    if force {
        options.create(true).truncate(true);
    } else {
        options.create_new(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }

    let mut file = options
        .open(key_path)
        .with_context(|| format!("failed to create OTA private key {}", key_path.display()))?;
    file.write_all(contents.as_bytes())
        .with_context(|| format!("failed to write OTA private key {}", key_path.display()))?;
    file.sync_all()
        .with_context(|| format!("failed to flush OTA private key {}", key_path.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(key_path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to restrict permissions on {}", key_path.display()))?;
    }
    Ok(())
}

/// Loads the Ed25519 signing key from `signing_key_env` (defaulting to
/// [`DEFAULT_SIGNING_KEY_ENV`]) or `ota_dir` and verifies its public key equals
/// `expected_public_key`.
///
/// # Errors
/// Returns an error if no key is configured, permissions are too permissive, or
/// the loaded key's verifying key differs from `expected_public_key`.
pub async fn load_signing_key(
    host: &Host,
    ota_dir: &Path,
    expected_public_key: &[u8; 32],
    signing_key_env: Option<&str>,
) -> Result<SigningKey> {
    let env_name = signing_key_env.unwrap_or(DEFAULT_SIGNING_KEY_ENV);
    let signing_key = if let Some(env_value) = host.env(env_name)
        && !env_value.is_empty()
    {
        let text = env_value
            .to_str()
            .ok_or_else(|| eyre::eyre!("environment variable `{env_name}` is not valid UTF-8"))?;
        parse_signing_key_hex(text)
            .with_context(|| format!("invalid signing key in `{env_name}`"))?
    } else {
        let key_path = ota_key_path(ota_dir, &hex::encode(expected_public_key));
        if !key_path.is_file() {
            bail!(
                "missing OTA signing key at {} (and `{env_name}` is unset); run `water ota keygen` or set `{env_name}`",
                key_path.display()
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let metadata = fs::metadata(&key_path).await?;
            let mode = metadata.permissions().mode() & 0o777;
            if (mode & 0o077) != 0 {
                bail!(
                    "OTA private key {} has permissive mode {:03o}; run `chmod 600 {}`",
                    key_path.display(),
                    mode,
                    key_path.display()
                );
            }
        }
        let text = fs::read_to_string(&key_path)
            .await
            .with_context(|| format!("failed to read OTA private key {}", key_path.display()))?;
        parse_signing_key_hex(&text)
            .with_context(|| format!("invalid signing key in {}", key_path.display()))?
    };

    let actual_public = signing_key.verifying_key().to_bytes();
    if actual_public != *expected_public_key {
        bail!(
            "OTA signing key public key `{}` does not match Water.toml [ota].public_key `{}`",
            hex::encode(actual_public),
            hex::encode(expected_public_key)
        );
    }
    Ok(signing_key)
}

/// Validates that `bundle_manifest` satisfies every constraint declared in the
/// binary's `requirement` manifest before signing.
///
/// # Errors
/// Returns an error naming the mismatched runtime fingerprint, missing mounted
/// module, or both expected and found props contract hashes.
pub fn verify_bundle_matches_requirement(
    requirement: &TsRequirementManifest,
    bundle_manifest: &BundleManifest,
) -> Result<()> {
    if bundle_manifest.runtime() != requirement.runtime {
        bail!(
            "runtime fingerprint mismatch: binary requires `{}`, bundle declares `{}`",
            requirement.runtime,
            bundle_manifest.runtime()
        );
    }
    for required in &requirement.modules {
        let Some(found_hash) = bundle_manifest.modules().get(&required.module) else {
            bail!(
                "bundle manifest is missing mounted module `{}` (binary requires contract `{}`)",
                required.module,
                required.contract_hash
            );
        };
        if *found_hash != required.contract_hash {
            bail!(
                "props contract hash mismatch for module `{}`: binary requires `{}`, bundle provides `{}`",
                required.module,
                required.contract_hash,
                found_hash
            );
        }
    }
    Ok(())
}

/// Signs `manifest.signed_bytes()` with `signing_key` and checks the resulting
/// signature using [`VerifyingKey::verify_strict`].
///
/// # Errors
/// Returns an error if strict self-verification fails.
pub fn sign_bundle_manifest(
    manifest: BundleManifest,
    signing_key: &SigningKey,
) -> Result<SignedManifest> {
    let bytes = manifest.signed_bytes();
    let signature = signing_key.sign(&bytes);
    let sig_bytes = signature.to_bytes();
    signing_key
        .verifying_key()
        .verify_strict(&bytes, &Signature::from_bytes(&sig_bytes))
        .map_err(|error| eyre::eyre!("signed OTA manifest failed strict verification: {error}"))?;
    Ok(SignedManifest::new(manifest, HexBytes::new(sig_bytes)))
}

/// Inputs for [`publish_ota_bundle`].
#[derive(Debug, Clone, Copy)]
pub struct PublishBundleRequest<'a> {
    /// Opened project owning `Water.toml` (`[ota].public_key`).
    pub project: &'a Project,
    /// Binary requirement manifest to validate against before signing.
    pub requirement: &'a TsRequirementManifest,
    /// Path to the built JS bundle file on disk.
    pub bundle_path: &'a Path,
    /// Path to the unsigned `BundleManifest` JSON produced beside the bundle.
    pub bundle_manifest_path: &'a Path,
    /// Output directory where the bundle and signed `manifest.json` are written.
    pub out_dir: &'a Path,
    /// Optional environment variable holding the 64-hex signing seed in CI.
    pub signing_key_env: Option<&'a str>,
}

/// Validates, signs, and writes a bundle + signed `manifest.json` into `request.out_dir`.
///
/// # Errors
/// Returns an error if `[ota].public_key` is missing, the signing key fails to
/// load, the bundle is non-UTF-8 or differs in size/SHA-256 from its manifest,
/// the bundle fails runtime/contract verification against `request.requirement`,
/// or any file cannot be written.
pub async fn publish_ota_bundle(
    host: &Host,
    ota_dir: &Path,
    request: &PublishBundleRequest<'_>,
) -> Result<OtaPublishOutcome> {
    let PublishBundleRequest {
        project,
        requirement,
        bundle_path,
        bundle_manifest_path,
        out_dir,
        signing_key_env,
    } = *request;
    let expected_public_key = project
        .manifest()
        .ota()
        .and_then(|ota| ota.public_key_bytes().transpose())
        .transpose()?
        .ok_or_else(|| {
            eyre::eyre!(
                "Water.toml does not declare [ota].public_key; run `water ota keygen` first"
            )
        })?;
    let signing_key =
        load_signing_key(host, ota_dir, &expected_public_key, signing_key_env).await?;

    let manifest_text = fs::read_to_string(bundle_manifest_path)
        .await
        .with_context(|| {
            format!(
                "failed to read bundle manifest {}",
                bundle_manifest_path.display()
            )
        })?;
    let bundle_manifest = BundleManifest::from_json(&manifest_text).with_context(|| {
        format!(
            "failed to parse bundle manifest JSON {}",
            bundle_manifest_path.display()
        )
    })?;

    verify_bundle_matches_requirement(requirement, &bundle_manifest)?;

    let bundle_bytes = fs::read(bundle_path)
        .await
        .with_context(|| format!("failed to read bundle file {}", bundle_path.display()))?;
    core::str::from_utf8(&bundle_bytes)
        .with_context(|| format!("bundle file {} is not valid UTF-8", bundle_path.display()))?;

    let actual_size = u64::try_from(bundle_bytes.len())
        .map_err(|_| eyre::eyre!("bundle file length exceeds u64"))?;
    let actual_sha256 = Sha256Digest::new(Sha256::digest(&bundle_bytes).into());
    if bundle_manifest.bundle().size() != actual_size {
        bail!(
            "bundle size mismatch for {}: manifest declares {} bytes, file has {} bytes",
            bundle_path.display(),
            bundle_manifest.bundle().size(),
            actual_size
        );
    }
    if *bundle_manifest.bundle().sha256() != actual_sha256 {
        bail!(
            "bundle SHA-256 mismatch for {}: manifest declares `{}`, file has `{}`",
            bundle_path.display(),
            bundle_manifest.bundle().sha256(),
            actual_sha256
        );
    }

    let bundle_dest_rel = resolve_bundle_dest_rel(bundle_manifest.bundle().url(), bundle_path)?;
    let bundle_out = out_dir.join(&bundle_dest_rel);
    let manifest_out = out_dir.join(PUBLISHED_MANIFEST_NAME);

    let signed = sign_bundle_manifest(bundle_manifest, &signing_key)?;
    let version = signed.manifest().version();
    let runtime = signed.manifest().runtime().to_string();
    let sha256_hex = signed.manifest().bundle().sha256().to_string();
    let signature_hex = signed.signature().to_string();
    let manifest_json = signed.to_json();

    if let Some(parent) = bundle_out.parent() {
        fs::create_dir_all(parent).await?;
    }
    fs::create_dir_all(out_dir).await?;
    fs::write(&bundle_out, &bundle_bytes)
        .await
        .with_context(|| format!("failed to write published bundle {}", bundle_out.display()))?;
    fs::write(&manifest_out, manifest_json.as_bytes())
        .await
        .with_context(|| {
            format!(
                "failed to write published signed manifest {}",
                manifest_out.display()
            )
        })?;

    Ok(OtaPublishOutcome {
        kind: "ota_publish",
        version,
        runtime,
        bundle_path: bundle_out,
        manifest_path: manifest_out,
        sha256: sha256_hex,
        size: actual_size,
        signature: signature_hex,
    })
}

/// Validates a `ContractHash` comparison helper unused unless exposed elsewhere.
#[allow(dead_code)]
const fn _contract_hash_size_check(_: ContractHash) {}

fn resolve_bundle_dest_rel(bundle_url: &str, bundle_path: &Path) -> Result<PathBuf> {
    let raw = if bundle_url.contains("://") {
        let trimmed = bundle_url.split('?').next().unwrap_or(bundle_url);
        let tail = trimmed
            .rsplit('/')
            .find(|segment| !segment.is_empty())
            .ok_or_else(|| eyre::eyre!("bundle.url `{bundle_url}` has no file name"))?;
        PathBuf::from(tail)
    } else {
        PathBuf::from(bundle_url)
    };

    if raw.as_os_str().is_empty() || raw.is_absolute() {
        bail!("bundle.url `{bundle_url}` must resolve to a relative file path");
    }
    if raw.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        bail!("bundle.url `{bundle_url}` escapes the output directory");
    }
    if raw.file_name().is_none() {
        let fallback = bundle_path
            .file_name()
            .ok_or_else(|| eyre::eyre!("bundle path {} has no file name", bundle_path.display()))?;
        return Ok(PathBuf::from(fallback));
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use waterui_ts_schema::{BundleFile, RuntimeFingerprint};

    use super::*;
    use crate::ts::RequiredModuleEntry;

    fn sample_requirement() -> TsRequirementManifest {
        TsRequirementManifest {
            runtime: RuntimeFingerprint::new(0x1111_2222_3333_4444, 0x5555_6666_7777_8888),
            modules: vec![
                RequiredModuleEntry {
                    module: "src/views/about.tsx".to_owned(),
                    props: "NoProps".to_owned(),
                    contract_hash: ContractHash(0xaaaa_bbbb_cccc_dddd),
                },
                RequiredModuleEntry {
                    module: "src/views/promo.tsx".to_owned(),
                    props: "PromoProps".to_owned(),
                    contract_hash: ContractHash(0x0123_4567_89ab_cdef),
                },
            ],
        }
    }

    fn sample_bundle_manifest(
        runtime: RuntimeFingerprint,
        promo_hash: u64,
        bundle_bytes: &[u8],
    ) -> BundleManifest {
        BundleManifest::new(
            3,
            runtime,
            BundleFile::new(
                "bundle-3.js",
                u64::try_from(bundle_bytes.len()).expect("len"),
                Sha256Digest::new(Sha256::digest(bundle_bytes).into()),
            ),
            BTreeMap::from([
                (
                    "src/views/about.tsx".to_owned(),
                    ContractHash(0xaaaa_bbbb_cccc_dddd),
                ),
                ("src/views/promo.tsx".to_owned(), ContractHash(promo_hash)),
            ]),
        )
    }

    #[test]
    fn keygen_writes_owner_only_key_and_updates_water_toml() {
        let temp = tempfile::tempdir().expect("tempdir");
        let app_dir = temp.path().join("app");
        let ota_dir = temp.path().join("water-home/ota");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::write(
            app_dir.join("Water.toml"),
            "[package]\nname = \"Demo\"\nbundle_identifier = \"dev.waterui.demo\"\n",
        )
        .unwrap();

        smol::block_on(async {
            let outcome = keygen_in(
                &app_dir,
                &ota_dir,
                Some("https://cdn.example.com/manifest.json".to_owned()),
                false,
            )
            .await
            .expect("first keygen succeeds");
            assert_eq!(outcome.public_key.len(), 64);
            assert!(outcome.key_path.is_file());

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(&outcome.key_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "private key must have owner-only mode 0600");
            }

            let saved = Manifest::open(app_dir.join("Water.toml")).await.unwrap();
            let ota = saved.ota().expect("[ota] recorded in Water.toml");
            assert_eq!(ota.public_key(), Some(outcome.public_key.as_str()));
            assert_eq!(
                ota.manifest_url(),
                Some("https://cdn.example.com/manifest.json")
            );

            // Rotating without --force must refuse cleanly.
            let refused = keygen_in(&app_dir, &ota_dir, None, false)
                .await
                .expect_err("second keygen without --force must fail");
            assert!(refused.to_string().contains("--force"));

            // Rotating with --force writes a new keypair.
            let rotated = keygen_in(&app_dir, &ota_dir, None, true)
                .await
                .expect("keygen --force succeeds");
            assert_ne!(rotated.public_key, outcome.public_key);
        });
    }

    #[test]
    fn load_signing_key_supports_env_and_rejects_mismatch_or_loose_permissions() {
        let temp = tempfile::tempdir().expect("tempdir");
        let ota_dir = temp.path().join("ota");
        let key = generate_signing_key().expect("signing key");
        let pub_bytes = key.verifying_key().to_bytes();
        let seed_hex = hex::encode(key.to_bytes());
        let other = generate_signing_key().expect("other key");
        let other_hex = hex::encode(other.to_bytes());

        let env_name = "WATERUI_TEST_OTA_KEY";
        let host_with_key = Host::current().with_env(env_name, &seed_hex);
        let loaded = smol::block_on(load_signing_key(
            &host_with_key,
            &ota_dir,
            &pub_bytes,
            Some(env_name),
        ))
        .expect("load signing key from env");
        assert_eq!(loaded.verifying_key().to_bytes(), pub_bytes);

        let host_wrong_key = Host::current().with_env(env_name, &other_hex);
        let mismatch = smol::block_on(load_signing_key(
            &host_wrong_key,
            &ota_dir,
            &pub_bytes,
            Some(env_name),
        ))
        .expect_err("mismatched env signing key must fail");
        assert!(mismatch.to_string().contains(&hex::encode(pub_bytes)));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let key_path = ota_key_path(&ota_dir, &hex::encode(pub_bytes));
            write_private_key_file(&ota_dir, &key_path, &seed_hex, false).unwrap();
            std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
            let host_no_env = Host::current().with_env(env_name, "");
            let err = smol::block_on(load_signing_key(
                &host_no_env,
                &ota_dir,
                &pub_bytes,
                Some(env_name),
            ))
            .expect_err("group/world-readable key file must be refused");
            assert!(err.to_string().contains("chmod 600"));
        }
    }

    #[test]
    fn requirement_check_names_module_and_both_hashes_on_mismatch() {
        let req = sample_requirement();
        let bytes = b"console.log('hi');\n";

        let wrong_contract = sample_bundle_manifest(req.runtime, 0xdead_beef_cafe_babe, bytes);
        let err = verify_bundle_matches_requirement(&req, &wrong_contract)
            .expect_err("contract mismatch must fail");
        let msg = err.to_string();
        assert!(msg.contains("src/views/promo.tsx"), "{msg}");
        assert!(msg.contains("0123456789abcdef"), "{msg}");
        assert!(msg.contains("deadbeefcafebabe"), "{msg}");

        let wrong_runtime =
            sample_bundle_manifest(RuntimeFingerprint::new(1, 2), 0x0123_4567_89ab_cdef, bytes);
        let err = verify_bundle_matches_requirement(&req, &wrong_runtime)
            .expect_err("runtime mismatch must fail");
        assert!(err.to_string().contains(&req.runtime.to_string()));
    }

    #[test]
    fn sign_and_verify_strict_matches_runtime_ota_verifier() {
        let req = sample_requirement();
        let bytes = b"globalThis.__waterui = true;\n";
        let manifest = sample_bundle_manifest(req.runtime, 0x0123_4567_89ab_cdef, bytes);
        verify_bundle_matches_requirement(&req, &manifest).expect("matching requirement");

        let signing_key = generate_signing_key().expect("key");
        let other_key = generate_signing_key().expect("other key");
        let signed = sign_bundle_manifest(manifest, &signing_key).expect("sign manifest");
        let json = signed.to_json();
        let reparsed = SignedManifest::from_json(&json).expect("reparse published manifest.json");

        let sig = Signature::from_bytes(reparsed.signature().as_bytes());
        signing_key
            .verifying_key()
            .verify_strict(&reparsed.manifest().signed_bytes(), &sig)
            .expect("embedded verifying key accepts published manifest strictly");
        assert!(
            other_key
                .verifying_key()
                .verify_strict(&reparsed.manifest().signed_bytes(), &sig)
                .is_err(),
            "different verifying key must reject published manifest"
        );
    }
}
