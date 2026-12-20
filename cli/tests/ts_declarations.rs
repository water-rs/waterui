//! Integration tests for compiled-`.rlib` TypeScript mount discovery,
//! requirement manifest generation, and `.d.ts` declaration emission.

use std::path::{Path, PathBuf};

use cargo_metadata::Message;
use waterui_cli::artifact_symbols::ArtifactSymbols;
use waterui_cli::project::{ManagedBackends, Project};
use waterui_cli::toolchain::Host;
use waterui_cli::ts::{
    MountedModuleSchema, TsBuildMetadata, build_components_catalog_report,
    prepare_project_ts_artifacts, read_project_ts_catalog, sync_leaf_ts_requirement,
};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("cli lives inside the workspace root")
        .to_path_buf()
}

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/ts_mounts")
}

fn stage_ts_mounts_crate(workspace: &Path) -> tempfile::TempDir {
    let staged = tempfile::tempdir().expect("tempdir for ts_mounts fixture");
    let root = staged.path();
    std::fs::copy(workspace.join("Cargo.lock"), root.join("Cargo.lock"))
        .expect("seed offline fixture resolution");
    std::fs::create_dir_all(root.join("src")).expect("create staged src/");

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
    std::fs::write(root.join("Cargo.toml"), manifest).expect("write staged Cargo.toml");
    std::fs::copy(fixture_dir().join("src/lib.rs"), root.join("src/lib.rs"))
        .expect("copy fixture src/lib.rs");
    staged
}

fn build_fixture_rlib(staged: &Path, target_dir: &Path, features: &str) -> ArtifactSymbols {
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
    let output = cmd.output().expect("run cargo rustc on ts_mounts fixture");
    assert!(
        output.status.success(),
        "ts_mounts fixture ({features}) failed to compile:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let rlib = Message::parse_stream(output.stdout.as_slice())
        .map(|msg| msg.expect("valid cargo json message"))
        .find_map(|msg| match msg {
            Message::CompilerArtifact(artifact) if artifact.target.name == "ts_mounts_fixture" => {
                artifact
                    .filenames
                    .into_iter()
                    .find(|path| path.extension() == Some("rlib"))
                    .map(cargo_metadata::camino::Utf8PathBuf::into_std_path_buf)
            }
            _ => None,
        })
        .expect("cargo rustc must report ts_mounts_fixture .rlib artifact");

    ArtifactSymbols::read(&rlib).expect("decode compiled fixture .rlib symbols")
}

#[test]
fn three_rlib_join_writes_manifest_and_dts_matching_expected() {
    let workspace = workspace_root();
    let staged = stage_ts_mounts_crate(&workspace);
    let target_dir = staged.path().join("target");

    let app_syms = build_fixture_rlib(staged.path(), &target_dir, "role_app");
    let ts_syms = build_fixture_rlib(staged.path(), &target_dir, "role_ts");
    let internal_syms = build_fixture_rlib(staged.path(), &target_dir, "role_internal");

    let metadata = TsBuildMetadata::from_artifacts(&app_syms, &internal_syms, &ts_syms)
        .expect("join TS metadata across app + waterui-internal + waterui-ts rlibs");
    assert!(metadata.uses_ts());
    assert_eq!(
        metadata
            .modules()
            .iter()
            .map(MountedModuleSchema::module)
            .collect::<Vec<_>>(),
        vec!["src/views/about.tsx", "src/views/promo.tsx"]
    );

    let out_root = tempfile::tempdir().expect("tempdir for outputs");
    let leaf_dir = out_root.path().join("leaf");
    let decls_dir = out_root.path().join("ts-decls");
    let project_root = out_root.path().join("app");
    std::fs::create_dir_all(&project_root).expect("create project root");

    let (requirement_json, requirement_rs, generated) = smol::block_on(async {
        sync_leaf_ts_requirement(&leaf_dir, &metadata).await?;
        let generated = metadata
            .generate_declarations(&decls_dir, Some(&project_root))
            .await?;
        let json = std::fs::read_to_string(leaf_dir.join("requirement.json"))?;
        let rs = std::fs::read_to_string(leaf_dir.join("src/ts_requirement.rs"))?;
        Ok::<_, eyre::Report>((json, rs, generated))
    })
    .expect("generate TS requirement manifest and .d.ts declarations");

    let paths = generated.tsconfig_paths(Some(&project_root));
    assert!(paths.contains_key("waterui"));
    assert!(paths.contains_key("waterui/jsx-runtime"));
    assert!(paths.contains_key("@waterui/mounts/*"));

    let about_dts = std::fs::read_to_string(&generated.module_files["src/views/about.tsx"])
        .expect("read generated about.d.ts");
    let promo_dts = std::fs::read_to_string(&generated.module_files["src/views/promo.tsx"])
        .expect("read generated promo.d.ts");
    let index_dts =
        std::fs::read_to_string(&generated.waterui_index).expect("read generated index.d.ts");
    let jsx_dts = std::fs::read_to_string(&generated.waterui_jsx_runtime)
        .expect("read generated jsx-runtime.d.ts");
    let mount_checks = std::fs::read_to_string(
        generated
            .mount_checks
            .as_ref()
            .expect("mount-checks.ts must be generated when mounts are present"),
    )
    .expect("read mount-checks.ts");

    assert!(
        about_dts.contains("export type ModuleDefaultExport = (props: Props) => Element;")
            && promo_dts.contains("export type ModuleDefaultExport = (props: Props) => Element;")
    );
    assert!(
        mount_checks.contains("const _verifyMount0: (props: Props0) => Element = Module0;")
            && mount_checks.contains("const _verifyMount1: (props: Props1) => Element = Module1;")
    );
    assert!(requirement_rs.contains("pub const REQUIREMENT: Requirement = Requirement::new("));

    let catalog = metadata.catalog().expect("decoded host catalog");
    let catalog_report =
        build_components_catalog_report(catalog).expect("render components catalog JSON");
    assert_eq!(catalog_report.kind, "components");
    assert_eq!(catalog_report.components[0].name, "VStack");
    assert_eq!(catalog_report.modifiers[0].name, "padding");
    assert_eq!(catalog_report.modifiers[0].signature, "boolean | number");

    let expected_dir = fixture_dir().join("expected");
    if std::env::var_os("UPDATE_TS_EXPECTED").is_some() {
        std::fs::create_dir_all(&expected_dir).expect("create expected dir");
        std::fs::write(expected_dir.join("requirement.json"), &requirement_json).unwrap();
        std::fs::write(expected_dir.join("about.d.ts"), &about_dts).unwrap();
        std::fs::write(expected_dir.join("promo.d.ts"), &promo_dts).unwrap();
        std::fs::write(expected_dir.join("index.d.ts"), &index_dts).unwrap();
        std::fs::write(expected_dir.join("jsx-runtime.d.ts"), &jsx_dts).unwrap();
    } else {
        assert_eq!(
            requirement_json,
            std::fs::read_to_string(expected_dir.join("requirement.json"))
                .expect("expected/requirement.json"),
            "requirement.json mismatch"
        );
        assert_eq!(
            about_dts,
            std::fs::read_to_string(expected_dir.join("about.d.ts")).expect("expected/about.d.ts"),
            "about.d.ts mismatch"
        );
        assert_eq!(
            promo_dts,
            std::fs::read_to_string(expected_dir.join("promo.d.ts")).expect("expected/promo.d.ts"),
            "promo.d.ts mismatch"
        );
        assert_eq!(
            index_dts,
            std::fs::read_to_string(expected_dir.join("index.d.ts")).expect("expected/index.d.ts"),
            "index.d.ts mismatch"
        );
        assert_eq!(
            jsx_dts,
            std::fs::read_to_string(expected_dir.join("jsx-runtime.d.ts"))
                .expect("expected/jsx-runtime.d.ts"),
            "jsx-runtime.d.ts mismatch"
        );
    }
}

#[test]
fn adding_rust_props_field_changes_dts_and_contract_hash_without_source_parsing() {
    let workspace = workspace_root();
    let staged = stage_ts_mounts_crate(&workspace);
    let target_dir = staged.path().join("target");

    let app_base = build_fixture_rlib(staged.path(), &target_dir, "role_app");
    let app_extra = build_fixture_rlib(staged.path(), &target_dir, "role_app,extra_field");
    let ts_syms = build_fixture_rlib(staged.path(), &target_dir, "role_ts");
    let internal_syms = build_fixture_rlib(staged.path(), &target_dir, "role_internal");

    let base_meta = TsBuildMetadata::from_artifacts(&app_base, &internal_syms, &ts_syms)
        .expect("decode base TS metadata");
    let extra_meta = TsBuildMetadata::from_artifacts(&app_extra, &internal_syms, &ts_syms)
        .expect("decode extra_field TS metadata");

    let base_manifest = base_meta.requirement_manifest().expect("base manifest");
    let extra_manifest = extra_meta.requirement_manifest().expect("extra manifest");

    assert_eq!(
        base_manifest.modules[0], extra_manifest.modules[0],
        "about.tsx contract hash must stay identical"
    );
    assert_ne!(
        base_manifest.modules[1].contract_hash, extra_manifest.modules[1].contract_hash,
        "promo.tsx contract hash must change when a Rust props field is added"
    );

    let decls_base = tempfile::tempdir().expect("tempdir base decls");
    let decls_extra = tempfile::tempdir().expect("tempdir extra decls");
    let (gen_base, gen_extra) = smol::block_on(async {
        let a = base_meta
            .generate_declarations(decls_base.path(), None)
            .await?;
        let b = extra_meta
            .generate_declarations(decls_extra.path(), None)
            .await?;
        Ok::<_, eyre::Report>((a, b))
    })
    .expect("generate declarations before/after field addition");

    let promo_before =
        std::fs::read_to_string(&gen_base.module_files["src/views/promo.tsx"]).unwrap();
    let promo_after =
        std::fs::read_to_string(&gen_extra.module_files["src/views/promo.tsx"]).unwrap();
    assert!(!promo_before.contains("subtitle"));
    assert!(promo_after.contains("  subtitle?: string | null;"));

    // Verify cleanup when an app has no TS mounts (`uses_ts() == false`).
    let leaf = decls_base.path().join("leaf");
    smol::block_on(async {
        sync_leaf_ts_requirement(&leaf, &base_meta).await?;
        assert!(leaf.join("requirement.json").is_file());
        assert!(leaf.join("src/ts_requirement.rs").is_file());
        sync_leaf_ts_requirement(&leaf, &TsBuildMetadata::empty()).await?;
        assert!(!leaf.join("requirement.json").exists());
        assert!(!leaf.join("src/ts_requirement.rs").exists());
        Ok::<_, eyre::Report>(())
    })
    .expect("sync_leaf_ts_requirement cleans up when uses_ts is false");
}

#[test]
#[ignore = "compiles the full workspace waterui crate with the ts feature"]
fn workspace_waterui_tsx_host_rlib_roundtrip() {
    let workspace = workspace_root();
    let temp = tempfile::tempdir().expect("tempdir for real waterui ts app");
    let app_dir = temp.path();
    std::fs::create_dir_all(app_dir.join("src/views")).expect("create src/views");

    let patches = waterui_cli::framework::checkout_patch_tables(&workspace)
        .expect("read workspace patch tables");
    let patch_toml = toml::to_string(&patches).expect("serialize workspace patches");
    let workspace_path = toml::Value::String(workspace.to_string_lossy().into_owned()).to_string();
    let manifest = format!(
        r#"[package]
name = "ts-e2e-app"
version = "0.1.0"
edition = "2024"
publish = false

[workspace]

[lib]
crate-type = ["rlib"]

[dependencies]
waterui = {{ path = {workspace_path}, default-features = false, features = ["ts"] }}

{patch_toml}
"#
    );
    std::fs::write(app_dir.join("Cargo.toml"), manifest).expect("write app Cargo.toml");
    std::fs::copy(workspace.join("Cargo.lock"), app_dir.join("Cargo.lock"))
        .expect("seed Cargo.lock");
    std::fs::write(
        app_dir.join("Water.toml"),
        format!(
            "waterui_path = {workspace_path}\n\n[package]\nname = \"TsE2eApp\"\nbundle_identifier = \"dev.waterui.tse2eapp\"\n"
        ),
    )
    .expect("write Water.toml");
    std::fs::write(
        app_dir.join("src/views/about.tsx"),
        "export default function About() { return null as any; }\n",
    )
    .expect("write about.tsx");
    std::fs::write(
        app_dir.join("src/views/promo.tsx"),
        "export default function Promo(props: { title: string }) { return null as any; }\n",
    )
    .expect("write promo.tsx");
    std::fs::write(
        app_dir.join("src/lib.rs"),
        r#"use waterui::{TsProps, tsx};

#[derive(TsProps)]
pub struct PromoProps {
    pub title: String,
    pub count: u32,
}

pub fn render_views() {
    let _ = tsx!("views/about.tsx");
    let _ = tsx!(
        "views/promo.tsx",
        PromoProps {
            title: String::from("hello"),
            count: 7,
        }
    );
}
"#,
    )
    .expect("write src/lib.rs");

    let host = Host::current();
    let leaf_dir = app_dir.join(".leaf");
    let decls_dir = app_dir.join(".ts-decls");
    let meta = smol::block_on(async {
        let project = Project::open(&host, app_dir, ManagedBackends::NONE).await?;
        prepare_project_ts_artifacts(&project, &[], Some(&leaf_dir), Some(&decls_dir)).await
    })
    .expect("build host rlib and prepare real TS artifacts");

    assert!(meta.uses_ts());
    assert_eq!(meta.modules().len(), 2);
    assert!(meta.catalog().is_some());
    assert!(leaf_dir.join("requirement.json").is_file());
    assert!(decls_dir.join("waterui/index.d.ts").is_file());
    assert!(decls_dir.join("modules/src/views/promo.d.ts").is_file());

    let report = smol::block_on(async {
        let project = Project::open(&host, app_dir, ManagedBackends::NONE).await?;
        let catalog = read_project_ts_catalog(&project, &[]).await?;
        build_components_catalog_report(&catalog)
    })
    .expect("read catalog from host rlib and build components report");
    assert_eq!(report.kind, "components");
    assert!(report.components.iter().any(|c| c.name == "VStack"));
    assert!(report.modifiers.iter().any(|m| m.name == "padding"));
}
