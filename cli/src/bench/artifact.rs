//! Portable bench artifacts: build on one machine, run on another without
//! workspace source, `cargo`, `cargo-nextest`, or network access.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

use cargo_metadata::{Message, MetadataCommand};
use eyre::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use target_lexicon::{OperatingSystem, Triple};
use waterui_assets_planner::{FontPlatform, FontSource, GraphScope, dependency_font_declarations};
use waterui_preview_protocol::bench::{BenchBudgets, BenchRunConfig};
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

use super::{
    BenchSuiteRun, absolute_path, apply_bench_run_envs, collect_reports, ensure_reports_non_empty,
    is_bench_test, prepare_report_dir,
};
use crate::toolchain::Host;

/// Current on-disk schema version of `manifest.json` inside a bench artifact.
pub const BENCH_ARTIFACT_SCHEMA_VERSION: u32 = 1;

/// Name of the top-level manifest file inside a bench artifact.
pub const BENCH_ARTIFACT_MANIFEST_FILE: &str = "manifest.json";

/// Environment variable telling `waterui-testing` to read bundled declared
/// fonts instead of running `cargo metadata` against `CARGO_MANIFEST_DIR`.
const DECLARED_FONTS_MANIFEST_ENV: &str = "WATERUI_DECLARED_FONTS_MANIFEST";

/// Suffix appended to each packaged executable for its sidecar font manifest.
const BUNDLED_FONTS_SUFFIX: &str = ".waterui-bundled-fonts.json";

/// JSON shape read by `waterui-testing::declared_fonts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BundledDeclaredFontsManifest {
    fonts: Vec<PathBuf>,
}

/// Top-level manifest written at `manifest.json` inside a bench artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchArtifactManifest {
    /// Format version (`BENCH_ARTIFACT_SCHEMA_VERSION`).
    pub schema_version: u32,
    /// Target triple the packaged test executables were compiled for.
    pub target_triple: String,
    /// Bench executables contained in this artifact.
    pub binaries: Vec<BenchArtifactBinary>,
}

/// One packaged test executable carrying one or more `#[waterui::bench]` tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchArtifactBinary {
    /// Cargo package name that owns this test target.
    pub crate_name: String,
    /// Cargo target name.
    pub target_name: String,
    /// Path to the executable relative to the artifact root (forward slashes).
    pub executable: String,
    /// Path to the sidecar bundled-fonts manifest relative to the artifact root.
    pub fonts_manifest: String,
    /// Exact Rust test names (`--exact`) inside `executable` matching
    /// `waterui_bench_` (and any build-time filter).
    pub benches: Vec<String>,
}

/// Options for building a self-contained bench artifact.
#[derive(Debug, Clone)]
pub struct BenchArtifactBuildOptions {
    /// Project or crate directory containing the benches.
    path: PathBuf,
    /// Output archive path for the built bench artifact.
    output: PathBuf,
    /// Optional substring narrowing which benches are packaged.
    filter: Option<String>,
}

impl BenchArtifactBuildOptions {
    /// Options building a bench artifact for the project at `path` into `output`.
    #[must_use]
    pub const fn new(path: PathBuf, output: PathBuf, filter: Option<String>) -> Self {
        Self {
            path,
            output,
            filter,
        }
    }

    /// Project or crate directory containing the benches.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Output archive path for the built bench artifact.
    #[must_use]
    pub fn output(&self) -> &Path {
        &self.output
    }

    /// Optional substring narrowing which benches are packaged.
    #[must_use]
    pub fn filter(&self) -> Option<&str> {
        self.filter.as_deref()
    }
}

/// Summary of a completed bench artifact build.
#[derive(Debug, Clone)]
pub struct BenchArtifactBuild {
    /// Path of the written artifact archive.
    output: PathBuf,
    /// Target triple the artifact targets.
    target_triple: String,
    /// Number of test executables packaged.
    binary_count: usize,
    /// Total number of `#[waterui::bench]` entries packaged.
    bench_count: usize,
    /// Number of unique declared font files bundled.
    font_count: usize,
}

impl BenchArtifactBuild {
    /// Path of the written artifact archive.
    #[must_use]
    pub fn output(&self) -> &Path {
        &self.output
    }

    /// Target triple the artifact targets.
    #[must_use]
    pub fn target_triple(&self) -> &str {
        &self.target_triple
    }

    /// Number of test executables packaged.
    #[must_use]
    pub const fn binary_count(&self) -> usize {
        self.binary_count
    }

    /// Total number of `#[waterui::bench]` entries packaged.
    #[must_use]
    pub const fn bench_count(&self) -> usize {
        self.bench_count
    }

    /// Number of unique declared font files bundled.
    #[must_use]
    pub const fn font_count(&self) -> usize {
        self.font_count
    }
}

/// Options for running benches from a prebuilt bench artifact.
#[derive(Debug, Clone)]
pub struct BenchArtifactRunOptions {
    /// Path to a bench artifact archive or extracted artifact directory.
    artifact: PathBuf,
    /// Optional substring narrowing which benches run.
    filter: Option<String>,
    /// Frame-run shape exported to the benches.
    config: BenchRunConfig,
    /// Directory receiving per-bench report JSON files (a temp dir when unset).
    report_dir: Option<PathBuf>,
    /// Budget caps exported to the benches.
    budget_caps: BenchBudgets,
}

impl BenchArtifactRunOptions {
    /// Options running benches from `artifact`.
    #[must_use]
    pub const fn new(
        artifact: PathBuf,
        filter: Option<String>,
        config: BenchRunConfig,
        report_dir: Option<PathBuf>,
        budget_caps: BenchBudgets,
    ) -> Self {
        Self {
            artifact,
            filter,
            config,
            report_dir,
            budget_caps,
        }
    }

    /// Path to the bench artifact archive or extracted directory.
    #[must_use]
    pub fn artifact(&self) -> &Path {
        &self.artifact
    }

    /// Optional substring narrowing which benches run.
    #[must_use]
    pub fn filter(&self) -> Option<&str> {
        self.filter.as_deref()
    }

    /// Frame-run shape exported to the benches.
    #[must_use]
    pub const fn config(&self) -> &BenchRunConfig {
        &self.config
    }

    /// Directory receiving per-bench report JSON files.
    #[must_use]
    pub fn report_dir(&self) -> Option<&Path> {
        self.report_dir.as_deref()
    }

    /// Budget caps exported to the benches.
    #[must_use]
    pub const fn budget_caps(&self) -> &BenchBudgets {
        &self.budget_caps
    }
}

/// Compiled test executable carrying at least one matching bench test.
struct BuiltBenchTarget {
    crate_name: String,
    manifest_path: PathBuf,
    target_name: String,
    executable_path: PathBuf,
    benches: Vec<String>,
}

/// Builds a self-contained bench artifact archive at `options.output`.
///
/// Compiles the project's test binaries with Cargo, discovers `#[waterui::bench]`
/// tests, resolves each owning package's declared local fonts via `cargo metadata`,
/// and packages executables, sidecar font manifests, fonts, and `manifest.json`
/// into a single zip archive that runs without workspace source, Cargo, or network.
///
/// # Errors
/// Returns an error when compilation fails, no matching benches exist, declared
/// font metadata/files fail to resolve, or the archive cannot be written.
pub async fn build_bench_artifact(
    host: &Host,
    options: BenchArtifactBuildOptions,
) -> Result<BenchArtifactBuild> {
    let project_path = absolute_path(host, &options.path);
    if !project_path.join("Cargo.toml").is_file() {
        bail!(
            "cannot build bench artifact: `{}` does not contain a Cargo.toml",
            project_path.display()
        );
    }

    let output_path = absolute_path(host, &options.output);
    if output_path.is_dir() {
        bail!(
            "bench artifact output `{}` is an existing directory; pass an archive file path",
            output_path.display()
        );
    }

    let target_triple = Triple::host().to_string();
    let font_platform = host_font_platform()?;

    let built_artifacts = compile_test_artifacts(host, &project_path).await?;
    let mut bench_targets = Vec::new();
    for built in built_artifacts {
        let benches =
            discover_benches(host, &built.executable_path, options.filter.as_deref()).await?;
        if benches.is_empty() {
            continue;
        }
        bench_targets.push(BuiltBenchTarget {
            crate_name: built.crate_name,
            manifest_path: built.manifest_path,
            target_name: built.target_name,
            executable_path: built.executable_path,
            benches,
        });
    }

    if bench_targets.is_empty() {
        bail!(
            "no `#[waterui::bench]` tests were found under {}{}",
            project_path.display(),
            options
                .filter
                .as_deref()
                .map_or_default(|filter| format!(" matching `{filter}`"))
        );
    }

    let mut package_fonts: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    for target in &bench_targets {
        if package_fonts.contains_key(&target.manifest_path) {
            continue;
        }
        let fonts =
            resolve_package_local_fonts(host, &target.manifest_path, &target_triple, font_platform)
                .await?;
        package_fonts.insert(target.manifest_path.clone(), fonts);
    }

    write_bench_artifact_archive(&output_path, &target_triple, &bench_targets, &package_fonts)
}

/// Executes benches from a prebuilt artifact archive or extracted directory and
/// collects their reports without requiring `cargo`, `cargo-nextest`, workspace
/// source, or network access.
///
/// # Errors
/// Returns an error when the artifact cannot be read/extracted, `manifest.json`
/// is invalid or built for a different target triple, no benches match `filter`,
/// or report files fail to parse.
pub async fn run_bench_artifact(
    host: &Host,
    options: BenchArtifactRunOptions,
) -> Result<BenchSuiteRun> {
    let artifact_path = absolute_path(host, &options.artifact);
    let _extracted_dir;
    let artifact_root = if artifact_path.is_dir() {
        artifact_path
    } else if artifact_path.is_file() {
        let temp_dir = tempfile::Builder::new()
            .prefix("waterui-bench-artifact-")
            .tempdir_in(host.temp_dir())
            .wrap_err("failed to create temporary directory for bench artifact extraction")?;
        let extract_root = temp_dir.path().to_path_buf();
        extract_zip_archive(&artifact_path, &extract_root)?;
        _extracted_dir = temp_dir;
        extract_root
    } else {
        bail!(
            "bench artifact `{}` does not exist or is neither a file nor directory",
            artifact_path.display()
        );
    };

    let manifest = read_and_validate_manifest(&artifact_root)?;
    let selected = select_artifact_benches(&artifact_root, &manifest, options.filter.as_deref())?;

    let (_report_temp_dir, report_dir) =
        prepare_report_dir(host, options.report_dir.as_deref()).await?;

    let mut all_succeeded = true;
    for invocation in &selected {
        let ok = run_single_artifact_bench(
            host,
            &artifact_root,
            invocation,
            &report_dir,
            options.config,
            options.budget_caps,
        )
        .await?;
        all_succeeded &= ok;
    }

    let reports = collect_reports(&report_dir).await?;
    ensure_reports_non_empty(
        &reports,
        all_succeeded,
        &format!(
            "bench artifact `{}` produced no reports{}",
            options.artifact.display(),
            options
                .filter
                .as_deref()
                .map_or_default(|filter| format!(" matching `{filter}`"))
        ),
    )?;

    Ok(BenchSuiteRun::new(reports, all_succeeded))
}

struct CompiledTestArtifact {
    crate_name: String,
    manifest_path: PathBuf,
    target_name: String,
    executable_path: PathBuf,
}

async fn compile_test_artifacts(
    host: &Host,
    project_path: &Path,
) -> Result<Vec<CompiledTestArtifact>> {
    let mut command = smol::process::Command::from(host.std_command("cargo")?);
    command
        .args([
            "test",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ])
        .current_dir(project_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);

    let output = command
        .output()
        .await
        .wrap_err("failed to invoke `cargo test --no-run`")?;
    if !output.status.success() {
        bail!(
            "`cargo test --no-run` failed in `{}` with status {}",
            project_path.display(),
            output.status
        );
    }

    let mut built = Vec::new();
    let mut package_names: BTreeMap<PathBuf, String> = BTreeMap::new();

    for message in Message::parse_stream(output.stdout.as_slice()) {
        let message = message.wrap_err("failed to parse Cargo build JSON message")?;
        if let Message::CompilerArtifact(artifact) = message
            && artifact.profile.test
            && let Some(executable) = artifact.executable
        {
            let manifest_path = artifact.manifest_path.into_std_path_buf();
            let crate_name = if let Some(name) = package_names.get(&manifest_path) {
                name.clone()
            } else {
                let name = read_package_name(host, &manifest_path).await?;
                package_names.insert(manifest_path.clone(), name.clone());
                name
            };
            built.push(CompiledTestArtifact {
                crate_name,
                manifest_path,
                target_name: artifact.target.name,
                executable_path: executable.into_std_path_buf(),
            });
        }
    }

    if built.is_empty() {
        bail!(
            "`cargo test --no-run` built no test executables under `{}`",
            project_path.display()
        );
    }

    Ok(built)
}

async fn read_package_name(host: &Host, manifest_path: &Path) -> Result<String> {
    let mut cmd = MetadataCommand::new();
    cmd.manifest_path(manifest_path).no_deps();
    let metadata = host.cargo_metadata(&cmd).await.wrap_err_with(|| {
        format!(
            "failed to read Cargo metadata for `{}`",
            manifest_path.display()
        )
    })?;
    let canonical_manifest =
        std::fs::canonicalize(manifest_path).unwrap_or_else(|_| manifest_path.to_path_buf());
    metadata
        .packages
        .into_iter()
        .find(|package| {
            let candidate = package.manifest_path.as_std_path();
            candidate == manifest_path
                || std::fs::canonicalize(candidate).is_ok_and(|p| p == canonical_manifest)
        })
        .map(|package| package.name.to_string())
        .ok_or_else(|| {
            eyre::eyre!(
                "Cargo metadata for `{}` did not contain its root package",
                manifest_path.display()
            )
        })
}

async fn discover_benches(
    host: &Host,
    executable: &Path,
    filter: Option<&str>,
) -> Result<Vec<String>> {
    let mut command = smol::process::Command::from(host.std_command(executable)?);
    command
        .args(["--list", "--format", "terse"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = command.output().await.wrap_err_with(|| {
        format!(
            "failed to list tests in compiled executable `{}`",
            executable.display()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "`{} --list --format terse` failed with status {}: {stderr}",
            executable.display(),
            output.status
        );
    }

    let stdout = String::from_utf8(output.stdout).wrap_err_with(|| {
        format!(
            "`{} --list --format terse` emitted non-UTF-8 output",
            executable.display()
        )
    })?;

    let mut benches = Vec::new();
    for line in stdout.lines() {
        let Some(test_name) = line.strip_suffix(": test") else {
            continue;
        };
        if is_bench_test(test_name, filter) {
            benches.push(test_name.to_owned());
        }
    }
    benches.sort();
    benches.dedup();
    Ok(benches)
}

async fn resolve_package_local_fonts(
    host: &Host,
    manifest_path: &Path,
    target_triple: &str,
    font_platform: FontPlatform,
) -> Result<Vec<PathBuf>> {
    let mut cmd = MetadataCommand::new();
    cmd.manifest_path(manifest_path).other_options([
        "--all-features".to_string(),
        "--offline".to_string(),
        "--filter-platform".to_string(),
        target_triple.to_string(),
    ]);
    let metadata = host.cargo_metadata(&cmd).await.wrap_err_with(|| {
        format!(
            "`cargo metadata` failed resolving declared fonts for `{}`",
            manifest_path.display()
        )
    })?;

    let declarations =
        dependency_font_declarations(&metadata, GraphScope::Test).wrap_err_with(|| {
            format!(
                "invalid declared font configuration for `{}`",
                manifest_path.display()
            )
        })?;

    let mut seen = BTreeSet::new();
    let mut fonts = Vec::new();
    for declaration in declarations {
        if !declaration.bundled_on(font_platform) {
            continue;
        }
        if let FontSource::Local {
            crate_root,
            relative_path,
        } = declaration.source()
        {
            let font_path = crate_root.join(relative_path);
            let metadata = std::fs::metadata(&font_path).wrap_err_with(|| {
                format!(
                    "declared font `{}` from `{}` is inaccessible at `{}`",
                    declaration.name(),
                    declaration.crate_name(),
                    font_path.display()
                )
            })?;
            if !metadata.is_file() {
                bail!(
                    "declared font `{}` from `{}` at `{}` is not a regular file",
                    declaration.name(),
                    declaration.crate_name(),
                    font_path.display()
                );
            }
            let dedup_key = std::fs::canonicalize(&font_path).unwrap_or_else(|_| font_path.clone());
            if seen.insert(dedup_key) {
                fonts.push(font_path);
            }
        }
    }
    Ok(fonts)
}

fn write_bench_artifact_archive(
    output_path: &Path,
    target_triple: &str,
    targets: &[BuiltBenchTarget],
    package_fonts: &BTreeMap<PathBuf, Vec<PathBuf>>,
) -> Result<BenchArtifactBuild> {
    let parent = output_path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).wrap_err_with(|| {
        format!(
            "failed to create parent directory `{}` for bench artifact",
            parent.display()
        )
    })?;

    let staging = tempfile::Builder::new()
        .prefix(".waterui-bench-artifact-")
        .tempfile_in(parent)
        .wrap_err_with(|| format!("failed to create staging archive in `{}`", parent.display()))?;

    let (staged_file, staged_path) = staging
        .keep()
        .wrap_err("failed to retain staging archive")?;
    let write_result = populate_bench_artifact_zip(
        staged_file,
        output_path,
        target_triple,
        targets,
        package_fonts,
    );

    match write_result {
        Ok(summary) => {
            std::fs::rename(&staged_path, output_path).wrap_err_with(|| {
                format!(
                    "failed to move bench artifact into `{}`",
                    output_path.display()
                )
            })?;
            Ok(summary)
        }
        Err(error) => {
            let _ = std::fs::remove_file(&staged_path);
            Err(error)
        }
    }
}

fn populate_bench_artifact_zip(
    staged_file: File,
    output_path: &Path,
    target_triple: &str,
    targets: &[BuiltBenchTarget],
    package_fonts: &BTreeMap<PathBuf, Vec<PathBuf>>,
) -> Result<BenchArtifactBuild> {
    let mut archive = zip::ZipWriter::new(staged_file);
    let exec_options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o100_755);
    let file_options = SimpleFileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o100_644);

    let mut font_map: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut font_sources: Vec<(PathBuf, String)> = Vec::new();
    let mut manifest_binaries = Vec::with_capacity(targets.len());
    let mut total_benches = 0usize;

    for (index, target) in targets.iter().enumerate() {
        let pkg_fonts = package_fonts
            .get(&target.manifest_path)
            .map_or(&[][..], Vec::as_slice);
        let binary = archive_bench_target(
            &mut archive,
            index,
            target,
            pkg_fonts,
            exec_options,
            file_options,
            &mut font_map,
            &mut font_sources,
        )?;
        total_benches += binary.benches.len();
        manifest_binaries.push(binary);
    }

    for (source_path, entry_name) in &font_sources {
        write_file_to_zip(
            &mut archive,
            entry_name,
            source_path,
            file_options,
            "bundled font",
        )?;
    }

    let manifest = BenchArtifactManifest {
        schema_version: BENCH_ARTIFACT_SCHEMA_VERSION,
        target_triple: target_triple.to_owned(),
        binaries: manifest_binaries,
    };
    archive.start_file(BENCH_ARTIFACT_MANIFEST_FILE, file_options)?;
    archive.write_all(&serde_json::to_vec_pretty(&manifest)?)?;
    archive.finish()?;

    Ok(BenchArtifactBuild {
        output: output_path.to_path_buf(),
        target_triple: target_triple.to_owned(),
        binary_count: targets.len(),
        bench_count: total_benches,
        font_count: font_sources.len(),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "archives one target binary, registers its deduplicated fonts, and emits its manifest entry"
)]
fn archive_bench_target(
    archive: &mut zip::ZipWriter<File>,
    index: usize,
    target: &BuiltBenchTarget,
    pkg_fonts: &[PathBuf],
    exec_options: SimpleFileOptions,
    file_options: SimpleFileOptions,
    font_map: &mut BTreeMap<PathBuf, String>,
    font_sources: &mut Vec<(PathBuf, String)>,
) -> Result<BenchArtifactBinary> {
    let safe_crate = sanitize_entry_segment(&target.crate_name);
    let safe_target = sanitize_entry_segment(&target.target_name);
    let exe_rel = format!(
        "bin/{index:02}_{safe_crate}_{safe_target}{}",
        std::env::consts::EXE_SUFFIX
    );
    let fonts_manifest_rel = format!("{exe_rel}{BUNDLED_FONTS_SUFFIX}");

    write_file_to_zip(
        archive,
        &exe_rel,
        &target.executable_path,
        exec_options,
        "compiled bench executable",
    )?;

    let mut relative_font_paths = Vec::with_capacity(pkg_fonts.len());
    for font_path in pkg_fonts {
        let canonical = std::fs::canonicalize(font_path).unwrap_or_else(|_| font_path.clone());
        let font_rel = font_map.get(&canonical).cloned().unwrap_or_else(|| {
            let font_index = font_sources.len();
            let file_name = font_path
                .file_name()
                .and_then(|s| s.to_str())
                .map_or_else(|| "font.ttf".to_string(), sanitize_entry_segment);
            let entry_name = format!("fonts/{font_index:04}_{file_name}");
            font_map.insert(canonical, entry_name.clone());
            font_sources.push((font_path.clone(), entry_name.clone()));
            entry_name
        });
        // Relative to `bin/<exe>.waterui-bundled-fonts.json`.
        relative_font_paths.push(PathBuf::from(format!("../{font_rel}")));
    }

    let bundled_manifest = BundledDeclaredFontsManifest {
        fonts: relative_font_paths,
    };
    archive.start_file(&fonts_manifest_rel, file_options)?;
    archive.write_all(&serde_json::to_vec_pretty(&bundled_manifest)?)?;

    Ok(BenchArtifactBinary {
        crate_name: target.crate_name.clone(),
        target_name: target.target_name.clone(),
        executable: exe_rel,
        fonts_manifest: fonts_manifest_rel,
        benches: target.benches.clone(),
    })
}

fn write_file_to_zip(
    archive: &mut zip::ZipWriter<File>,
    entry_name: &str,
    source_path: &Path,
    options: SimpleFileOptions,
    label: &str,
) -> Result<()> {
    archive.start_file(entry_name, options)?;
    let mut source = File::open(source_path)
        .wrap_err_with(|| format!("failed to open {label} `{}`", source_path.display()))?;
    std::io::copy(&mut source, archive)
        .wrap_err_with(|| format!("failed to archive {label} `{}`", source_path.display()))?;
    Ok(())
}

fn extract_zip_archive(archive_path: &Path, destination: &Path) -> Result<()> {
    let file = File::open(archive_path).wrap_err_with(|| {
        format!(
            "failed to open bench artifact archive `{}`",
            archive_path.display()
        )
    })?;
    let mut archive = zip::ZipArchive::new(file).wrap_err_with(|| {
        format!(
            "bench artifact `{}` is not a valid zip archive",
            archive_path.display()
        )
    })?;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let Some(relative_path) = entry.enclosed_name() else {
            bail!(
                "bench artifact `{}` contains an unsafe entry path `{}`",
                archive_path.display(),
                String::from_utf8_lossy(entry.name_raw())
            );
        };
        let target_path = destination.join(relative_path);
        if entry.is_dir() {
            std::fs::create_dir_all(&target_path)?;
            continue;
        }
        if let Some(parent) = target_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out = File::create(&target_path).wrap_err_with(|| {
            format!(
                "failed to extract bench artifact file `{}`",
                target_path.display()
            )
        })?;
        std::io::copy(&mut entry, &mut out)?;
        drop(out);

        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&target_path, std::fs::Permissions::from_mode(mode))?;
        }
    }
    Ok(())
}

fn read_and_validate_manifest(artifact_root: &Path) -> Result<BenchArtifactManifest> {
    let manifest_path = artifact_root.join(BENCH_ARTIFACT_MANIFEST_FILE);
    let mut raw = Vec::new();
    File::open(&manifest_path)
        .wrap_err_with(|| {
            format!(
                "bench artifact `{}` is missing `{BENCH_ARTIFACT_MANIFEST_FILE}`",
                artifact_root.display()
            )
        })?
        .read_to_end(&mut raw)?;

    let manifest: BenchArtifactManifest = serde_json::from_slice(&raw).wrap_err_with(|| {
        format!(
            "failed to parse `{}` inside bench artifact",
            manifest_path.display()
        )
    })?;

    if manifest.schema_version != BENCH_ARTIFACT_SCHEMA_VERSION {
        bail!(
            "unsupported bench artifact schema version {} (expected {})",
            manifest.schema_version,
            BENCH_ARTIFACT_SCHEMA_VERSION
        );
    }

    let current_triple = Triple::host().to_string();
    if manifest.target_triple != current_triple {
        bail!(
            "bench artifact was built for `{}` and cannot run on `{current_triple}`",
            manifest.target_triple
        );
    }

    Ok(manifest)
}

struct ArtifactBenchInvocation {
    executable_path: PathBuf,
    fonts_manifest_path: PathBuf,
    bench_name: String,
}

fn select_artifact_benches(
    artifact_root: &Path,
    manifest: &BenchArtifactManifest,
    filter: Option<&str>,
) -> Result<Vec<ArtifactBenchInvocation>> {
    let mut selected = Vec::new();
    for binary in &manifest.binaries {
        let executable_path = resolve_artifact_relative_path(artifact_root, &binary.executable)?;
        if !executable_path.is_file() {
            bail!(
                "bench artifact is missing executable `{}`",
                executable_path.display()
            );
        }
        let fonts_manifest_path =
            resolve_artifact_relative_path(artifact_root, &binary.fonts_manifest)?;
        if !fonts_manifest_path.is_file() {
            bail!(
                "bench artifact is missing declared fonts manifest `{}`",
                fonts_manifest_path.display()
            );
        }
        ensure_executable(&executable_path)?;

        for bench_name in &binary.benches {
            if is_bench_test(bench_name, filter) {
                selected.push(ArtifactBenchInvocation {
                    executable_path: executable_path.clone(),
                    fonts_manifest_path: fonts_manifest_path.clone(),
                    bench_name: bench_name.clone(),
                });
            }
        }
    }

    if selected.is_empty() {
        bail!(
            "no `#[waterui::bench]` entries in bench artifact `{}` match{}",
            artifact_root.display(),
            filter.map_or_else(String::new, |f| format!(" `{f}`"))
        );
    }

    Ok(selected)
}

fn resolve_artifact_relative_path(artifact_root: &Path, relative: &str) -> Result<PathBuf> {
    let path = Path::new(relative);
    if path.is_absolute()
        || !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        bail!("invalid relative path `{relative}` inside bench artifact manifest");
    }
    Ok(artifact_root.join(path))
}

fn ensure_executable(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let metadata = std::fs::metadata(path)?;
        let mode = metadata.permissions().mode();
        if mode & 0o111 == 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o755))?;
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

async fn run_single_artifact_bench(
    host: &Host,
    artifact_root: &Path,
    invocation: &ArtifactBenchInvocation,
    report_dir: &Path,
    config: BenchRunConfig,
    budget_caps: BenchBudgets,
) -> Result<bool> {
    let mut command = smol::process::Command::from(host.std_command(&invocation.executable_path)?);
    command
        .arg(&invocation.bench_name)
        .arg("--exact")
        .arg("--nocapture")
        .current_dir(artifact_root)
        .env(DECLARED_FONTS_MANIFEST_ENV, &invocation.fonts_manifest_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    apply_bench_run_envs(&mut command, config, report_dir, budget_caps);

    let output = command.output().await.wrap_err_with(|| {
        format!(
            "failed to run packaged bench `{}` from `{}`",
            invocation.bench_name,
            invocation.executable_path.display()
        )
    })?;

    // Stream bench diagnostics to stderr so `--format json` stdout remains valid JSON.
    if !output.stdout.is_empty() {
        let _ = std::io::stderr().write_all(&output.stdout);
    }
    if !output.stderr.is_empty() {
        let _ = std::io::stderr().write_all(&output.stderr);
    }

    Ok(output.status.success())
}

fn host_font_platform() -> Result<FontPlatform> {
    let triple = Triple::host();
    match triple.operating_system {
        OperatingSystem::MacOSX(_) | OperatingSystem::Darwin(_) => Ok(FontPlatform::Macos),
        OperatingSystem::Linux => Ok(FontPlatform::Linux),
        OperatingSystem::Windows => Ok(FontPlatform::Windows),
        other => bail!("unsupported host operating system `{other}` for `water bench`"),
    }
}

fn sanitize_entry_segment(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use waterui_preview_protocol::bench::{
        BENCH_MAX_P95_US_ENV, BENCH_REPETITIONS_ENV, BENCH_REPORT_DIR_ENV, BENCH_SAMPLES_ENV,
        BENCH_WARMUPS_ENV, BenchBudgets, BenchReport, BenchRunConfig, PerfMeasurement,
        bench_report_file_name,
    };

    use super::*;
    use crate::toolchain::testing::TestMachine;

    fn sample_fixture_crate(root: &Path) {
        fs::create_dir_all(root.join("src")).expect("src dir");
        fs::create_dir_all(root.join("assets")).expect("assets dir");
        fs::write(
            root.join("assets/BundledTest.ttf"),
            b"fake-font-payload-123",
        )
        .expect("write fixture font");

        fs::write(
            root.join("Cargo.toml"),
            r#"[package]
name = "bench-artifact-fixture"
version = "0.1.0"
edition = "2024"

[workspace]

[[package.metadata.waterui.assets.font]]
name = "Bundled Test"
local_path = "assets/BundledTest.ttf"
"#,
        )
        .expect("write Cargo.toml");

        fs::write(root.join("src/lib.rs"), sample_fixture_lib_rs()).expect("write src/lib.rs");
    }

    fn sample_fixture_lib_rs() -> String {
        let manifest_env = DECLARED_FONTS_MANIFEST_ENV;
        let samples_env = BENCH_SAMPLES_ENV;
        let warmups_env = BENCH_WARMUPS_ENV;
        let reps_env = BENCH_REPETITIONS_ENV;
        let report_dir_env = BENCH_REPORT_DIR_ENV;
        let max_p95_env = BENCH_MAX_P95_US_ENV;

        format!(
            r##"
#[cfg(test)]
mod tests {{
    use std::path::Path;

    #[test]
    fn unit_non_bench_must_not_run() {{
        panic!("non-bench test must never be invoked by bench artifact");
    }}

    #[test]
    fn waterui_bench_alpha() {{
        assert!(std::env::var_os("CARGO").is_none(), "CARGO must not be set");
        assert!(
            std::env::var_os("CARGO_MANIFEST_DIR").is_none(),
            "CARGO_MANIFEST_DIR must not be set"
        );

        let manifest_path = std::env::var_os("{manifest_env}")
            .expect("bundled fonts manifest env must be set");
        let manifest_raw = std::fs::read_to_string(&manifest_path)
            .expect("bundled fonts manifest must be readable");
        assert!(
            manifest_raw.contains("BundledTest.ttf"),
            "manifest must reference bundled font: {{manifest_raw}}"
        );
        // Extract first relative path between quotes after `[` and verify bytes exist.
        let marker = "BundledTest.ttf";
        let end = manifest_raw.find(marker).expect("font filename") + marker.len();
        let start = manifest_raw[..end].rfind('"').expect("opening quote") + 1;
        let rel = &manifest_raw[start..end];
        let font_path = Path::new(&manifest_path).parent().unwrap().join(rel);
        assert_eq!(
            std::fs::read(&font_path).expect("bundled font must exist on measurement machine"),
            b"fake-font-payload-123"
        );

        let warmups: u32 = std::env::var("{warmups_env}").unwrap().parse().unwrap();
        let samples: u32 = std::env::var("{samples_env}").unwrap().parse().unwrap();
        let reps: u32 = std::env::var("{reps_env}").unwrap().parse().unwrap();
        let max_p95: u64 = std::env::var("{max_p95_env}").unwrap().parse().unwrap();
        let report_dir = std::env::var("{report_dir_env}").unwrap();

        let report_json = format!(
            r#"{{{{
  "crate_name": "bench-artifact-fixture",
  "bench_name": "alpha",
  "config": {{{{ "warmups": {{warmups}}, "samples": {{samples}}, "repetitions": {{reps}} }}}},
  "budgets": {{{{ "max_p95_us": {{max_p95}} }}}},
  "measurements": []
}}}}"#
        );
        std::fs::write(
            Path::new(&report_dir).join("bench-artifact-fixture__alpha.json"),
            report_json,
        )
        .unwrap();
    }}

    #[test]
    fn waterui_bench_beta() {{
        let report_dir = std::env::var("{report_dir_env}").unwrap();
        let warmups: u32 = std::env::var("{warmups_env}").unwrap().parse().unwrap();
        let samples: u32 = std::env::var("{samples_env}").unwrap().parse().unwrap();
        let reps: u32 = std::env::var("{reps_env}").unwrap().parse().unwrap();
        let report_json = format!(
            r#"{{{{
  "crate_name": "bench-artifact-fixture",
  "bench_name": "beta",
  "config": {{{{ "warmups": {{warmups}}, "samples": {{samples}}, "repetitions": {{reps}} }}}},
  "budgets": {{{{}}}},
  "measurements": []
}}}}"#
        );
        std::fs::write(
            Path::new(&report_dir).join("bench-artifact-fixture__beta.json"),
            report_json,
        )
        .unwrap();
    }}
}}
"##
        )
    }

    #[test]
    fn built_bench_artifact_runs_without_source_cargo_or_network() {
        let workspace = tempfile::tempdir().expect("temp workspace");
        let crate_dir = workspace.path().join("crate");
        sample_fixture_crate(&crate_dir);

        let artifact_dir = tempfile::tempdir().expect("artifact dir");
        let archive_path = artifact_dir.path().join("bench-bundle.zip");

        let build = smol::block_on(build_bench_artifact(
            &Host::current(),
            BenchArtifactBuildOptions::new(crate_dir.clone(), archive_path.clone(), None),
        ))
        .expect("build_bench_artifact succeeds");

        assert_eq!(build.binary_count(), 1);
        assert_eq!(build.bench_count(), 2);
        assert_eq!(build.font_count(), 1);
        assert!(archive_path.is_file());

        // Delete the source crate completely so the measurement host cannot touch it.
        fs::remove_dir_all(&crate_dir).expect("remove source crate");
        assert!(!crate_dir.exists());

        // Clean TestMachine host: no cargo, no cargo-nextest, empty PATH, no CARGO env.
        let machine = TestMachine::new();
        let measurement_host = machine.host::<&str, &str>([]);

        let suite = smol::block_on(run_bench_artifact(
            &measurement_host,
            BenchArtifactRunOptions::new(
                archive_path.clone(),
                None,
                BenchRunConfig::new(2, 5, 3),
                None,
                BenchBudgets::default().with_max_p95_us(Some(5_000)),
            ),
        ))
        .expect("run_bench_artifact succeeds without workspace, cargo, or network");

        assert!(suite.nextest_succeeded());
        assert_eq!(suite.reports().len(), 2);
        assert_eq!(suite.reports()[0].bench_name, "alpha");
        assert_eq!(suite.reports()[0].config, BenchRunConfig::new(2, 5, 3));
        assert_eq!(suite.reports()[0].budgets.max_p95_us(), Some(5_000));
        assert_eq!(suite.reports()[1].bench_name, "beta");

        // Also verify filter narrowing on the already-built artifact and running from an
        // extracted directory directly.
        let unpacked = machine.dir("unpacked");
        extract_zip_archive(&archive_path, &unpacked).expect("extract archive");
        let filtered_suite = smol::block_on(run_bench_artifact(
            &measurement_host,
            BenchArtifactRunOptions::new(
                unpacked,
                Some("alpha".to_string()),
                BenchRunConfig::new(1, 4, 2),
                None,
                BenchBudgets::default().with_max_p95_us(Some(9_000)),
            ),
        ))
        .expect("filtered run from unpacked artifact succeeds");

        assert!(filtered_suite.nextest_succeeded());
        assert_eq!(filtered_suite.reports().len(), 1);
        assert_eq!(filtered_suite.reports()[0].bench_name, "alpha");
        assert_eq!(
            filtered_suite.reports()[0].config,
            BenchRunConfig::new(1, 4, 2)
        );
    }

    #[test]
    fn target_triple_mismatch_is_rejected_before_running() {
        let machine = TestMachine::new();
        let artifact_dir = machine.dir("wrong-target");
        let manifest = BenchArtifactManifest {
            schema_version: BENCH_ARTIFACT_SCHEMA_VERSION,
            target_triple: "riscv64gc-unknown-linux-gnu".to_string(),
            binaries: Vec::new(),
        };
        fs::write(
            artifact_dir.join(BENCH_ARTIFACT_MANIFEST_FILE),
            serde_json::to_vec(&manifest).expect("serialize manifest"),
        )
        .expect("write manifest");

        let err = smol::block_on(run_bench_artifact(
            &machine.host::<&str, &str>([]),
            BenchArtifactRunOptions::new(
                artifact_dir,
                None,
                BenchRunConfig::new(1, 2, 1),
                None,
                BenchBudgets::default(),
            ),
        ))
        .expect_err("wrong target triple must fail");
        assert!(err.to_string().contains("riscv64gc-unknown-linux-gnu"));
    }

    #[test]
    fn failing_bench_reports_nextest_failure_without_dropping_other_reports() {
        let workspace = tempfile::tempdir().expect("temp workspace");
        let crate_dir = workspace.path().join("crate");
        fs::create_dir_all(crate_dir.join("src")).expect("src dir");
        fs::write(
            crate_dir.join("Cargo.toml"),
            r#"[package]
name = "failing-bench-fixture"
version = "0.1.0"
edition = "2024"

[workspace]
"#,
        )
        .expect("write Cargo.toml");

        let report_dir_env = BENCH_REPORT_DIR_ENV;
        let report_file = bench_report_file_name("failing-bench-fixture", "passing");
        let empty_report = serde_json::to_string(&BenchReport {
            crate_name: "failing-bench-fixture".to_string(),
            bench_name: "passing".to_string(),
            config: BenchRunConfig::new(1, 2, 1),
            budgets: BenchBudgets::default(),
            measurements: Vec::<PerfMeasurement>::new(),
        })
        .expect("serialize report");

        let lib_rs = format!(
            r##"
#[cfg(test)]
mod tests {{
    use std::path::Path;

    #[test]
    fn waterui_bench_fail() {{
        panic!("simulated budget failure");
    }}

    #[test]
    fn waterui_bench_passing() {{
        let report_dir = std::env::var("{report_dir_env}").unwrap();
        std::fs::write(
            Path::new(&report_dir).join("{report_file}"),
            r#"{empty_report}"#,
        )
        .unwrap();
    }}
}}
"##
        );
        fs::write(crate_dir.join("src/lib.rs"), lib_rs).expect("write src/lib.rs");

        let artifact_dir = tempfile::tempdir().expect("artifact dir");
        let archive_path = artifact_dir.path().join("failing-bundle.zip");
        smol::block_on(build_bench_artifact(
            &Host::current(),
            BenchArtifactBuildOptions::new(crate_dir.clone(), archive_path.clone(), None),
        ))
        .expect("build_bench_artifact succeeds");
        fs::remove_dir_all(&crate_dir).expect("remove source crate");

        let machine = TestMachine::new();
        let suite = smol::block_on(run_bench_artifact(
            &machine.host::<&str, &str>([]),
            BenchArtifactRunOptions::new(
                archive_path,
                None,
                BenchRunConfig::new(1, 2, 1),
                None,
                BenchBudgets::default(),
            ),
        ))
        .expect("suite collects reports even when one bench fails");

        assert!(!suite.nextest_succeeded());
        assert_eq!(suite.reports().len(), 1);
        assert_eq!(suite.reports()[0].bench_name, "passing");
    }
}
