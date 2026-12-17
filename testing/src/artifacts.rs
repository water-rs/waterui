use std::path::{Path, PathBuf};

use crate::Snapshot;
use crate::error::VisualDiffError;
use crate::golden::{
    GoldenReport, GoldenThreshold, assert_golden_baseline, compare_golden_baseline,
};

/// Snapshot captured to `WaterUI`'s canonical test artifact layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedSnapshot {
    snapshot: Snapshot,
    path: PathBuf,
}

impl CapturedSnapshot {
    /// Creates a captured snapshot record from pixels and output path.
    #[must_use]
    pub const fn new(snapshot: Snapshot, path: PathBuf) -> Self {
        Self { snapshot, path }
    }

    /// Returns the captured pixels.
    #[must_use]
    pub const fn snapshot(&self) -> &Snapshot {
        &self.snapshot
    }

    /// Returns the path where the snapshot was written.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Splits the captured snapshot into pixels and output path.
    #[must_use]
    pub fn into_parts(self) -> (Snapshot, PathBuf) {
        (self.snapshot, self.path)
    }
}

/// Centralized artifact output helper for `WaterUI` tests.
#[derive(Debug, Clone)]
pub struct TestArtifacts {
    root: PathBuf,
}

impl TestArtifacts {
    /// Creates an artifact store rooted under the given suite name.
    #[must_use]
    pub fn new(suite: impl AsRef<str>) -> Self {
        let root = artifact_root().join(suite.as_ref());
        Self { root }
    }

    /// Returns the root directory used by this suite.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the directory for one logical test case.
    #[must_use]
    pub fn case_dir(&self, case: impl AsRef<str>) -> PathBuf {
        self.root.join(case.as_ref())
    }

    /// Builds the canonical PNG path for a named snapshot stage.
    #[must_use]
    pub fn snapshot_path(&self, case: impl AsRef<str>, stage: impl AsRef<str>) -> PathBuf {
        self.case_dir(case).join(format!("{}.png", stage.as_ref()))
    }

    /// Saves one snapshot and returns both the pixels and canonical artifact path.
    ///
    /// # Panics
    ///
    /// Panics if the PNG cannot be written to the artifact directory.
    pub fn capture_snapshot(
        &self,
        case: impl AsRef<str>,
        stage: impl AsRef<str>,
        snapshot: Snapshot,
    ) -> CapturedSnapshot {
        let path = self.snapshot_path(case, stage);
        snapshot
            .save_png(&path)
            .expect("TestArtifacts::capture_snapshot: snapshot PNG should be writable");
        CapturedSnapshot::new(snapshot, path)
    }

    /// Saves one snapshot using `WaterUI`'s canonical artifact layout.
    pub fn save_snapshot(
        &self,
        case: impl AsRef<str>,
        stage: impl AsRef<str>,
        snapshot: &Snapshot,
    ) -> PathBuf {
        self.capture_snapshot(case, stage, snapshot.clone())
            .into_parts()
            .1
    }

    /// Compares `candidate` against a golden baseline PNG stored at
    /// `<baseline_dir>/<case>/<stage>.png`, writing any failure artifacts into
    /// this suite's `<case>` artifact directory.
    ///
    /// Respects `WATERUI_UPDATE_GOLDENS=1` to record or update the baseline.
    ///
    /// # Errors
    ///
    /// Returns [`VisualDiffError`] on I/O, image decoding/encoding, missing
    /// baseline, or invalid configuration errors.
    pub fn compare_snapshot(
        &self,
        case: impl AsRef<str>,
        stage: impl AsRef<str>,
        baseline_dir: impl AsRef<Path>,
        candidate: &Snapshot,
        threshold: GoldenThreshold,
    ) -> Result<GoldenReport, VisualDiffError> {
        let baseline_path = baseline_dir
            .as_ref()
            .join(case.as_ref())
            .join(format!("{}.png", stage.as_ref()));
        let diff_dir = self.case_dir(case.as_ref());
        compare_golden_baseline(&baseline_path, &diff_dir, candidate, threshold, None)
    }

    /// Asserts that `candidate` matches the golden baseline PNG stored at
    /// `<baseline_dir>/<case>/<stage>.png` under `threshold` (or updates it
    /// when `WATERUI_UPDATE_GOLDENS=1`), writing failure artifacts into this
    /// suite's `<case>` artifact directory and panicking on mismatch.
    ///
    /// # Panics
    ///
    /// Panics if comparison fails with an error or if any configured threshold
    /// is exceeded.
    #[track_caller]
    pub fn assert_snapshot(
        &self,
        case: impl AsRef<str>,
        stage: impl AsRef<str>,
        baseline_dir: impl AsRef<Path>,
        candidate: &Snapshot,
        threshold: GoldenThreshold,
    ) -> GoldenReport {
        let baseline_path = baseline_dir
            .as_ref()
            .join(case.as_ref())
            .join(format!("{}.png", stage.as_ref()));
        let diff_dir = self.case_dir(case.as_ref());
        assert_golden_baseline(&baseline_path, &diff_dir, candidate, threshold, None)
    }
}

/// Returns the global artifact root used by `WaterUI` tests.
#[must_use]
pub fn artifact_root() -> PathBuf {
    std::env::var_os("WATERUI_TEST_ARTIFACTS_DIR").map_or_else(
        || std::env::temp_dir().join("waterui-testing-artifacts"),
        PathBuf::from,
    )
}
