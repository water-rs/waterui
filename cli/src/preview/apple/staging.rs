//! Completed runtime, runner executable, and payload `cdylib` preparation,
//! tracked independently.
//!
//! Cargo's uplifted preview runner, payload `cdylib`, and shared `WaterUI`
//! runtime are never mutated in place: mutating them in `profile_dir` causes
//! Cargo to re-uplift raw artifacts on the next run, invalidating preparation
//! records even when no source changed. Instead, all staged artifacts live in
//! `staged/<triple>/` under the preview workspace so `@loader_path` resolves
//! the staged shared libraries identically while keeping Cargo's outputs
//! untouched.
//!
//! Runtime, runner executable, and payload records are tracked separately so
//! incremental edits to user code rebuild and re-stage only the tiny `payload`
//! `cdylib`, leaving `libwaterui_dylib.dylib` and the staged `runner`
//! executable completely untouched (preserving `runner`'s warm validated
//! Mach-O executable inode).

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process;

use eyre::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::project_model::facts::FileStamp;

/// Staged Apple preview executable and payload `cdylib` ready to run.
#[derive(Debug)]
pub(super) struct StagedApplePreview {
    pub(super) executable: PathBuf,
    pub(super) payload: PathBuf,
}

/// Prepare only runtime, runner executable, or payload files whose Cargo
/// inputs or staged outputs changed, returning the staged runner and payload
/// ready to execute.
pub(super) async fn prepare_runtime(
    project: &crate::project::Project,
    built: &crate::build::BuiltApplePreview,
    triple: &target_lexicon::Triple,
) -> Result<StagedApplePreview> {
    use crate::apple::dynamic_runtime;

    let executable = built.runner.executable()?;
    let payload = built.payload.as_path();
    let shared_runtime = built.runner.shared_runtime()?;
    let apple_runtime = built.apple_runtime.as_deref();

    let crate_dir = project.apple_preview_crate_path();
    let staged_dir = crate_dir.join("staged").join(triple.to_string());
    let staged_executable = staged_file_path(&staged_dir, executable);
    let staged_payload = staged_file_path(&staged_dir, payload);

    let runtime_record = crate_dir.join(format!("runtime-{triple}.json"));
    let executable_record = crate_dir.join(format!("executable-{triple}.json"));
    let payload_record = crate_dir.join(format!("payload-{triple}.json"));

    let mut runtime_inputs = vec![shared_runtime.to_path_buf()];
    if let Some(apple_runtime) = apple_runtime {
        runtime_inputs.push(apple_runtime.to_path_buf());
    }
    let mut executable_inputs = vec![executable.to_path_buf(), shared_runtime.to_path_buf()];
    let mut payload_inputs = vec![payload.to_path_buf(), shared_runtime.to_path_buf()];
    if let Some(apple_runtime) = apple_runtime {
        executable_inputs.push(apple_runtime.to_path_buf());
        payload_inputs.push(apple_runtime.to_path_buf());
    }

    let (runtime_current, executable_current, payload_current) = futures_util::try_join!(
        is_record_current(&runtime_record, "runtime", &runtime_inputs, None),
        is_record_current(
            &executable_record,
            "executable",
            &executable_inputs,
            Some(&staged_executable),
        ),
        is_record_current(
            &payload_record,
            "payload",
            &payload_inputs,
            Some(&staged_payload),
        ),
    )?;

    if runtime_current && executable_current && payload_current {
        return Ok(StagedApplePreview {
            executable: staged_executable,
            payload: staged_payload,
        });
    }

    smol::fs::create_dir_all(&staged_dir)
        .await
        .wrap_err_with(|| {
            format!(
                "Failed to create Apple preview staging directory {}",
                staged_dir.display()
            )
        })?;

    // Capture the runtime's original `LC_ID_DYLIB` from Cargo's untouched
    // output once before refreshing any stale staged artifact.
    let install_name = dynamic_runtime::install_name(shared_runtime).await?;

    if !runtime_current {
        let staged_outputs = stage_shared_runtime(
            project,
            built,
            triple,
            executable,
            apple_runtime,
            &staged_dir,
            &install_name,
        )
        .await?;
        write_record(&runtime_record, runtime_inputs, staged_outputs).await?;
    }

    if !executable_current {
        refresh_staged_module(
            project.host(),
            executable,
            &staged_executable,
            &staged_dir,
            &install_name,
            &executable_record,
            executable_inputs,
        )
        .await?;
    }

    if !payload_current {
        refresh_staged_module(
            project.host(),
            payload,
            &staged_payload,
            &staged_dir,
            &install_name,
            &payload_record,
            payload_inputs,
        )
        .await?;
    }

    Ok(StagedApplePreview {
        executable: staged_executable,
        payload: staged_payload,
    })
}

async fn refresh_staged_module(
    host: &crate::toolchain::Host,
    source: &Path,
    destination: &Path,
    staged_dir: &Path,
    install_name: &str,
    record_path: &Path,
    inputs: Vec<PathBuf>,
) -> Result<()> {
    stage_prepared_module(host, source, destination, staged_dir, install_name).await?;
    write_record(record_path, inputs, vec![destination.to_path_buf()]).await
}

async fn stage_shared_runtime(
    project: &crate::project::Project,
    built: &crate::build::BuiltApplePreview,
    triple: &target_lexicon::Triple,
    executable: &Path,
    apple_runtime: Option<&Path>,
    staged_dir: &Path,
    install_name: &str,
) -> Result<Vec<PathBuf>> {
    use crate::apple::dynamic_runtime;
    use crate::build::RustDynamicLibraries;

    let libraries = RustDynamicLibraries::resolve(&built.runner, triple, project).await?;
    libraries.stage(staged_dir).await?;
    let staged_name = libraries.waterui_staged_name().to_string_lossy();
    let expected_rpath = format!("@rpath/{staged_name}");
    let mut staged_outputs = Vec::new();
    if install_name != expected_rpath {
        let staged_runtime = libraries.stage_apple_canonical(staged_dir).await?;
        dynamic_runtime::prepare_host_runtime(project.host(), &staged_runtime).await?;
        ad_hoc_sign(project.host(), &staged_runtime).await?;
        staged_outputs.push(staged_runtime);
    }
    for path in libraries.staged_files(staged_dir) {
        if path.starts_with(staged_dir) && !staged_outputs.contains(&path) {
            staged_outputs.push(path);
        }
    }
    if let Some(apple_runtime) = apple_runtime {
        let staged_apple_runtime =
            staged_apple_runtime_path(staged_dir, executable, apple_runtime).await?;
        stage_prepared_module(
            project.host(),
            apple_runtime,
            &staged_apple_runtime,
            staged_dir,
            install_name,
        )
        .await?;
        if !staged_outputs.contains(&staged_apple_runtime) {
            staged_outputs.push(staged_apple_runtime);
        }
    }
    Ok(staged_outputs)
}

fn staged_file_path(staged_dir: &Path, artifact: &Path) -> PathBuf {
    let name = artifact
        .file_name()
        .expect("preview artifact has a file name");
    staged_dir.join(name)
}

/// Resolve the file name under `staged_dir` that `executable`'s
/// `LC_LOAD_DYLIB` commands record for `apple_runtime`.
async fn staged_apple_runtime_path(
    staged_dir: &Path,
    executable: &Path,
    apple_runtime: &Path,
) -> Result<PathBuf> {
    let default_name = apple_runtime
        .file_name()
        .expect("apple-runtime dylib has a file name")
        .to_string_lossy();
    let stem = default_name.strip_suffix(".dylib").unwrap_or(&default_name);
    let libraries = crate::apple::dynamic_runtime::linked_libraries(executable).await?;
    let recorded = libraries.iter().find_map(|entry| {
        let base = entry.rsplit('/').next().unwrap_or(entry);
        (base == default_name
            || (base.starts_with(stem)
                && base.as_bytes().get(stem.len()) == Some(&b'-')
                && Path::new(base)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("dylib"))))
        .then_some(base)
    });
    Ok(staged_dir.join(recorded.unwrap_or(&default_name)))
}

/// Whether `staged_dir` already holds the dylib named by an `@rpath/<file>`
/// `LC_ID_DYLIB` and `binary`'s load commands already reference it directly.
///
/// When true, Cargo's linker-signed binary or `cdylib` resolves the staged
/// runtime through its `@loader_path` rpath without `install_name_tool` or
/// re-signing.
async fn module_resolves_staged_rpath(
    binary: &Path,
    staged_dir: &Path,
    runtime_install_name: &str,
) -> Result<bool> {
    let Some(file_name) = runtime_install_name.strip_prefix("@rpath/") else {
        return Ok(false);
    };
    if file_name.is_empty() || file_name.contains('/') {
        return Ok(false);
    }
    let staged_runtime = staged_dir.join(file_name);
    if !smol::fs::metadata(&staged_runtime)
        .await
        .is_ok_and(|metadata| metadata.is_file())
    {
        return Ok(false);
    }
    let libraries = crate::apple::dynamic_runtime::linked_libraries(binary).await?;
    Ok(libraries
        .iter()
        .filter(|library| library.as_str() == runtime_install_name)
        .count()
        == 1)
}

async fn stage_prepared_module(
    host: &crate::toolchain::Host,
    source: &Path,
    destination: &Path,
    staged_dir: &Path,
    runtime_install_name: &str,
) -> Result<()> {
    use crate::apple::dynamic_runtime;

    let mut pending_name = destination
        .file_name()
        .expect("staged preview module has a file name")
        .to_os_string();
    pending_name.push(format!(".pending-{}", process::id()));
    let pending = destination.with_file_name(pending_name);

    let outcome = async {
        crate::utils::copy_file(source, &pending)
            .await
            .wrap_err_with(|| {
                format!(
                    "Failed to stage Apple preview artifact {} to {}",
                    source.display(),
                    pending.display()
                )
            })?;
        if !module_resolves_staged_rpath(&pending, staged_dir, runtime_install_name).await? {
            dynamic_runtime::retarget_module_from_install_name(
                host,
                &pending,
                runtime_install_name,
            )
            .await?;
            ad_hoc_sign(host, &pending).await?;
        }
        smol::fs::rename(&pending, destination)
            .await
            .wrap_err_with(|| {
                format!(
                    "Failed to install staged Apple preview artifact {}",
                    destination.display()
                )
            })?;
        Ok(())
    }
    .await;

    if outcome.is_err() {
        let _ = smol::fs::remove_file(&pending).await;
    }
    outcome
}

async fn ad_hoc_sign(host: &crate::toolchain::Host, binary: &Path) -> Result<()> {
    if cfg!(target_os = "macos") {
        host.run(
            "codesign",
            [
                OsStr::new("-s"),
                OsStr::new("-"),
                OsStr::new("-f"),
                binary.as_os_str(),
            ],
        )
        .await?;
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct PreparedFile {
    path: PathBuf,
    stamp: FileStamp,
}

#[derive(Serialize, Deserialize)]
struct StageRecord {
    inputs: Vec<PreparedFile>,
    outputs: Vec<PreparedFile>,
}

async fn read_record(record: &Path, kind: &str) -> Result<Option<StageRecord>> {
    let bytes = match smol::fs::read(record).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(path = %record.display(), kind, "Apple preview preparation record is missing");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    match serde_json::from_slice(&bytes) {
        Ok(parsed) => Ok(Some(parsed)),
        Err(error) => {
            tracing::debug!(
                path = %record.display(),
                kind,
                %error,
                "ignoring incompatible Apple preview preparation record format"
            );
            Ok(None)
        }
    }
}

async fn is_record_current(
    record: &Path,
    kind: &'static str,
    expected_inputs: &[PathBuf],
    expected_single_output: Option<&Path>,
) -> Result<bool> {
    let Some(stage) = read_record(record, kind).await? else {
        return Ok(false);
    };
    if stage.inputs.len() != expected_inputs.len()
        || stage
            .inputs
            .iter()
            .zip(expected_inputs.iter())
            .any(|(recorded, expected)| recorded.path != *expected)
    {
        tracing::debug!(kind, "Apple preview input artifact paths changed");
        return Ok(false);
    }
    if stage.outputs.is_empty() {
        return Ok(false);
    }
    if let Some(expected_output) = expected_single_output
        && (stage.outputs.len() != 1 || stage.outputs[0].path.as_path() != expected_output)
    {
        tracing::debug!(kind, "Apple preview staged output path changed");
        return Ok(false);
    }
    smol::unblock(move || {
        for input in stage.inputs {
            if !FileStamp::of(&input.path)?
                .is_some_and(|stamp| stamp.same_cargo_output(input.stamp))
            {
                tracing::debug!(path = %input.path.display(), kind, "Apple preview input changed");
                return Ok(false);
            }
        }
        for output in stage.outputs {
            if !FileStamp::of(&output.path)?.is_some_and(|stamp| stamp == output.stamp) {
                tracing::debug!(path = %output.path.display(), kind, "Apple preview staged output changed");
                return Ok(false);
            }
        }
        Ok(true)
    })
    .await
}

async fn write_record(record: &Path, inputs: Vec<PathBuf>, outputs: Vec<PathBuf>) -> Result<()> {
    let stage = smol::unblock(move || {
        let stamp_all = |paths: Vec<PathBuf>| -> Result<Vec<PreparedFile>> {
            paths
                .into_iter()
                .map(|path| {
                    let stamp = FileStamp::of(&path)?.ok_or_else(|| {
                        eyre::eyre!("prepared runtime file is missing: {}", path.display())
                    })?;
                    Ok(PreparedFile { path, stamp })
                })
                .collect()
        };
        Ok::<StageRecord, eyre::Report>(StageRecord {
            inputs: stamp_all(inputs)?,
            outputs: stamp_all(outputs)?,
        })
    })
    .await?;
    let bytes = serde_json::to_vec(&stage)?;
    let pending = record.with_extension("json.pending");
    smol::fs::write(&pending, bytes).await?;
    smol::fs::rename(pending, record).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replace_preserving_mtime(target: &Path, replacement_path: &Path, bytes: &[u8]) {
        let modified =
            filetime::FileTime::from_last_modification_time(&std::fs::metadata(target).unwrap());
        std::fs::write(replacement_path, bytes).unwrap();
        filetime::set_file_mtime(replacement_path, modified).unwrap();
        std::fs::rename(replacement_path, target).unwrap();
    }

    #[test]
    fn runtime_record_reuses_and_invalidates_runtime_changes() {
        smol::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let runtime = dir.path().join("libwaterui_dylib-hash.dylib");
            let staged_runtime = dir.path().join("libwaterui_dylib.dylib");
            let runtime_record = dir.path().join("runtime.json");

            for path in [&runtime, &staged_runtime] {
                std::fs::write(path, b"artifact").unwrap();
            }
            let inputs = vec![runtime.clone()];
            assert!(
                !is_record_current(&runtime_record, "runtime", &inputs, None)
                    .await
                    .unwrap()
            );

            write_record(
                &runtime_record,
                inputs.clone(),
                vec![staged_runtime.clone()],
            )
            .await
            .unwrap();
            assert!(
                is_record_current(&runtime_record, "runtime", &inputs, None)
                    .await
                    .unwrap()
            );

            replace_preserving_mtime(&runtime, &dir.path().join("replacement"), b"artifact");
            assert!(
                is_record_current(&runtime_record, "runtime", &inputs, None)
                    .await
                    .unwrap()
            );

            std::fs::write(&runtime, b"rebuilt runtime").unwrap();
            assert!(
                !is_record_current(&runtime_record, "runtime", &inputs, None)
                    .await
                    .unwrap()
            );

            write_record(
                &runtime_record,
                inputs.clone(),
                vec![staged_runtime.clone()],
            )
            .await
            .unwrap();
            std::fs::remove_file(&staged_runtime).unwrap();
            assert!(
                !is_record_current(&runtime_record, "runtime", &inputs, None)
                    .await
                    .unwrap()
            );
        });
    }

    #[test]
    fn payload_edit_invalidates_only_payload_while_preserving_runner_and_runtime() {
        smol::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let staged_dir = dir.path().join("staged");
            std::fs::create_dir_all(&staged_dir).unwrap();
            let runner = dir.path().join("preview-runner");
            let payload = dir.path().join("libpreview_payload.dylib");
            let runtime = dir.path().join("libwaterui_dylib-hash.dylib");
            let staged_runner = staged_file_path(&staged_dir, &runner);
            let staged_payload = staged_file_path(&staged_dir, &payload);
            let staged_runtime = staged_dir.join("libwaterui_dylib.dylib");
            let runtime_rec = dir.path().join("runtime.json");
            let runner_rec = dir.path().join("executable.json");
            let payload_rec = dir.path().join("payload.json");

            for path in [
                &runner,
                &payload,
                &runtime,
                &staged_runner,
                &staged_payload,
                &staged_runtime,
            ] {
                std::fs::write(path, b"artifact").unwrap();
            }

            let rt_in = vec![runtime.clone()];
            let run_in = vec![runner.clone(), runtime.clone()];
            let pay_in = vec![payload.clone(), runtime.clone()];
            write_record(&runtime_rec, rt_in.clone(), vec![staged_runtime])
                .await
                .unwrap();
            write_record(&runner_rec, run_in.clone(), vec![staged_runner.clone()])
                .await
                .unwrap();
            write_record(&payload_rec, pay_in.clone(), vec![staged_payload.clone()])
                .await
                .unwrap();

            // User code edit rebuilds only `payload`: `runtime` and `runner` stay current so
            // `staged_runner` keeps its warm validated inode.
            std::fs::write(&payload, b"rebuilt payload").unwrap();
            let after_payload = futures_util::try_join!(
                is_record_current(&runtime_rec, "runtime", &rt_in, None),
                is_record_current(&runner_rec, "executable", &run_in, Some(&staged_runner)),
                is_record_current(&payload_rec, "payload", &pay_in, Some(&staged_payload)),
            )
            .unwrap();
            assert_eq!(after_payload, (true, true, false));

            // Rebuilding `runtime` invalidates runtime, runner, and payload together.
            write_record(&payload_rec, pay_in.clone(), vec![staged_payload.clone()])
                .await
                .unwrap();
            std::fs::write(&runtime, b"rebuilt runtime").unwrap();
            let after_runtime = futures_util::try_join!(
                is_record_current(&runtime_rec, "runtime", &rt_in, None),
                is_record_current(&runner_rec, "executable", &run_in, Some(&staged_runner)),
                is_record_current(&payload_rec, "payload", &pay_in, Some(&staged_payload)),
            )
            .unwrap();
            assert_eq!(after_runtime, (false, false, false));
        });
    }

    #[test]
    fn legacy_array_record_is_treated_as_stale() {
        smol::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let runtime = dir.path().join("libwaterui_dylib.dylib");
            let record_path = dir.path().join("runtime.json");
            std::fs::write(&runtime, b"artifact").unwrap();
            std::fs::write(&record_path, b"[]").unwrap();
            assert!(
                !is_record_current(&record_path, "runtime", &[runtime], None)
                    .await
                    .unwrap()
            );
        });
    }

    fn dylib_load_command(cmd: u32, name: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        let name_bytes = name.as_bytes();
        let unpadded = 24 + name_bytes.len() + 1;
        let cmdsize = (unpadded + 7) & !7;
        bytes.extend_from_slice(&cmd.to_le_bytes());
        bytes.extend_from_slice(&(u32::try_from(cmdsize).unwrap()).to_le_bytes());
        bytes.extend_from_slice(&24u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(name_bytes);
        bytes.resize(cmdsize, 0);
        bytes
    }

    fn minimal_macho64(commands: &[Vec<u8>]) -> Vec<u8> {
        let sizeofcmds: usize = commands.iter().map(Vec::len).sum();
        let mut bytes = Vec::with_capacity(32 + sizeofcmds);
        bytes.extend_from_slice(&object::macho::MH_MAGIC_64.to_le_bytes());
        bytes.extend_from_slice(&object::macho::CPU_TYPE_ARM64.0.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&object::macho::MH_EXECUTE.0.to_le_bytes());
        bytes.extend_from_slice(&(u32::try_from(commands.len()).unwrap()).to_le_bytes());
        bytes.extend_from_slice(&(u32::try_from(sizeofcmds).unwrap()).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        for command in commands {
            bytes.extend_from_slice(command);
        }
        bytes
    }

    #[test]
    fn executable_rpath_check_skips_retarget_only_when_staged_dylib_matches() {
        smol::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let staged_dir = dir.path().join("staged");
            std::fs::create_dir_all(&staged_dir).unwrap();
            let binary = dir.path().join("preview");
            let runtime_name = "libwaterui_dylib-abc123.dylib";
            let rpath_id = format!("@rpath/{runtime_name}");
            let bytes = minimal_macho64(&[
                dylib_load_command(object::macho::LC_LOAD_DYLIB.0, &rpath_id),
                dylib_load_command(object::macho::LC_LOAD_DYLIB.0, "/usr/lib/libSystem.B.dylib"),
            ]);
            std::fs::write(&binary, bytes).unwrap();

            // Missing staged dylib must not skip retargeting.
            assert!(
                !module_resolves_staged_rpath(&binary, &staged_dir, &rpath_id)
                    .await
                    .unwrap()
            );

            // Present staged dylib matching LC_LOAD_DYLIB skips retargeting + re-signing.
            std::fs::write(staged_dir.join(runtime_name), b"dylib").unwrap();
            assert!(
                module_resolves_staged_rpath(&binary, &staged_dir, &rpath_id)
                    .await
                    .unwrap()
            );

            // Non-@rpath install name must still retarget.
            assert!(
                !module_resolves_staged_rpath(&binary, &staged_dir, "/abs/libwaterui_dylib.dylib")
                    .await
                    .unwrap()
            );
        });
    }
}
