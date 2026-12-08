//! Packet tunnel provider packaging end to end: the fixture crate's
//! declaration record decodes through
//! `apple::network_extension::declared_packet_tunnel`, and on macOS each
//! generated entry compiles and links against the fixture's archive into the
//! executable the bundle ships.

use std::path::{Path, PathBuf};
use std::time::Duration;

use cargo_metadata::Message;
use waterui_cli::apple::network_extension::{DeclaredProvider, declared_packet_tunnel};
use waterui_cli::artifact_symbols::ArtifactSymbols;
use waterui_cli::toolchain::Host;

/// The staged fixture's `Cargo.toml`: the fixture's own workspace, with
/// `waterui-meta` from this checkout as its only dependency.
#[derive(serde::Serialize)]
struct FixtureManifest {
    package: FixturePackage,
    workspace: toml::Table,
    lib: FixtureLib,
    dependencies: std::collections::BTreeMap<&'static str, FixtureDependency>,
}

#[derive(serde::Serialize)]
struct FixturePackage {
    name: &'static str,
    version: &'static str,
    edition: &'static str,
}

/// A static library, the shape Apple packaging links the provider from.
#[derive(serde::Serialize)]
struct FixtureLib {
    path: PathBuf,
    #[serde(rename = "crate-type")]
    crate_type: [&'static str; 1],
}

#[derive(serde::Serialize)]
struct FixtureDependency {
    path: PathBuf,
}

/// Builds the fixture under `profile` and returns its static library.
fn build_fixture(profile: &str) -> PathBuf {
    smol::block_on(async {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("the CLI is a workspace member");
        let host = Host::current().with_cwd(workspace);
        let metadata = host
            .output_within(
                env!("CARGO"),
                ["metadata", "--no-deps", "--format-version=1", "--offline"],
                Duration::from_secs(30),
            )
            .await
            .expect("read the workspace target directory");
        assert!(metadata.status.success(), "{metadata:?}");
        let metadata: cargo_metadata::Metadata =
            serde_json::from_slice(&metadata.stdout).expect("Cargo metadata decodes");
        let target_dir = metadata.target_directory.into_std_path_buf();
        let staging = target_dir.join("test-fixtures");
        std::fs::create_dir_all(&staging).unwrap_or_else(|error| {
            panic!(
                "the fixture staging directory {} is creatable: {error}",
                staging.display()
            )
        });
        let staged = tempfile::tempdir_in(&staging).expect("a staged fixture directory");
        let manifest = FixtureManifest {
            package: FixturePackage {
                name: "packet-tunnel-app",
                version: "0.0.0",
                edition: "2024",
            },
            workspace: toml::Table::new(),
            lib: FixtureLib {
                path: Path::new(env!("CARGO_MANIFEST_DIR"))
                    .join("tests/fixtures/packet_tunnel_app/src/lib.rs"),
                crate_type: ["staticlib"],
            },
            dependencies: std::iter::once((
                "waterui-meta",
                FixtureDependency {
                    path: workspace.join("utils/meta"),
                },
            ))
            .collect(),
        };
        std::fs::write(
            staged.path().join("Cargo.toml"),
            toml::to_string(&manifest).expect("the fixture manifest serializes"),
        )
        .expect("write the staged fixture manifest");
        let output = host
            .with_cwd(staged.path())
            .with_env("CARGO_TARGET_DIR", &target_dir)
            .output_within(
                env!("CARGO"),
                [
                    "build",
                    "--lib",
                    "--offline",
                    "--profile",
                    profile,
                    "--message-format=json-render-diagnostics",
                ],
                Duration::from_secs(300),
            )
            .await
            .expect("build the packet tunnel fixture");
        assert!(
            output.status.success(),
            "the packet tunnel fixture must build:\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Message::parse_stream(output.stdout.as_slice())
            .map(|message| message.expect("Cargo emits valid messages"))
            .find_map(|message| match message {
                Message::CompilerArtifact(artifact)
                    if artifact.target.name == "packet_tunnel_app" =>
                {
                    artifact
                        .filenames
                        .into_iter()
                        .find(|path| matches!(path.extension(), Some("a" | "lib")))
                        .map(cargo_metadata::camino::Utf8PathBuf::into_std_path_buf)
                }
                _ => None,
            })
            .expect("Cargo reports the fixture's static library")
    })
}

fn fixture_provider() -> DeclaredProvider {
    DeclaredProvider {
        class: "FixtureTunnelProvider".to_owned(),
        register: "fixture_register_tunnel_provider".to_owned(),
    }
}

#[test]
#[ignore = "builds framework source; runs in the nightly's ignored-test pass"]
fn the_declaration_record_decodes_in_every_profile() {
    for profile in ["dev", "release"] {
        let artifact = build_fixture(profile);
        let symbols = ArtifactSymbols::read(&artifact).expect("the fixture archive reads");
        assert_eq!(
            declared_packet_tunnel(&symbols).expect("the declaration decodes"),
            Some(fixture_provider()),
            "{profile}"
        );
    }
}

/// Each bundle's generated entry compiles and links against the fixture's
/// archive: the registration symbol resolves, and the app extension enters at
/// `NSExtensionMain`.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "builds framework source; runs in the nightly's ignored-test pass"]
fn each_generated_entry_links_against_the_provider_archive() {
    use waterui_cli::apple::network_extension::{ProviderBundle, render_entry};

    let artifact = build_fixture("dev");
    let scratch = tempfile::tempdir().expect("a scratch directory");
    smol::block_on(async {
        let host = Host::current();
        for (bundle, extra) in [
            (
                ProviderBundle::AppExtension,
                &["-fapplication-extension", "-Wl,-e,_NSExtensionMain"][..],
            ),
            (ProviderBundle::SystemExtension, &[][..]),
        ] {
            let source = scratch.path().join(format!("{bundle:?}.m"));
            std::fs::write(
                &source,
                render_entry(bundle, &fixture_provider()).expect("the entry renders"),
            )
            .expect("write the entry");
            let executable = scratch.path().join(format!("{bundle:?}"));
            let mut args = vec![
                "--sdk".into(),
                "macosx".into(),
                "clang".into(),
                "-target".into(),
                "arm64-apple-macos".into(),
                "-fobjc-arc".into(),
                "-framework".into(),
                "Foundation".into(),
                "-framework".into(),
                "NetworkExtension".into(),
                source.into_os_string(),
                artifact.clone().into_os_string(),
                "-o".into(),
                executable.clone().into_os_string(),
            ];
            args.extend(extra.iter().map(std::ffi::OsString::from));
            let output = host
                .output_within("xcrun", &args, Duration::from_secs(120))
                .await
                .expect("run clang");
            assert!(
                output.status.success(),
                "{bundle:?} entry must link:\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(executable.is_file(), "{bundle:?}");
        }
    });
}
