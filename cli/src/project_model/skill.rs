//! Project-local `WaterUI` agent skill (`.claude/skills/waterui/`) management.
//!
//! Sources `.claude/skills/waterui/` exclusively from the framework revision
//! or local `waterui_path` checkout that the project resolves against — never
//! from an embedded copy inside the `water` binary.

use std::{
    fmt,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use eyre::{Result, WrapErr as _, bail};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use smol::fs;
use walkdir::WalkDir;

use super::{
    framework::{ResolvedFramework, git_tree::FrameworkTree},
    project::Project,
    water_dir,
};
use crate::mcp::ensure_mcp_json;
use crate::toolchain::Host;

/// Relative path where agent skills live inside a `WaterUI` project or checkout.
pub const SKILL_RELATIVE_DIR: &str = ".claude/skills/waterui";

const SKILL_DOC_FILE: &str = "SKILL.md";
const SKILL_SNIPPETS_DIR: &str = "skill_snippets";
const CACHE_PARENT_DIR: &str = "framework_skills";
const CACHE_SKILL_SUBDIR: &str = "skill";
const REVISION_STAMP_FILE: &str = ".revision";

pub(super) enum SkillTarget {
    Project(PathBuf),
    Workspace(PathBuf),
}

/// Framework source used to populate `.claude/skills/waterui/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SkillSourceSummary {
    /// Copied directly from a local `waterui_path` framework checkout.
    LocalCheckout {
        /// Local checkout root directory.
        root: PathBuf,
    },
    /// Extracted from the resolved framework Git revision.
    GitRevision {
        /// Framework Git repository URL.
        repository: String,
        /// Exact pinned Git commit hash.
        revision: String,
    },
}

impl fmt::Display for SkillSourceSummary {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalCheckout { root } => write!(formatter, "local checkout {}", root.display()),
            Self::GitRevision {
                repository,
                revision,
            } => {
                let short = revision.get(..8).unwrap_or(revision);
                write!(formatter, "{repository}@{short}")
            }
        }
    }
}

/// Outcome of ensuring or refreshing a project's `WaterUI` agent skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[non_exhaustive]
pub enum SkillInstallOutcome {
    /// Installed `.claude/skills/waterui/` where none existed.
    Installed {
        /// Installed skill directory inside the project.
        path: PathBuf,
        /// Framework source that supplied the skill.
        source: SkillSourceSummary,
    },
    /// Replaced an existing `.claude/skills/waterui/` with the project's current selection.
    Refreshed {
        /// Installed skill directory inside the project.
        path: PathBuf,
        /// Framework source that supplied the skill.
        source: SkillSourceSummary,
    },
    /// Preserved an existing `.claude/skills/waterui/` without overwriting user edits.
    PreservedExisting {
        /// Existing skill directory left untouched.
        path: PathBuf,
    },
}

impl SkillInstallOutcome {
    /// Path of the project's `.claude/skills/waterui/` directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Installed { path, .. }
            | Self::Refreshed { path, .. }
            | Self::PreservedExisting { path } => path,
        }
    }
}

/// Returns the `.claude/skills/waterui` path under `project_root`.
#[must_use]
pub fn project_skill_dir(project_root: &Path) -> PathBuf {
    project_root.join(".claude").join("skills").join("waterui")
}

/// Best-effort cache warm called while [`FrameworkTree`] is already fetched so
/// `water create` and `water channel` do not re-fetch the same revision.
///
/// Logs cache write failures at debug level so channel construction stays
/// resilient when the host has no writable cache directory.
pub(in crate::project_model) async fn warm_cache_from_tree_best_effort(
    host: &Host,
    tree: &FrameworkTree,
    repository: &str,
) {
    if let Err(error) = warm_cache_from_tree(host, tree, repository).await {
        tracing::debug!(
            repository,
            revision = %tree.revision,
            "Skipped warming framework skill cache: {error:#}"
        );
    }
}

/// Populates the skill cache directly from an already-fetched [`FrameworkTree`].
///
/// Returns `Ok(false)` when `tree` predates `.claude/skills/waterui`.
pub(in crate::project_model) async fn warm_cache_from_tree(
    host: &Host,
    tree: &FrameworkTree,
    repository: &str,
) -> Result<bool> {
    let cache_dir = cache_entry_dir(host, repository, &tree.revision)?;
    if cache_hit(&cache_dir, repository, &tree.revision).await {
        return Ok(true);
    }

    let extract_stage = tempfile::Builder::new()
        .prefix("waterui-skill-extract-")
        .tempdir_in(host.temp_dir())?;
    if !tree
        .extract_dir(host, SKILL_RELATIVE_DIR, extract_stage.path())
        .await?
    {
        return Ok(false);
    }

    let extracted_skill = project_skill_dir(extract_stage.path());
    if !extracted_skill.join(SKILL_DOC_FILE).is_file() {
        return Ok(false);
    }

    write_cache_entry(&cache_dir, &extracted_skill, repository, &tree.revision).await?;
    Ok(true)
}

/// Reports whether the skill for `framework`'s Git revision is already present
/// in `~/.water/framework_skills/`.
pub(in crate::project_model) async fn is_cached_for(
    host: &Host,
    framework: &ResolvedFramework,
) -> Result<bool> {
    let Some((repository, revision)) = framework.git_coordinates()? else {
        return Ok(false);
    };
    let Ok(cache_dir) = cache_entry_dir(host, repository, revision) else {
        return Ok(false);
    };
    Ok(cache_hit(&cache_dir, repository, revision).await)
}

/// Installs `.claude/skills/waterui/` for `project_root` from `framework` when
/// absent; never overwrites an existing `.claude/skills/waterui/` directory.
///
/// # Errors
/// Returns an error if the existing destination cannot be inspected, the
/// framework skill cannot be resolved or fetched, or installation fails.
pub async fn ensure_project_skill(
    host: &Host,
    project_root: &Path,
    framework: &ResolvedFramework,
) -> Result<SkillInstallOutcome> {
    let dest = project_skill_dir(project_root);
    match fs::symlink_metadata(&dest).await {
        Ok(_) => return Ok(SkillInstallOutcome::PreservedExisting { path: dest }),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).wrap_err_with(|| {
                format!(
                    "failed to inspect existing skill directory {}",
                    dest.display()
                )
            });
        }
    }

    install_skill_tree(host, project_root, framework, false).await
}

/// Installs or replaces `.claude/skills/waterui/` for `project_root` from
/// `framework`.
///
/// # Errors
/// Returns an error if the framework skill cannot be resolved or fetched, or if
/// replacing the project skill directory fails.
pub async fn refresh_project_skill(
    host: &Host,
    project_root: &Path,
    framework: &ResolvedFramework,
) -> Result<SkillInstallOutcome> {
    install_skill_tree(host, project_root, framework, true).await
}

/// Installs or refreshes `.claude/skills/waterui/` for the `WaterUI` project or
/// Cargo workspace at `path`. For an application, also creates a missing
/// `.mcp.json` after a successful refresh.
///
/// # Errors
/// Returns an error if `path` names no `WaterUI` project or workspace, members
/// disagree on framework selection, no framework is recorded, installing the
/// skill fails, or writing the MCP configuration fails.
pub async fn install_or_refresh_skill_at(
    host: &Host,
    path: impl AsRef<Path>,
) -> Result<SkillInstallOutcome> {
    let (target, framework) = Project::resolve_skill_target(host, path.as_ref()).await?;
    let root = match &target {
        SkillTarget::Project(root) | SkillTarget::Workspace(root) => root,
    };
    let outcome = refresh_project_skill(host, root, &framework).await?;
    if let SkillTarget::Project(project) = target {
        ensure_mcp_json(&project)
            .await
            .wrap_err_with(|| format!("failed to register water mcp in {}", project.display()))?;
    }
    Ok(outcome)
}

async fn install_skill_tree(
    host: &Host,
    project_root: &Path,
    framework: &ResolvedFramework,
    replace_existing: bool,
) -> Result<SkillInstallOutcome> {
    let dest = project_skill_dir(project_root);
    let skills_parent = dest
        .parent()
        .expect("project skill dir always sits under .claude/skills");
    fs::create_dir_all(skills_parent).await.wrap_err_with(|| {
        format!(
            "failed to create skills parent directory {}",
            skills_parent.display()
        )
    })?;

    let staging = tempfile::Builder::new()
        .prefix(".waterui-skill-staging-")
        .tempdir_in(skills_parent)
        .wrap_err_with(|| {
            format!(
                "failed to create skill staging directory in {}",
                skills_parent.display()
            )
        })?;
    let source = populate_skill_staging(host, framework, staging.path()).await?;

    let existing = match fs::symlink_metadata(&dest).await {
        Ok(_) => true,
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error)
                .wrap_err_with(|| format!("failed to inspect skill directory {}", dest.display()));
        }
    };
    if existing && !replace_existing {
        return Ok(SkillInstallOutcome::PreservedExisting { path: dest });
    }

    let staged_path = staging.keep();
    if let Err(error) = swap_staged_dir(&staged_path, &dest, existing, skills_parent).await {
        let _ = fs::remove_dir_all(&staged_path).await;
        return Err(error);
    }

    Ok(if existing {
        SkillInstallOutcome::Refreshed { path: dest, source }
    } else {
        SkillInstallOutcome::Installed { path: dest, source }
    })
}

async fn swap_staged_dir(
    staged_path: &Path,
    dest: &Path,
    existing: bool,
    skills_parent: &Path,
) -> Result<()> {
    if !existing {
        return fs::rename(staged_path, dest)
            .await
            .wrap_err_with(|| format!("failed to install skill at {}", dest.display()));
    }

    let backup_holder = tempfile::Builder::new()
        .prefix(".waterui-skill-backup-")
        .tempdir_in(skills_parent)
        .wrap_err_with(|| {
            format!(
                "failed to reserve backup path in {}",
                skills_parent.display()
            )
        })?;
    let backup_path = backup_holder.keep();
    fs::remove_dir(&backup_path).await.wrap_err_with(|| {
        format!(
            "failed to prepare skill backup slot {}",
            backup_path.display()
        )
    })?;

    fs::rename(dest, &backup_path)
        .await
        .wrap_err_with(|| format!("failed to stage existing skill at {}", dest.display()))?;

    if let Err(error) = fs::rename(staged_path, dest).await {
        let _ = fs::rename(&backup_path, dest).await;
        return Err(error)
            .wrap_err_with(|| format!("failed to move refreshed skill into {}", dest.display()));
    }

    if let Err(error) = fs::remove_dir_all(&backup_path).await {
        tracing::warn!(
            backup = %backup_path.display(),
            "Failed to remove previous skill backup directory: {error}"
        );
    }
    Ok(())
}

async fn populate_skill_staging(
    host: &Host,
    framework: &ResolvedFramework,
    staging_dir: &Path,
) -> Result<SkillSourceSummary> {
    if let Some(root) = framework.local_checkout_root() {
        let source_dir = root.join(".claude").join("skills").join("waterui");
        if !source_dir.is_dir() || !source_dir.join(SKILL_DOC_FILE).is_file() {
            bail!(
                "local WaterUI checkout at {} does not contain {SKILL_RELATIVE_DIR}/{SKILL_DOC_FILE}",
                root.display()
            );
        }
        copy_filtered_skill_dir(&source_dir, staging_dir).await?;
        return Ok(SkillSourceSummary::LocalCheckout {
            root: root.to_path_buf(),
        });
    }

    let Some((repository, revision)) = framework.git_coordinates()? else {
        unreachable!("`None` coordinates name only a local checkout")
    };
    let summary = SkillSourceSummary::GitRevision {
        repository: repository.to_owned(),
        revision: revision.to_owned(),
    };

    if let Ok(cache_dir) = cache_entry_dir(host, repository, revision)
        && cache_hit(&cache_dir, repository, revision).await
    {
        copy_filtered_skill_dir(&cache_dir.join(CACHE_SKILL_SUBDIR), staging_dir).await?;
        return Ok(summary);
    }

    if host.offline() {
        let cache_hint = cache_entry_dir(host, repository, revision).map_or_else(
            |_| String::from("~/.water"),
            |dir| dir.display().to_string(),
        );
        bail!(
            "framework skill for {repository}@{revision} is not cached at {cache_hint}, and \
             `--offline` / CARGO_NET_OFFLINE prevents fetching it"
        );
    }

    let tree = FrameworkTree::fetch(host, repository, revision).await?;
    let extract_stage = tempfile::Builder::new()
        .prefix("waterui-skill-extract-")
        .tempdir_in(host.temp_dir())?;
    if !tree
        .extract_dir(host, SKILL_RELATIVE_DIR, extract_stage.path())
        .await?
    {
        bail!("the framework at {repository}@{revision} does not contain {SKILL_RELATIVE_DIR}");
    }
    let extracted_skill = project_skill_dir(extract_stage.path());
    if !extracted_skill.join(SKILL_DOC_FILE).is_file() {
        bail!(
            "the framework at {repository}@{revision} has {SKILL_RELATIVE_DIR} without {SKILL_DOC_FILE}"
        );
    }

    copy_filtered_skill_dir(&extracted_skill, staging_dir).await?;

    if let Ok(cache_dir) = cache_entry_dir(host, repository, revision)
        && let Err(error) =
            write_cache_entry(&cache_dir, &extracted_skill, repository, revision).await
    {
        tracing::debug!(
            cache_dir = %cache_dir.display(),
            "Skipped persisting framework skill cache: {error:#}"
        );
    }

    Ok(summary)
}

fn cache_entry_dir(host: &Host, repository: &str, revision: &str) -> Result<PathBuf> {
    let home = water_dir::water_home_dir(host)?;
    let mut hasher = Sha256::new();
    hasher.update(repository.as_bytes());
    hasher.update([0]);
    hasher.update(revision.as_bytes());
    let key = hex::encode(hasher.finalize());
    Ok(home.join(CACHE_PARENT_DIR).join(key))
}

fn stamp_contents(repository: &str, revision: &str) -> String {
    format!("{repository}\n{revision}\n")
}

async fn cache_hit(cache_dir: &Path, repository: &str, revision: &str) -> bool {
    let Ok(stamped) = fs::read_to_string(cache_dir.join(REVISION_STAMP_FILE)).await else {
        return false;
    };
    stamped == stamp_contents(repository, revision)
        && cache_dir
            .join(CACHE_SKILL_SUBDIR)
            .join(SKILL_DOC_FILE)
            .is_file()
}

async fn write_cache_entry(
    cache_dir: &Path,
    extracted_skill: &Path,
    repository: &str,
    revision: &str,
) -> Result<()> {
    let parent = cache_dir
        .parent()
        .expect("cache entry dir sits under ~/.water/framework_skills");
    fs::create_dir_all(parent).await?;

    let staged = tempfile::Builder::new()
        .prefix(".cache-staging-")
        .tempdir_in(parent)?;
    let staged_skill = staged.path().join(CACHE_SKILL_SUBDIR);
    fs::create_dir_all(&staged_skill).await?;
    copy_filtered_skill_dir(extracted_skill, &staged_skill).await?;
    fs::write(
        staged.path().join(REVISION_STAMP_FILE),
        stamp_contents(repository, revision),
    )
    .await?;

    if cache_hit(cache_dir, repository, revision).await {
        return Ok(());
    }
    if fs::symlink_metadata(cache_dir).await.is_ok() {
        let _ = fs::remove_dir_all(cache_dir).await;
    }

    let staged_path = staged.keep();
    if let Err(error) = fs::rename(&staged_path, cache_dir).await {
        let _ = fs::remove_dir_all(&staged_path).await;
        if cache_hit(cache_dir, repository, revision).await {
            return Ok(());
        }
        return Err(error).wrap_err_with(|| {
            format!(
                "failed to populate framework skill cache at {}",
                cache_dir.display()
            )
        });
    }
    Ok(())
}

async fn copy_filtered_skill_dir(source: &Path, dest: &Path) -> Result<()> {
    let source = source.to_path_buf();
    let dest = dest.to_path_buf();
    smol::unblock(move || copy_filtered_skill_dir_sync(&source, &dest)).await
}

fn copy_filtered_skill_dir_sync(source: &Path, dest: &Path) -> Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in WalkDir::new(source)
        .min_depth(1)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !(entry.depth() == 1 && entry.file_name() == SKILL_SNIPPETS_DIR))
    {
        let entry = entry?;
        let rel = entry
            .path()
            .strip_prefix(source)
            .expect("walkdir entry is always under source");
        let target = dest.join(rel);
        let file_type = entry.file_type();
        if file_type.is_dir() {
            std::fs::create_dir_all(&target)?;
        } else if file_type.is_file() {
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(entry.path(), &target)?;
        } else if file_type.is_symlink() {
            let meta = std::fs::metadata(entry.path()).wrap_err_with(|| {
                format!("skill entry {} is a broken symlink", entry.path().display())
            })?;
            if meta.is_file() {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(entry.path(), &target)?;
            } else {
                bail!(
                    "unsupported directory symlink inside skill tree: {}",
                    entry.path().display()
                );
            }
        }
    }
    if !dest.join(SKILL_DOC_FILE).is_file() {
        bail!(
            "copied skill tree from {} does not contain {SKILL_DOC_FILE}",
            source.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framework::test_fixtures::{
        git_commit_all, stable_checkout_framework_at, write_local_checkout,
        write_local_checkout_workspace,
    };
    use crate::project::{CreateOptions, Project};
    use crate::project_types::BundleIdentifier;
    use crate::toolchain::git;
    use crate::toolchain::testing::TestMachine;

    fn assert_default_mcp_config(root: &Path) {
        let bytes = std::fs::read(root.join(".mcp.json")).expect("project MCP config");
        let registration: serde_json::Value = serde_json::from_slice(&bytes).expect("MCP JSON");
        assert_eq!(
            registration,
            serde_json::json!({"mcpServers":{"app":{"command":"water","args":["mcp"]}}})
        );
    }

    fn test_host_with_real_git(machine: &TestMachine) -> Host {
        crate::toolchain::testing::real_toolchain_host(machine.home())
    }

    fn commit_skill_revision(origin: &Path, skill_body: &str, ref_body: &str) -> String {
        let skill_dir = origin.join(".claude/skills/waterui");
        std::fs::create_dir_all(skill_dir.join("references")).expect("references dir");
        std::fs::create_dir_all(skill_dir.join("skill_snippets")).expect("snippets dir");
        std::fs::write(skill_dir.join("SKILL.md"), skill_body).expect("SKILL.md");
        std::fs::write(skill_dir.join("references/project.md"), ref_body).expect("project.md");
        std::fs::write(
            skill_dir.join("skill_snippets/Cargo.toml"),
            "[package]\nname = \"s\"\n",
        )
        .expect("snippets Cargo.toml");
        git_commit_all(origin, "update skill").expect("commit skill revision")
    }

    #[test]
    fn create_installs_skill_from_local_checkout_and_never_overwrites_existing() {
        let machine = TestMachine::new();
        let host = test_host_with_real_git(&machine);
        let checkout = machine.root().join("waterui");
        write_local_checkout_workspace(&checkout).expect("write local checkout");

        let project_root = machine.root().join("demo-app");
        let project = smol::block_on(Project::create(
            &host,
            &project_root,
            CreateOptions::new(
                "Demo App".into(),
                BundleIdentifier::try_from("dev.waterui.demo").expect("bundle id"),
                "Test".into(),
            )
            .with_waterui_path(Some(checkout.clone())),
        ))
        .expect("project create should succeed");

        let installed = project_skill_dir(project.root());
        assert_default_mcp_config(project.root());
        assert_eq!(
            std::fs::read_to_string(installed.join("SKILL.md")).expect("SKILL.md"),
            "# Building apps with WaterUI\n"
        );
        assert_eq!(
            std::fs::read_to_string(installed.join("references/project.md")).expect("project.md"),
            "# Project CLI reference\n"
        );
        assert!(
            !installed.join("skill_snippets").exists(),
            "internal compile-gate crate must not be copied into user projects"
        );

        std::fs::write(installed.join("SKILL.md"), "user customized skill\n")
            .expect("customize skill");
        std::fs::write(installed.join("custom-note.md"), "keep me\n").expect("custom note");

        let framework = smol::block_on(ResolvedFramework::for_local_checkout(&host, &checkout))
            .expect("local checkout resolves");
        let outcome = smol::block_on(ensure_project_skill(&host, project.root(), &framework))
            .expect("ensure_project_skill should preserve existing directory");
        assert_eq!(
            outcome,
            SkillInstallOutcome::PreservedExisting {
                path: installed.clone()
            }
        );
        assert_eq!(
            std::fs::read_to_string(installed.join("SKILL.md")).expect("preserved SKILL.md"),
            "user customized skill\n"
        );
        assert_eq!(
            std::fs::read_to_string(installed.join("custom-note.md")).expect("custom note"),
            "keep me\n"
        );
    }

    #[test]
    fn refresh_replaces_skill_across_git_revisions_and_uses_offline_cache() {
        let machine = TestMachine::new();
        let host = test_host_with_real_git(&machine);
        let origin = machine.root().join("origin-waterui");
        write_local_checkout(&origin).expect("write origin checkout");

        let allow_upload = host.clone().with_cwd(&origin);
        smol::block_on(async {
            git::run(
                &allow_upload,
                ["config", "uploadpack.allowAnySHA1InWant", "true"],
            )
            .await?;
            git::run(&allow_upload, ["config", "uploadpack.allowFilter", "true"]).await
        })
        .expect("configure origin git");

        let rev1 = commit_skill_revision(&origin, "# skill v1\n", "# ref v1\n");
        let rev2 = commit_skill_revision(&origin, "# skill v2\n", "# ref v2\n");
        let origin_url = url::Url::from_directory_path(&origin)
            .expect("file url")
            .to_string();

        let project_root = machine.root().join("my-app");
        let checkout = machine.root().join("local-waterui");
        write_local_checkout_workspace(&checkout).expect("write local checkout");
        let project = smol::block_on(Project::create(
            &host,
            &project_root,
            CreateOptions::new(
                "My App".into(),
                BundleIdentifier::try_from("dev.waterui.myapp").expect("bundle id"),
                "Test".into(),
            )
            .with_waterui_path(Some(checkout)),
        ))
        .expect("project create");

        // Switch project manifest to git revision 1 (simulating `water channel`).
        let mut manifest = project.manifest().clone();
        manifest.set_waterui_path(None);
        manifest.set_framework(Some(stable_checkout_framework_at(&origin_url, &rev1)));
        smol::block_on(manifest.save(project.root())).expect("save rev1 manifest");

        let outcome_v1 = smol::block_on(install_or_refresh_skill_at(&host, project.root()))
            .expect("refresh skill to rev1");
        assert!(matches!(outcome_v1, SkillInstallOutcome::Refreshed { .. }));
        let skill_dir = project_skill_dir(project.root());
        assert_eq!(
            std::fs::read_to_string(skill_dir.join("SKILL.md")).expect("v1 skill"),
            "# skill v1\n"
        );
        assert_eq!(
            std::fs::read_to_string(skill_dir.join("references/project.md")).expect("v1 ref"),
            "# ref v1\n"
        );

        // Switch project manifest to git revision 2, then refresh.
        manifest.set_framework(Some(stable_checkout_framework_at(&origin_url, &rev2)));
        smol::block_on(manifest.save(project.root())).expect("save rev2 manifest");
        let custom = br#"{"mcpServers":{"app":{"command":"custom"}}}"#;
        std::fs::write(project.root().join(".mcp.json"), custom).expect("write custom MCP config");
        let outcome_v2 = smol::block_on(install_or_refresh_skill_at(&host, project.root()))
            .expect("refresh skill to rev2");
        assert!(matches!(outcome_v2, SkillInstallOutcome::Refreshed { .. }));
        assert_eq!(
            std::fs::read_to_string(skill_dir.join("SKILL.md")).expect("v2 skill"),
            "# skill v2\n"
        );
        assert!(!skill_dir.join("skill_snippets").exists());
        assert_eq!(
            std::fs::read(project.root().join(".mcp.json")).expect("custom MCP config"),
            custom
        );

        // Switching back to rev1 works offline because rev1 is already cached.
        manifest.set_framework(Some(stable_checkout_framework_at(&origin_url, &rev1)));
        smol::block_on(manifest.save(project.root())).expect("save rev1 manifest");
        let config = project.root().join(".mcp.json");
        std::fs::remove_file(&config).expect("simulate an app without MCP configuration");
        let offline_host = host.with_offline(true);
        let outcome_offline =
            smol::block_on(install_or_refresh_skill_at(&offline_host, project.root()))
                .expect("cached rev1 must refresh offline");
        assert!(matches!(
            outcome_offline,
            SkillInstallOutcome::Refreshed { .. }
        ));
        assert_eq!(
            std::fs::read_to_string(skill_dir.join("SKILL.md")).expect("v1 offline skill"),
            "# skill v1\n"
        );
        assert_default_mcp_config(project.root());

        // An uncached revision fails clearly offline without clobbering existing skill.
        let uncached_rev = "b".repeat(40);
        manifest.set_framework(Some(stable_checkout_framework_at(
            &origin_url,
            &uncached_rev,
        )));
        smol::block_on(manifest.save(project.root())).expect("save uncached manifest");
        let error = smol::block_on(install_or_refresh_skill_at(&offline_host, project.root()))
            .expect_err("uncached revision must fail offline");
        assert!(format!("{error:#}").contains("offline"), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(skill_dir.join("SKILL.md")).expect("skill stays intact"),
            "# skill v1\n"
        );
    }

    #[test]
    fn missing_skill_in_checkout_fails_fast_and_preserves_existing_project_skill() {
        let machine = TestMachine::new();
        let host = test_host_with_real_git(&machine);
        let checkout = machine.root().join("waterui");
        write_local_checkout_workspace(&checkout).expect("write local checkout");

        let project_root = machine.root().join("demo");
        let project = smol::block_on(Project::create(
            &host,
            &project_root,
            CreateOptions::new(
                "Demo".into(),
                BundleIdentifier::try_from("dev.waterui.demo").expect("bundle id"),
                "Test".into(),
            )
            .with_waterui_path(Some(checkout.clone())),
        ))
        .expect("project create");

        std::fs::remove_dir_all(checkout.join(".claude/skills/waterui"))
            .expect("remove checkout skill");
        std::fs::remove_file(project.root().join(".mcp.json")).expect("remove fixture MCP config");
        let error = smol::block_on(install_or_refresh_skill_at(&host, project.root()))
            .expect_err("missing skill in checkout must fail");
        assert!(
            format!("{error:#}").contains(".claude/skills/waterui"),
            "{error:#}"
        );
        assert_eq!(
            std::fs::read_to_string(project_skill_dir(project.root()).join("SKILL.md"))
                .expect("previous skill preserved"),
            "# Building apps with WaterUI\n"
        );
        assert!(!project.root().join(".mcp.json").exists());
    }

    #[test]
    fn install_or_refresh_at_workspace_root_installs_agreed_member_skill() {
        let machine = TestMachine::new();
        let host = test_host_with_real_git(&machine);
        let checkout = machine.root().join("waterui");
        write_local_checkout_workspace(&checkout).expect("write local checkout");

        let ws_root = machine.root().join("workspace");
        let app_root = ws_root.join("app");
        smol::block_on(Project::create(
            &host,
            &app_root,
            CreateOptions::new(
                "App".into(),
                BundleIdentifier::try_from("dev.waterui.wsapp").expect("bundle id"),
                "Test".into(),
            )
            .with_waterui_path(Some(checkout.clone())),
        ))
        .expect("member project create");

        let mut app_cargo: toml_edit::DocumentMut =
            std::fs::read_to_string(app_root.join("Cargo.toml"))
                .expect("app Cargo.toml")
                .parse()
                .expect("parse app Cargo.toml");
        app_cargo.remove("workspace");
        std::fs::write(app_root.join("Cargo.toml"), app_cargo.to_string())
            .expect("strip standalone workspace table from member");
        std::fs::write(
            ws_root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"app\"]\n",
        )
        .expect("workspace Cargo.toml");

        let outcome = smol::block_on(install_or_refresh_skill_at(&host, &ws_root))
            .expect("workspace root skill install");
        assert!(matches!(outcome, SkillInstallOutcome::Installed { .. }));
        assert_eq!(
            std::fs::read_to_string(project_skill_dir(&ws_root).join("SKILL.md"))
                .expect("workspace skill"),
            "# Building apps with WaterUI\n"
        );

        std::fs::write(
            checkout.join(".claude/skills/waterui/SKILL.md"),
            "# Updated workspace skill\n",
        )
        .expect("update checkout skill");
        let refreshed = smol::block_on(install_or_refresh_skill_at(&host, &ws_root))
            .expect("workspace root skill refresh");
        assert!(matches!(refreshed, SkillInstallOutcome::Refreshed { .. }));
        assert_eq!(
            std::fs::read_to_string(project_skill_dir(&ws_root).join("SKILL.md"))
                .expect("refreshed workspace skill"),
            "# Updated workspace skill\n"
        );
        assert!(!ws_root.join(".mcp.json").exists());
    }
}
