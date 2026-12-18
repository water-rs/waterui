"""Integration tests for the scope machinery that runs against the real
repository:

the rules file's behaviour through the shared affected-crates binary
(`AFFECTED_CRATES`), and the `nextest-fixtures` check of the `test-fonts`
setup-script rule against the package graph — each skipped when its
binary is absent. The tests synthesize commits on top of HEAD via git
plumbing objects — the worktree is never touched — so each case is a
single-path diff.
"""

import json
import os
from pathlib import Path
import subprocess
import tempfile

import pytest

REPO = Path(__file__).resolve().parents[2]
TOOL = Path(os.environ["AFFECTED_CRATES"]) if "AFFECTED_CRATES" in os.environ else None
FIXTURES_TOOL = (
    REPO / ".github/tools/nextest-fixtures/target/release/nextest-fixtures"
)
RULES = REPO / ".github/affected-rules.toml"


def _commit_with(edits):
    """Commit `edits` on top of HEAD and return the sha, without touching
    the worktree: a temp index, read-tree, update-index, write-tree,
    commit-tree. The commit carries its own identity, since a CI runner has
    none configured."""
    env = dict(os.environ)
    for role in ("AUTHOR", "COMMITTER"):
        env[f"GIT_{role}_NAME"] = "affected test"
        env[f"GIT_{role}_EMAIL"] = "affected-test@invalid"
    with tempfile.NamedTemporaryFile(prefix="affected-idx-", delete=False) as handle:
        env["GIT_INDEX_FILE"] = handle.name
    subprocess.check_call(["git", "read-tree", "HEAD"], env=env, cwd=REPO)
    for path, content in edits.items():
        blob = (
            subprocess.check_output(
                ["git", "hash-object", "-w", "--stdin"],
                input=content.encode(),
                cwd=REPO,
            )
            .strip()
            .decode()
        )
        subprocess.check_call(
            ["git", "update-index", "--add", "--cacheinfo", f"100644,{blob},{path}"],
            env=env,
            cwd=REPO,
        )
    tree = (
        subprocess.check_output(["git", "write-tree"], env=env, cwd=REPO)
        .strip()
        .decode()
    )
    sha = (
        subprocess.check_output(
            ["git", "commit-tree", tree, "-p", "HEAD", "-m", "affected test"],
            env=env,
            cwd=REPO,
        )
        .strip()
        .decode()
    )
    os.unlink(env["GIT_INDEX_FILE"])
    return sha


def _report(edits):
    """The tool's report for a commit carrying `edits` on top of HEAD: the
    tool diffs the checkout it runs in against its base, so the commit is
    checked out as a detached worktree."""
    head = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=REPO)
    sha = _commit_with(edits)
    with tempfile.TemporaryDirectory(prefix="affected-report-") as tmp:
        root = Path(tmp) / "tree"
        subprocess.check_call(
            ["git", "worktree", "add", "--detach", "--quiet", str(root), sha],
            cwd=REPO,
        )
        try:
            return json.loads(
                subprocess.check_output(
                    [
                        str(TOOL),
                        "--locked",
                        "--root",
                        str(root),
                        "--rules",
                        str(RULES),
                        "--base",
                        head.strip().decode(),
                    ],
                    text=True,
                )
            )
        finally:
            subprocess.check_call(
                ["git", "worktree", "remove", "--force", str(root)], cwd=REPO
            )


pytestmark_tool = pytest.mark.skipif(
    TOOL is None or not TOOL.exists(), reason="the affected-crates binary is not set"
)
pytestmark_fixtures = pytest.mark.skipif(
    not FIXTURES_TOOL.exists(), reason="the nextest-fixtures checker is not built"
)


@pytestmark_tool
def test_clippy_toml_selects_the_workspace():
    report = _report({"Clippy.toml": "[lints]\n"})
    assert report["workspace"] is True


@pytestmark_tool
def test_lowercase_lint_config_selects_the_workspace():
    # The determinator's shipped defaults mark `clippy.toml`/`rustfmt.toml`
    # as changing nothing — rules.toml overrides them to the workspace.
    report = _report({"clippy.toml": "[lints]\n"})
    assert report["workspace"] is True


@pytestmark_tool
def test_an_unknown_top_level_file_selects_the_workspace():
    # It ancestor-matches only the root `waterui` package, whose directory
    # is the repository root — a non-source top-level file is reported as
    # unmatched instead of silently narrowing to waterui plus revdeps.
    report = _report({"some-random-config.yaml": "k: v\n"})
    assert report["workspace"] is True


@pytestmark_tool
def test_layout_twins_results_select_the_workspace():
    report = _report(
        {"tests/layout-twins/results/waterui/x-s1/probe.json": "{}\n"}
    )
    assert report["workspace"] is True


@pytestmark_tool
def test_in_package_markdown_selects_its_package():
    report = _report(
        {"components/devtools/mcp/protocol/src/instructions.md": "# hi\n"}
    )
    assert report["workspace"] is False
    assert report["affected"] == ["waterui-mcp-protocol"]


@pytestmark_tool
def test_top_level_markdown_selects_nothing():
    report = _report({"README.md": "# hi\n"})
    assert report["workspace"] is False
    assert report["affected"] == []


@pytestmark_tool
def test_root_package_sources_select_waterui():
    report = _report({"facade.rs": "// comment\n"})
    assert report["workspace"] is False
    assert "waterui" in report["affected"]


def _fixture_check(edits):
    """Run `nextest-fixtures` on a detached worktree of HEAD with
    `edits` applied; returns the completed process."""
    sha = _commit_with(edits)
    with tempfile.TemporaryDirectory(prefix="affected-fixtures-") as tmp:
        root = Path(tmp) / "tree"
        subprocess.check_call(
            ["git", "worktree", "add", "--detach", "--quiet", str(root), sha],
            cwd=REPO,
        )
        try:
            # The edits only add or drop an edge between workspace
            # members, which re-resolves the lockfile without the network.
            return subprocess.run(
                [str(FIXTURES_TOOL), "--root", str(root)],
                capture_output=True,
                text=True,
                cwd=REPO,
                env={**os.environ, "CARGO_NET_OFFLINE": "true"},
            )
        finally:
            subprocess.check_call(
                ["git", "worktree", "remove", "--force", str(root)], cwd=REPO
            )


@pytestmark_fixtures
def test_test_fonts_rule_matches_the_graph():
    result = _fixture_check({})
    assert result.returncode == 0, result.stderr


@pytestmark_fixtures
def test_dropping_a_testing_edge_flags_the_rule():
    manifest = "components/foundation/controls/Cargo.toml"
    text = (REPO / manifest).read_text()
    edge = 'waterui-testing = { path = "../../../testing" }\n'
    assert edge in text
    result = _fixture_check({manifest: text.replace(edge, "")})
    assert result.returncode == 1
    assert (
        'extra (their tests link no consumer crate): ["waterui-controls"]'
        in result.stderr
    )


@pytestmark_fixtures
def test_gaining_a_testing_edge_flags_the_rule():
    manifest = "utils/meta/Cargo.toml"
    text = (REPO / manifest).read_text()
    assert "[dev-dependencies]" not in text
    edge = '\n[dev-dependencies]\nwaterui-testing = { path = "../../testing" }\n'
    result = _fixture_check({manifest: text + edge})
    assert result.returncode == 1
    assert (
        'missing (their tests link a consumer crate): ["waterui-meta"]'
        in result.stderr
    )
