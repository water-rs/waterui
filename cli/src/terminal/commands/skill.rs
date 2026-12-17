//! `water skill` command implementation.

use std::path::PathBuf;

use clap::Args as ClapArgs;
use eyre::Result;
use waterui_cli::skill::{SkillInstallOutcome, install_or_refresh_skill_at};
use waterui_cli::toolchain::Host;

use crate::shell::Shell;
use crate::{note, success};

/// Arguments for the `skill` command.
#[derive(ClapArgs, Debug)]
pub struct Args {
    /// Project directory whose `WaterUI` agent skill is installed or refreshed
    /// (defaults to the current directory).
    #[arg(long, default_value = ".")]
    path: PathBuf,

    /// Use only cached framework skills without accessing the network
    /// (honours `CARGO_NET_OFFLINE`).
    #[arg(long)]
    offline: bool,
}

impl Args {
    /// The project directory this command works on.
    pub(crate) fn project_dir(&self) -> &std::path::Path {
        &self.path
    }
}

/// Run the `skill` command.
pub async fn run(shell: &Shell, args: Args) -> Result<()> {
    let project_path = crate::project_path::canonicalize(&args.path)?;
    let host = Host::current().with_offline(args.offline);

    let spinner = shell.spinner("Installing WaterUI agent skill...");
    let outcome = install_or_refresh_skill_at(&host, &project_path).await;
    if let Some(pb) = spinner {
        pb.finish_and_clear();
    }
    let outcome = outcome?;

    if shell.is_json() {
        shell.json_raw(&serde_json::to_string(&outcome)?)?;
        return Ok(());
    }

    match outcome {
        SkillInstallOutcome::Installed { path, source } => {
            success!(
                shell,
                "Installed WaterUI agent skill at {} (from {source})",
                path.display()
            );
        }
        SkillInstallOutcome::Refreshed { path, source } => {
            success!(
                shell,
                "Refreshed WaterUI agent skill at {} (from {source})",
                path.display()
            );
        }
        SkillInstallOutcome::PreservedExisting { path } => {
            note!(
                shell,
                "Preserved existing WaterUI agent skill at {}",
                path.display()
            );
        }
        other => {
            success!(
                shell,
                "Updated WaterUI agent skill at {}",
                other.path().display()
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser as _;

    use super::Args;

    #[derive(clap::Parser)]
    struct TestCli {
        #[command(flatten)]
        args: Args,
    }

    fn parse(argv: &[&str]) -> Args {
        let mut full = vec!["water-skill"];
        full.extend_from_slice(argv);
        TestCli::try_parse_from(full)
            .expect("skill args parse")
            .args
    }

    #[test]
    fn defaults_to_current_directory_and_online() {
        let args = parse(&[]);
        assert_eq!(args.path, PathBuf::from("."));
        assert!(!args.offline);
    }

    #[test]
    fn accepts_path_and_offline_flags() {
        let args = parse(&["--path", "/tmp/demo", "--offline"]);
        assert_eq!(args.path, PathBuf::from("/tmp/demo"));
        assert!(args.offline);
    }
}
