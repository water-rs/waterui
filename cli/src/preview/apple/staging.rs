//! Completed runtime and executable preparation, tracked independently.
//!
//! Cargo's uplifted preview binary and shared `WaterUI` runtime are never
//! mutated in place: mutating either in `profile_dir` causes Cargo to
//! re-uplift the raw artifact on the next run, invalidating the preparation
//! record even when no source changed. Instead, both the shared runtime and
//! the prepared preview executable are staged into a dedicated directory under
//! the preview crate (`staged/<triple>/`), so `@loader_path` resolves the
//! staged shared libraries identically while keeping Cargo's outputs untouched.
//! The runtime and executable preparation records are tracked separately so
//! incremental user edits never re-copy or re-sign `libwaterui_dylib.dylib`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process;

use eyre::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::project_model::facts::FileStamp;

/// Prepare only runtime or executable files whose Cargo inputs or staged
/// outputs changed, returning the staged executable ready to run.
pub(super) async fn prepare_runtime(
    project: &crate::project::Project,
    built: &crate::build::BuiltTarget,
    triple: &target_lexicon::Triple,
) -> Result<PathBuf> {
    use crate::apple::dynamic_runtime;
    use crate::build::RustDynamicLibraries;

    let executable = built.executable()?;
    let shared_runtime = built.shared_runtime()?;
    let crate_dir = project.apple_preview_crate_path();
    let staged_dir = crate_dir.join("staged").join(triple.to_string());
    let staged_executable = staged_executable_path(&staged_dir, executable);
    let runtime_record = crate_dir.join(format!("runtime-{triple}.json"));
    let executable_record = crate_dir.join(format!("executable-{triple}.json"));

    let runtime_current = is_runtime_current(&runtime_record, shared_runtime).await?;
    let executable_current = is_executable_current(
        &executable_record,
        executable,
        shared_runtime,
        &staged_executable,
    )
    .await?;

    if !runtime_current || !executable_current {
        smol::fs::create_dir_all(&staged_dir)
            .await
            .wrap_err_with(|| {
                format!(
                    "Failed to create Apple preview staging directory {}",
                    staged_dir.display()
                )
            })?;
    }

    // Capture the runtime's original `LC_ID_DYLIB` from Cargo's untouched output
    // whenever either the runtime or the executable must be staged.
    let runtime_install_name = if runtime_current && executable_current {
        None
    } else {
        Some(dynamic_runtime::install_name(shared_runtime).await?)
    };

    if !runtime_current {
        let libraries = RustDynamicLibraries::resolve(built, triple, project).await?;
        libraries.stage(&staged_dir).await?;
        let install_name = runtime_install_name
            .as_deref()
            .expect("install name resolved when runtime is not current");
        let staged_name = libraries.waterui_staged_name().to_string_lossy();
        let expected_rpath = format!("@rpath/{staged_name}");
        let mut paths = vec![shared_runtime.to_path_buf()];
        if install_name != expected_rpath {
            let staged_runtime = libraries.stage_apple_canonical(&staged_dir).await?;
            dynamic_runtime::prepare_host_runtime(project.host(), &staged_runtime).await?;
            ad_hoc_sign(project.host(), &staged_runtime).await?;
            paths.push(staged_runtime);
        }
        for path in libraries.staged_files(&staged_dir) {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        record(&runtime_record, paths).await?;
    }

    if !executable_current {
        let install_name = runtime_install_name
            .as_deref()
            .expect("install name resolved when executable is not current");
        stage_prepared_executable(
            project.host(),
            executable,
            &staged_executable,
            &staged_dir,
            install_name,
        )
        .await?;
        record(
            &executable_record,
            vec![
                executable.to_path_buf(),
                shared_runtime.to_path_buf(),
                staged_executable.clone(),
            ],
        )
        .await?;
    }

    Ok(staged_executable)
}

fn staged_executable_path(staged_dir: &Path, executable: &Path) -> PathBuf {
    let name = executable
        .file_name()
        .expect("preview executable has a file name");
    staged_dir.join(name)
}

/// Whether `staged_dir` already holds the dylib named by an `@rpath/<file>`
/// `LC_ID_DYLIB` and `binary`'s load commands already reference it directly.
///
/// When true, Cargo's linker-signed executable resolves the staged runtime
/// through its `@loader_path` rpath without `install_name_tool` or re-signing.
async fn executable_resolves_staged_rpath(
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

async fn stage_prepared_executable(
    host: &crate::toolchain::Host,
    source: &Path,
    destination: &Path,
    staged_dir: &Path,
    runtime_install_name: &str,
) -> Result<()> {
    use crate::apple::dynamic_runtime;

    let mut pending_name = destination
        .file_name()
        .expect("staged preview executable has a file name")
        .to_os_string();
    pending_name.push(format!(".pending-{}", process::id()));
    let pending = destination.with_file_name(pending_name);

    let outcome = async {
        crate::utils::copy_file(source, &pending)
            .await
            .wrap_err_with(|| {
                format!(
                    "Failed to stage preview executable {} to {}",
                    source.display(),
                    pending.display()
                )
            })?;
        if !executable_resolves_staged_rpath(&pending, staged_dir, runtime_install_name).await? {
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
                    "Failed to install staged preview executable {}",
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

async fn read_record(record: &Path, kind: &str) -> Result<Option<Vec<PreparedFile>>> {
    let bytes = match smol::fs::read(record).await {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(path = %record.display(), kind, "Apple preview preparation record is missing");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    Ok(Some(serde_json::from_slice(&bytes)?))
}

pub(super) async fn is_runtime_current(record: &Path, runtime: &Path) -> Result<bool> {
    let Some(files) = read_record(record, "runtime").await? else {
        return Ok(false);
    };
    if files.len() < 2 || files[0].path.as_path() != runtime {
        tracing::debug!("Apple preview shared runtime artifact paths changed");
        return Ok(false);
    }
    smol::unblock(move || {
        let mut files = files.into_iter();
        let runtime = files.next().expect("validated runtime record");
        if !FileStamp::of(&runtime.path)?
            .is_some_and(|stamp| stamp.same_cargo_output(runtime.stamp))
        {
            tracing::debug!(path = %runtime.path.display(), "Apple preview shared runtime changed");
            return Ok(false);
        }
        for file in files {
            if !FileStamp::of(&file.path)?.is_some_and(|stamp| stamp == file.stamp) {
                tracing::debug!(path = %file.path.display(), "Apple preview staged runtime file changed");
                return Ok(false);
            }
        }
        Ok(true)
    })
    .await
}

pub(super) async fn is_executable_current(
    record: &Path,
    executable: &Path,
    runtime: &Path,
    staged_executable: &Path,
) -> Result<bool> {
    let Some(files) = read_record(record, "executable").await? else {
        return Ok(false);
    };
    if files.len() != 3
        || files[0].path.as_path() != executable
        || files[1].path.as_path() != runtime
        || files[2].path.as_path() != staged_executable
    {
        tracing::debug!("Apple preview executable artifact paths changed");
        return Ok(false);
    }
    smol::unblock(move || {
        let [executable, runtime, staged]: [PreparedFile; 3] = files
            .try_into()
            .ok()
            .expect("validated executable record length");
        if !FileStamp::of(&executable.path)?
            .is_some_and(|stamp| stamp.same_cargo_output(executable.stamp))
        {
            tracing::debug!(path = %executable.path.display(), "Apple preview executable changed");
            return Ok(false);
        }
        if !FileStamp::of(&runtime.path)?
            .is_some_and(|stamp| stamp.same_cargo_output(runtime.stamp))
        {
            tracing::debug!(path = %runtime.path.display(), "Apple preview executable runtime edge changed");
            return Ok(false);
        }
        if !FileStamp::of(&staged.path)?.is_some_and(|stamp| stamp == staged.stamp) {
            tracing::debug!(path = %staged.path.display(), "Apple preview staged executable changed");
            return Ok(false);
        }
        Ok(true)
    })
    .await
}

pub(super) async fn record(record: &Path, paths: Vec<PathBuf>) -> Result<()> {
    let files = smol::unblock(move || {
        paths
            .into_iter()
            .map(|path| {
                let stamp = FileStamp::of(&path)?.ok_or_else(|| {
                    eyre::eyre!("prepared runtime file is missing: {}", path.display())
                })?;
                Ok(PreparedFile { path, stamp })
            })
            .collect::<Result<Vec<_>>>()
    })
    .await?;
    let bytes = serde_json::to_vec(&files)?;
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
            assert!(!is_runtime_current(&runtime_record, &runtime).await.unwrap());

            record(
                &runtime_record,
                vec![runtime.clone(), staged_runtime.clone()],
            )
            .await
            .unwrap();
            assert!(is_runtime_current(&runtime_record, &runtime).await.unwrap());

            replace_preserving_mtime(&runtime, &dir.path().join("replacement"), b"artifact");
            assert!(is_runtime_current(&runtime_record, &runtime).await.unwrap());

            std::fs::write(&runtime, b"rebuilt runtime").unwrap();
            assert!(!is_runtime_current(&runtime_record, &runtime).await.unwrap());

            record(
                &runtime_record,
                vec![runtime.clone(), staged_runtime.clone()],
            )
            .await
            .unwrap();
            std::fs::remove_file(&staged_runtime).unwrap();
            assert!(!is_runtime_current(&runtime_record, &runtime).await.unwrap());
        });
    }

    #[test]
    fn executable_record_tracks_executable_independently_from_runtime() {
        smol::block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let staged_dir = dir.path().join("staged");
            std::fs::create_dir_all(&staged_dir).unwrap();
            let executable = dir.path().join("preview");
            let staged_executable = staged_executable_path(&staged_dir, &executable);
            let runtime = dir.path().join("libwaterui_dylib-hash.dylib");
            let staged_runtime = staged_dir.join("libwaterui_dylib.dylib");
            let runtime_record = dir.path().join("runtime.json");
            let executable_record = dir.path().join("executable.json");

            for path in [&executable, &staged_executable, &runtime, &staged_runtime] {
                std::fs::write(path, b"artifact").unwrap();
            }

            let runtime_paths = vec![runtime.clone(), staged_runtime.clone()];
            let exec_paths = vec![
                executable.clone(),
                runtime.clone(),
                staged_executable.clone(),
            ];
            record(&runtime_record, runtime_paths.clone())
                .await
                .unwrap();
            record(&executable_record, exec_paths.clone())
                .await
                .unwrap();

            // Cargo can replace either uplift to a fresh inode with the same timestamp and bytes.
            for output in [&executable, &runtime] {
                replace_preserving_mtime(output, &dir.path().join("replacement"), b"artifact");
                assert!(
                    is_executable_current(
                        &executable_record,
                        &executable,
                        &runtime,
                        &staged_executable,
                    )
                    .await
                    .unwrap()
                );
            }

            // Incremental user edit: runtime stays current, executable invalidates.
            std::fs::write(&executable, b"rebuilt executable").unwrap();
            assert!(is_runtime_current(&runtime_record, &runtime).await.unwrap());
            assert!(
                !is_executable_current(
                    &executable_record,
                    &executable,
                    &runtime,
                    &staged_executable,
                )
                .await
                .unwrap()
            );

            // Rebuilding the shared runtime invalidates both records.
            record(&executable_record, exec_paths.clone())
                .await
                .unwrap();
            std::fs::write(&runtime, b"rebuilt runtime").unwrap();
            assert!(!is_runtime_current(&runtime_record, &runtime).await.unwrap());
            assert!(
                !is_executable_current(
                    &executable_record,
                    &executable,
                    &runtime,
                    &staged_executable,
                )
                .await
                .unwrap()
            );

            // Missing staged executable invalidates only the executable record.
            record(&runtime_record, runtime_paths).await.unwrap();
            record(&executable_record, exec_paths).await.unwrap();
            std::fs::remove_file(&staged_executable).unwrap();
            assert!(is_runtime_current(&runtime_record, &runtime).await.unwrap());
            assert!(
                !is_executable_current(
                    &executable_record,
                    &executable,
                    &runtime,
                    &staged_executable,
                )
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
                !executable_resolves_staged_rpath(&binary, &staged_dir, &rpath_id)
                    .await
                    .unwrap()
            );

            // Present staged dylib matching LC_LOAD_DYLIB skips retargeting + re-signing.
            std::fs::write(staged_dir.join(runtime_name), b"dylib").unwrap();
            assert!(
                executable_resolves_staged_rpath(&binary, &staged_dir, &rpath_id)
                    .await
                    .unwrap()
            );

            // Non-@rpath install name must still retarget.
            assert!(
                !executable_resolves_staged_rpath(
                    &binary,
                    &staged_dir,
                    "/abs/libwaterui_dylib.dylib"
                )
                .await
                .unwrap()
            );
        });
    }
}
