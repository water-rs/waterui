use std::time::Duration;

use waterui::component::{text, vstack};
use waterui::layout::{ResizableSplit, SplitDividerStyle, SplitOrientation, SplitPane};
use waterui::reactive::binding;
use waterui_core::Signal as _;

use crate::{Role, ui};

#[test]
fn resizable_split_semantic_two_pane_and_accessibility_adjustments() {
    let split = binding(0.3_f32);
    let mut app = ui().mount({
        let split = split.clone();
        move || {
            ResizableSplit::horizontal(
                &split,
                (
                    SplitPane::new(text("Sidebar pane")).min_size(80.0),
                    SplitPane::new(text("Editor pane")).min_size(120.0),
                ),
            )
            .divider_style(SplitDividerStyle::Thin)
        }
    });

    app.query().label("Sidebar pane").assert_exists();
    app.query().label("Editor pane").assert_exists();
    app.query()
        .role(Role::SPLITTER)
        .label("Split divider")
        .value("30%")
        .assert_exists();

    // Incrementing the splitter advances the bound fraction by 5%.
    app.query()
        .role(Role::SPLITTER)
        .label("Split divider")
        .increment();
    assert!((split.snapshot() - 0.35).abs() < 1e-4);
    app.query()
        .role(Role::SPLITTER)
        .label("Split divider")
        .value("35%")
        .assert_exists();

    // Programmatic update reflects immediately on the splitter value.
    split.set(0.6);
    assert!(
        app.query()
            .role(Role::SPLITTER)
            .label("Split divider")
            .value("60%")
            .wait_for_existence(Duration::from_secs(2))
    );

    // Decrementing steps back down by 5%.
    app.query()
        .role(Role::SPLITTER)
        .label("Split divider")
        .decrement();
    assert!((split.snapshot() - 0.55).abs() < 1e-4);
}

#[test]
fn resizable_split_semantic_three_pane_vertical_exposes_indexed_splitters() {
    let dividers = binding(vec![0.25_f32, 0.75_f32]);
    let mut app = ui().mount({
        let dividers = dividers.clone();
        move || {
            ResizableSplit::panes(
                SplitOrientation::Vertical,
                &dividers,
                (text("Top pane"), text("Middle pane"), text("Bottom pane")),
            )
            .divider_style(SplitDividerStyle::Thick)
        }
    });

    app.query().label("Top pane").assert_exists();
    app.query().label("Middle pane").assert_exists();
    app.query().label("Bottom pane").assert_exists();
    app.query()
        .role(Role::SPLITTER)
        .label("Split divider 1")
        .value("25%")
        .assert_exists();
    app.query()
        .role(Role::SPLITTER)
        .label("Split divider 2")
        .value("75%")
        .assert_exists();

    app.query()
        .role(Role::SPLITTER)
        .label("Split divider 1")
        .increment();
    let updated = dividers.snapshot();
    assert!((updated[0] - 0.3).abs() < 1e-4);
    assert!((updated[1] - 0.75).abs() < 1e-4);
}

#[test]
fn resizable_split_offscreen_drag_updates_binding_and_respects_min_sizes() {
    let split = binding(0.5_f32);
    let mut app = ui()
        .theme(hydrolysis_m3::Material3::defaults())
        .viewport(401, 240)
        .mount_offscreen({
            let split = split.clone();
            move || {
                ResizableSplit::horizontal(
                    &split,
                    (
                        SplitPane::new(vstack((text("Left"),))).min_size(100.0),
                        SplitPane::new(vstack((text("Right"),))).min_size(120.0),
                    ),
                )
                .divider_style(SplitDividerStyle::Thin)
            }
        });

    app.query().label("Left").assert_exists();
    app.query().label("Right").assert_exists();

    // Available extent is 401 - 1 (thin divider) = 400pt; divider starts at x = 200.5.
    // Drag right by +40pt -> fraction moves from 0.50 to ~0.60.
    app.drag_from_to(200.5, 120.0, 240.5, 120.0);
    assert!(
        (split.snapshot() - 0.6).abs() < 0.02,
        "expected ~0.6 after +40pt drag, got {}",
        split.snapshot()
    );

    // Drag far right past the right pane's 120pt minimum (max fraction = 280 / 400 = 0.70).
    app.drag_from_to(240.5, 120.0, 390.0, 120.0);
    assert!(
        (split.snapshot() - 0.7).abs() < 0.02,
        "expected clamp at ~0.70 for right min_size 120pt, got {}",
        split.snapshot()
    );

    // Drag far left past the left pane's 100pt minimum (min fraction = 100 / 400 = 0.25).
    app.drag_from_to(280.5, 120.0, 10.0, 120.0);
    assert!(
        (split.snapshot() - 0.25).abs() < 0.02,
        "expected clamp at ~0.25 for left min_size 100pt, got {}",
        split.snapshot()
    );
}
