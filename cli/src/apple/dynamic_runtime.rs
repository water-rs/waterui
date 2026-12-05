//! Shared `WaterUI` runtime linkage for dynamically loaded Apple modules.

use std::ffi::OsStr;
use std::path::Path;

use eyre::{Context as _, Result, bail};

pub const INSTALL_NAME: &str = "@rpath/libwaterui_dylib.dylib";

/// The `-l` link name `staged_name` implies — the recorded runtime file
/// name `libwaterui_dylib-<metadata>.dylib` maps to `waterui_dylib-<metadata>`.
///
/// Linking the canonical `libwaterui_dylib.dylib` would record the
/// canonical install name next to rustc's hashed dependency edge whenever
/// the module resolves a runtime symbol through it, and `retarget_module`'s
/// rename would leave a duplicate `LC_LOAD_DYLIB` that aborts in dyld
/// (water-rs/waterui#1949). Binding the hashed file records the same
/// `@rpath/libwaterui_dylib-<metadata>.dylib` entry the edge carries — one
/// reference the retarget step redirects to [`INSTALL_NAME`].
///
/// `staged_name` comes from [`crate::workflows`]' `RustDynamicLibraries` —
/// the name the artifact's own dynamic section recorded this build — so
/// stale artifacts left beside it cannot influence the flag. A name that
/// is not a hashed runtime file keeps the canonical `waterui_dylib`.
pub fn runtime_link_name(staged_name: &str) -> String {
    let stem = staged_name.strip_prefix("lib").unwrap_or(staged_name);
    let stem = stem.strip_suffix(".dylib").unwrap_or(stem);
    if stem.starts_with("waterui_dylib-") {
        stem.to_string()
    } else {
        "waterui_dylib".to_string()
    }
}

pub async fn prepare_host_runtime(host: &crate::toolchain::Host, path: &Path) -> Result<()> {
    require_runtime(path)?;
    if install_name(path).await? != INSTALL_NAME {
        host.run(
            "install_name_tool",
            [
                OsStr::new("-id"),
                OsStr::new(INSTALL_NAME),
                path.as_os_str(),
            ],
        )
        .await
        .wrap_err("Failed to assign the shared WaterUI runtime install name")?;
    }
    if install_name(path).await? != INSTALL_NAME {
        bail!(
            "Shared WaterUI runtime {} did not retain install name {}",
            path.display(),
            INSTALL_NAME
        );
    }
    Ok(())
}

/// Give a module the canonical `@rpath/<file>` install name a bundled
/// executable binds when it links the file by path. Idempotent.
pub async fn canonicalize_install_name(host: &crate::toolchain::Host, path: &Path) -> Result<()> {
    let file_name = path
        .file_name()
        .ok_or_else(|| eyre::eyre!("Module {} has no file name", path.display()))?;
    let wanted = format!("@rpath/{}", file_name.to_string_lossy());
    if install_name(path).await? != wanted {
        host.run(
            "install_name_tool",
            [
                OsStr::new("-id"),
                OsStr::new(wanted.as_str()),
                path.as_os_str(),
            ],
        )
        .await
        .wrap_err("Failed to assign the module install name")?;
    }
    if install_name(path).await? != wanted {
        bail!(
            "Module {} did not retain install name {}",
            path.display(),
            wanted
        );
    }
    Ok(())
}

pub async fn retarget_module(
    host: &crate::toolchain::Host,
    module_path: &Path,
    runtime_path: &Path,
) -> Result<()> {
    require_runtime(runtime_path)?;
    let current_install_name = install_name(runtime_path).await?;
    retarget_module_from_install_name(host, module_path, &current_install_name).await
}

/// Redirect `module_path`'s `LC_LOAD_DYLIB` edge from `current_install_name` to
/// [`INSTALL_NAME`] and verify the image records exactly one reference to
/// [`INSTALL_NAME`] directly from its Mach-O load commands.
pub async fn retarget_module_from_install_name(
    host: &crate::toolchain::Host,
    module_path: &Path,
    current_install_name: &str,
) -> Result<()> {
    if current_install_name != INSTALL_NAME {
        host.run(
            "install_name_tool",
            [
                OsStr::new("-change"),
                OsStr::new(current_install_name),
                OsStr::new(INSTALL_NAME),
                module_path.as_os_str(),
            ],
        )
        .await
        .wrap_err("Failed to redirect preview module to the host WaterUI runtime")?;
    }

    let libraries = linked_libraries(module_path).await?;
    let references = libraries
        .iter()
        .filter(|library| library.as_str() == INSTALL_NAME)
        .count();
    if references != 1 {
        bail!(
            "Preview module {} records {} references to the shared host runtime {} — expected exactly one",
            module_path.display(),
            references,
            INSTALL_NAME
        );
    }
    Ok(())
}

fn require_runtime(path: &Path) -> Result<()> {
    if !path.is_file() {
        bail!("Shared WaterUI runtime was not built at {}", path.display());
    }
    Ok(())
}

/// The `LC_ID_DYLIB` install name the 64-bit Mach-O dylib at `path`
/// records for itself, read from its load commands alone — the image
/// itself (tens of megabytes for the shared runtime) is never read.
pub async fn install_name(path: &Path) -> Result<String> {
    let path = path.to_path_buf();
    smol::unblock(move || {
        recorded_install_name(&path)
            .wrap_err_with(|| format!("Failed to inspect dynamic library {}", path.display()))?
            .ok_or_else(|| eyre::eyre!("Dynamic library {} has no install name", path.display()))
    })
    .await
}

pub async fn linked_libraries(path: &Path) -> Result<Vec<String>> {
    let path = path.to_path_buf();
    smol::unblock(move || {
        recorded_linked_libraries(&path).wrap_err_with(|| {
            format!(
                "Failed to inspect preview module linkage {}",
                path.display()
            )
        })
    })
    .await
}

fn recorded_install_name(path: &Path) -> Result<Option<String>> {
    use object::read::macho::{LoadCommandVariant, MachHeader as _};

    let cache = object::ReadCache::new(std::fs::File::open(path)?);
    let header = object::macho::MachHeader64::<object::Endianness>::parse(&cache, 0)
        .map_err(|error| eyre::eyre!("not a 64-bit Mach-O image: {error}"))?;
    let endian = header
        .endian()
        .map_err(|error| eyre::eyre!("unreadable Mach-O header: {error}"))?;
    let mut commands = header
        .load_commands(endian, &cache, 0)
        .map_err(|error| eyre::eyre!("unreadable load commands: {error}"))?;
    while let Some(command) = commands
        .next()
        .map_err(|error| eyre::eyre!("unreadable load command: {error}"))?
    {
        if let LoadCommandVariant::IdDylib(dylib) = command
            .variant()
            .map_err(|error| eyre::eyre!("unreadable load command: {error}"))?
        {
            let name = command
                .string(endian, dylib.dylib.name)
                .map_err(|error| eyre::eyre!("unreadable install name: {error}"))?;
            return Ok(Some(String::from_utf8_lossy(name).into_owned()));
        }
    }
    Ok(None)
}

/// The `LC_*_DYLIB` dependency names a 64-bit Mach-O image records, read from
/// its load commands alone — its own `LC_ID_DYLIB` identity is excluded.
fn recorded_linked_libraries(path: &Path) -> Result<Vec<String>> {
    use object::read::macho::MachHeader as _;

    let cache = object::ReadCache::new(std::fs::File::open(path)?);
    let header = object::macho::MachHeader64::<object::Endianness>::parse(&cache, 0)
        .map_err(|error| eyre::eyre!("not a 64-bit Mach-O image: {error}"))?;
    let endian = header
        .endian()
        .map_err(|error| eyre::eyre!("unreadable Mach-O header: {error}"))?;
    let mut commands = header
        .load_commands(endian, &cache, 0)
        .map_err(|error| eyre::eyre!("unreadable load commands: {error}"))?;
    let mut libraries = Vec::new();
    while let Some(command) = commands
        .next()
        .map_err(|error| eyre::eyre!("unreadable load command: {error}"))?
    {
        if let Some(dylib) = command
            .dylib()
            .map_err(|error| eyre::eyre!("unreadable load command: {error}"))?
        {
            let name = command
                .string(endian, dylib.dylib.name)
                .map_err(|error| eyre::eyre!("unreadable linked library name: {error}"))?;
            libraries.push(String::from_utf8_lossy(name).into_owned());
        }
    }
    Ok(libraries)
}

#[cfg(test)]
mod tests {
    use super::{
        INSTALL_NAME, recorded_install_name, recorded_linked_libraries, runtime_link_name,
    };

    fn dylib_load_command(cmd: u32, name: &str) -> Vec<u8> {
        // `dylib_command` is 24 bytes (cmd, cmdsize, name_offset, timestamp,
        // current_version, compatibility_version) followed by the NUL-terminated
        // string padded to an 8-byte boundary for 64-bit Mach-O.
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
        bytes.extend_from_slice(&object::macho::MH_DYLIB.0.to_le_bytes());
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
    fn parses_macho_install_name_and_linked_libraries() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("libpreview.dylib");
        let bytes = minimal_macho64(&[
            dylib_load_command(object::macho::LC_ID_DYLIB.0, "@rpath/libpreview.dylib"),
            dylib_load_command(object::macho::LC_LOAD_DYLIB.0, INSTALL_NAME),
            dylib_load_command(object::macho::LC_LOAD_DYLIB.0, "/usr/lib/libSystem.B.dylib"),
        ]);
        std::fs::write(&image, bytes).unwrap();

        assert_eq!(
            recorded_install_name(&image).unwrap().as_deref(),
            Some("@rpath/libpreview.dylib")
        );
        assert_eq!(
            recorded_linked_libraries(&image).unwrap(),
            vec![
                INSTALL_NAME.to_string(),
                "/usr/lib/libSystem.B.dylib".to_string()
            ]
        );
    }

    #[test]
    fn link_name_follows_the_hashed_artifact_name() {
        assert_eq!(
            runtime_link_name("libwaterui_dylib-74e47922123ae009.dylib"),
            "waterui_dylib-74e47922123ae009"
        );
    }

    #[test]
    fn link_name_stays_canonical_for_the_unhashed_artifact() {
        assert_eq!(runtime_link_name("libwaterui_dylib.dylib"), "waterui_dylib");
    }

    #[test]
    fn link_name_stays_canonical_for_unrelated_artifacts() {
        assert_eq!(
            runtime_link_name("libstd-3f21d70fba8f3088.dylib"),
            "waterui_dylib"
        );
        assert_eq!(runtime_link_name("libc++.1.dylib"), "waterui_dylib");
    }
}
