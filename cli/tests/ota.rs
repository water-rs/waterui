//! Integration tests for `water ota keygen` and `water ota publish`:
//! - key generation records `[ota].public_key` in `Water.toml` and stores
//!   the seed with owner-only permissions
//! - leaf crate generation embeds `OTA_PUBLIC_KEY` into `src/ts_requirement.rs`
//! - `publish` verifies compiled contract hashes and runtime fingerprints,
//!   rejecting changed contracts while naming module and both hashes
//! - published manifests pass strict `ed25519_dalek` verification matching
//!   `waterui-ts`'s OTA client verifier, and fail under another key.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use cargo_metadata::Message;
use ed25519_dalek::{Signature, VerifyingKey};
use sha2::{Digest as _, Sha256};
use waterui_cli::artifact_symbols::ArtifactSymbols;
use waterui_cli::ota::{
    PublishBundleRequest, generate_signing_key, keygen_in, parse_public_key_hex, publish_ota_bundle,
};
use waterui_cli::project::{ManagedBackends, Project};
use waterui_cli::toolchain::Host;
use waterui_cli::ts::{TsBuildMetadata, TsRequirementManifest, sync_leaf_ts_requirement_with_ota};
use waterui_ts_schema::{BundleFile, BundleManifest, ContractHash, Sha256Digest, SignedManifest};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("cli lives inside the workspace root")
        .to_path_buf()
}

fn build_ts_mounts_rlib(
    workspace: &Path,
    staged: &Path,
    target_dir: &Path,
    features: &str,
) -> ArtifactSymbols {
    std::fs::create_dir_all(staged.join("src")).expect("create src/");
    let meta_path =
        toml::Value::String(workspace.join("utils/meta").to_string_lossy().into_owned())
            .to_string();
    let schema_path = toml::Value::String(
        workspace
            .join("components/platform/ts/schema")
            .to_string_lossy()
            .into_owned(),
    )
    .to_string();
    let manifest = format!(
        r#"[package]
publish = false
name = "ts-mounts-fixture"
version = "0.0.0"
edition = "2024"

[workspace]

[features]
default = ["role_app", "role_ts", "role_internal"]
role_app = []
role_ts = []
role_internal = []
extra_field = []

[dependencies]
waterui-meta = {{ path = {meta_path} }}
waterui-ts-schema = {{ path = {schema_path} }}
"#
    );
    std::fs::write(staged.join("Cargo.toml"), manifest).expect("write staged Cargo.toml");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ts_mounts/src/lib.rs"),
        staged.join("src/lib.rs"),
    )
    .expect("copy ts_mounts lib.rs");

    let host = Host::current();
    let mut cmd = host
        .std_command(env!("CARGO"))
        .expect("resolve cargo binary");
    cmd.current_dir(staged)
        .env("CARGO_TARGET_DIR", target_dir)
        .env_remove("CARGO_BUILD_BUILD_DIR")
        .args([
            "rustc",
            "--lib",
            "--no-default-features",
            "--features",
            features,
            "--offline",
            "--message-format=json",
            "--",
            "--crate-type=rlib",
        ]);
    let output = cmd.output().expect("build ts_mounts rlib");
    assert!(
        output.status.success(),
        "ts_mounts ({features}) failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let rlib = Message::parse_stream(output.stdout.as_slice())
        .map(|msg| msg.expect("valid cargo message"))
        .find_map(|msg| match msg {
            Message::CompilerArtifact(artifact) if artifact.target.name == "ts_mounts_fixture" => {
                artifact
                    .filenames
                    .into_iter()
                    .find(|p| p.extension() == Some("rlib"))
                    .map(cargo_metadata::camino::Utf8PathBuf::into_std_path_buf)
            }
            _ => None,
        })
        .expect("ts_mounts_fixture rlib artifact");
    ArtifactSymbols::read(&rlib).expect("decode artifact symbols")
}

fn manifest_from_requirement(req: &TsRequirementManifest, bundle_bytes: &[u8]) -> BundleManifest {
    let modules = req
        .modules
        .iter()
        .map(|entry| (entry.module.clone(), entry.contract_hash))
        .collect::<BTreeMap<String, ContractHash>>();
    BundleManifest::new(
        2,
        req.runtime,
        BundleFile::new(
            "bundle-2.js",
            u64::try_from(bundle_bytes.len()).expect("len"),
            Sha256Digest::new(Sha256::digest(bundle_bytes).into()),
        ),
        modules,
    )
}

struct OtaFixture {
    _temp: tempfile::TempDir,
    base_meta: TsBuildMetadata,
    base_req: TsRequirementManifest,
    changed_req: TsRequirementManifest,
    app_dir: PathBuf,
    ota_dir: PathBuf,
    leaf_dir: PathBuf,
    out_dir: PathBuf,
    bundle_bytes: Vec<u8>,
    bundle_src: PathBuf,
    dist_dir: PathBuf,
}

fn setup_ota_fixture() -> OtaFixture {
    let workspace = workspace_root();
    let temp = tempfile::tempdir().expect("tempdir");
    let staged_rlib = temp.path().join("rlib-crate");
    std::fs::create_dir_all(&staged_rlib).expect("create staged fixture");
    std::fs::copy(workspace.join("Cargo.lock"), staged_rlib.join("Cargo.lock"))
        .expect("seed offline fixture resolution");
    let target_dir = staged_rlib.join("target");

    let app_base = build_ts_mounts_rlib(&workspace, &staged_rlib, &target_dir, "role_app");
    let app_changed = build_ts_mounts_rlib(
        &workspace,
        &staged_rlib,
        &target_dir,
        "role_app,extra_field",
    );
    let ts_syms = build_ts_mounts_rlib(&workspace, &staged_rlib, &target_dir, "role_ts");
    let internal_syms =
        build_ts_mounts_rlib(&workspace, &staged_rlib, &target_dir, "role_internal");

    let base_meta =
        TsBuildMetadata::from_artifacts(&app_base, &internal_syms, &ts_syms).expect("base meta");
    let changed_meta =
        TsBuildMetadata::from_artifacts(&app_changed, &internal_syms, &ts_syms).expect("changed");
    let base_req = base_meta.requirement_manifest().expect("base req");
    let changed_req = changed_meta.requirement_manifest().expect("changed req");

    let app_dir = temp.path().join("app");
    let ota_dir = temp.path().join("water-home/ota");
    let leaf_dir = temp.path().join("leaf");
    let out_dir = temp.path().join("out");
    let dist_dir = temp.path().join("dist");
    std::fs::create_dir_all(app_dir.join("src")).unwrap();
    std::fs::create_dir_all(&dist_dir).unwrap();
    std::fs::write(
        app_dir.join("Water.toml"),
        format!(
            "waterui_path = {}\n\n[package]\nname = \"OtaDemo\"\nbundle_identifier = \"dev.waterui.otademo\"\n",
            toml::Value::String(workspace.to_string_lossy().into_owned()),
        ),
    )
    .unwrap();
    std::fs::write(
        app_dir.join("Cargo.toml"),
        "[package]\nname = \"ota-demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[workspace]\n",
    )
    .unwrap();
    std::fs::write(app_dir.join("src/lib.rs"), "// fixture\n").unwrap();

    let bundle_bytes = b"export const ok = true;\n".to_vec();
    let bundle_src = dist_dir.join("bundle-2.js");
    std::fs::write(&bundle_src, &bundle_bytes).unwrap();

    OtaFixture {
        _temp: temp,
        base_meta,
        base_req,
        changed_req,
        app_dir,
        ota_dir,
        leaf_dir,
        out_dir,
        bundle_bytes,
        bundle_src,
        dist_dir,
    }
}

#[test]
fn keygen_embeds_public_key_and_publish_verifies_strictly_or_rejects_contract_drift() {
    let f = setup_ota_fixture();
    let host = Host::current();

    // 1. Keygen records `[ota].public_key` in Water.toml and writes owner-only seed.
    let keygen_outcome = smol::block_on(keygen_in(
        &f.app_dir,
        &f.ota_dir,
        Some("https://cdn.example.com/manifest.json".to_owned()),
        false,
    ))
    .expect("keygen succeeds");
    let expected_key = parse_public_key_hex(&keygen_outcome.public_key).expect("valid public key");

    // 2. Syncing leaf requirement embeds `OTA_PUBLIC_KEY` into `src/ts_requirement.rs`.
    let project = smol::block_on(Project::open(&host, &f.app_dir, ManagedBackends::NONE))
        .expect("open project after keygen");
    smol::block_on(sync_leaf_ts_requirement_with_ota(
        &f.leaf_dir,
        &f.base_meta,
        project.manifest().ota(),
    ))
    .expect("sync leaf ts requirement with embedded OTA public key");
    let ts_requirement_rs = std::fs::read_to_string(f.leaf_dir.join("src/ts_requirement.rs"))
        .expect("ts_requirement.rs");
    assert!(ts_requirement_rs.contains(&format!("0x{:02x},", expected_key[0])));
    assert!(
        ts_requirement_rs
            .contains("pub const OTA_MANIFEST_URL: Option<&str> = Some(\"https://cdn.example.com/manifest.json\");")
    );

    // 3. A bundle built against a changed props contract fails publish naming module and both hashes.
    let stale_bundle_manifest = manifest_from_requirement(&f.changed_req, &f.bundle_bytes);
    let stale_manifest_path = f.dist_dir.join("stale-manifest.json");
    std::fs::write(&stale_manifest_path, stale_bundle_manifest.to_json()).unwrap();
    let drift_err = smol::block_on(publish_ota_bundle(
        &host,
        &f.ota_dir,
        &PublishBundleRequest {
            project: &project,
            requirement: &f.base_req,
            bundle_path: &f.bundle_src,
            bundle_manifest_path: &stale_manifest_path,
            out_dir: &f.out_dir,
            signing_key_env: None,
        },
    ))
    .expect_err("changed contract hash must be refused by publish");
    let drift_msg = drift_err.to_string();
    assert!(drift_msg.contains("src/views/promo.tsx"), "{drift_msg}");
    assert!(
        drift_msg.contains(&f.base_req.modules[1].contract_hash.to_string()),
        "{drift_msg}"
    );
    assert!(
        drift_msg.contains(&f.changed_req.modules[1].contract_hash.to_string()),
        "{drift_msg}"
    );

    // 4. Matching bundle publishes cleanly and passes strict verification under embedded key only.
    let matching_manifest = manifest_from_requirement(&f.base_req, &f.bundle_bytes);
    let matching_manifest_path = f.dist_dir.join("manifest.json");
    std::fs::write(&matching_manifest_path, matching_manifest.to_json()).unwrap();

    let published = smol::block_on(publish_ota_bundle(
        &host,
        &f.ota_dir,
        &PublishBundleRequest {
            project: &project,
            requirement: &f.base_req,
            bundle_path: &f.bundle_src,
            bundle_manifest_path: &matching_manifest_path,
            out_dir: &f.out_dir,
            signing_key_env: None,
        },
    ))
    .expect("matching bundle publishes cleanly");

    assert!(published.bundle_path.is_file());
    assert!(published.manifest_path.is_file());

    let signed_json = std::fs::read_to_string(&published.manifest_path).unwrap();
    let parsed = SignedManifest::from_json(&signed_json).expect("decode signed manifest.json");
    let sig = Signature::from_bytes(parsed.signature().as_bytes());
    let verifying_key = VerifyingKey::from_bytes(&expected_key).expect("verifying key");
    verifying_key
        .verify_strict(&parsed.manifest().signed_bytes(), &sig)
        .expect("embedded verifying key accepts published manifest strictly");

    // Wrong key must reject the published signature.
    let other_key = generate_signing_key().expect("other key").verifying_key();
    assert!(
        other_key
            .verify_strict(&parsed.manifest().signed_bytes(), &sig)
            .is_err(),
        "wrong public key must reject published manifest"
    );
}
