//! TypeScript view artifact metadata, requirement manifests, and `.d.ts`
//! declaration generation.
//!
//! Reads post-expansion compiler ground truth out of compiled `.rlib` / object
//! artifacts via [`ArtifactSymbols`] and `waterui-ts-schema`:
//!
//! - `waterui_meta_tsx_*` from the user crate's library artifact -> mounted modules
//! - `waterui_meta_tsprops_*` from the user + `waterui-ts` artifacts -> props schemas
//! - `waterui_meta_ts_catalog` from `waterui-internal`'s rlib -> component catalog
//! - `waterui_meta_ts_runtime_library` (`waterui-ts`) and
//!   `waterui_meta_ts_runtime_catalog` (`waterui-internal`) -> runtime fingerprint

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use eyre::{Result, WrapErr as _, bail};
use serde::{Deserialize, Serialize};
use smol::fs;
use waterui_ts_schema::{
    Catalog, ChildrenSlot, ContractHash, MODIFIER_ORDER_SENTENCE, MountPoint, RuntimeFingerprint,
    RuntimePart, contract_hash as ts_contract_hash, decode_catalog, owned,
};

use super::project::Project;
use crate::artifact_symbols::{
    ArtifactSymbols, TS_CATALOG_META_NAME, TS_RUNTIME_CATALOG_META_NAME,
    TS_RUNTIME_LIBRARY_META_NAME,
};
use crate::workflows::build::{BuiltTarget, build_host_rlib};

const GENERATED_WATERUI_DIR: &str = "waterui";
const GENERATED_MODULES_DIR: &str = "modules";
const MOUNT_CHECKS_FILE: &str = "mount-checks.ts";
const LEAF_REQUIREMENT_JSON: &str = "requirement.json";
const LEAF_REQUIREMENT_RS: &str = "src/ts_requirement.rs";

/// One mounted TypeScript view module joined with its resolved props contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MountedModuleSchema {
    module: String,
    props_name: String,
    contract_hash: ContractHash,
    schema: owned::Struct,
}

impl MountedModuleSchema {
    /// Creates a joined module schema record.
    #[must_use]
    pub const fn new(
        module: String,
        props_name: String,
        contract_hash: ContractHash,
        schema: owned::Struct,
    ) -> Self {
        Self {
            module,
            props_name,
            contract_hash,
            schema,
        }
    }

    /// Module identifier (forward-slashed `.tsx` path relative to crate root).
    #[must_use]
    pub fn module(&self) -> &str {
        &self.module
    }

    /// Rust props struct name from its resolved `TypeSchema`.
    #[must_use]
    pub fn props_name(&self) -> &str {
        &self.props_name
    }

    /// Hash of the props schema contract.
    #[must_use]
    pub const fn contract_hash(&self) -> ContractHash {
        self.contract_hash
    }

    /// Decoded props struct schema.
    #[must_use]
    pub const fn schema(&self) -> &owned::Struct {
        &self.schema
    }
}

/// Complete TypeScript metadata recovered from compiled library artifacts.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TsBuildMetadata {
    runtime_fingerprint: Option<RuntimeFingerprint>,
    catalog: Option<Catalog>,
    modules: Vec<MountedModuleSchema>,
    schemas: BTreeMap<u64, owned::Schema>,
}

impl TsBuildMetadata {
    /// Empty metadata representing an application that does not use TypeScript.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            runtime_fingerprint: None,
            catalog: None,
            modules: Vec::new(),
            schemas: BTreeMap::new(),
        }
    }

    /// Reads and joins TS mount, props, catalog, and runtime-fingerprint statics
    /// from the built target's app library and linked dependency `.rlib`s.
    ///
    /// # Errors
    /// Returns an error if any artifact cannot be read or decoded, or if a
    /// mounted module lacks its props schema or runtime catalog/fingerprint.
    pub async fn read(built: &BuiltTarget) -> Result<Self> {
        let (app, internal, ts) = futures_util::try_join!(
            built.app_symbols(),
            built.waterui_internal_symbols(),
            built.waterui_ts_symbols()
        )?;
        Self::from_artifacts(&app, &internal, &ts)
    }

    /// Reads only the compiled `waterui_meta_ts_catalog` record from a built target.
    ///
    /// # Errors
    /// Returns an error if artifacts cannot be read, catalog records conflict,
    /// or decoding fails.
    pub async fn read_catalog(built: &BuiltTarget) -> Result<Option<Catalog>> {
        let (app, internal, ts) = futures_util::try_join!(
            built.app_symbols(),
            built.waterui_internal_symbols(),
            built.waterui_ts_symbols()
        )?;
        first_ts_catalog([&internal, &app, &ts])
    }

    /// Decodes and joins TS metadata across the app, `waterui-internal`, and
    /// `waterui-ts` artifacts.
    ///
    /// # Errors
    /// Returns an error if records conflict or fail decoding, or if a mounted
    /// module cannot be joined with its props schema, catalog, or fingerprint.
    pub fn from_artifacts(
        app: &ArtifactSymbols,
        waterui_internal: &ArtifactSymbols,
        waterui_ts: &ArtifactSymbols,
    ) -> Result<Self> {
        let mounts = app.ts_mount_records()?;
        let schemas = collect_props_schemas([app, waterui_ts, waterui_internal])?;
        let catalog = first_ts_catalog([waterui_internal, app, waterui_ts])?;
        let library_half = first_runtime_half(
            [waterui_ts, app, waterui_internal],
            TS_RUNTIME_LIBRARY_META_NAME,
            RuntimePart::Library,
        )?;
        let catalog_half = first_runtime_half(
            [waterui_internal, app, waterui_ts],
            TS_RUNTIME_CATALOG_META_NAME,
            RuntimePart::Catalog,
        )?;

        let runtime_fingerprint = match (library_half, catalog_half) {
            (Some(library), Some(catalog_hash)) => {
                Some(RuntimeFingerprint::new(library, catalog_hash))
            }
            (None, None) => None,
            (Some(_), None) | (None, Some(_)) if mounts.is_empty() => None,
            (Some(_), None) => {
                bail!(
                    "missing `{TS_RUNTIME_CATALOG_META_NAME}` in compiled artifacts while joining TS mounts"
                );
            }
            (None, Some(_)) => {
                bail!(
                    "missing `{TS_RUNTIME_LIBRARY_META_NAME}` in compiled artifacts while joining TS mounts"
                );
            }
        };

        let modules = join_mounts_with_schemas(&mounts, &schemas)?;
        if !modules.is_empty() {
            if runtime_fingerprint.is_none() {
                bail!(
                    "compiled application mounts {} TS module(s) (`waterui_meta_tsx_*`), but \
                     runtime fingerprint records (`{TS_RUNTIME_LIBRARY_META_NAME}` / \
                     `{TS_RUNTIME_CATALOG_META_NAME}`) were missing from dependency artifacts",
                    modules.len()
                );
            }
            if catalog.is_none() {
                bail!(
                    "compiled application mounts {} TS module(s), but `{TS_CATALOG_META_NAME}` \
                     was missing from `waterui-internal` / app artifacts",
                    modules.len()
                );
            }
        }

        Ok(Self {
            runtime_fingerprint,
            catalog,
            modules,
            schemas,
        })
    }

    /// Whether the application compiled at least one `tsx!` mount.
    #[must_use]
    pub const fn uses_ts(&self) -> bool {
        !self.modules.is_empty()
    }

    /// Combined `(library, catalog)` runtime fingerprint when present.
    #[must_use]
    pub const fn runtime_fingerprint(&self) -> Option<RuntimeFingerprint> {
        self.runtime_fingerprint
    }

    /// Decoded component catalog from `waterui_meta_ts_catalog`, if present.
    #[must_use]
    pub const fn catalog(&self) -> Option<&Catalog> {
        self.catalog.as_ref()
    }

    /// Mounted `.tsx` modules paired with their props schemas, sorted by module id.
    #[must_use]
    pub fn modules(&self) -> &[MountedModuleSchema] {
        &self.modules
    }

    /// All decoded `waterui_meta_tsprops_*` schemas keyed by contract hash.
    #[must_use]
    pub const fn schemas(&self) -> &BTreeMap<u64, owned::Schema> {
        &self.schemas
    }

    /// Builds the binary's requirement manifest (`runtime` + mounted modules).
    ///
    /// # Errors
    /// Returns an error if the metadata carries no mounted TS modules or lacks a
    /// decoded runtime fingerprint.
    pub fn requirement_manifest(&self) -> Result<TsRequirementManifest> {
        if self.modules.is_empty() {
            bail!("application contains no `tsx!` mounts to build a TS requirement manifest");
        }
        let Some(runtime) = self.runtime_fingerprint else {
            bail!("missing runtime fingerprint for TS requirement manifest");
        };
        let modules = self
            .modules
            .iter()
            .map(|module| RequiredModuleEntry {
                module: module.module.clone(),
                props: module.props_name.clone(),
                contract_hash: module.contract_hash,
            })
            .collect();
        Ok(TsRequirementManifest { runtime, modules })
    }

    /// Writes generated `.d.ts` declarations (`waterui` module declarations and
    /// one declaration file per mounted `.tsx` module) into `out_dir`.
    ///
    /// When `project_root` is `Some`, also writes `mount-checks.ts` so `tsc`
    /// fails if any mounted module's default export fails to accept `Props`.
    ///
    /// # Errors
    /// Returns an error if no catalog is available, declaration rendering fails,
    /// or files cannot be written.
    pub async fn generate_declarations(
        &self,
        out_dir: &Path,
        project_root: Option<&Path>,
    ) -> Result<GeneratedTsDeclarations> {
        let Some(catalog) = self.catalog.as_ref() else {
            bail!("cannot generate TypeScript declarations without `{TS_CATALOG_META_NAME}`");
        };

        let out_dir_owned = out_dir.to_path_buf();
        let modules_root = out_dir_owned.join(GENERATED_MODULES_DIR);
        let waterui_root = out_dir_owned.join(GENERATED_WATERUI_DIR);

        let waterui_dts = render_waterui_declarations(catalog)?;
        fs::create_dir_all(&waterui_root).await?;
        let index_dts = waterui_root.join("index.d.ts");
        let jsx_runtime_dts = waterui_root.join("jsx-runtime.d.ts");
        write_if_changed(&index_dts, waterui_dts.index_dts.as_bytes()).await?;
        write_if_changed(&jsx_runtime_dts, waterui_dts.jsx_runtime_dts.as_bytes()).await?;

        fs::create_dir_all(&modules_root).await?;
        let mut expected_module_files = BTreeSet::new();
        let mut module_files = BTreeMap::new();
        for module in &self.modules {
            let rel_dts = module_dts_relative_path(module.module())?;
            let dest = modules_root.join(&rel_dts);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).await?;
            }
            let rendered = render_module_props_dts(module)?;
            write_if_changed(&dest, rendered.as_bytes()).await?;
            expected_module_files.insert(dest.clone());
            module_files.insert(module.module.clone(), dest);
        }
        prune_stale_dts(&modules_root, &expected_module_files).await?;

        let mount_checks = match project_root {
            Some(root) if !self.modules.is_empty() => {
                let path = out_dir_owned.join(MOUNT_CHECKS_FILE);
                let content = render_mount_checks_ts(&self.modules, &out_dir_owned, root)?;
                write_if_changed(&path, content.as_bytes()).await?;
                Some(path)
            }
            _ => {
                remove_file_if_present(&out_dir_owned.join(MOUNT_CHECKS_FILE)).await?;
                None
            }
        };

        Ok(GeneratedTsDeclarations {
            out_dir: out_dir_owned,
            waterui_index: index_dts,
            waterui_jsx_runtime: jsx_runtime_dts,
            module_files,
            mount_checks,
        })
    }
}

/// One required mounted module entry in [`TsRequirementManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RequiredModuleEntry {
    /// Module id (`.tsx` path relative to crate root).
    pub module: String,
    /// Rust props struct name.
    pub props: String,
    /// 64-bit contract hash encoded as 16 lowercase hex digits in JSON.
    pub contract_hash: ContractHash,
}

/// Requirement manifest derived from compiled host/app rlib metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TsRequirementManifest {
    /// Combined `(library, catalog)` runtime fingerprint.
    pub runtime: RuntimeFingerprint,
    /// Mounted modules paired with their contract hashes.
    pub modules: Vec<RequiredModuleEntry>,
}

impl TsRequirementManifest {
    /// Serializes the requirement manifest as formatted JSON.
    ///
    /// # Errors
    /// Returns an error if serialization fails.
    pub fn to_json_pretty(&self) -> Result<String> {
        let mut json = serde_json::to_string_pretty(self)?;
        json.push('\n');
        Ok(json)
    }

    /// Renders the leaf-crate Rust `const REQUIREMENT: Requirement` definition
    /// and embedded OTA public key constants.
    #[must_use]
    pub fn render_rust_source(&self) -> String {
        self.format_rust_source(None, None)
    }

    /// Renders `src/ts_requirement.rs` including embedded `OTA_PUBLIC_KEY` and
    /// `OTA_MANIFEST_URL` constants when `[ota]` is configured in `Water.toml`.
    ///
    /// # Errors
    /// Returns an error if `[ota].public_key` cannot be decoded or validated.
    pub fn render_rust_source_with_ota(
        &self,
        ota: Option<&crate::ota::OtaConfig>,
    ) -> Result<String> {
        let public_key = ota
            .and_then(|cfg| cfg.public_key_bytes().transpose())
            .transpose()?;
        let manifest_url = ota.and_then(crate::ota::OtaConfig::manifest_url);
        Ok(self.format_rust_source(public_key.as_ref(), manifest_url))
    }

    fn format_rust_source(&self, ota_key: Option<&[u8; 32]>, ota_url: Option<&str>) -> String {
        let mut out = String::from(
            "// @generated by waterui-cli from compiled rlib metadata.\n\
             use waterui::ts::{RUNTIME_FINGERPRINT, RequiredModule, Requirement};\n\n\
             pub const REQUIREMENT: Requirement = Requirement::new(\n\
             \x20   RUNTIME_FINGERPRINT,\n\
             \x20   &[\n",
        );
        for entry in &self.modules {
            out.push_str("        RequiredModule::new(\"");
            push_rust_str_escaped(&mut out, &entry.module);
            let _ = writeln!(out, "\", 0x{:016x}),", entry.contract_hash.0);
        }
        out.push_str("    ],\n);\n\n");

        match ota_key {
            Some(bytes) => {
                out.push_str("pub const OTA_PUBLIC_KEY: Option<[u8; 32]> = Some([\n");
                for chunk in bytes.chunks(8) {
                    out.push_str("    ");
                    for (index, byte) in chunk.iter().enumerate() {
                        if index > 0 {
                            out.push(' ');
                        }
                        let _ = write!(out, "0x{byte:02x},");
                    }
                    out.push('\n');
                }
                out.push_str("]);\n");
            }
            None => {
                out.push_str("pub const OTA_PUBLIC_KEY: Option<[u8; 32]> = None;\n");
            }
        }

        match ota_url {
            Some(url) => {
                out.push_str("pub const OTA_MANIFEST_URL: Option<&str> = Some(\"");
                push_rust_str_escaped(&mut out, url);
                out.push_str("\");\n");
            }
            None => {
                out.push_str("pub const OTA_MANIFEST_URL: Option<&str> = None;\n");
            }
        }
        out
    }
}

fn push_rust_str_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
}

/// Rendered `waterui` module TypeScript declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GeneratedWateruiDts {
    /// Declarations for `import { ... } from "waterui"`.
    pub index_dts: String,
    /// Declarations for `waterui/jsx-runtime` (`JSX.IntrinsicElements` + modifiers).
    pub jsx_runtime_dts: String,
}

/// Files written by [`TsBuildMetadata::generate_declarations`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct GeneratedTsDeclarations {
    /// Out-of-tree declaration root.
    pub out_dir: PathBuf,
    /// Path to `waterui/index.d.ts`.
    pub waterui_index: PathBuf,
    /// Path to `waterui/jsx-runtime.d.ts`.
    pub waterui_jsx_runtime: PathBuf,
    /// Per-module `.d.ts` files keyed by module id.
    pub module_files: BTreeMap<String, PathBuf>,
    /// Optional `mount-checks.ts` enforcing default exports accept `Props`.
    pub mount_checks: Option<PathBuf>,
}

impl GeneratedTsDeclarations {
    /// `compilerOptions.paths` entries for a project `tsconfig.json` pointing at
    /// this out-of-tree declaration directory.
    #[must_use]
    pub fn tsconfig_paths(&self, tsconfig_dir: Option<&Path>) -> BTreeMap<String, Vec<String>> {
        let format_path = |target: &Path| {
            let rendered = tsconfig_dir
                .and_then(|base| pathdiff::diff_paths(target, base))
                .unwrap_or_else(|| target.to_path_buf());
            let mut text = rendered.to_string_lossy().replace('\\', "/");
            if !text.starts_with('.') && !text.starts_with('/') {
                text.insert_str(0, "./");
            }
            text
        };
        let modules_glob = self.out_dir.join(GENERATED_MODULES_DIR).join("*");
        BTreeMap::from([
            (
                "waterui".to_string(),
                vec![format_path(&self.waterui_index)],
            ),
            (
                "waterui/jsx-runtime".to_string(),
                vec![format_path(&self.waterui_jsx_runtime)],
            ),
            (
                "@waterui/mounts/*".to_string(),
                vec![format_path(&modules_glob)],
            ),
        ])
    }
}

/// Builds the project's host `.rlib` and decodes its TS metadata.
///
/// # Errors
/// Returns an error if the host build fails or the compiled metadata cannot be
/// decoded.
pub async fn read_host_ts_metadata(
    project: &Project,
    features: &[String],
) -> Result<TsBuildMetadata> {
    Box::pin(async move {
        let built = build_host_rlib(project, features)
            .await
            .map_err(eyre::Report::new)?;
        TsBuildMetadata::read(&built).await
    })
    .await
}

/// Synchronizes `requirement.json` and `src/ts_requirement.rs` inside a
/// generated leaf crate (`apple_companion` or `hydrolysis` launcher).
///
/// Removes stale requirement files when `metadata.uses_ts()` is `false`.
///
/// # Errors
/// Returns an error if writing or removing requirement files fails.
pub async fn sync_leaf_ts_requirement(leaf_dir: &Path, metadata: &TsBuildMetadata) -> Result<()> {
    sync_leaf_ts_requirement_with_ota(leaf_dir, metadata, None).await
}

/// Synchronizes `requirement.json` and `src/ts_requirement.rs` inside a
/// generated leaf crate, embedding `[ota]` public key and URL constants when
/// present.
///
/// Removes stale requirement files when `metadata.uses_ts()` is `false`.
///
/// # Errors
/// Returns an error if OTA configuration is invalid or requirement files fail
/// to write or remove.
pub async fn sync_leaf_ts_requirement_with_ota(
    leaf_dir: &Path,
    metadata: &TsBuildMetadata,
    ota: Option<&crate::ota::OtaConfig>,
) -> Result<()> {
    let json_path = leaf_dir.join(LEAF_REQUIREMENT_JSON);
    let rs_path = leaf_dir.join(LEAF_REQUIREMENT_RS);
    if !metadata.uses_ts() {
        remove_file_if_present(&json_path).await?;
        remove_file_if_present(&rs_path).await?;
        return Ok(());
    }
    let manifest = metadata.requirement_manifest()?;
    let rust_source = manifest.render_rust_source_with_ota(ota)?;
    fs::create_dir_all(leaf_dir.join("src")).await?;
    write_if_changed(&json_path, manifest.to_json_pretty()?.as_bytes()).await?;
    write_if_changed(&rs_path, rust_source.as_bytes()).await?;
    Ok(())
}

/// Resolves TS artifacts for a project before leaf-crate scaffolding or build.
///
/// Avoids invoking a host `.rlib` build entirely when `waterui-ts` is absent
/// from the project's resolved Cargo dependency graph. When `waterui-ts` is
/// linked and `tsx!` mounts exist, writes `.d.ts` declarations into the
/// managed cache (`declarations_dir`) and writes the requirement manifest into
/// `leaf_dir`.
///
/// # Errors
/// Returns an error if dependency inspection, host `.rlib` compilation, metadata
/// decoding, or declaration/requirement writing fails.
pub async fn prepare_project_ts_artifacts(
    project: &Project,
    features: &[String],
    leaf_dir: Option<&Path>,
    declarations_dir: Option<&Path>,
) -> Result<TsBuildMetadata> {
    Box::pin(async move {
        let links_ts = project
            .links_runtime_package(&target_lexicon::Triple::host(), "waterui-ts")
            .await?;
        let ota = project.manifest().ota();
        if !links_ts {
            let empty = TsBuildMetadata::empty();
            if let Some(leaf) = leaf_dir {
                sync_leaf_ts_requirement_with_ota(leaf, &empty, ota).await?;
            }
            return Ok(empty);
        }

        let metadata = read_host_ts_metadata(project, features).await?;
        if let Some(leaf) = leaf_dir {
            sync_leaf_ts_requirement_with_ota(leaf, &metadata, ota).await?;
        }
        if metadata.uses_ts()
            && let Some(out_dir) = declarations_dir
        {
            metadata
                .generate_declarations(out_dir, Some(project.root()))
                .await?;
        }
        Ok(metadata)
    })
    .await
}

/// Children slot accepted by a catalog component.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CatalogChildrenKind {
    /// Component accepts no children.
    None,
    /// Component accepts general child elements.
    Content,
    /// Component accepts a label child.
    Label,
    /// Component accepts text content.
    Text,
}

impl From<ChildrenSlot> for CatalogChildrenKind {
    fn from(slot: ChildrenSlot) -> Self {
        match slot {
            ChildrenSlot::Content => Self::Content,
            ChildrenSlot::Label => Self::Label,
            ChildrenSlot::Text => Self::Text,
            _ => Self::None,
        }
    }
}

/// Machine-readable description of a component attribute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CatalogAttributeEntry {
    /// Attribute property name (`camelCase`).
    pub name: String,
    /// Whether callers must supply the attribute.
    pub required: bool,
    /// Formatted TypeScript type signature for the attribute value.
    pub signature: String,
    /// Full decoded schema for the attribute value.
    pub schema: owned::Schema,
}

/// Machine-readable description of one public component in the host catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CatalogComponentEntry {
    /// JSX / component tag name (`"VStack"`, `"Text"`).
    pub name: String,
    /// TypeScript module exposing the component (`"waterui/jsx-runtime"`).
    pub module: &'static str,
    /// One-sentence summary from the host component catalog.
    pub summary: String,
    /// Children slot accepted by the component.
    pub children: CatalogChildrenKind,
    /// Formatted TypeScript JSX signature for editor library panels.
    pub signature: String,
    /// Component configuration attributes in declaration order.
    pub attributes: Vec<CatalogAttributeEntry>,
}

/// Machine-readable description of one view modifier in the host catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CatalogModifierEntry {
    /// Modifier attribute name (`"padding"`, `"background"`).
    pub name: String,
    /// TypeScript module exposing `WateruiModifiers` (`"waterui/jsx-runtime"`).
    pub module: &'static str,
    /// One-sentence summary from the host modifier catalog.
    pub summary: String,
    /// Formatted TypeScript type signature accepted by the modifier.
    pub signature: String,
    /// Full decoded schema for the modifier parameter.
    pub schema: owned::Schema,
}

/// Machine-readable component and modifier catalog for `water components --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ComponentsCatalogReport {
    /// JSON object discriminator (`"components"`).
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// Components exported by the host catalog in declaration order.
    pub components: Vec<CatalogComponentEntry>,
    /// View modifiers exported by the host catalog in declaration order.
    pub modifiers: Vec<CatalogModifierEntry>,
}

/// Projects a decoded [`Catalog`] into the machine-readable report emitted by
/// `water components --json`.
///
/// # Errors
/// Returns an error if any attribute or modifier schema cannot be formatted.
pub fn build_components_catalog_report(catalog: &Catalog) -> Result<ComponentsCatalogReport> {
    let hoisted = HoistedTypes::default();
    let mut components = Vec::with_capacity(catalog.components().len());
    for component in catalog.components() {
        let mut attributes = Vec::with_capacity(component.attributes().len());
        let mut sig_parts = Vec::with_capacity(component.attributes().len());
        for field in component.attributes() {
            let (required, signature) = match field.ty() {
                owned::Schema::Option(inner) => (
                    false,
                    format!(
                        "{} | null",
                        render_schema(inner, &hoisted, TypeContext::JsxAttribute)?
                    ),
                ),
                ty => (
                    true,
                    render_schema(ty, &hoisted, TypeContext::JsxAttribute)?,
                ),
            };
            let opt = if required { "" } else { "?" };
            sig_parts.push(format!(
                "{}{opt}: {signature}",
                ts_property_name(field.name())
            ));
            attributes.push(CatalogAttributeEntry {
                name: ts_property_name(field.name()),
                required,
                signature,
                schema: field.ty().clone(),
            });
        }
        let children = CatalogChildrenKind::from(component.children());
        let attrs_text = sig_parts.join(", ");
        let body = match children {
            CatalogChildrenKind::None => String::new(),
            CatalogChildrenKind::Content => "children?: Children".to_owned(),
            CatalogChildrenKind::Label => "children?: LabelChildren".to_owned(),
            CatalogChildrenKind::Text => "children?: TextChildren".to_owned(),
        };
        let signature = match (attrs_text.is_empty(), body.is_empty()) {
            (true, true) => format!("<{} />", component.name()),
            (false, true) => format!("<{} {attrs_text} />", component.name()),
            (true, false) => format!("<{}>{{{body}}}</{}>", component.name(), component.name()),
            (false, false) => format!(
                "<{} {attrs_text}>{{{body}}}</{}>",
                component.name(),
                component.name()
            ),
        };
        components.push(CatalogComponentEntry {
            name: component.name().to_owned(),
            module: "waterui/jsx-runtime",
            summary: component.summary().to_owned(),
            children,
            signature,
            attributes,
        });
    }

    let mut modifiers = Vec::with_capacity(catalog.modifiers().len());
    for modifier in catalog.modifiers() {
        let signature = render_schema(modifier.value(), &hoisted, TypeContext::JsxAttribute)?;
        modifiers.push(CatalogModifierEntry {
            name: ts_property_name(modifier.name()),
            module: "waterui/jsx-runtime",
            summary: modifier.summary().to_owned(),
            signature,
            schema: modifier.value().clone(),
        });
    }

    Ok(ComponentsCatalogReport {
        kind: "components",
        components,
        modifiers,
    })
}

/// Resolves the Cargo feature list needed to expose `waterui_meta_ts_catalog`
/// when building `project`'s host `.rlib`.
///
/// # Errors
/// Returns an error if the manifest cannot be parsed or the crate does not
/// depend on `waterui` or `waterui-ts`.
pub async fn resolve_ts_catalog_features(
    project: &Project,
    user_features: &[String],
) -> Result<Vec<String>> {
    Box::pin(async move {
        let links_ts = project
            .links_runtime_package(&target_lexicon::Triple::host(), "waterui-ts")
            .await?;
        let cargo_toml_path = project.root().join("Cargo.toml");
        let manifest = smol::unblock(move || cargo_toml::Manifest::from_path(&cargo_toml_path))
            .await
            .wrap_err("failed to parse project Cargo.toml")?;
        let auto_feature = resolve_ts_feature_for_manifest(&manifest, links_ts)?;

        let mut features = Vec::with_capacity(user_features.len() + 1);
        for feature in user_features {
            if !features.contains(feature) {
                features.push(feature.clone());
            }
        }
        if let Some(extra) = auto_feature
            && !features.contains(&extra)
        {
            features.push(extra);
        }
        Ok(features)
    })
    .await
}

fn resolve_ts_feature_for_manifest(
    manifest: &cargo_toml::Manifest,
    links_ts: bool,
) -> Result<Option<String>> {
    if links_ts {
        return Ok(None);
    }
    if let Some(package) = manifest.package.as_ref() {
        if matches!(package.name.as_str(), "waterui" | "waterui-internal") {
            return Ok(Some("ts".to_owned()));
        }
        if package.name == "waterui-ts" {
            return Ok(None);
        }
    }
    let deps = manifest
        .dependencies
        .iter()
        .chain(manifest.target.values().flat_map(|t| t.dependencies.iter()))
        .collect::<Vec<_>>();
    for target_pkg in ["waterui", "waterui-internal"] {
        if let Some((key, _)) = deps
            .iter()
            .find(|(key, dep)| dep.package().unwrap_or(key.as_str()) == target_pkg)
        {
            return Ok(Some(format!("{key}/ts")));
        }
    }
    bail!(
        "this crate does not depend on `waterui` or `waterui-ts`, so no component catalog is available"
    );
}

/// Builds the project's host `.rlib` with TypeScript catalog metadata enabled
/// and decodes the [`waterui_meta_ts_catalog`](crate::artifact_symbols::TS_CATALOG_META_NAME) record.
///
/// # Errors
/// Returns an error if TS feature resolution fails, the host `.rlib` build
/// fails, or compiled artifacts carry no `waterui_meta_ts_catalog` record.
pub async fn read_project_ts_catalog(project: &Project, features: &[String]) -> Result<Catalog> {
    Box::pin(async move {
        let effective_features = resolve_ts_catalog_features(project, features).await?;
        let built = Box::pin(build_host_rlib(project, &effective_features))
            .await
            .map_err(eyre::Report::new)?;
        let Some(catalog) = TsBuildMetadata::read_catalog(&built).await? else {
            bail!("compiled artifacts carry no `{TS_CATALOG_META_NAME}` metadata record");
        };
        Ok(catalog)
    })
    .await
}

/// Renders one module's `Props` declaration file from its joined contract.
///
/// # Errors
/// Returns an error if the schema contains an unprojectable structure.
pub fn render_module_props_dts(module: &MountedModuleSchema) -> Result<String> {
    let mut hoisted = HoistedTypes::default();
    for field in module.schema.fields() {
        hoisted.collect(field.ty());
    }

    let mut uses_signal = false;
    let mut uses_accessor = false;
    let mut uses_view = false;
    let mut probe_body = String::new();
    for field in module.schema.fields() {
        scan_imports(
            field.ty(),
            &mut uses_signal,
            &mut uses_accessor,
            &mut uses_view,
        );
    }

    let mut imports = vec!["Element"];
    if uses_accessor {
        imports.push("Accessor");
    }
    if uses_signal {
        imports.push("Signal");
    }
    let _ = uses_view;
    imports.sort_unstable();

    let mut out = format!(
        "// Generated from compiled artifact contract {:016x} for {}.\n\
         import type {{ {} }} from \"waterui\";\n\n",
        module.contract_hash.0,
        module.module,
        imports.join(", ")
    );

    hoisted.emit_definitions(&mut out, TypeContext::PropsValue)?;
    if !hoisted.definitions.is_empty() {
        out.push('\n');
    }

    writeln!(probe_body, "export interface Props {{")?;
    for field in module.schema.fields() {
        emit_object_member(&mut probe_body, field, &hoisted, TypeContext::PropsValue, 2)?;
    }
    writeln!(probe_body, "}}")?;
    out.push_str(&probe_body);
    out.push_str("\nexport type ModuleDefaultExport = (props: Props) => Element;\n");
    Ok(out)
}

/// Generates `waterui` and `waterui/jsx-runtime` `.d.ts` declarations from the
/// catalog decoded out of `waterui_meta_ts_catalog`.
///
/// # Errors
/// Returns an error if a catalog schema cannot be projected to TypeScript.
pub fn render_waterui_declarations(catalog: &Catalog) -> Result<GeneratedWateruiDts> {
    let mut hoisted = HoistedTypes::default();
    for modifier in catalog.modifiers() {
        hoisted.collect(modifier.value());
    }
    for component in catalog.components() {
        for field in component.attributes() {
            hoisted.collect(field.ty());
        }
    }

    let mut named_types = String::new();
    hoisted.emit_definitions(&mut named_types, TypeContext::JsxAttribute)?;

    let index_dts = render_waterui_index_dts(&named_types);
    let jsx_runtime_dts = render_waterui_jsx_runtime_dts(catalog, &hoisted)?;

    Ok(GeneratedWateruiDts {
        index_dts,
        jsx_runtime_dts,
    })
}

fn render_waterui_index_dts(named_types: &str) -> String {
    let mut out = String::from(
        "// Generated `waterui` module declarations from `waterui_meta_ts_catalog`.\n\n\
         import type { WateruiModifiers, JSX } from \"./jsx-runtime\";\n\
         export type { JSX, WateruiModifiers };\n\
         export type Element = JSX.Element;\n\n\
         export type EqualsFn<T> = false | ((previous: T, next: T) => boolean);\n\
         export interface SignalOptions<T> {\n  equals?: EqualsFn<T>;\n}\n\
         export interface Accessor<T> {\n  (): T;\n  map<U>(f: (value: T) => U): Accessor<U>;\n  peek(): T;\n}\n\
         export interface Signal<T> extends Accessor<T> {\n\
           set(value: T | ((previous: T) => T)): void;\n\
           update(f: (previous: T) => T): void;\n\
           [Symbol.iterator](): IterableIterator<[Accessor<T>, (value: T | ((previous: T) => T)) => void]>;\n\
         }\n\
         export type MaybeReactive<T> = T | Accessor<T> | Signal<T>;\n\
         export interface Owner { readonly __brand: \"waterui.owner\"; }\n\
         export declare function createSignal<T>(initial: T, options?: SignalOptions<T>): Signal<T>;\n\
         export declare function createMemo<T>(compute: (previous: T | undefined) => T, options?: SignalOptions<T>): Accessor<T>;\n\
         export declare function createEffect(fn: (previous: unknown) => void): void;\n\
         export declare function createRoot<T>(fn: (dispose: () => void) => T): T;\n\
         export declare function createScope<T>(fn: (dispose: () => void) => T): T;\n\
         export declare function onCleanup(fn: () => void): void;\n\
         export declare function getOwner(): Owner | null;\n\
         export declare function runWithOwner<T>(owner: Owner | null, fn: () => T): T;\n\
         export declare function untrack<T>(fn: () => T): T;\n\
         export declare function batch<T>(fn: () => T): T;\n\
         export declare function isSignal(value: unknown): value is Signal<unknown>;\n\
         export declare function isMemo(value: unknown): value is Accessor<unknown>;\n\
         export declare function isAccessor(value: unknown): boolean;\n\
         export type Store<T> = T;\n\
         export interface SetStore<T> {\n  (producer: (store: Store<T>) => void | T): void;\n  (...args: unknown[]): void;\n}\n\
         export declare function createStore<T extends object>(initial: T): [Store<T>, SetStore<T>];\n\n\
         export interface Resource<T> extends Accessor<T | undefined> {\n  readonly loading: boolean;\n  readonly error: unknown;\n}\n\
         export interface ResourceActions {\n  refetch(): void;\n}\n\
         export type AbsentSource = undefined | null | false;\n\
         export declare function createResource<S, T>(source: () => S | AbsentSource, fetcher: (source: S) => T | PromiseLike<T>): [Resource<T>, ResourceActions];\n\
         export declare function createResource<S, T>(source: S | AbsentSource, fetcher: (source: S) => T | PromiseLike<T>): [Resource<T>, ResourceActions];\n\n\
         export type TextArgValue = string | number | bigint;\n\
         export type TextArg = TextArgValue | (() => TextArgValue) | Accessor<TextArgValue>;\n\
         export interface LocalizedText {\n  readonly key: string;\n  readonly args?: Readonly<Record<string, TextArg>>;\n}\n\
         export declare function t(strings: TemplateStringsArray, ...values: TextArg[]): LocalizedText;\n\
         export declare function t(key: string, args?: Readonly<Record<string, TextArg>>): LocalizedText;\n\n\
         export interface Color {\n  red: number;\n  green: number;\n  blue: number;\n  headroom: number;\n  opacity: number;\n}\n\
         export interface Theme {\n  colorScheme: \"light\" | \"dark\";\n  foreground?: Color;\n  background?: Color;\n  surface?: Color;\n  surfaceVariant?: Color;\n  border?: Color;\n  accent?: Color;\n  mutedForeground?: Color;\n  tertiaryForeground?: Color;\n  disabledForeground?: Color;\n  accentForeground?: Color;\n  accentContainer?: Color;\n  tertiary?: Color;\n  tertiaryContainer?: Color;\n  selectionContainer?: Color;\n  selectionForeground?: Color;\n  unemphasizedSelection?: Color;\n  error?: Color;\n  errorForeground?: Color;\n}\n\
         export interface Locale {\n  identifier: string;\n  languageCode: string;\n  textDirection: \"ltr\" | \"rtl\";\n}\n\
         export declare function useTheme(): Accessor<Theme>;\n\
         export declare function useLocale(): Accessor<Locale>;\n\n\
         export interface ShowProps<T> {\n  when: MaybeReactive<T>;\n  fallback?: Element | (() => Element);\n  children?: Element | ((item: Accessor<NonNullable<T>>) => Element);\n}\n\
         export declare function Show<T>(props: ShowProps<T>): Element;\n\
         export type Key = string | number | bigint | boolean;\n\
         export type ForProps<T> = {\n  each: MaybeReactive<readonly T[]>;\n  children: (item: T, index: Accessor<number>) => Element;\n} & ([T] extends [Key] ? { by?: (item: T) => Key } : { by: (item: T) => Key });\n\
         export declare function For<T>(props: ForProps<T>): Element;\n\
         export interface SuspenseProps {\n  fallback?: Element | (() => Element);\n  children?: Element | (() => Element);\n}\n\
         export declare function Suspense(props: SuspenseProps): Element;\n\
         export type BoxProps = {\n  children: Element;\n} & WateruiModifiers;\n\
         export declare function Box(props: BoxProps): Element;\n\
         export declare function Fragment(props: { children?: unknown }): Element;\n\
         export declare function spreadProps<P extends object>(props: P): P;\n",
    );
    if !named_types.is_empty() {
        out.push('\n');
        out.push_str(named_types);
    }
    out
}

fn render_waterui_jsx_runtime_dts(catalog: &Catalog, hoisted: &HoistedTypes) -> Result<String> {
    let mut out = String::from(
        "// Generated `waterui/jsx-runtime` declarations from `waterui_meta_ts_catalog`.\n\n\
         import type { Accessor, LocalizedText, MaybeReactive, Signal } from \"./index\";\n\n\
         export type Element = { readonly __brand: \"waterui.element\" };\n\
         export type Children = Element | readonly Children[] | null | undefined | false;\n\
         export type LabelChildren = Element | string | LocalizedText | Accessor<string | null | undefined> | Accessor<LocalizedText | null | undefined> | (() => string | LocalizedText | null | undefined) | readonly LabelChildren[];\n\
         export type TextChildren = string | number | bigint | LocalizedText | Accessor<string | number | bigint | LocalizedText | null | undefined> | (() => string | number | bigint | LocalizedText | null | undefined) | readonly TextChildren[];\n\n",
    );
    hoisted.emit_definitions(&mut out, TypeContext::JsxAttribute)?;
    if !hoisted.definitions.is_empty() {
        out.push('\n');
    }

    writeln!(out, "export interface WateruiModifiers {{")?;
    for modifier in catalog.modifiers() {
        emit_jsdoc(&mut out, &[MODIFIER_ORDER_SENTENCE, modifier.summary()], 2)?;
        let prop = ts_property_name(modifier.name());
        let ty = render_schema(modifier.value(), hoisted, TypeContext::JsxAttribute)?;
        writeln!(out, "  {prop}?: {ty};")?;
    }
    writeln!(out, "}}\n")?;

    for component in catalog.components() {
        emit_jsdoc(&mut out, &[component.summary()], 0)?;
        let iface = format!("{}Props", component.name());
        writeln!(out, "export interface {iface} extends WateruiModifiers {{")?;
        let mut has_children = false;
        for field in component.attributes() {
            if field.name() == "children" {
                has_children = true;
            }
            emit_object_member(&mut out, field, hoisted, TypeContext::JsxAttribute, 2)?;
        }
        if !has_children {
            match component.children() {
                ChildrenSlot::Content => writeln!(out, "  children?: Children;")?,
                ChildrenSlot::Label => writeln!(out, "  children?: LabelChildren;")?,
                ChildrenSlot::Text => writeln!(out, "  children?: TextChildren;")?,
                _ => {}
            }
        }
        writeln!(out, "}}\n")?;
    }

    writeln!(out, "export declare namespace JSX {{")?;
    writeln!(
        out,
        "  export type Element = import(\"./jsx-runtime\").Element;"
    )?;
    writeln!(
        out,
        "  export interface ElementChildrenAttribute {{ children: {{}}; }}"
    )?;
    writeln!(out, "  export interface IntrinsicAttributes {{}}")?;
    writeln!(out, "  export interface IntrinsicElements {{")?;
    for component in catalog.components() {
        emit_jsdoc(&mut out, &[component.summary()], 4)?;
        let name = ts_property_name(component.name());
        writeln!(out, "    {name}: {}Props;", component.name())?;
    }
    writeln!(out, "  }}")?;
    writeln!(out, "}}\n")?;
    out.push_str(
        "export declare function Fragment(props: { children?: Children }): Element;\n\
         export declare function spreadProps<P extends object>(props: P): P;\n\
         export declare function jsx(type: unknown, props: unknown): Element;\n\
         export declare const jsxs: typeof jsx;\n\
         export declare function jsxDEV(type: unknown, props: unknown, key?: unknown, isStaticChildren?: boolean, source?: unknown, self?: unknown): Element;\n",
    );
    Ok(out)
}

fn render_mount_checks_ts(
    modules: &[MountedModuleSchema],
    out_dir: &Path,
    project_root: &Path,
) -> Result<String> {
    let mut out = String::from(
        "// Generated mount contract verification: `tsc` fails if any mounted module's\n\
         // default export does not accept its declared `Props`.\n\
         import type { Element } from \"waterui\";\n",
    );
    for (index, module) in modules.iter().enumerate() {
        let source_path = project_root.join(strip_tsx_extension(module.module()));
        let rel_source = pathdiff::diff_paths(&source_path, out_dir)
            .unwrap_or(source_path)
            .to_string_lossy()
            .replace('\\', "/");
        let source_specifier = if rel_source.starts_with('.') {
            rel_source
        } else {
            format!("./{rel_source}")
        };
        let dts_rel = module_dts_relative_path(module.module())?
            .to_string_lossy()
            .replace('\\', "/");
        let dts_rel_no_ext = dts_rel.strip_suffix(".d.ts").unwrap_or(&dts_rel);
        let source_lit = serde_json::to_string(&source_specifier)?;
        let dts_lit =
            serde_json::to_string(&format!("./{GENERATED_MODULES_DIR}/{dts_rel_no_ext}"))?;
        writeln!(out, "import Module{index} from {source_lit};")?;
        writeln!(
            out,
            "import type {{ Props as Props{index} }} from {dts_lit};"
        )?;
        writeln!(
            out,
            "const _verifyMount{index}: (props: Props{index}) => Element = Module{index};"
        )?;
    }
    Ok(out)
}

fn collect_props_schemas<'a>(
    artifacts: impl IntoIterator<Item = &'a ArtifactSymbols>,
) -> Result<BTreeMap<u64, owned::Schema>> {
    let mut merged = BTreeMap::new();
    for artifact in artifacts {
        for (hash, schema) in artifact.ts_props_records()? {
            if let Some(existing) = merged.get(&hash) {
                if existing != &schema {
                    bail!(
                        "conflicting `waterui_meta_tsprops_*` schemas across artifacts for hash {hash:016x}"
                    );
                }
            } else {
                merged.insert(hash, schema);
            }
        }
    }
    Ok(merged)
}

fn first_ts_catalog<'a>(
    artifacts: impl IntoIterator<Item = &'a ArtifactSymbols>,
) -> Result<Option<Catalog>> {
    for artifact in artifacts {
        if let Some(catalog) = artifact.ts_catalog()? {
            return Ok(Some(catalog));
        }
    }
    Ok(None)
}

fn first_runtime_half<'a>(
    artifacts: impl IntoIterator<Item = &'a ArtifactSymbols>,
    leaf: &str,
    expected_part: RuntimePart,
) -> Result<Option<u64>> {
    for artifact in artifacts {
        if let Some(hash) = artifact.ts_runtime_half(leaf, expected_part)? {
            return Ok(Some(hash));
        }
    }
    Ok(None)
}

fn join_mounts_with_schemas(
    mounts: &[MountPoint],
    schemas: &BTreeMap<u64, owned::Schema>,
) -> Result<Vec<MountedModuleSchema>> {
    let mut joined = Vec::with_capacity(mounts.len());
    for mount in mounts {
        let hash = mount.contract_hash();
        let Some(schema) = schemas.get(&hash) else {
            bail!(
                "missing `waterui_meta_tsprops_*` schema for mounted module `{}` \
                 (props `{}` hash {hash:016x})",
                mount.module(),
                mount.props()
            );
        };
        let owned::Schema::Struct(props_struct) = schema else {
            bail!(
                "mounted module `{}` props contract `{}` ({hash:016x}) did not decode to a struct",
                mount.module(),
                mount.props()
            );
        };
        if props_struct.name() != mount.props() {
            bail!(
                "mounted module `{}` expected props `{}` at {hash:016x}, but schema recorded `{}`",
                mount.module(),
                mount.props(),
                props_struct.name()
            );
        }
        joined.push(MountedModuleSchema::new(
            mount.module().to_owned(),
            mount.props().to_owned(),
            ContractHash(hash),
            props_struct.clone(),
        ));
    }
    Ok(joined)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TypeContext {
    PropsValue,
    JsxAttribute,
}

#[derive(Clone)]
enum NamedDef {
    Struct(owned::Struct),
    Enum(owned::Enum),
}

impl NamedDef {
    fn matches_struct(&self, candidate: &owned::Struct) -> bool {
        matches!(self, Self::Struct(existing) if existing == candidate)
    }

    fn matches_enum(&self, candidate: &owned::Enum) -> bool {
        matches!(self, Self::Enum(existing) if existing == candidate)
    }
}

#[derive(Default)]
struct HoistedTypes {
    order: Vec<String>,
    definitions: BTreeMap<String, NamedDef>,
}

impl HoistedTypes {
    fn collect(&mut self, schema: &owned::Schema) {
        match schema {
            owned::Schema::Option(inner)
            | owned::Schema::List(inner)
            | owned::Schema::Array { item: inner, .. }
            | owned::Schema::Signal(inner)
            | owned::Schema::Accessor(inner) => self.collect(inner),
            owned::Schema::Map { key, value } => {
                self.collect(key);
                self.collect(value);
            }
            owned::Schema::AsyncCallback { argument, result } => {
                self.collect(argument);
                self.collect(result);
            }
            owned::Schema::Callback(args) | owned::Schema::Union(args) => {
                for item in args {
                    self.collect(item);
                }
            }
            owned::Schema::Struct(s) => {
                for field in s.fields() {
                    self.collect(field.ty());
                }
                let name = s.name();
                if name != "Props" && !self.definitions.contains_key(name) {
                    self.definitions
                        .insert(name.to_owned(), NamedDef::Struct(s.clone()));
                    self.order.push(name.to_owned());
                }
            }
            owned::Schema::Enum(e) => {
                for variant in e.variants() {
                    match variant.payload() {
                        owned::Payload::Tuple(items) => {
                            for item in items {
                                self.collect(item);
                            }
                        }
                        owned::Payload::Struct(fields) => {
                            for field in fields {
                                self.collect(field.ty());
                            }
                        }
                        _ => {}
                    }
                }
                let name = e.name();
                if name != "Props" && !self.definitions.contains_key(name) {
                    self.definitions
                        .insert(name.to_owned(), NamedDef::Enum(e.clone()));
                    self.order.push(name.to_owned());
                }
            }
            _ => {}
        }
    }

    fn emit_definitions(&self, out: &mut String, ctx: TypeContext) -> Result<()> {
        for name in &self.order {
            let Some(def) = self.definitions.get(name) else {
                continue;
            };
            match def {
                NamedDef::Struct(s) => {
                    writeln!(out, "export interface {name} {{")?;
                    for field in s.fields() {
                        emit_object_member(out, field, self, ctx, 2)?;
                    }
                    writeln!(out, "}}")?;
                }
                NamedDef::Enum(e) => {
                    let rhs = render_enum_inline(e, self, ctx)?;
                    writeln!(out, "export type {name} = {rhs};")?;
                }
            }
        }
        Ok(())
    }
}

fn scan_imports(
    schema: &owned::Schema,
    uses_signal: &mut bool,
    uses_accessor: &mut bool,
    uses_view: &mut bool,
) {
    match schema {
        owned::Schema::Signal(inner) => {
            *uses_signal = true;
            scan_imports(inner, uses_signal, uses_accessor, uses_view);
        }
        owned::Schema::Accessor(inner) => {
            *uses_accessor = true;
            scan_imports(inner, uses_signal, uses_accessor, uses_view);
        }
        owned::Schema::View | owned::Schema::ViewBuilder => {
            *uses_view = true;
        }
        owned::Schema::Option(inner)
        | owned::Schema::List(inner)
        | owned::Schema::Array { item: inner, .. } => {
            scan_imports(inner, uses_signal, uses_accessor, uses_view);
        }
        owned::Schema::Map { key, value } => {
            scan_imports(key, uses_signal, uses_accessor, uses_view);
            scan_imports(value, uses_signal, uses_accessor, uses_view);
        }
        owned::Schema::AsyncCallback { argument, result } => {
            scan_imports(argument, uses_signal, uses_accessor, uses_view);
            scan_imports(result, uses_signal, uses_accessor, uses_view);
        }
        owned::Schema::Callback(items) | owned::Schema::Union(items) => {
            for item in items {
                scan_imports(item, uses_signal, uses_accessor, uses_view);
            }
        }
        owned::Schema::Struct(s) => {
            for field in s.fields() {
                scan_imports(field.ty(), uses_signal, uses_accessor, uses_view);
            }
        }
        owned::Schema::Enum(e) => {
            for variant in e.variants() {
                match variant.payload() {
                    owned::Payload::Tuple(items) => {
                        for item in items {
                            scan_imports(item, uses_signal, uses_accessor, uses_view);
                        }
                    }
                    owned::Payload::Struct(fields) => {
                        for field in fields {
                            scan_imports(field.ty(), uses_signal, uses_accessor, uses_view);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn emit_object_member(
    out: &mut String,
    field: &owned::Field,
    hoisted: &HoistedTypes,
    ctx: TypeContext,
    indent: usize,
) -> Result<()> {
    let pad = " ".repeat(indent);
    let prop = ts_property_name(field.name());
    if let owned::Schema::Option(inner) = field.ty() {
        let rendered = render_schema(inner, hoisted, ctx)?;
        writeln!(out, "{pad}{prop}?: {rendered} | null;")?;
    } else {
        let rendered = render_schema(field.ty(), hoisted, ctx)?;
        writeln!(out, "{pad}{prop}: {rendered};")?;
    }
    Ok(())
}

fn render_schema(
    schema: &owned::Schema,
    hoisted: &HoistedTypes,
    ctx: TypeContext,
) -> Result<String> {
    Ok(match schema {
        owned::Schema::Unit => "void".to_owned(),
        owned::Schema::Bool => "boolean".to_owned(),
        owned::Schema::Number(kind) => kind.ts_name().to_owned(),
        owned::Schema::String => "string".to_owned(),
        owned::Schema::Option(inner) => {
            let inner_ts = render_schema_atom(inner, hoisted, ctx)?;
            format!("{inner_ts} | null")
        }
        owned::Schema::List(inner) => {
            let inner_ts = render_schema_atom(inner, hoisted, ctx)?;
            format!("{inner_ts}[]")
        }
        owned::Schema::Array { item, len } => {
            let item_ts = render_schema(item, hoisted, ctx)?;
            let elems = std::iter::repeat_n(item_ts, *len).collect::<Vec<_>>();
            format!("[{}]", elems.join(", "))
        }
        owned::Schema::Map { key, value } => {
            let key_ts = render_schema(key, hoisted, ctx)?;
            let val_ts = render_schema(value, hoisted, ctx)?;
            format!("Record<{key_ts}, {val_ts}>")
        }
        owned::Schema::Signal(inner) => {
            let inner_ts = render_schema(inner, hoisted, TypeContext::PropsValue)?;
            format!("Signal<{inner_ts}>")
        }
        owned::Schema::Accessor(inner) => {
            let inner_ts = render_schema(inner, hoisted, TypeContext::PropsValue)?;
            match ctx {
                TypeContext::PropsValue => format!("Accessor<{inner_ts}>"),
                TypeContext::JsxAttribute => {
                    format!("MaybeReactive<{inner_ts}> | (() => {inner_ts})")
                }
            }
        }
        owned::Schema::View => "Element".to_owned(),
        owned::Schema::ViewBuilder => "() => Element".to_owned(),
        owned::Schema::AsyncCallback { argument, result } => {
            let parameter = if **argument == owned::Schema::Unit {
                String::new()
            } else {
                let ty = render_schema(argument, hoisted, TypeContext::PropsValue)?;
                format!("arg0: {ty}")
            };
            let result = render_schema(result, hoisted, TypeContext::PropsValue)?;
            format!("({parameter}) => Promise<{result}>")
        }
        owned::Schema::Callback(args) => {
            let mut rendered_args = Vec::with_capacity(args.len());
            for (index, arg) in args.iter().enumerate() {
                let ty = render_schema(arg, hoisted, TypeContext::PropsValue)?;
                rendered_args.push(format!("arg{index}: {ty}"));
            }
            format!("({}) => void", rendered_args.join(", "))
        }
        owned::Schema::Union(members) => {
            let mut parts = Vec::new();
            for member in members {
                let rendered = render_schema(member, hoisted, ctx)?;
                if !parts.contains(&rendered) {
                    parts.push(rendered);
                }
            }
            if parts.is_empty() {
                "never".to_owned()
            } else {
                parts.join(" | ")
            }
        }
        owned::Schema::Struct(s) => {
            if hoisted
                .definitions
                .get(s.name())
                .is_some_and(|def| def.matches_struct(s))
            {
                s.name().to_owned()
            } else {
                render_struct_inline(s, hoisted, ctx)?
            }
        }
        owned::Schema::Enum(e) => {
            if hoisted
                .definitions
                .get(e.name())
                .is_some_and(|def| def.matches_enum(e))
            {
                e.name().to_owned()
            } else {
                render_enum_inline(e, hoisted, ctx)?
            }
        }
        _ => bail!("unsupported schema node in TypeScript declaration emitter"),
    })
}

fn render_schema_atom(
    schema: &owned::Schema,
    hoisted: &HoistedTypes,
    ctx: TypeContext,
) -> Result<String> {
    let rendered = render_schema(schema, hoisted, ctx)?;
    let needs_parens = matches!(
        schema,
        owned::Schema::Option(_)
            | owned::Schema::Union(_)
            | owned::Schema::Callback(_)
            | owned::Schema::AsyncCallback { .. }
            | owned::Schema::ViewBuilder
    ) || matches!(schema, owned::Schema::Accessor(_) if ctx == TypeContext::JsxAttribute)
        || matches!(schema, owned::Schema::Enum(e) if hoisted.definitions.get(e.name()).is_none_or(|d| !d.matches_enum(e)));
    Ok(if needs_parens {
        format!("({rendered})")
    } else {
        rendered
    })
}

fn render_struct_inline(
    s: &owned::Struct,
    hoisted: &HoistedTypes,
    ctx: TypeContext,
) -> Result<String> {
    if s.fields().is_empty() {
        return Ok("{}".to_owned());
    }
    let mut parts = Vec::with_capacity(s.fields().len());
    for field in s.fields() {
        let prop = ts_property_name(field.name());
        if let owned::Schema::Option(inner) = field.ty() {
            let ty = render_schema(inner, hoisted, ctx)?;
            parts.push(format!("{prop}?: {ty} | null"));
        } else {
            let ty = render_schema(field.ty(), hoisted, ctx)?;
            parts.push(format!("{prop}: {ty}"));
        }
    }
    Ok(format!("{{ {} }}", parts.join("; ")))
}

fn render_enum_inline(e: &owned::Enum, hoisted: &HoistedTypes, ctx: TypeContext) -> Result<String> {
    if e.variants().is_empty() {
        return Ok("never".to_owned());
    }
    match e.representation() {
        owned::Representation::StringUnion => {
            let literals = e
                .variants()
                .iter()
                .map(|variant| serde_json::to_string(variant.name()).map_err(eyre::Report::from))
                .collect::<Result<Vec<_>>>()?;
            Ok(literals.join(" | "))
        }
        owned::Representation::Tagged { tag, content } => {
            let tag_key = ts_property_name(tag);
            let content_key = ts_property_name(content);
            let mut arms = Vec::with_capacity(e.variants().len());
            for variant in e.variants() {
                let lit = serde_json::to_string(variant.name())?;
                match variant.payload() {
                    owned::Payload::Unit => arms.push(format!("{{ {tag_key}: {lit} }}")),
                    owned::Payload::Tuple(items) => {
                        let rendered = items
                            .iter()
                            .map(|item| render_schema(item, hoisted, ctx))
                            .collect::<Result<Vec<_>>>()?;
                        arms.push(format!(
                            "{{ {tag_key}: {lit}; {content_key}: [{}] }}",
                            rendered.join(", ")
                        ));
                    }
                    owned::Payload::Struct(fields) => {
                        let struct_body = render_struct_inline(
                            &owned::Struct::new(variant.name().to_owned(), fields.clone()),
                            hoisted,
                            ctx,
                        )?;
                        arms.push(format!(
                            "{{ {tag_key}: {lit}; {content_key}: {struct_body} }}"
                        ));
                    }
                    _ => bail!("unsupported enum payload in TypeScript declaration emitter"),
                }
            }
            Ok(arms.join(" | "))
        }
        _ => bail!("unsupported enum representation in TypeScript declaration emitter"),
    }
}

fn emit_jsdoc(out: &mut String, lines: &[&str], indent: usize) -> Result<()> {
    let non_empty: Vec<&str> = lines
        .iter()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect();
    if non_empty.is_empty() {
        return Ok(());
    }
    let pad = " ".repeat(indent);
    if non_empty.len() == 1 {
        let escaped = non_empty[0].replace("*/", "*\\/");
        writeln!(out, "{pad}/** {escaped} */")?;
        return Ok(());
    }
    writeln!(out, "{pad}/**")?;
    for line in non_empty {
        let escaped = line.replace("*/", "*\\/");
        writeln!(out, "{pad} * {escaped}")?;
    }
    writeln!(out, "{pad} */")?;
    Ok(())
}

fn ts_property_name(name: &str) -> String {
    let mut chars = name.chars();
    let valid = chars.next().is_some_and(|first| {
        (first.is_ascii_alphabetic() || first == '_' || first == '$')
            && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
    });
    if valid {
        name.to_owned()
    } else {
        serde_json::to_string(name).expect("JSON string quoting succeeds for property name")
    }
}

fn strip_tsx_extension(module: &str) -> &str {
    module
        .strip_suffix(".tsx")
        .or_else(|| module.strip_suffix(".ts"))
        .unwrap_or(module)
}

fn module_dts_relative_path(module: &str) -> Result<PathBuf> {
    let rel = Path::new(module);
    if rel.is_absolute()
        || rel
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        bail!("module id `{module}` must be a clean crate-relative path");
    }
    let stem_rel = Path::new(strip_tsx_extension(module));
    Ok(stem_rel.with_extension("d.ts"))
}

async fn write_if_changed(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Ok(existing) = fs::read(path).await
        && existing == bytes
    {
        return Ok(());
    }
    fs::write(path, bytes)
        .await
        .wrap_err_with(|| format!("failed to write {}", path.display()))
}

async fn remove_file_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).wrap_err_with(|| format!("failed to remove {}", path.display())),
    }
}

async fn prune_stale_dts(root: &Path, expected: &BTreeSet<PathBuf>) -> Result<()> {
    let root_owned = root.to_path_buf();
    let expected = expected.clone();
    smol::unblock(move || {
        for entry in walkdir::WalkDir::new(&root_owned).contents_first(true) {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type().is_file() {
                if !expected.contains(path) {
                    std::fs::remove_file(path)?;
                }
            } else if entry.file_type().is_dir() && path != root_owned {
                let _ = std::fs::remove_dir(path);
            }
        }
        Ok(())
    })
    .await
}

/// Decodes a single catalog payload directly from raw `.wmeta` bytes (helper
/// kept concise for callers holding `ts_catalog` bytes).
///
/// # Errors
/// Returns an error if the payload cannot be decoded as a `waterui-ts` catalog.
pub fn decode_catalog_payload(payload: &[u8]) -> Result<Catalog> {
    decode_catalog(payload).map_err(|error| eyre::eyre!("failed to decode TS catalog: {error}"))
}

/// Computes the 64-bit contract hash over an encoded props payload.
#[must_use]
pub const fn schema_contract_hash(payload: &[u8]) -> ContractHash {
    ContractHash(ts_contract_hash(payload))
}

#[cfg(test)]
mod tests {
    use super::*;
    use waterui_ts_schema::{
        CatalogSchema, ComponentSchema, FieldSchema, ModifierSchema, NumberKind, StructSchema,
        TypeSchema, encode, encode_catalog, encode_mount, encode_runtime_half, payload,
    };

    #[test]
    fn renders_requirement_manifest_json_and_rust_const() {
        let runtime = RuntimeFingerprint::new(0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210);
        let manifest = TsRequirementManifest {
            runtime,
            modules: vec![
                RequiredModuleEntry {
                    module: "src/views/about.tsx".to_owned(),
                    props: "NoProps".to_owned(),
                    contract_hash: ContractHash(0x1111_2222_3333_4444),
                },
                RequiredModuleEntry {
                    module: "src/views/promo.tsx".to_owned(),
                    props: "PromoProps".to_owned(),
                    contract_hash: ContractHash(0xaaaa_bbbb_cccc_dddd),
                },
            ],
        };
        let json = manifest.to_json_pretty().expect("json serializes");
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(
            parsed["runtime"].as_str(),
            Some("2-0123456789abcdef-fedcba9876543210")
        );
        assert_eq!(
            parsed["modules"][0]["contract_hash"].as_str(),
            Some("1111222233334444")
        );

        let rust = manifest.render_rust_source();
        assert!(rust.contains("RequiredModule::new(\"src/views/about.tsx\", 0x1111222233334444)"));
        assert!(rust.contains("RequiredModule::new(\"src/views/promo.tsx\", 0xaaaabbbbccccdddd)"));
    }

    #[test]
    fn renders_nested_props_enums_and_reactives_to_valid_dts() {
        let badge_schema = owned::Struct::new(
            "Badge".to_owned(),
            vec![
                owned::Field::new("label".to_owned(), owned::Schema::String),
                owned::Field::new("count".to_owned(), owned::Schema::Number(NumberKind::U32)),
                owned::Field::new("rank".to_owned(), owned::Schema::Number(NumberKind::U64)),
            ],
        );
        let status_enum = owned::Enum::new(
            "Status".to_owned(),
            owned::Representation::Tagged {
                tag: "kind".to_owned(),
                content: "value".to_owned(),
            },
            vec![
                owned::Variant::new("Idle".to_owned(), owned::Payload::Unit),
                owned::Variant::new(
                    "Loaded".to_owned(),
                    owned::Payload::Struct(vec![owned::Field::new(
                        "items".to_owned(),
                        owned::Schema::List(Box::new(owned::Schema::String)),
                    )]),
                ),
            ],
        );
        let module = MountedModuleSchema::new(
            "src/views/promo.tsx".to_owned(),
            "PromoProps".to_owned(),
            ContractHash(0x0123_4567_89ab_cdef),
            owned::Struct::new(
                "PromoProps".to_owned(),
                vec![
                    owned::Field::new("badge".to_owned(), owned::Schema::Struct(badge_schema)),
                    owned::Field::new("status".to_owned(), owned::Schema::Enum(status_enum)),
                    owned::Field::new(
                        "title".to_owned(),
                        owned::Schema::Accessor(Box::new(owned::Schema::String)),
                    ),
                    owned::Field::new(
                        "enabled".to_owned(),
                        owned::Schema::Signal(Box::new(owned::Schema::Bool)),
                    ),
                    owned::Field::new(
                        "note".to_owned(),
                        owned::Schema::Option(Box::new(owned::Schema::String)),
                    ),
                    owned::Field::new(
                        "onDismiss".to_owned(),
                        owned::Schema::Callback(vec![owned::Schema::Bool]),
                    ),
                    owned::Field::new(
                        "loadBadge".to_owned(),
                        owned::Schema::AsyncCallback {
                            argument: Box::new(owned::Schema::String),
                            result: Box::new(owned::Schema::Bool),
                        },
                    ),
                    owned::Field::new("footer".to_owned(), owned::Schema::ViewBuilder),
                ],
            ),
        );

        let dts = render_module_props_dts(&module).expect("render module dts");
        assert!(dts.contains("import type { Accessor, Element, Signal } from \"waterui\";"));
        assert!(dts.contains("export interface Badge {"));
        assert!(dts.contains("  count: number;"));
        assert!(dts.contains("  rank: bigint;"));
        assert!(dts.contains(
            "export type Status = { kind: \"Idle\" } | { kind: \"Loaded\"; value: { items: string[] } };"
        ));
        assert!(dts.contains("export interface Props {"));
        assert!(dts.contains("  badge: Badge;"));
        assert!(dts.contains("  title: Accessor<string>;"));
        assert!(dts.contains("  enabled: Signal<boolean>;"));
        assert!(dts.contains("  note?: string | null;"));
        assert!(dts.contains("  onDismiss: (arg0: boolean) => void;"));
        assert!(dts.contains("  loadBadge: (arg0: string) => Promise<boolean>;"));
        assert!(dts.contains("  footer: () => Element;"));
        assert!(dts.contains("export type ModuleDefaultExport = (props: Props) => Element;"));
    }

    #[test]
    fn renders_waterui_catalog_dts_with_modifier_order_and_children_slots() {
        const PADDING_TYPE: TypeSchema =
            TypeSchema::Union(&[TypeSchema::Bool, TypeSchema::Number(NumberKind::F64)]);
        const MODIFIERS: [ModifierSchema; 1] = [ModifierSchema::new(
            "padding",
            "Insets around the view.",
            &PADDING_TYPE,
        )];
        const VSTACK_ATTRS: StructSchema = StructSchema::new(
            "VStackAttributes",
            &[FieldSchema::new(
                "spacing",
                TypeSchema::Option(&TypeSchema::Accessor(&TypeSchema::Number(NumberKind::F32))),
            )],
        );
        const SPACER_ATTRS: StructSchema = StructSchema::new("SpacerAttributes", &[]);
        const COMPONENTS: [ComponentSchema; 2] = [
            ComponentSchema::new(
                "VStack",
                "Stacks its children top to bottom.",
                VSTACK_ATTRS,
                ChildrenSlot::Content,
            ),
            ComponentSchema::new("Spacer", "Flexible gap.", SPACER_ATTRS, ChildrenSlot::None),
        ];
        const SCHEMA: CatalogSchema = CatalogSchema::new(&COMPONENTS, &MODIFIERS);
        const BYTES: [u8; waterui_ts_schema::catalog_encoded_len(&SCHEMA) + 1] =
            encode_catalog(&SCHEMA);
        let decoded = decode_catalog(payload(&BYTES)).expect("decode catalog");
        let generated = render_waterui_declarations(&decoded).expect("render catalog dts");

        assert!(
            generated.jsx_runtime_dts.contains(MODIFIER_ORDER_SENTENCE),
            "modifier doc comment must open with ordering sentence"
        );
        assert!(
            generated
                .jsx_runtime_dts
                .contains("spacing?: MaybeReactive<number> | (() => number) | null;")
        );
        assert!(
            generated
                .jsx_runtime_dts
                .contains("export interface VStackProps extends WateruiModifiers {\n  spacing?:")
        );
        assert!(
            generated
                .jsx_runtime_dts
                .contains("  children?: Children;\n}")
        );
        assert!(
            generated
                .jsx_runtime_dts
                .contains("export interface SpacerProps extends WateruiModifiers {\n}")
        );
        assert!(generated.index_dts.contains("export declare function Show"));
    }

    #[test]
    fn schema_roundtrip_and_sync_leaf_cleanup() {
        const PROPS_SCHEMA: TypeSchema = TypeSchema::Struct(StructSchema::new(
            "AboutProps",
            &[FieldSchema::new(
                "version",
                TypeSchema::Number(NumberKind::U32),
            )],
        ));
        const PROPS_BYTES: [u8; waterui_ts_schema::encoded_len(&PROPS_SCHEMA) + 1] =
            encode(&PROPS_SCHEMA);
        const MOUNT_BYTES: [u8; waterui_ts_schema::mount_encoded_len(
            "src/about.tsx",
            "AboutProps",
            1,
        ) + 1] = encode_mount("src/about.tsx", "AboutProps", 1);
        let _ = MOUNT_BYTES;
        let props_payload = payload(&PROPS_BYTES);
        let hash = ts_contract_hash(props_payload);
        let half = encode_runtime_half::<
            { waterui_ts_schema::runtime_half_encoded_len(RuntimePart::Library, 42) + 1 },
        >(RuntimePart::Library, 42);
        assert_eq!(
            waterui_ts_schema::decode_runtime_half(payload(&half))
                .expect("decode half")
                .hash(),
            42
        );
        assert_ne!(hash, 0);

        let dir = tempfile::tempdir().expect("tempdir");
        let leaf = dir.path().join("leaf");
        let empty = TsBuildMetadata::empty();
        assert!(!empty.uses_ts());
        smol::block_on(async {
            fs::create_dir_all(leaf.join("src")).await?;
            fs::write(leaf.join(LEAF_REQUIREMENT_JSON), "stale").await?;
            fs::write(leaf.join(LEAF_REQUIREMENT_RS), "stale").await?;
            sync_leaf_ts_requirement(&leaf, &empty).await?;
            assert!(!leaf.join(LEAF_REQUIREMENT_JSON).exists());
            assert!(!leaf.join(LEAF_REQUIREMENT_RS).exists());
            Ok::<_, eyre::Report>(())
        })
        .expect("cleanup stale leaf TS requirement files");
    }

    #[test]
    fn builds_components_catalog_report_and_resolves_ts_feature_for_manifest() {
        const PADDING_TYPE: TypeSchema =
            TypeSchema::Union(&[TypeSchema::Bool, TypeSchema::Number(NumberKind::F64)]);
        const MODIFIERS: [ModifierSchema; 1] = [ModifierSchema::new(
            "padding",
            "Insets around the view.",
            &PADDING_TYPE,
        )];
        const VSTACK_ATTRS: StructSchema = StructSchema::new(
            "VStackAttributes",
            &[FieldSchema::new(
                "spacing",
                TypeSchema::Option(&TypeSchema::Accessor(&TypeSchema::Number(NumberKind::F32))),
            )],
        );
        const COMPONENTS: [ComponentSchema; 1] = [ComponentSchema::new(
            "VStack",
            "Stacks its children top to bottom.",
            VSTACK_ATTRS,
            ChildrenSlot::Content,
        )];
        const SCHEMA: CatalogSchema = CatalogSchema::new(&COMPONENTS, &MODIFIERS);
        const BYTES: [u8; waterui_ts_schema::catalog_encoded_len(&SCHEMA) + 1] =
            encode_catalog(&SCHEMA);

        let catalog = decode_catalog(payload(&BYTES)).expect("decode catalog");
        let report = build_components_catalog_report(&catalog).expect("build catalog report");
        assert_eq!(report.kind, "components");
        assert_eq!(report.components.len(), 1);
        assert_eq!(report.components[0].name, "VStack");
        assert_eq!(report.components[0].module, "waterui/jsx-runtime");
        assert_eq!(report.components[0].children, CatalogChildrenKind::Content);
        assert_eq!(report.components[0].attributes.len(), 1);
        assert!(!report.components[0].attributes[0].required);
        assert!(
            report.components[0]
                .signature
                .starts_with("<VStack spacing?: MaybeReactive<number>")
        );
        assert_eq!(report.modifiers.len(), 1);
        assert_eq!(report.modifiers[0].name, "padding");
        assert_eq!(report.modifiers[0].signature, "boolean | number");

        let json = serde_json::to_value(&report).expect("serialize report");
        assert_eq!(json["type"], "components");

        let app_manifest = cargo_toml::Manifest::from_str(
            "[package]\nname = \"my-app\"\nversion = \"0.1.0\"\n\n[dependencies]\nwaterui = \"0.6\"\n",
        )
        .unwrap();
        assert_eq!(
            resolve_ts_feature_for_manifest(&app_manifest, false).unwrap(),
            Some("waterui/ts".to_owned())
        );
        assert_eq!(
            resolve_ts_feature_for_manifest(&app_manifest, true).unwrap(),
            None
        );

        let renamed_manifest = cargo_toml::Manifest::from_str(
            "[package]\nname = \"my-app\"\nversion = \"0.1.0\"\n\n[dependencies]\nwui = { package = \"waterui\", version = \"0.6\" }\n",
        )
        .unwrap();
        assert_eq!(
            resolve_ts_feature_for_manifest(&renamed_manifest, false).unwrap(),
            Some("wui/ts".to_owned())
        );

        let unrelated_manifest = cargo_toml::Manifest::from_str(
            "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1\"\n",
        )
        .unwrap();
        assert!(resolve_ts_feature_for_manifest(&unrelated_manifest, false).is_err());
    }
}
