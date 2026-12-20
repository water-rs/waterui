//! Git-owned channel facts, read from one fetched object database.

use std::path::Path;

use eyre::{Result, WrapErr as _, bail, eyre};

use crate::toolchain::{Host, git};

#[derive(Debug)]
pub(in crate::project_model) struct FrameworkTree {
    directory: tempfile::TempDir,
    repository: String,
    pub(in crate::project_model) revision: String,
}

impl FrameworkTree {
    pub(in crate::project_model) async fn fetch(
        host: &Host,
        repository: &str,
        revision: &str,
    ) -> Result<Self> {
        super::validate_rev(revision)?;
        let directory = tempfile::Builder::new()
            .prefix("waterui-framework-")
            .tempdir_in(host.temp_dir())?;
        let repo = host.clone().with_cwd(directory.path());
        git::run(&repo, ["init", "-q"]).await?;
        git::run(&repo, ["remote", "add", "origin", repository]).await?;
        if revision.len() == 40 {
            git::run(&repo, ["fetch", "-q", "--depth=1", "origin", revision])
                .await
                .wrap_err_with(|| {
                    format!("could not fetch revision {revision} from {repository}")
                })?;
        } else {
            // Upload-pack accepts full object IDs, not abbreviations. The
            // complete trunk history is needed to resolve an abbreviated pin.
            git::run(
                &repo,
                [
                    "fetch",
                    "-q",
                    "--no-tags",
                    "origin",
                    "refs/heads/main:refs/remotes/origin/main",
                ],
            )
            .await?;
        }
        let revision = git::run(
            &repo,
            ["rev-parse", "--verify", &format!("{revision}^{{commit}}")],
        )
        .await
        .wrap_err_with(|| {
            format!("--rev {revision} does not name a unique commit in {repository}")
        })?
        .trim()
        .to_owned();
        super::validate_revision(&revision)?;
        Ok(Self {
            directory,
            repository: repository.to_owned(),
            revision,
        })
    }

    pub(super) async fn ensure_dev_ancestor(&self, host: &Host) -> Result<()> {
        let repo = host.clone().with_cwd(self.directory.path());
        let shallow = git::run(&repo, ["rev-parse", "--is-shallow-repository"]).await?;
        let shallow = match shallow.trim() {
            "true" => true,
            "false" => false,
            value => bail!("git returned an invalid shallow-repository state: {value}"),
        };
        if !shallow {
            git::run(
                &repo,
                [
                    "fetch",
                    "-q",
                    "--no-tags",
                    "origin",
                    "refs/heads/main:refs/remotes/origin/main",
                ],
            )
            .await?;
            let head = git::run(
                &repo,
                ["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"],
            )
            .await?;
            let head = head.trim();
            super::validate_revision(head)?;
            if self.is_ancestor(&repo, head).await? {
                return Ok(());
            }
            bail!(
                "--rev {} is not an ancestor of the framework's main head {head}",
                self.revision
            )
        }

        // Fast path: when `--rev` is already the current `refs/heads/main` tip,
        // `ls-remote` settles ancestry without fetching history or mutating
        // `.git/shallow`.
        if let Some(tip) = self.remote_main_head(&repo).await?
            && tip == self.revision
        {
            return Ok(());
        }

        // A second `--depth=1` fetch followed by `git fetch --unshallow` on a
        // repository with multiple shallow boundaries fails in Git with
        // `fatal: shallow file has changed since we read it`. Fetch only the
        // non-shallow commit graph of `refs/heads/main` into a fresh scratch
        // repository so ancestry is decided against complete history without
        // touching `.git/shallow`.
        let ancestry_dir = tempfile::Builder::new()
            .prefix("waterui-ancestry-")
            .tempdir_in(host.temp_dir())?;
        let ancestry_repo = host.clone().with_cwd(ancestry_dir.path());
        git::run(&ancestry_repo, ["init", "-q"]).await?;
        git::run(
            &ancestry_repo,
            ["remote", "add", "origin", &self.repository],
        )
        .await?;
        git::run(
            &ancestry_repo,
            [
                "fetch",
                "-q",
                "--no-tags",
                "--filter=tree:0",
                "origin",
                "refs/heads/main:refs/remotes/origin/main",
            ],
        )
        .await?;
        let head = git::run(
            &ancestry_repo,
            ["rev-parse", "--verify", "refs/remotes/origin/main^{commit}"],
        )
        .await?;
        let head = head.trim();
        super::validate_revision(head)?;
        if self.has_commit(&ancestry_repo).await? && self.is_ancestor(&ancestry_repo, head).await? {
            return Ok(());
        }
        bail!(
            "--rev {} is not an ancestor of the framework's main head {head}",
            self.revision
        )
    }

    async fn remote_main_head(&self, host: &Host) -> Result<Option<String>> {
        let output = git::run(host, ["ls-remote", "origin", "refs/heads/main"]).await?;
        let Some((head, _)) = output
            .lines()
            .find_map(|line| line.split_once('\t'))
            .filter(|(_, reference)| *reference == "refs/heads/main")
        else {
            return Ok(None);
        };
        let head = head.trim();
        super::validate_revision(head)?;
        Ok(Some(head.to_owned()))
    }

    async fn has_commit(&self, host: &Host) -> Result<bool> {
        let output = git::output(
            host,
            [
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{}^{{commit}}", self.revision),
            ],
        )
        .await?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) if output.stderr.is_empty() => Ok(false),
            _ => bail!(
                "git ancestry check failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    }

    async fn is_ancestor(&self, host: &Host, head: &str) -> Result<bool> {
        let output =
            git::output(host, ["merge-base", "--is-ancestor", &self.revision, head]).await?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!(
                "git ancestry check failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    }

    pub(super) async fn file(&self, host: &Host, path: &str) -> Result<Vec<u8>> {
        let output = git::output(
            &host.clone().with_cwd(self.directory.path()),
            ["show", &format!("{}:{path}", self.revision)],
        )
        .await?;
        if !output.status.success() {
            bail!(
                "could not read {path} at {}: {}",
                self.revision,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(output.stdout)
    }

    async fn entry(&self, host: &Host, path: &str) -> Result<Option<(String, String)>> {
        let output = git::run(
            &host.clone().with_cwd(self.directory.path()),
            [
                "--literal-pathspecs",
                "ls-tree",
                "-z",
                &self.revision,
                "--",
                path,
            ],
        )
        .await?;
        let entry = output.strip_suffix('\0').unwrap_or(&output);
        if entry.contains('\0') {
            bail!("git returned multiple tree entries for {path}");
        }
        let header = entry.split_once('\t').map_or(entry, |(header, _)| header);
        let fields: Vec<_> = header.split_whitespace().collect();
        match fields.as_slice() {
            [] => Ok(None),
            [_, kind, object] => {
                super::validate_revision(object)?;
                Ok(Some(((*kind).to_owned(), (*object).to_owned())))
            }
            _ => Err(eyre!("invalid git tree entry for {path}: {output}")),
        }
    }

    pub(super) async fn optional_file(&self, host: &Host, path: &str) -> Result<Option<Vec<u8>>> {
        match self.entry(host, path).await? {
            None => Ok(None),
            Some((kind, _)) if kind == "blob" => self.file(host, path).await.map(Some),
            Some((kind, _)) => bail!("expected a file at {path}, found a git {kind}"),
        }
    }

    pub(super) async fn submodule_pin(&self, host: &Host, path: &str) -> Result<Option<String>> {
        Ok(self
            .entry(host, path)
            .await?
            .and_then(|(kind, object)| (kind == "commit").then_some(object)))
    }

    /// Materializes `repo_rel` at `self.revision` into `dest_work_tree`
    /// without mutating this object-store repository's working tree or index.
    ///
    /// Returns `Ok(false)` when `repo_rel` does not exist at `self.revision`.
    ///
    /// # Errors
    /// Returns an error if `repo_rel` is not a git tree entry or `git checkout` fails.
    pub(in crate::project_model) async fn extract_dir(
        &self,
        host: &Host,
        repo_rel: &str,
        dest_work_tree: &Path,
    ) -> Result<bool> {
        match self.entry(host, repo_rel).await? {
            None => return Ok(false),
            Some((kind, _)) if kind == "tree" => {}
            Some((kind, _)) => {
                bail!(
                    "expected a directory at {repo_rel} at {}, found a git {kind}",
                    self.revision
                );
            }
        }
        smol::fs::create_dir_all(dest_work_tree).await?;
        let index_dir = tempfile::Builder::new()
            .prefix("waterui-skill-index-")
            .tempdir_in(host.temp_dir())?;
        let index_file = index_dir.path().join("index");
        let work_tree = dest_work_tree.to_string_lossy().into_owned();
        let repo_host = host
            .clone()
            .with_cwd(self.directory.path())
            .with_env("GIT_INDEX_FILE", &index_file);
        git::run(
            &repo_host,
            [
                "-c",
                "core.autocrlf=false",
                "--work-tree",
                work_tree.as_str(),
                "checkout",
                self.revision.as_str(),
                "--",
                repo_rel,
            ],
        )
        .await
        .wrap_err_with(|| {
            format!(
                "failed to check out {repo_rel} at {} from {}",
                self.revision, self.repository
            )
        })?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_origin_repo(host: &Host) -> (tempfile::TempDir, String, String, String) {
        let dir = tempfile::Builder::new()
            .prefix("waterui-git-origin-")
            .tempdir_in(host.temp_dir())
            .expect("create temporary origin repo");
        let repo = host
            .clone()
            .with_cwd(dir.path())
            .with_env("GIT_AUTHOR_NAME", "Test")
            .with_env("GIT_AUTHOR_EMAIL", "test@example.com")
            .with_env("GIT_COMMITTER_NAME", "Test")
            .with_env("GIT_COMMITTER_EMAIL", "test@example.com");
        smol::block_on(async {
            git::run(&repo, ["init", "-q"]).await?;
            git::run(&repo, ["config", "uploadpack.allowAnySHA1InWant", "true"]).await?;
            git::run(&repo, ["config", "uploadpack.allowFilter", "true"]).await?;

            let mut parent: Option<String> = None;
            let mut commits = Vec::new();
            for index in 1..=4 {
                smol::fs::write(dir.path().join("marker.txt"), format!("{index}\n")).await?;
                git::run(&repo, ["add", "marker.txt"]).await?;
                let tree = git::run(&repo, ["write-tree"]).await?.trim().to_owned();
                let mut args = vec!["commit-tree", tree.as_str(), "-m", "fixture commit"];
                if let Some(ref parent_sha) = parent {
                    args.extend(["-p", parent_sha.as_str()]);
                }
                let sha = git::run(&repo, args).await?.trim().to_owned();
                parent = Some(sha.clone());
                commits.push(sha);
            }
            let tip = commits.last().expect("four commits created").clone();
            let historical = commits[0].clone();
            git::run(&repo, ["update-ref", "refs/heads/main", &tip]).await?;

            smol::fs::write(dir.path().join("marker.txt"), "side\n").await?;
            git::run(&repo, ["add", "marker.txt"]).await?;
            let side_tree = git::run(&repo, ["write-tree"]).await?.trim().to_owned();
            let unrelated = git::run(&repo, ["commit-tree", &side_tree, "-m", "side commit"])
                .await?
                .trim()
                .to_owned();
            git::run(&repo, ["update-ref", "refs/heads/side", &unrelated]).await?;

            Ok::<_, eyre::Report>((dir, historical, tip, unrelated))
        })
        .expect("initialize local git origin")
    }

    #[test]
    fn real_git_verifies_historical_tip_and_unrelated_revisions() {
        let host = Host::current();
        let (origin, historical, tip, unrelated) = init_origin_repo(&host);
        let url = url::Url::from_directory_path(origin.path())
            .expect("origin path converts to file URL")
            .to_string();

        smol::block_on(async {
            let historical_tree = FrameworkTree::fetch(&host, &url, &historical).await?;
            historical_tree.ensure_dev_ancestor(&host).await?;
            assert_eq!(historical_tree.file(&host, "marker.txt").await?, b"1\n");

            let tip_tree = FrameworkTree::fetch(&host, &url, &tip).await?;
            tip_tree.ensure_dev_ancestor(&host).await?;
            assert_eq!(tip_tree.file(&host, "marker.txt").await?, b"4\n");

            let short_tree = FrameworkTree::fetch(&host, &url, &historical[..10]).await?;
            short_tree.ensure_dev_ancestor(&host).await?;
            assert_eq!(short_tree.revision, historical);

            let unrelated_tree = FrameworkTree::fetch(&host, &url, &unrelated).await?;
            let error = unrelated_tree
                .ensure_dev_ancestor(&host)
                .await
                .expect_err("unrelated commit must be rejected as non-ancestor");
            assert!(
                error.to_string().contains("is not an ancestor"),
                "unexpected error: {error:#}"
            );
            Ok::<_, eyre::Report>(())
        })
        .expect("real git ancestry verification should succeed");
    }

    #[test]
    fn extract_dir_checks_out_subtree_at_pinned_revision() {
        let host = Host::current()
            .with_env("GIT_CONFIG_COUNT", "1")
            .with_env("GIT_CONFIG_KEY_0", "core.autocrlf")
            .with_env("GIT_CONFIG_VALUE_0", "true");
        let (origin, _historical, tip, _unrelated) = init_origin_repo(&host);
        let repo = host
            .clone()
            .with_cwd(origin.path())
            .with_env("GIT_AUTHOR_NAME", "Test")
            .with_env("GIT_AUTHOR_EMAIL", "test@example.com")
            .with_env("GIT_COMMITTER_NAME", "Test")
            .with_env("GIT_COMMITTER_EMAIL", "test@example.com");
        let rev = smol::block_on(async {
            smol::fs::create_dir_all(origin.path().join(".claude/skills/waterui/references"))
                .await?;
            smol::fs::write(
                origin.path().join(".claude/skills/waterui/SKILL.md"),
                "v1\n",
            )
            .await?;
            smol::fs::write(
                origin
                    .path()
                    .join(".claude/skills/waterui/references/project.md"),
                "ref\n",
            )
            .await?;
            git::run(&repo, ["add", ".claude/skills/waterui"]).await?;
            let tree = git::run(&repo, ["write-tree"]).await?.trim().to_owned();
            let sha = git::run(&repo, ["commit-tree", &tree, "-p", &tip, "-m", "add skill"])
                .await?
                .trim()
                .to_owned();
            git::run(&repo, ["update-ref", "refs/heads/main", &sha]).await?;
            Ok::<_, eyre::Report>(sha)
        })
        .expect("commit skill directory");

        let url = url::Url::from_directory_path(origin.path())
            .expect("origin path converts to file URL")
            .to_string();
        smol::block_on(async {
            let fetched = FrameworkTree::fetch(&host, &url, &rev).await?;
            let missing_stage = tempfile::tempdir_in(host.temp_dir())?;
            assert!(
                !fetched
                    .extract_dir(&host, ".claude/skills/missing", missing_stage.path())
                    .await?
            );

            let stage = tempfile::tempdir_in(host.temp_dir())?;
            assert!(
                fetched
                    .extract_dir(&host, ".claude/skills/waterui", stage.path())
                    .await?
            );
            assert_eq!(
                smol::fs::read_to_string(stage.path().join(".claude/skills/waterui/SKILL.md"))
                    .await?,
                "v1\n"
            );
            assert_eq!(
                smol::fs::read_to_string(
                    stage
                        .path()
                        .join(".claude/skills/waterui/references/project.md")
                )
                .await?,
                "ref\n"
            );
            Ok::<_, eyre::Report>(())
        })
        .expect("extract_dir should materialize subtree");
    }
}
