//! Library artifact handles captured while cargo's report still streams.
//!
//! A `compiler-artifact` message names files under Cargo's intermediates
//! directories, which Cargo may reclaim once the invocation ends. The reader
//! therefore opens each library file the selected artifacts can resolve to
//! as its line completes; the open handle — never the path — is what the
//! selection parses for the `BuiltTarget` symbol accessors.

use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;

use smol::io::{AsyncBufReadExt as _, BufReader};

use crate::artifact_symbols::ArtifactSymbols;

use super::{
    BuiltManifest, RustBuildError, app_library_artifact_for, app_library_extension_rank,
    cargo_message_reason, kind_is_library, named_library_artifact,
};

/// The dependency libraries a build captures symbol metadata for — each
/// package's target name plus the underscore spelling Cargo reports for it.
const NAMED_DEPENDENCY_LIBRARIES: [&[&str]; 3] = [
    &["waterui-catalog", "waterui_catalog"],
    &["waterui-internal", "waterui_internal"],
    &["waterui-ts", "waterui_ts"],
];

/// A cargo invocation's process output plus the library files its stdout
/// reader opened while the `compiler-artifact` messages streamed by.
pub struct CargoBuildOutput {
    /// The completed process output — `stdout` collected byte-exactly.
    pub output: std::process::Output,
    /// The reported library files captured during the stream.
    pub captured: CapturedLibraries,
}

/// The library files a cargo stdout stream reported, opened while their
/// `compiler-artifact` reports streamed — keyed by the reported path. A
/// selected path whose open failed keeps the error so its accessor reports
/// the vanish instead of silently reopening.
pub struct CapturedLibraries {
    /// The project crate's manifest, opened on the caller's blocking worker:
    /// an `Err` here is the selection's error, not a failed capture.
    manifest: Option<Result<BuiltManifest, RustBuildError>>,
    /// Reported candidate paths to their open handles.
    files: BTreeMap<PathBuf, io::Result<std::fs::File>>,
}

impl CapturedLibraries {
    /// A capture for one cargo invocation; `app_manifest_path` is the
    /// project crate's manifest — `None` for a build with no project.
    pub(crate) fn new(app_manifest_path: Option<PathBuf>) -> Self {
        Self {
            manifest: app_manifest_path.map(|path| BuiltManifest::open(&path)),
            files: BTreeMap::new(),
        }
    }

    /// One completed stdout line: when it is a `compiler-artifact` report
    /// for the app crate or a named dependency library, open the filenames
    /// at the rank the final selection prefers. Other messages — and a
    /// malformed artifact line, which the post-exit parse still reports —
    /// are skipped.
    fn observe_line(&mut self, line: &[u8]) {
        let Ok(line) = str::from_utf8(line) else {
            return;
        };
        let Some(artifact) = compiler_artifact(line) else {
            return;
        };
        if !artifact.target.kind.iter().any(kind_is_library) {
            return;
        }
        let is_app = self.manifest.as_ref().is_some_and(|manifest| {
            manifest
                .as_ref()
                .is_ok_and(|m| m.is(artifact.manifest_path.as_std_path()))
        });
        let is_named = NAMED_DEPENDENCY_LIBRARIES
            .iter()
            .any(|names| names.contains(&artifact.target.name.as_str()));
        if !is_app && !is_named {
            return;
        }
        // A report can list several library filenames — a crate-type list
        // emits an rlib beside the giant staticlib — and only the best rank
        // is a selection candidate.
        let Some(best) = artifact
            .filenames
            .iter()
            .filter_map(|filename| app_library_extension_rank(filename.as_std_path()))
            .min()
        else {
            return;
        };
        for filename in &artifact.filenames {
            let path = filename.as_std_path();
            if app_library_extension_rank(path) == Some(best) {
                self.files
                    .insert(path.to_owned(), std::fs::File::open(path));
            }
        }
    }

    /// The symbols of the selected library at `path`, consumed from the
    /// captured handles — a file the stream never saw or failed to open
    /// becomes the deferred error its accessor reports, never a reopen.
    fn select(&mut self, path: &std::path::Path) -> LibrarySymbols {
        let inner = match self.files.remove(path) {
            Some(Ok(file)) => {
                ArtifactSymbols::from_file(path, file).map_err(|error| format!("{error:#}"))
            }
            Some(Err(error)) => Err(format!(
                "failed to read artifact {}: {error}",
                path.display()
            )),
            None => Err(format!(
                "cargo reported library artifact {} but its file was not captured while the build ran",
                path.display()
            )),
        };
        LibrarySymbols { inner }
    }
}

/// The symbols one selected library artifact produced — or the read error,
/// deferred to the accessor that asks for them.
#[derive(Debug)]
pub struct LibrarySymbols {
    inner: std::result::Result<ArtifactSymbols, String>,
}

impl LibrarySymbols {
    /// The captured symbols, or the deferred read error — its message names
    /// the reported artifact path.
    ///
    /// # Errors
    /// Returns an error when the artifact could not be read or parsed.
    pub(crate) fn symbols(&self) -> eyre::Result<ArtifactSymbols> {
        match &self.inner {
            Ok(symbols) => Ok(symbols.clone()),
            Err(message) => Err(eyre::eyre!("{message}")),
        }
    }
}

/// The four library symbol selections a [`super::BuiltTarget`] carries.
pub struct SelectedLibraries {
    /// The project crate's own library, when the build produced one.
    pub app: Option<LibrarySymbols>,
    /// The `waterui-catalog` dependency library, when linked.
    pub catalog: Option<LibrarySymbols>,
    /// The `waterui-internal` dependency library, when linked.
    pub internal: Option<LibrarySymbols>,
    /// The `waterui-ts` dependency library, when linked.
    pub ts: Option<LibrarySymbols>,
}

/// Pick the app and named dependency libraries out of a build's
/// `compiler-artifact` reports — the same ranking and manifest-identity
/// rules the post-exit selectors apply — then parse each selected artifact
/// through the handle the stdout reader captured for it. Named paths equal
/// to the selected app's drop out — the same-as-app dedup the accessors
/// once applied.
///
/// The whole selection runs on a blocking worker: `manifest.is` stats a
/// lexically different reported path and the selected archives are whole
/// compiled crates.
///
/// # Errors
/// Returns an error when the manifest could not be inspected or the app
/// library selection is ambiguous, matching
/// `app_library_artifact`'s failures.
pub async fn select_library_symbols(
    reported: Vec<cargo_metadata::Artifact>,
    mut captured: CapturedLibraries,
) -> Result<SelectedLibraries, RustBuildError> {
    smol::unblock(move || {
        let app = match captured.manifest.take() {
            Some(Ok(manifest)) => app_library_artifact_for(&reported, &manifest)?,
            Some(Err(error)) => return Err(error),
            None => None,
        };
        let [catalog, internal, ts] =
            NAMED_DEPENDENCY_LIBRARIES.map(|names| named_library_artifact(&reported, names));
        let catalog = catalog.filter(|path| Some(path) != app.as_ref());
        let internal = internal.filter(|path| Some(path) != app.as_ref());
        let ts = ts.filter(|path| Some(path) != app.as_ref());
        Ok(SelectedLibraries {
            app: app.map(|path| captured.select(&path)),
            catalog: catalog.map(|path| captured.select(&path)),
            internal: internal.map(|path| captured.select(&path)),
            ts: ts.map(|path| captured.select(&path)),
        })
    })
    .await
}

/// Drain `reader` to EOF, collecting every byte while `capture` observes
/// each completed line — a final line need not be newline-terminated, so
/// reported library files are opened while they still exist. Called on a
/// blocking worker: the opens it performs are ordinary file IO that never
/// belongs on the executor.
pub fn drain_stdout(
    reader: impl smol::io::AsyncRead + Unpin,
    capture: &mut CapturedLibraries,
) -> io::Result<Vec<u8>> {
    let mut collected = Vec::new();
    smol::block_on(async {
        let mut reader = BufReader::new(reader);
        loop {
            let start = collected.len();
            if reader.read_until(b'\n', &mut collected).await? == 0 {
                return io::Result::Ok(());
            }
            capture.observe_line(&collected[start..]);
        }
    })?;
    Ok(collected)
}

/// The `compiler-artifact` payload of one stdout line, or `None` for any
/// other cargo message or a line that fails to parse — a malformed artifact
/// line is still reported by the post-exit scan of the same bytes, so
/// skipping it here hides nothing.
fn compiler_artifact(line: &str) -> Option<cargo_metadata::Artifact> {
    cargo_message_reason(line)
        .is_ok_and(|reason| reason == "compiler-artifact")
        .then(|| serde_json::from_str(line).ok())
        .flatten()
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;

    use super::*;

    /// An `AsyncRead` yielding `chunks` in order, running `on_yield`
    /// before each one — the seam that lets a test reclaim a reported path
    /// while the stream is still being read.
    struct HookedReader<F: FnMut(usize)> {
        chunks: std::vec::IntoIter<Vec<u8>>,
        current: io::Cursor<Vec<u8>>,
        on_yield: F,
        yielded: usize,
    }

    impl<F: FnMut(usize)> HookedReader<F> {
        fn new(chunks: Vec<Vec<u8>>, on_yield: F) -> Self {
            Self {
                chunks: chunks.into_iter(),
                current: io::Cursor::new(Vec::new()),
                on_yield,
                yielded: 0,
            }
        }
    }

    impl<F: FnMut(usize)> Unpin for HookedReader<F> {}

    impl<F: FnMut(usize)> smol::io::AsyncRead for HookedReader<F> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut [u8],
        ) -> std::task::Poll<io::Result<usize>> {
            if self.current.position() == self.current.get_ref().len() as u64 {
                let Some(chunk) = self.chunks.next() else {
                    return std::task::Poll::Ready(Ok(0));
                };
                self.yielded += 1;
                let yielded = self.yielded;
                (self.on_yield)(yielded);
                self.current = io::Cursor::new(chunk);
            }
            std::task::Poll::Ready(std::io::Read::read(&mut self.current, buf))
        }
    }

    /// The `compiler-artifact` JSON line cargo emits for a library target —
    /// the same shape `tests::shared_runtime_artifact_json` writes, with the
    /// lib kind set.
    fn library_artifact_json(
        manifest: &std::path::Path,
        file: &std::path::Path,
        name: &str,
        fresh: bool,
    ) -> String {
        serde_json::json!({
            "reason": "compiler-artifact",
            "package_id": format!("path+file:///x#{name}@0.1.0"),
            "manifest_path": manifest,
            "target": {
                "kind": ["lib"],
                "crate_types": ["lib"],
                "name": name,
                "src_path": manifest.parent().expect("manifest dir").join("src/lib.rs"),
                "edition": "2021",
                "doc": false,
                "doctest": false,
                "test": false,
            },
            "profile": {
                "opt_level": "0",
                "debuginfo": 0,
                "debug_assertions": true,
                "overflow_checks": true,
                "test": false,
            },
            "features": [],
            "filenames": [file],
            "executable": null,
            "fresh": fresh,
        })
        .to_string()
    }

    /// A manifest file under `dir`, created so `CapturedLibraries::new` can
    /// stat it.
    fn write_manifest(dir: &std::path::Path) -> PathBuf {
        std::fs::create_dir_all(dir).expect("the manifest dir is created");
        let manifest = dir.join("Cargo.toml");
        std::fs::write(&manifest, "[package]\nname = \"sample\"\n").expect("manifest writes");
        manifest
    }

    /// A `BuiltTarget` whose fields other than the selected libraries are
    /// all absent — the accessors only read the four symbol fields.
    fn target_with_libraries(libraries: SelectedLibraries) -> super::super::BuiltTarget {
        super::super::BuiltTarget {
            build_scripts: Vec::new(),
            features: Vec::new(),
            profile_dir: PathBuf::new(),
            artifact: PathBuf::new(),
            executable: None,
            entry_binary: None,
            shared_runtime: None,
            app_library: libraries.app,
            catalog_library: libraries.catalog,
            waterui_internal_library: libraries.internal,
            waterui_ts_library: libraries.ts,
            library_rlibs: Vec::new(),
            cef_helper: None,
            services: Vec::new(),
        }
    }

    /// The regression: a `compiler-artifact` report names an intermediates
    /// path cargo is free to reclaim while the build still runs, so the
    /// reader must have opened it when its line arrived — the symbols a
    /// `BuiltTarget` serves then still parse once the path is replaced.
    #[test]
    fn captured_app_and_dependency_libraries_survive_their_paths() -> eyre::Result<()> {
        let fixture =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/meta_static");
        let manifest = fixture.join("Cargo.toml");
        let built = crate::artifact_symbols::tests::built_lib_fixture(&fixture, &[])?;
        let temp = tempfile::tempdir()?;
        let app_lib = temp.path().join("libmeta_static-aaaa1111.rlib");
        let dep_lib = temp.path().join("libwaterui_catalog-bbbb2222.rlib");
        std::fs::copy(&built, &app_lib)?;
        std::fs::copy(&built, &dep_lib)?;

        // A non-artifact line and the app library reported `fresh` in the
        // first chunk; the named dependency library in the second with no
        // terminating newline. The second chunk's yield swaps the app's
        // path for junk — the test's stand-in for the collector reclaiming
        // reported intermediates.
        let dep_manifest = temp.path().join("waterui-catalog/Cargo.toml");
        let chunks = vec![
            format!(
                "{{\"reason\":\"build-finished\",\"success\":true}}\n{}\n",
                library_artifact_json(&manifest, &app_lib, "meta-static", true),
            )
            .into_bytes(),
            library_artifact_json(&dep_manifest, &dep_lib, "waterui-catalog", false).into_bytes(),
        ];
        let stream: Vec<u8> = chunks.concat();
        let swapped = temp.path().join("swapped-away.rlib");
        let poisoned = app_lib.clone();
        let reader = HookedReader::new(chunks, move |index| {
            if index == 2 {
                std::fs::rename(&poisoned, &swapped).expect("the path is reclaimed");
                std::fs::write(&poisoned, b"not an archive").expect("junk replaces it");
            }
        });

        let mut captured = CapturedLibraries::new(Some(manifest));
        let stdout = drain_stdout(reader, &mut captured).expect("the stream drains");
        assert_eq!(stdout, stream);
        assert!(captured.files.contains_key(&app_lib));
        assert!(captured.files.contains_key(&dep_lib));

        // The dependency's path is gone too before selection runs.
        std::fs::remove_file(&dep_lib)?;

        let reported = crate::build::compiler_artifacts(&stdout).expect("the stream parses");
        let libraries = smol::block_on(select_library_symbols(reported, captured))?;
        let target = target_with_libraries(libraries);

        let symbols = smol::block_on(target.app_symbols()).expect("app symbols parse");
        assert_eq!(
            symbols.meta_record("waterui_meta_test_dir_probe")?,
            b"dir probe".to_vec()
        );
        assert_eq!(
            symbols.leaves_with_prefix("waterui_preview_"),
            ["waterui_preview_meta_static_probe"]
        );
        // A second read answers from the retained index, not the path.
        let again = smol::block_on(target.app_symbols())?;
        assert_eq!(
            again.meta_record("waterui_meta_test_dir_probe")?,
            b"dir probe".to_vec()
        );

        let catalog = smol::block_on(target.catalog_symbols())?;
        assert_eq!(
            catalog.meta_record("waterui_meta_test_dir_probe")?,
            b"dir probe".to_vec()
        );
        assert!(smol::block_on(target.waterui_internal_symbols())?.is_empty());
        Ok(())
    }

    /// A `compiler-artifact` for another crate's manifest is never the app
    /// library: nothing is opened for it and the selection finds none.
    #[test]
    fn nonmatching_manifest_is_not_captured() -> eyre::Result<()> {
        let temp = tempfile::tempdir()?;
        let manifest = write_manifest(&temp.path().join("app"));
        let other_manifest = write_manifest(&temp.path().join("other"));
        let lib = temp.path().join("libother-cc33dd44.rlib");
        std::fs::write(&lib, b"placeholder")?;

        let stream = format!(
            "{}\n",
            library_artifact_json(&other_manifest, &lib, "other", false)
        );
        let mut captured = CapturedLibraries::new(Some(manifest));
        let stdout = drain_stdout(stream.as_bytes(), &mut captured)?;
        assert_eq!(stdout, stream.as_bytes());
        assert!(captured.files.is_empty());

        let reported = crate::build::compiler_artifacts(&stdout).expect("the stream parses");
        let libraries = smol::block_on(select_library_symbols(reported, captured))?;
        assert!(libraries.app.is_none());
        Ok(())
    }

    /// One report's filenames all contend: only the best readability rank is
    /// opened — never the giant staticlib sitting beside the rlib.
    #[test]
    fn capture_opens_only_the_best_rank_per_report() -> eyre::Result<()> {
        let temp = tempfile::tempdir()?;
        let manifest = write_manifest(temp.path());
        let rlib = temp.path().join("libmeta_static-aaaa1111.rlib");
        let staticlib = temp.path().join("libmeta_static.a");
        std::fs::write(&rlib, b"placeholder")?;
        std::fs::write(&staticlib, b"placeholder")?;

        let mut artifact: serde_json::Value = serde_json::from_str(&library_artifact_json(
            &manifest,
            &rlib,
            "meta-static",
            false,
        ))?;
        artifact["filenames"] = serde_json::json!([rlib, staticlib]);
        let stream = format!("{}\n", serde_json::to_string(&artifact)?);
        let mut captured = CapturedLibraries::new(Some(manifest));
        let _ = drain_stdout(stream.as_bytes(), &mut captured)?;
        assert!(captured.files.contains_key(&rlib));
        assert!(!captured.files.contains_key(&staticlib));
        Ok(())
    }

    /// A selected library whose reported file could not be opened while the
    /// stream ran surfaces that error — naming the path — at its accessor.
    #[test]
    fn unreadable_selected_library_reports_its_path() -> eyre::Result<()> {
        let temp = tempfile::tempdir()?;
        let manifest = write_manifest(temp.path());
        let dep_manifest = write_manifest(&temp.path().join("waterui-ts"));
        let missing = PathBuf::from("/nonexistent/libwaterui_ts-eeee5555.rlib");
        let stream = format!(
            "{}\n",
            library_artifact_json(&dep_manifest, &missing, "waterui-ts", false)
        );
        let mut captured = CapturedLibraries::new(Some(manifest));
        let stdout = drain_stdout(stream.as_bytes(), &mut captured)?;

        let reported = crate::build::compiler_artifacts(&stdout).expect("the stream parses");
        let libraries = smol::block_on(select_library_symbols(reported, captured))?;
        let target = target_with_libraries(libraries);
        let error = smol::block_on(target.waterui_ts_symbols())
            .expect_err("a vanished selected library errors");
        assert!(
            format!("{error:#}").contains(&missing.display().to_string()),
            "the error names the reported path: {error:#}"
        );
        Ok(())
    }

    /// A named dependency reporting the same path as the app library stays
    /// the same-as-app dedup: no selection is made and its accessor answers
    /// empty.
    #[test]
    fn dependency_matching_app_library_stays_deduplicated() -> eyre::Result<()> {
        let temp = tempfile::tempdir()?;
        let manifest = write_manifest(&temp.path().join("app"));
        let dep_manifest = write_manifest(&temp.path().join("waterui-catalog"));
        let lib = temp.path().join("libwaterui_catalog-aaaa1111.rlib");
        std::fs::write(&lib, b"placeholder")?;

        let stream = format!(
            "{}\n{}\n",
            library_artifact_json(&manifest, &lib, "meta-static", false),
            library_artifact_json(&dep_manifest, &lib, "waterui-catalog", false),
        );
        let mut captured = CapturedLibraries::new(Some(manifest));
        let stdout = drain_stdout(stream.as_bytes(), &mut captured)?;

        let reported = crate::build::compiler_artifacts(&stdout).expect("the stream parses");
        let libraries = smol::block_on(select_library_symbols(reported, captured))?;
        assert!(libraries.app.is_some());
        assert!(libraries.catalog.is_none());
        let target = target_with_libraries(libraries);
        assert!(smol::block_on(target.catalog_symbols())?.is_empty());
        Ok(())
    }

    /// Lines that are not `compiler-artifact` — and a malformed artifact
    /// line — never open files and never interrupt the drain; the post-exit
    /// scan of the same bytes still reports the malformed one.
    #[test]
    fn observer_skips_other_and_malformed_lines() -> eyre::Result<()> {
        let stream = "{\"reason\":\"build-finished\",\"success\":true}\n\
            plain text that is not a message\n\
            {\"reason\":\"compiler-artifact\",\"manifest_path\":\n"
            .to_string();
        let mut captured = CapturedLibraries::new(None);
        let stdout = drain_stdout(stream.as_bytes(), &mut captured)?;
        assert_eq!(stdout, stream.as_bytes());
        assert!(captured.files.is_empty());
        assert!(crate::build::compiler_artifacts(&stdout).is_err());
        Ok(())
    }
}
