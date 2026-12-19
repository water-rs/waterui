//! Symbols embedded in compiled Rust artifacts.
//!
//! Procedural macros report metadata to the CLI through `waterui_meta_*`
//! records in the `.wmeta` metadata directory, and through plain exports such
//! as `waterui_preview_*`. The records are read from the directory section,
//! the exports by enumerating the artifact's symbol table; both are ground
//! truth, because macros, cfgs, and generics are already resolved in them. The artifact is the one the target build just
//! produced — [`crate::build::BuiltTarget::app_library`] — never a separate
//! host-profile compile.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;

use color_eyre::eyre::{Context as _, Result, bail};
use object::read::archive::ArchiveFile;
use object::{File, FileKind, Object, ObjectSection, ObjectSymbol};
use waterui_assets_planner::BundleMountMeta;
use waterui_meta::catalog::{CATALOG_META_NAME, CatalogEntry, decode_catalog};
use waterui_meta::{DIR_SECTION, PREVIEW_META_PREFIX, PreviewMeta, dir_records};
use waterui_ts_schema::{
    Catalog as TsCatalog, MountPoint as TsMountPoint, RuntimePart as TsRuntimePart,
    contract_hash as ts_contract_hash, decode as decode_ts_schema,
    decode_catalog as decode_ts_catalog, decode_mount as decode_ts_mount,
    decode_runtime_half as decode_ts_runtime_half, owned as ts_owned,
};

/// Prefix of `.wmeta` metadata directory records emitted by `tsx!`.
pub const TSX_META_PREFIX: &str = "waterui_meta_tsx_";
/// Prefix of `.wmeta` metadata directory records emitted by `#[derive(TsProps)]`.
pub const TSPROPS_META_PREFIX: &str = "waterui_meta_tsprops_";
/// Name of the `.wmeta` catalog record emitted by `waterui-internal`.
pub const TS_CATALOG_META_NAME: &str = "waterui_meta_ts_catalog";
/// Name of the `.wmeta` library runtime-fingerprint half record emitted by `waterui-ts`.
pub const TS_RUNTIME_LIBRARY_META_NAME: &str = "waterui_meta_ts_runtime_library";
/// Name of the `.wmeta` catalog runtime-fingerprint half record emitted by `waterui-internal`.
pub const TS_RUNTIME_CATALOG_META_NAME: &str = "waterui_meta_ts_runtime_catalog";

/// Symbols of one compiled Rust artifact: an rlib/staticlib archive (every
/// member parsed) or a single object/dylib.
///
/// The index is extracted once — the archive bytes are not retained — so a
/// copy costs a shared-pointer clone.
#[derive(Clone)]
pub struct ArtifactSymbols {
    index: Option<std::sync::Arc<SymbolIndex>>,
    has_symbols: bool,
}

/// The cheap-to-share view of one artifact's symbol surface: every parsed
/// object's raw symbol names and metadata-directory section bytes, in
/// object/section order, without the archive they were read from.
struct SymbolIndex {
    /// Raw symbol names from every parsed object, NUL-separated, in object
    /// order. Demangling stays a query-time concern so the common prefix
    /// lookups never pay for names nobody asks about.
    symbol_names: Vec<u8>,
    /// `.wmeta` (`__wmeta` on Mach-O) section payloads, in object/section
    /// order.
    dir_sections: Vec<Vec<u8>>,
}

impl ArtifactSymbols {
    /// An artifact that carries no symbols — the reading built no library
    /// artifact for the crate, so every lookup reports nothing found.
    ///
    /// The argument-free counterpart of [`Self::read`]; used by callers whose
    /// build legitimately produced no readable artifact.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            index: None,
            has_symbols: false,
        }
    }

    /// Read every symbol of the artifact at `path`.
    ///
    /// Archive members that do not parse as object files (for example
    /// `lib.rmeta`) are skipped silently.
    ///
    /// # Errors
    /// Returns an error when the file cannot be read or no part of it parses
    /// as a recognized object or archive.
    pub fn read(path: &Path) -> Result<Self> {
        let file = std::fs::File::open(path)
            .wrap_err_with(|| format!("failed to read artifact {}", path.display()))?;
        Self::from_file(path, file)
    }

    /// Read every symbol of the artifact through the already-open `file`.
    /// The build opens the file when Cargo reports it. The handle stays
    /// readable if a collector subsequently unlinks the path.
    ///
    /// # Errors
    /// Returns an error when the file cannot be read or no part of it parses
    /// as a recognized object or archive.
    pub(crate) fn from_file(path: &Path, mut file: std::fs::File) -> Result<Self> {
        let mut data = Vec::new();
        file.read_to_end(&mut data)
            .wrap_err_with(|| format!("failed to read artifact {}", path.display()))?;
        let mut index = SymbolIndex {
            symbol_names: Vec::new(),
            dir_sections: Vec::new(),
        };
        let mut objects = 0usize;
        let mut has_symbols = false;
        for_each_object(&data, |file| {
            objects += 1;
            has_symbols |= file.symbols().next().is_some();
            for name in file.symbols().filter_map(|symbol| symbol.name().ok()) {
                index.symbol_names.extend_from_slice(name.as_bytes());
                index.symbol_names.push(0);
            }
            for_each_dir_section(&file, |section| index.dir_sections.push(section.to_vec()));
        });
        if objects == 0 {
            bail!("{} is not a recognized object or archive", path.display());
        }
        Ok(Self {
            index: Some(std::sync::Arc::new(index)),
            has_symbols,
        })
    }

    /// Whether the artifact carried no symbols at all.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        !self.has_symbols
    }

    /// Leaf names the artifact carries that start with `prefix`:
    /// demangled symbol leaves plus the names of `name`, NUL, `payload`,
    /// NUL records parked in the `.wmeta` (`__wmeta` on Mach-O) metadata
    /// directory — which answer on a linked image that keeps no symbol
    /// table at all, like a PE binary. Deduplicated and sorted.
    ///
    /// Names are demangled with the `{:#}` alternate form so trailing hashes
    /// are dropped; un-mangled names pass through unchanged. Only a name
    /// whose raw form contains `prefix` is demangled: both Rust manglings
    /// spell an identifier's ASCII characters verbatim — a punycoded one
    /// keeps its ASCII code points in order ahead of the encoded rest — so
    /// a leaf that starts with an ASCII `prefix` carries it in the raw
    /// name too.
    #[must_use]
    pub fn leaves_with_prefix(&self, prefix: &str) -> Vec<String> {
        let Some(index) = &self.index else {
            return Vec::new();
        };
        let mut leaves = BTreeSet::new();
        for raw in index.symbol_names.split(|byte| *byte == 0) {
            let Ok(raw) = str::from_utf8(raw) else {
                continue;
            };
            if !raw.contains(prefix) {
                continue;
            }
            if let Some(leaf) = leaf_of(&demangled_name(raw))
                && leaf.starts_with(prefix)
            {
                leaves.insert(leaf.to_owned());
            }
        }
        for section in &index.dir_sections {
            leaves.extend(
                dir_records(section)
                    .filter_map(|record| std::str::from_utf8(record.name).ok())
                    .filter(|name| name.starts_with(prefix))
                    .map(str::to_owned),
            );
        }
        leaves.into_iter().collect()
    }

    /// The bundle-mount metadata a `waterui_meta_bundle_*` static carries.
    ///
    /// The macro records the mount and project roots with
    /// `std::fs::canonicalize`, which on Windows spells them as verbatim
    /// `\\?\C:\...` paths. Those are valid for the standard library but not
    /// for what the CLI hands them to — a frontend package manager's working
    /// directory, Xcode and Gradle inputs, equality against paths the CLI
    /// resolved itself — so both roots are simplified to their ordinary
    /// spelling here, at the one place the payload enters the CLI.
    ///
    /// # Errors
    /// Returns an error when the static is missing or its payload does not
    /// decode.
    pub fn bundle_mount_meta(&self, leaf: &str) -> Result<BundleMountMeta> {
        let mut meta = BundleMountMeta::from_payload(&self.meta_record(leaf)?)?;
        meta.set_path(dunce::simplified(meta.path()).to_path_buf());
        let project = meta
            .project()
            .map(|project| dunce::simplified(project).to_path_buf());
        meta.set_project(project);
        Ok(meta)
    }

    /// The payload of the metadata-directory record named `leaf`: a
    /// `name`, NUL, `payload`, NUL record parked in the `.wmeta` (`__wmeta`
    /// on Mach-O) section. A record names itself, so it resolves on a
    /// linked image that carries no symbol table.
    ///
    /// # Errors
    /// Returns an error when no record has that name or when two records
    /// with that name carry different payloads.
    pub fn meta_record(&self, leaf: &str) -> Result<Vec<u8>> {
        self.optional_meta_record(leaf)?
            .ok_or_else(|| eyre::eyre!("no metadata record named `{leaf}` in the artifact"))
    }

    /// The payload of the metadata-directory record named `leaf`, or `None`
    /// when the artifact carries no such record.
    ///
    /// # Errors
    /// Returns an error when two records with that name carry different
    /// payloads.
    pub fn optional_meta_record(&self, leaf: &str) -> Result<Option<Vec<u8>>> {
        let mut payloads = BTreeSet::new();
        for section in self.dir_sections() {
            payloads.extend(
                dir_records(section)
                    .filter(|record| record.name == leaf.as_bytes())
                    .map(|record| record.payload.to_vec()),
            );
        }
        let mut payloads = payloads.into_iter();
        let Some(payload) = payloads.next() else {
            return Ok(None);
        };
        if payloads.next().is_some() {
            bail!("artifact defines `{leaf}` more than once with different payloads");
        }
        Ok(Some(payload))
    }

    /// Every `#[preview]` record emitted into the artifact's `.wmeta`
    /// (`__wmeta` on Mach-O) metadata directory under `waterui_meta_preview_*`.
    ///
    /// Records are deduplicated by symbol (returning an error when two records
    /// for the same symbol disagree) and returned in deterministic
    /// `(module_path, name, symbol)` order.
    ///
    /// # Errors
    /// Returns an error when a `waterui_meta_preview_*` payload fails to
    /// decode or two records for the same preview symbol carry conflicting
    /// metadata.
    pub fn preview_records(&self) -> Result<Vec<PreviewMeta>> {
        let mut by_symbol = BTreeMap::<String, PreviewMeta>::new();
        self.visit_dir_records_with_prefix(PREVIEW_META_PREFIX, |record_name, payload| {
            let meta = PreviewMeta::from_payload(payload).wrap_err_with(|| {
                format!("failed to decode preview metadata record `{record_name}`")
            })?;
            let symbol = meta.symbol().to_string();
            if let Some(existing) = by_symbol.get(&symbol) {
                if existing != &meta {
                    bail!("artifact defines conflicting preview metadata records for `{symbol}`");
                }
            } else {
                by_symbol.insert(symbol, meta);
            }
            Ok(())
        })?;
        let mut records: Vec<PreviewMeta> = by_symbol.into_values().collect();
        records.sort_by(|left, right| {
            left.module_path()
                .cmp(right.module_path())
                .then_with(|| left.name().cmp(right.name()))
                .then_with(|| left.symbol().cmp(right.symbol()))
        });
        Ok(records)
    }

    /// Component-catalog entries embedded in the artifact's `.wmeta` directory
    /// under `waterui_meta_catalog`, when the crate declares catalog cases.
    ///
    /// # Errors
    /// Returns an error when the artifact carries conflicting catalog records
    /// or when a catalog record fails to decode.
    pub fn catalog_entries(&self) -> Result<Option<Vec<CatalogEntry>>> {
        let Some(payload) = self.optional_meta_record(CATALOG_META_NAME)? else {
            return Ok(None);
        };
        decode_catalog(&payload)
            .map(Some)
            .map_err(|error| eyre::eyre!("failed to decode `{CATALOG_META_NAME}`: {error}"))
    }

    /// Every `tsx!` mount record emitted into the artifact's `.wmeta` directory
    /// under `waterui_meta_tsx_*`, sorted deterministically by module id.
    ///
    /// # Errors
    /// Returns an error when a record fails to decode or two mount records for
    /// the same module declare conflicting props contracts.
    pub fn ts_mount_records(&self) -> Result<Vec<TsMountPoint>> {
        let mut by_module = BTreeMap::<String, TsMountPoint>::new();
        self.visit_dir_records_with_prefix(TSX_META_PREFIX, |record_name, payload| {
            let mount = decode_ts_mount(payload).wrap_err_with(|| {
                format!("failed to decode TS mount metadata record `{record_name}`")
            })?;
            if let Some(existing) = by_module.get(mount.module()) {
                if existing != &mount {
                    bail!(
                        "artifact defines conflicting `tsx!` mounts for `{}`: `{}` ({:016x}) vs `{}` ({:016x})",
                        mount.module(),
                        existing.props(),
                        existing.contract_hash(),
                        mount.props(),
                        mount.contract_hash()
                    );
                }
            } else {
                by_module.insert(mount.module().to_owned(), mount);
            }
            Ok(())
        })?;
        Ok(by_module.into_values().collect())
    }

    /// Every `#[derive(TsProps)]` / props schema record emitted into the
    /// artifact's `.wmeta` directory under `waterui_meta_tsprops_*`, keyed by
    /// its props `CONTRACT_HASH`.
    ///
    /// # Errors
    /// Returns an error when a schema payload fails to decode or two records
    /// share the same contract hash with different schemas.
    pub fn ts_props_records(&self) -> Result<BTreeMap<u64, ts_owned::Schema>> {
        let mut schemas = BTreeMap::<u64, ts_owned::Schema>::new();
        self.visit_dir_records_with_prefix(TSPROPS_META_PREFIX, |record_name, payload| {
            let hash = ts_contract_hash(payload);
            let schema = decode_ts_schema(payload).wrap_err_with(|| {
                format!("failed to decode TS props schema record `{record_name}`")
            })?;
            if let Some(existing) = schemas.get(&hash) {
                if existing != &schema {
                    bail!(
                        "artifact defines conflicting `waterui_meta_tsprops_*` schemas at hash {hash:016x}"
                    );
                }
            } else {
                schemas.insert(hash, schema);
            }
            Ok(())
        })?;
        Ok(schemas)
    }

    /// TypeScript JSX component catalog embedded under `waterui_meta_ts_catalog`,
    /// when linked into this artifact.
    ///
    /// # Errors
    /// Returns an error when conflicting catalog records exist or the payload fails to decode.
    pub fn ts_catalog(&self) -> Result<Option<TsCatalog>> {
        let Some(payload) = self.optional_meta_record(TS_CATALOG_META_NAME)? else {
            return Ok(None);
        };
        decode_ts_catalog(&payload)
            .map(Some)
            .wrap_err_with(|| format!("failed to decode `{TS_CATALOG_META_NAME}`"))
    }

    /// Decodes one half of the TypeScript runtime fingerprint from `leaf`
    /// (`waterui_meta_ts_runtime_library` or `waterui_meta_ts_runtime_catalog`),
    /// returning `Ok(None)` when absent.
    ///
    /// # Errors
    /// Returns an error when conflicting records exist, decoding fails, or the
    /// decoded part tag differs from `expected_part`.
    pub fn ts_runtime_half(&self, leaf: &str, expected_part: TsRuntimePart) -> Result<Option<u64>> {
        let Some(payload) = self.optional_meta_record(leaf)? else {
            return Ok(None);
        };
        let half = decode_ts_runtime_half(&payload)
            .wrap_err_with(|| format!("failed to decode `{leaf}`"))?;
        if half.part() != expected_part {
            bail!(
                "metadata record `{leaf}` carries {:?} instead of {:?}",
                half.part(),
                expected_part
            );
        }
        Ok(Some(half.hash()))
    }

    fn visit_dir_records_with_prefix(
        &self,
        prefix: &str,
        mut visitor: impl FnMut(&str, &[u8]) -> Result<()>,
    ) -> Result<()> {
        for section in self.dir_sections() {
            for record in dir_records(section) {
                if !record.name.starts_with(prefix.as_bytes()) {
                    continue;
                }
                let record_name = String::from_utf8_lossy(record.name);
                visitor(&record_name, record.payload)?;
            }
        }
        Ok(())
    }

    /// Every `.wmeta` (`__wmeta` on Mach-O) section the index kept, in
    /// object/section order.
    fn dir_sections(&self) -> impl Iterator<Item = &[u8]> {
        self.index
            .iter()
            .flat_map(|index| index.dir_sections.iter().map(Vec::as_slice))
    }
}

impl std::fmt::Debug for ArtifactSymbols {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArtifactSymbols")
            .field("has_symbols", &self.has_symbols)
            .finish_non_exhaustive()
    }
}

/// Invoke `f` on the bytes of every metadata-directory section `file`
/// carries — `.wmeta` on COFF and ELF, `__wmeta` on Mach-O.
fn for_each_dir_section<'a>(file: &File<'a>, mut f: impl FnMut(&'a [u8])) {
    for section in file.sections() {
        let Ok(name) = section.name() else { continue };
        if !matches!(name, DIR_SECTION | "__wmeta") {
            continue;
        }
        let Ok(data) = section.data() else { continue };
        f(data);
    }
}

/// Invoke `f` on every object file contained in `data`: each member of an
/// archive, or `data` itself when it is a single object/dylib.
fn for_each_object<'a>(data: &'a [u8], mut f: impl FnMut(File<'a>)) {
    if matches!(FileKind::parse(data), Ok(FileKind::Archive))
        && let Ok(archive) = ArchiveFile::parse(data)
    {
        for member in archive.members().flatten() {
            if member.name() == b"lib.rmeta" {
                continue;
            }
            if let Ok(member_data) = member.data(data)
                && let Ok(file) = File::parse(member_data)
            {
                f(file);
            }
        }
        return;
    }
    if let Ok(file) = File::parse(data) {
        f(file);
    }
}

/// Demangle a raw symbol name, dropping the trailing disambiguation hash.
///
/// Mach-O prepends `_` to every external symbol; the legacy/v0 manglings
/// absorb it during demangling, but `#[no_mangle]` names keep it, so it is
/// stripped afterwards.
fn demangled_name(raw: &str) -> String {
    let demangled = format!("{:#}", rustc_demangle::demangle(raw));
    demangled
        .strip_prefix('_')
        .map_or_else(|| demangled.clone(), str::to_owned)
}

/// The leaf segment of a possibly-qualified demangled name.
fn leaf_of(name: &str) -> Option<&str> {
    name.rsplit("::").next().filter(|leaf| !leaf.is_empty())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::{Path, PathBuf};

    use super::*;

    /// The `cargo build` artifact stream for `fixture`'s own manifest — the
    /// same `compiler-artifact` scan [`crate::build::compiler_artifacts`]
    /// applies to a real target build, so tests read exactly the artifacts a
    /// `water` build produces.
    fn built_fixture(
        host: &crate::toolchain::Host,
        fixture: &Path,
        extra_args: &[&str],
    ) -> std::io::Result<Vec<cargo_metadata::Artifact>> {
        let output = host
            .std_command("cargo")?
            .args(["build", "--message-format=json-render-diagnostics"])
            .args(extra_args)
            .current_dir(fixture)
            .output()
            .expect("cargo build runs");
        assert!(
            output.status.success(),
            "the fixture build must succeed:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        crate::build::compiler_artifacts(&output.stdout)
            .map_err(|error| std::io::Error::other(format!("{error}")))
    }

    /// The library artifact `cargo build --lib` reported for `fixture`'s own
    /// manifest, selected the way `crate::build::app_library_artifact`
    /// selects it for a real target build.
    pub fn built_lib_fixture(fixture: &Path, extra_args: &[&str]) -> std::io::Result<PathBuf> {
        let mut args = Vec::with_capacity(extra_args.len() + 1);
        args.push("--lib");
        args.extend_from_slice(extra_args);
        let artifacts = built_fixture(
            &crate::toolchain::Host::current()
                .without_cargo_target_dir()
                .without_apple_deployment_targets(),
            fixture,
            &args,
        )?;
        Ok(
            crate::build::app_library_artifact(&artifacts, &fixture.join("Cargo.toml"))
                .expect("the artifact scan parses")
                .expect("cargo reported a library artifact for the fixture"),
        )
    }

    #[test]
    fn reads_meta_records_and_exports_from_built_rlib() -> std::io::Result<()> {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/meta_static");
        let rlib = built_lib_fixture(&fixture, &[])?;
        let symbols = ArtifactSymbols::read(&rlib).expect("rlib should parse");
        let previews = symbols.leaves_with_prefix("waterui_preview_");
        assert_eq!(previews, ["waterui_preview_meta_static_probe"]);
        assert_eq!(
            symbols
                .meta_record("waterui_meta_test_dir_probe")
                .expect("the dir record should be present"),
            b"dir probe",
            "a `.wmeta` record answers with its payload field, not the record"
        );
        Ok(())
    }

    /// The same fixture built for `wasm32-unknown-unknown`: an rlib there is
    /// an archive of wasm objects, which `for_each_object` must parse so the
    /// `waterui_*` names still enumerate. Static payload bytes live in wasm
    /// data segments the `object` reader does not expose back to a section
    /// index, so this format covers enumeration only.
    #[test]
    fn reads_meta_static_names_from_wasm_rlib() -> std::io::Result<()> {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/meta_static");
        let rlib = built_lib_fixture(&fixture, &["--target", "wasm32-unknown-unknown"])?;
        let symbols = ArtifactSymbols::read(&rlib).expect("wasm rlib should parse");
        let previews = symbols.leaves_with_prefix("waterui_preview_");
        assert_eq!(previews, ["waterui_preview_meta_static_probe"]);
        assert_eq!(
            symbols.leaves_with_prefix("waterui_meta_"),
            ["waterui_meta_test_dir_probe"],
            "the wasm rlib must enumerate the meta static names"
        );
        Ok(())
    }

    /// `#[used]` is linker-retained (`no_dead_strip` on Mach-O), so every
    /// `waterui_meta_*` static is `#[cfg(debug_assertions)]`: a release rlib
    /// must carry none.
    #[test]
    fn release_rlib_carries_no_meta_statics() -> std::io::Result<()> {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/meta_static");
        let rlib = built_lib_fixture(&fixture, &["--release"])?;
        let symbols = ArtifactSymbols::read(&rlib).expect("release rlib should parse");
        assert!(
            symbols.leaves_with_prefix("waterui_meta_").is_empty(),
            "a release rlib must not carry waterui_meta_* statics"
        );
        Ok(())
    }

    #[test]
    fn reads_sibling_preview_records_from_wmeta_and_omits_them_in_release() -> std::io::Result<()> {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/preview_meta");
        let debug_rlib = built_lib_fixture(&fixture, &["--offline"])?;
        let debug_symbols = ArtifactSymbols::read(&debug_rlib).expect("debug rlib should parse");
        let records = debug_symbols
            .preview_records()
            .expect("preview records should decode");
        assert_eq!(records.len(), 2, "expected two sibling card previews");
        assert_eq!(
            records[0].symbol(),
            "waterui_preview_preview_meta::alpha::card"
        );
        assert_eq!(records[0].name(), "card");
        assert_eq!(records[0].module_path(), "preview_meta::alpha");
        assert_eq!(records[0].crate_relative_path(), "alpha::card");
        assert!(records[0].file().ends_with("lib.rs"));
        assert!(records[0].line() > 0);
        assert_eq!(records[0].frame_size(), None);

        assert_eq!(
            records[1].symbol(),
            "waterui_preview_preview_meta::beta::card"
        );
        assert_eq!(records[1].name(), "card");
        assert_eq!(records[1].module_path(), "preview_meta::beta");
        assert_eq!(records[1].crate_relative_path(), "beta::card");
        assert!(records[1].file().ends_with("lib.rs"));
        assert!(records[1].line() > records[0].line());
        assert_eq!(records[1].frame_size(), Some((320.0, 240.0)));

        let release_rlib = built_lib_fixture(&fixture, &["--offline", "--release"])?;
        let release_symbols =
            ArtifactSymbols::read(&release_rlib).expect("release rlib should parse");
        assert!(
            release_symbols
                .preview_records()
                .expect("release preview records decode")
                .is_empty(),
            "release rlib must carry zero preview records"
        );
        Ok(())
    }

    /// The fixture's rlib, selected by target name and kind — never the
    /// `waterui-meta` path dependency's.
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    fn retention_lib(artifacts: &[cargo_metadata::Artifact]) -> PathBuf {
        artifacts
            .iter()
            .find(|artifact| {
                artifact.target.name == "meta_retention"
                    && artifact.target.kind.iter().any(|kind| {
                        matches!(
                            kind,
                            cargo_metadata::TargetKind::Lib | cargo_metadata::TargetKind::RLib
                        )
                    })
            })
            .and_then(|artifact| {
                artifact
                    .filenames
                    .iter()
                    .find(|path| path.extension() == Some("rlib"))
            })
            .map(|path| path.as_std_path().to_path_buf())
            .expect("cargo reported the fixture rlib")
    }

    /// The fixture's linked binary, selected by target name and kind.
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    fn retention_bin(artifacts: &[cargo_metadata::Artifact]) -> PathBuf {
        artifacts
            .iter()
            .find(|artifact| {
                artifact.target.name == "meta-retention"
                    && artifact
                        .target
                        .kind
                        .iter()
                        .any(|kind| matches!(kind, cargo_metadata::TargetKind::Bin))
            })
            .and_then(|artifact| artifact.executable.clone())
            .map(Into::into)
            .expect("cargo reported the fixture binary")
    }

    /// Stages `tests/fixtures/meta_retention/src/` into `fixture` and writes
    /// its manifest: one package, the checkout's `utils/meta` by path, one
    /// codegen unit in both profiles so linking the marker pulls the object
    /// the records live in.
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    fn stage_retention_fixture(cli_dir: &Path, fixture: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(fixture.join("src"))?;
        for source in ["lib.rs", "main.rs"] {
            std::fs::copy(
                cli_dir
                    .join("tests/fixtures/meta_retention/src")
                    .join(source),
                fixture.join("src").join(source),
            )?;
        }

        let mut package = cargo_toml::Package::new(
            "meta-retention".to_string(),
            "0.0.0".parse().expect("fixture version"),
        );
        package.edition = cargo_toml::Inheritable::Set(cargo_toml::Edition::E2024);
        let mut manifest = cargo_toml::Manifest::<()> {
            package: Some(package),
            ..Default::default()
        };
        manifest.dependencies.insert(
            "waterui-meta".to_string(),
            cargo_toml::Dependency::Detailed(Box::new(cargo_toml::DependencyDetail {
                path: Some(
                    cli_dir
                        .join("../utils/meta")
                        .to_str()
                        .expect("the meta crate path is UTF-8")
                        .to_string(),
                ),
                ..Default::default()
            })),
        );
        let single_cgu = cargo_toml::Profile {
            codegen_units: Some(1),
            ..Default::default()
        };
        manifest.profile.dev = Some(single_cgu.clone());
        manifest.profile.release = Some(single_cgu);
        std::fs::write(
            fixture.join("Cargo.toml"),
            toml::to_string(&manifest)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?,
        )
    }

    /// The records the shared `waterui_meta::dir_static!` emits stay in the
    /// rlib in every profile — the CLI reads them there — while the
    /// `__DWARF,__wmeta` placement lets `ld` strip them from a release
    /// binary: debug's `__DATA,__wmeta` keeps them in the linked image.
    ///
    /// Runs its own `cargo build` twice against fixture sources, so it is
    /// ignored for the suite and selected on an Apple aarch64 host.
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    #[ignore = "builds the fixture for debug and release"]
    #[test]
    fn apple_release_metadata_retention() -> std::io::Result<()> {
        const RECORDS: [(&str, &[u8]); 3] = [
            ("waterui_meta_retention_root", b"root record"),
            ("waterui_meta_retention_private", b"private module record"),
            ("waterui_meta_retention_anon", b"anonymous const record"),
        ];

        let cli_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let staging = tempfile::tempdir()?;
        let fixture = staging.path().join("meta-retention");
        stage_retention_fixture(cli_dir, &fixture)?;

        // A persistent target under the worktree lets a nextest retry and a
        // later run resume the two fixture builds rather than recompile.
        let target_dir = cli_dir
            .parent()
            .expect("cli has a worktree parent")
            .join("target/meta-retention");
        std::fs::create_dir_all(&target_dir)?;
        let host = crate::toolchain::Host::current()
            .with_env("CARGO_TARGET_DIR", &target_dir)
            .with_env("CARGO_NET_OFFLINE", "true");

        let debug = built_fixture(&host, &fixture, &["--offline"])?;
        let release = built_fixture(&host, &fixture, &["--offline", "--release"])?;

        for archive in [retention_lib(&debug), retention_lib(&release)] {
            let symbols = ArtifactSymbols::read(&archive).expect("fixture rlib parses");
            for (name, payload) in RECORDS {
                assert_eq!(
                    symbols
                        .meta_record(name)
                        .unwrap_or_else(|_| panic!("{name} in {}", archive.display())),
                    payload,
                    "{name} in {}",
                    archive.display(),
                );
            }
        }
        let debug_symbols =
            ArtifactSymbols::read(&retention_bin(&debug)).expect("the debug image parses");
        for (name, payload) in RECORDS {
            assert_eq!(
                debug_symbols
                    .meta_record(name)
                    .unwrap_or_else(|_| panic!("{name} in the debug image")),
                payload,
                "{name} in the debug image",
            );
        }

        let release_image = std::fs::read(retention_bin(&release))?;
        let object = File::parse(&*release_image).expect("the release image parses");
        assert!(
            object
                .sections()
                .all(|section| section.name() != Ok("__wmeta")),
            "ld stripped __DWARF,__wmeta from the release binary"
        );
        Ok(())
    }

    /// The `web_meta` fixture staged against the pinned framework: its sources
    /// copied beside a manifest whose `waterui` dependency resolves the
    /// enclosing checkout by path, so the revision lives in one place.
    ///
    /// The fixture lives under `target/test-fixtures/` rather than a tempdir:
    /// its `cargo build --lib` compiles the pinned framework's graph, which is
    /// the expensive part, and a persistent target dir lets a nextest retry —
    /// and the next cached CI run — resume that compile instead of restarting
    /// it cold every attempt. Sources stage into a wiped `crate/` beside the
    /// persistent `target/` so a file deleted from `tests/fixtures/web_meta`
    /// cannot survive in the staged tree.
    ///
    /// The returned file handle is a held lock covering the fixture for the
    /// whole test: a second caller's restage waits rather than wiping `crate/`
    /// under this one's build.
    fn web_meta_fixture() -> (PathBuf, std::fs::File) {
        let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/web_meta");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/test-fixtures/web-meta");
        std::fs::create_dir_all(&fixture).expect("the fixture directory is creatable");
        let lock_path = fixture.join(".restage.lock");
        let restage_lock = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .expect("the restage lock opens");
        fs4::FileExt::lock(&restage_lock).expect("the restage lock acquires");

        let staged = fixture.join("crate");
        for entry in std::fs::read_dir(&fixture).expect("the fixture directory is readable") {
            let path = entry.expect("a fixture entry is readable").path();
            if path == fixture.join("target") || path == staged || path == lock_path {
                continue;
            }
            if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            }
            .expect("a stale fixture entry is removable");
        }
        // `crate/` itself is wiped too — its `Cargo.lock` is re-seeded from
        // the checkout's below rather than kept, so a lock the first build
        // resolved cannot pin the checkout's git-pinned split crates to a
        // stale `dev` commit (#3577).
        if staged.is_dir() {
            std::fs::remove_dir_all(&staged).expect("the staged crate is removable");
        }
        fs_extra::dir::copy(
            &sources,
            &staged,
            &fs_extra::dir::CopyOptions::new()
                .content_only(true)
                .overwrite(true),
        )
        .expect("the fixture sources copy");
        std::fs::write(staged.join("Cargo.toml"), web_meta_manifest())
            .expect("the manifest is written");
        // The fixture is built with plain `cargo`, so the deployment targets
        // its `Water.toml` declares reach the build the way they reach a
        // project's own `cargo` commands: through the generated
        // `.cargo/config.toml`, which `built_lib_fixture` keeps the enclosing
        // workspace's inherited targets from overriding.
        let manifest = crate::project::Manifest::parse(
            &std::fs::read_to_string(staged.join("Water.toml")).expect("the fixture Water.toml"),
        )
        .expect("the fixture Water.toml parses");
        let declared = manifest.apple().deployment_targets();
        let cargo_config = futures_lite::future::block_on(async {
            crate::framework::ResolvedFramework::for_local_checkout(
                &crate::toolchain::Host::current(),
                &crate::pinned_framework::checkout(),
            )
            .await
            .expect("the pinned framework resolves")
            .cargo_config(&staged, declared)
            .await
            .expect("the fixture's deployment targets resolve")
        });
        std::fs::create_dir_all(staged.join(".cargo")).expect("the cargo config directory");
        std::fs::write(staged.join(".cargo/config.toml"), cargo_config.to_string())
            .expect("the cargo config is written");
        // The staged lock starts from the checkout's — the fixture build
        // runs without `--locked`, so Cargo prunes it to the fixture's graph
        // while keeping every version the checkout records.
        std::fs::copy(
            crate::pinned_framework::checkout().join("Cargo.lock"),
            staged.join("Cargo.lock"),
        )
        .expect("the fixture lock seeds from the checkout's");
        (fixture, restage_lock)
    }

    /// The staged fixture's `Cargo.toml`, with the `waterui` dependency
    /// resolved by path to the enclosing workspace — the checkout this crate
    /// lives in, which is the revision its own framework deps compile.
    fn web_meta_manifest() -> String {
        #[derive(serde::Serialize)]
        struct Manifest {
            package: Package,
            workspace: toml::Table,
            dependencies: std::collections::BTreeMap<&'static str, Dependency>,
            patch: toml::Table,
            profile: Profile,
        }
        #[derive(serde::Serialize)]
        struct Package {
            name: &'static str,
            version: &'static str,
            edition: &'static str,
        }
        #[derive(serde::Serialize)]
        struct Dependency {
            path: String,
            #[serde(rename = "default-features")]
            default_features: bool,
            features: Vec<&'static str>,
        }
        #[derive(serde::Serialize)]
        struct Profile {
            dev: DevProfile,
        }
        /// The rlib is read for `waterui_meta_*` statics, which live behind
        /// `debug_assertions` — debug info itself buys the test nothing, and
        /// emitting it for the whole framework graph is a real slice of a cold
        /// build's time.
        #[derive(serde::Serialize)]
        struct DevProfile {
            debug: u8,
        }

        let checkout = crate::pinned_framework::checkout();
        // The `[patch]` table the local-checkout resolver computes for the
        // pinned framework — its root `[patch.crates-io]` plus every
        // framework member — so the fixture tracks the selected revision's
        // dependency graph instead of a hand-maintained list that drifts
        // stale (#1638). An extracted crate the facade links from crates.io
        // (e.g. `waterui-image`) otherwise resolves registry copies of
        // framework crates, and every `View` becomes a different type on
        // either side.
        let patches = crate::framework::checkout_patch_tables(&checkout)
            .expect("the framework patch set resolves");
        let patch = toml::Value::try_from(&patches)
            .expect("the patch set serializes")
            .as_table()
            .expect("a patch set is a table")
            .clone();
        // The lean facade: `include_web!` expands against `waterui::webview`
        // and `waterui::Bundle`, nothing else of the framework is needed.
        let manifest = Manifest {
            package: Package {
                name: "web-meta",
                version: "0.0.0",
                edition: "2024",
            },
            workspace: toml::Table::new(),
            dependencies: std::iter::once((
                "waterui",
                Dependency {
                    path: checkout.to_string_lossy().into_owned(),
                    default_features: false,
                    features: vec!["webview", "assets"],
                },
            ))
            .collect(),
            patch,
            profile: Profile {
                dev: DevProfile { debug: 0 },
            },
        };
        toml::to_string(&manifest).expect("the manifest serializes")
    }

    /// `include_web!` is the one web mount an application declares; its
    /// metadata must reach the CLI through the same `waterui_meta_bundle_*`
    /// channel a plain `include_bundle!` uses, carrying the frontend project
    /// root so `water run` knows what to build (#587). The macro expands
    /// against the `waterui` facade, which this crate does not link, so the
    /// fixture builds the enclosing workspace's facade — a cold framework
    /// compile that belongs to the nightly job.
    #[test]
    #[ignore = "builds the fixture against the enclosing workspace"]
    fn reads_include_web_mount_meta_from_built_rlib() -> std::io::Result<()> {
        futures_lite::future::block_on(async {
            let (fixture, _restage_guard) = web_meta_fixture();
            let project = fixture.join("crate");
            let rlib = built_lib_fixture(&project, &[])?;
            let symbols = ArtifactSymbols::read(&rlib).expect("rlib should parse");
            let meta = symbols
                .bundle_mount_meta("waterui_meta_bundle_web")
                .expect("payload should decode as BundleMountMeta");
            assert_eq!(meta.mount(), "web");
            assert!(
                meta.path().ends_with("dist"),
                "the default out dir is dist: {}",
                meta.path().display()
            );
            assert_eq!(
                meta.project().map(PathBuf::as_path),
                Some(
                    dunce::canonicalize(project.join("web"))
                        .as_deref()
                        .expect("web root")
                )
            );
            Ok(())
        })
    }
}
