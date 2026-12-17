//! `water ota` command implementation (`keygen` and `publish`).

use std::path::{Path, PathBuf};

use clap::{Args as ClapArgs, Subcommand};
use eyre::{Result, WrapErr as _};
use waterui_cli::{
    ota::{
        DEFAULT_SIGNING_KEY_ENV, PublishBundleRequest, keygen, ota_keys_dir, publish_ota_bundle,
    },
    project::{ManagedBackends, Project},
    toolchain::Host,
    ts::{TsRequirementManifest, read_host_ts_metadata},
};

use crate::shell::Shell;
use crate::{line, success};

/// Over-the-air TypeScript view bundle commands.
#[derive(ClapArgs, Debug)]
pub struct Args {
    /// OTA action to perform.
    #[command(subcommand)]
    command: OtaCommand,
}

impl Args {
    /// The project directory targeted by this command.
    pub(crate) fn project_dir(&self) -> &Path {
        match &self.command {
            OtaCommand::Keygen(args) => &args.path,
            OtaCommand::Publish(args) => &args.path,
        }
    }
}

#[derive(Subcommand, Debug)]
enum OtaCommand {
    /// Generate an Ed25519 key pair for signing OTA TypeScript view bundles.
    Keygen(KeygenArgs),

    /// Verify, sign, and write a bundle release to an output directory.
    Publish(PublishArgs),
}

#[derive(ClapArgs, Debug)]
struct KeygenArgs {
    /// Project directory containing `Water.toml` (defaults to `.`).
    #[arg(long, default_value = ".")]
    path: PathBuf,

    /// Optional manifest URL to record under `[ota]` in `Water.toml`.
    #[arg(long)]
    manifest_url: Option<String>,

    /// Replace an existing `[ota].public_key` in `Water.toml`.
    #[arg(long)]
    force: bool,
}

#[derive(ClapArgs, Debug)]
struct PublishArgs {
    /// Project directory containing `Water.toml` (defaults to `.`).
    #[arg(long, default_value = ".")]
    path: PathBuf,

    /// Built TypeScript bundle file to sign and publish.
    #[arg(long, value_name = "FILE")]
    bundle: PathBuf,

    /// Unsigned bundle manifest JSON (defaults to `<bundle_dir>/manifest.json`).
    #[arg(long, value_name = "FILE")]
    manifest: Option<PathBuf>,

    /// Output directory where the signed `manifest.json` and bundle are written.
    #[arg(long, alias = "output", value_name = "DIR")]
    out: PathBuf,

    /// Precomputed binary requirement manifest JSON (`requirement.json`).
    /// When omitted, builds the project's host `.rlib` to extract it.
    #[arg(long, value_name = "FILE")]
    requirement: Option<PathBuf>,

    /// Cargo features forwarded when building host metadata for requirements.
    #[command(flatten)]
    features: super::FeatureArgs,

    /// Environment variable holding the 64-hex Ed25519 signing seed in CI.
    #[arg(long, default_value = DEFAULT_SIGNING_KEY_ENV, value_name = "VAR")]
    signing_key_env: String,
}

/// Dispatch `water ota` subcommands.
pub async fn run(shell: &Shell, args: Args) -> Result<()> {
    match args.command {
        OtaCommand::Keygen(args) => run_keygen(shell, args).await,
        OtaCommand::Publish(args) => run_publish(shell, args).await,
    }
}

async fn run_keygen(shell: &Shell, args: KeygenArgs) -> Result<()> {
    let project_path = crate::project_path::canonicalize(&args.path)?;
    let host = Host::current();
    let outcome = keygen(&host, &project_path, args.manifest_url, args.force).await?;

    if shell.is_json() {
        shell.json_raw(&serde_json::to_string(&outcome)?)?;
        return Ok(());
    }

    success!(
        shell,
        "Generated OTA signing keypair (public key: {})",
        outcome.public_key
    );
    line!(
        shell,
        "Private key saved (owner-only): {}",
        outcome.key_path.display()
    );
    line!(
        shell,
        "Public key written to {}",
        outcome.water_toml_path.display()
    );
    line!(
        shell,
        "For CI, export {DEFAULT_SIGNING_KEY_ENV}=$(cat {})",
        outcome.key_path.display()
    );
    Ok(())
}

async fn run_publish(shell: &Shell, args: PublishArgs) -> Result<()> {
    let project_path = crate::project_path::canonicalize(&args.path)?;
    let host = Host::current();
    let project = Project::open(&host, &project_path, ManagedBackends::NONE).await?;

    let requirement = if let Some(req_path) = args.requirement.as_ref() {
        let text = smol::fs::read_to_string(req_path)
            .await
            .with_context(|| format!("failed to read requirement file {}", req_path.display()))?;
        serde_json::from_str::<TsRequirementManifest>(&text)
            .with_context(|| format!("failed to parse requirement JSON {}", req_path.display()))?
    } else {
        let features = args
            .features
            .values()
            .map(ToOwned::to_owned)
            .collect::<Vec<_>>();
        let metadata = read_host_ts_metadata(&project, &features).await?;
        metadata.requirement_manifest()?
    };

    let bundle_manifest_path = args.manifest.unwrap_or_else(|| {
        args.bundle
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("manifest.json")
    });
    let ota_dir = ota_keys_dir(&host)?;
    let outcome = publish_ota_bundle(
        &host,
        &ota_dir,
        &PublishBundleRequest {
            project: &project,
            requirement: &requirement,
            bundle_path: &args.bundle,
            bundle_manifest_path: &bundle_manifest_path,
            out_dir: &args.out,
            signing_key_env: Some(&args.signing_key_env),
        },
    )
    .await?;

    if shell.is_json() {
        shell.json_raw(&serde_json::to_string(&outcome)?)?;
        return Ok(());
    }

    success!(
        shell,
        "Published signed OTA bundle v{} ({} bytes)",
        outcome.version,
        outcome.size
    );
    line!(shell, "Bundle: {}", outcome.bundle_path.display());
    line!(shell, "Manifest: {}", outcome.manifest_path.display());
    line!(shell, "Runtime: {}", outcome.runtime);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::Parser as _;

    use super::{Args, OtaCommand};

    #[derive(clap::Parser)]
    struct TestCli {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn ota_keygen_and_publish_parse_expected_flags() {
        let keygen = TestCli::try_parse_from([
            "water-ota",
            "keygen",
            "--path",
            "examples/form",
            "--manifest-url",
            "https://cdn.example.com/manifest.json",
            "--force",
        ])
        .expect("keygen parses");
        assert_eq!(keygen.args.project_dir(), Path::new("examples/form"));
        assert!(matches!(keygen.args.command, OtaCommand::Keygen(_)));

        let publish = TestCli::try_parse_from([
            "water-ota",
            "publish",
            "--path",
            "examples/form",
            "--bundle",
            "dist/bundle-1.js",
            "--manifest",
            "dist/bundle-1.manifest.json",
            "--out",
            "release",
            "--signing-key-env",
            "CI_OTA_KEY",
        ])
        .expect("publish parses");
        assert_eq!(publish.args.project_dir(), Path::new("examples/form"));
        assert!(matches!(publish.args.command, OtaCommand::Publish(_)));
    }
}
