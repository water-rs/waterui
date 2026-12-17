//! Integration tests for water-rs/waterui#666: golden baseline snapshot
//! comparison, configurable exact/perceptual thresholds, diff artifact output,
//! and env-gated baseline regeneration over real Hydrolysis offscreen renders.

use std::path::PathBuf;
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use waterui::component::vstack;
use waterui::graphics::color::Color;
use waterui_testing::{GoldenStore, GoldenThreshold, Snapshot, TestStyle, UPDATE_GOLDENS_ENV, ui};

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock after UNIX_EPOCH")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "waterui-testing-golden-{label}-{}-{nanos}",
            process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        Self(dir)
    }

    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn render_color_split(top: [u8; 3], bottom: [u8; 3]) -> Snapshot {
    let mut app = ui()
        .theme(TestStyle::new())
        .viewport(64, 64)
        .mount_offscreen(move || {
            vstack((
                Color::srgb(top[0], top[1], top[2]),
                Color::srgb(bottom[0], bottom[1], bottom[2]),
            ))
            .spacing(0.0)
        });
    app.settle();
    let snapshot = app.snapshot();
    assert!(!snapshot.analyze_blank().is_blank());
    snapshot
}

#[waterui::test]
fn hydrolysis_offscreen_golden_round_trip_compare_and_regression(
    _builder: waterui_testing::UiBuilder,
) {
    let scratch = ScratchDir::new("hydrolysis-roundtrip");
    let golden_root = scratch.path().join("goldens");
    let diff_root = scratch.path().join("diffs");

    let initial = render_color_split([0x1e, 0x3a, 0x8a], [0x10, 0xb9, 0x81]);
    let recorded = GoldenStore::new(&golden_root)
        .with_diff_root(&diff_root)
        .with_threshold(GoldenThreshold::perceptual_display_p3())
        .with_update(true)
        .assert_match("hydrolysis_color_split", "initial", &initial);
    assert!(recorded.updated_baseline);

    let baseline_path = golden_root.join("hydrolysis_color_split/initial.png");
    let baseline_bytes = std::fs::read(&baseline_path).expect("baseline PNG written");

    // Re-mounting the same view matches the recorded baseline under Display P3 FLIP.
    let repeat = render_color_split([0x1e, 0x3a, 0x8a], [0x10, 0xb9, 0x81]);
    let matched = GoldenStore::new(&golden_root)
        .with_diff_root(&diff_root)
        .with_threshold(GoldenThreshold::perceptual_display_p3())
        .with_update(false)
        .assert_match("hydrolysis_color_split", "initial", &repeat);
    assert!(matched.is_match());
    assert!(!matched.updated_baseline);

    // Rendering shifted colors fails against the baseline, emits artifacts, and
    // leaves the stored golden untouched.
    let regressed = render_color_split([0xef, 0x44, 0x44], [0xf5, 0x9e, 0x0b]);
    let mismatch = GoldenStore::new(&golden_root)
        .with_diff_root(&diff_root)
        .with_threshold(GoldenThreshold::perceptual_display_p3())
        .with_update(false)
        .check("hydrolysis_color_split", "initial", &regressed)
        .expect("check produces mismatch report");

    assert!(!mismatch.is_match());
    assert!(
        mismatch.flip.expect("FLIP metrics recorded").flip_mean > 0.2,
        "regressed colors should produce substantial FLIP error"
    );
    assert!(mismatch.actual_path.as_ref().is_some_and(|p| p.is_file()));
    assert!(mismatch.diff_path.as_ref().is_some_and(|p| p.is_file()));
    assert_eq!(
        std::fs::read(&baseline_path).expect("baseline remains readable"),
        baseline_bytes,
        "mismatch must never overwrite stored golden baseline"
    );
}

#[test]
fn snapshot_assert_golden_panics_with_diagnostic_paths_on_mismatch() {
    let scratch = ScratchDir::new("assert-panic");
    let baseline_path = scratch.path().join("card.png");
    let baseline = Snapshot::new(8, 8, [0, 0, 0, 255].repeat(64));
    baseline.save_png(&baseline_path).expect("save baseline");

    let regressed = Snapshot::new(8, 8, [255, 255, 255, 255].repeat(64));
    let panic = std::panic::catch_unwind(|| {
        regressed.assert_golden(&baseline_path, GoldenThreshold::exact());
    })
    .expect_err("assert_golden must panic on mismatch");
    let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
    assert!(message.contains("golden snapshot mismatch"));
    assert!(message.contains("actual:"));
    assert!(message.contains("diff:"));
    assert!(message.contains(UPDATE_GOLDENS_ENV));
}
