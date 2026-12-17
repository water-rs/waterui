//! `water components` command implementation.

use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use eyre::Result;
use waterui_cli::{
    project::Project,
    toolchain::Host,
    ts::{build_components_catalog_report, read_project_ts_catalog},
};

use crate::shell::Shell;
use crate::{header, line};

/// Arguments for the `components` command.
#[derive(ClapArgs, Debug)]
pub struct Args {
    /// Project or workspace crate directory (defaults to `.`).
    #[arg(long, default_value = ".")]
    path: PathBuf,

    /// Additional Cargo features to enable while building host metadata.
    #[command(flatten)]
    features: super::FeatureArgs,
}

impl Args {
    /// The project directory this command inspects.
    pub(crate) fn project_dir(&self) -> &Path {
        &self.path
    }
}

/// Inspect the compiled host component and modifier catalog.
pub async fn run(shell: &Shell, args: Args) -> Result<()> {
    let project_path = crate::project_path::canonicalize(&args.path)?;
    let host = Host::current();
    let features = args
        .features
        .values()
        .map(ToOwned::to_owned)
        .collect::<Vec<_>>();

    let spinner = shell.spinner("Reading WaterUI component catalog...");
    let result = async {
        let project = Project::open_for_preview_build(&host, &project_path).await?;
        let catalog = read_project_ts_catalog(&project, &features).await?;
        build_components_catalog_report(&catalog)
    }
    .await;
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    let report = result?;

    if shell.is_json() {
        shell.json_raw(&serde_json::to_string(&report)?)?;
        return Ok(());
    }

    header!(shell, "Components ({})", report.components.len());
    for component in &report.components {
        line!(shell, "  {} — {}", component.name, component.summary);
        line!(shell, "    {}", component.signature);
    }

    header!(shell, "Modifiers ({})", report.modifiers.len());
    for modifier in &report.modifiers {
        line!(
            shell,
            "  {}: {} — {}",
            modifier.name,
            modifier.signature,
            modifier.summary
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use clap::Parser as _;

    use super::Args;

    #[derive(clap::Parser)]
    struct TestCli {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn components_args_parse_path_and_features() {
        let parsed = TestCli::try_parse_from([
            "water-components",
            "--path",
            "examples/form",
            "--features",
            "image,webview",
        ])
        .expect("components args parse");
        assert_eq!(parsed.args.project_dir(), Path::new("examples/form"));
        assert_eq!(
            parsed.args.features.values().collect::<Vec<_>>(),
            ["image", "webview"]
        );
    }
}
