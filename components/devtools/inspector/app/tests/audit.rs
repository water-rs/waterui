//! End-to-end integration tests for the accessibility audit pane (water-rs/waterui#664).

use std::time::Duration;

use waterui::env::with;
use waterui::prelude::*;
use waterui_inspector_app::{Model, connection, ui};
use waterui_inspector_protocol::{Bounds, ChannelSet, NodeId, NodeState, TreeNode, TreeUpdate};
use waterui_testing::{OffscreenApp, Role, Selector};

const TIMEOUT: Duration = Duration::from_secs(5);

fn node(id: u64, role: &str, label: Option<&str>, size: (f32, f32), children: &[u64]) -> TreeNode {
    TreeNode {
        id: NodeId(id),
        role: String::from(role),
        label: label.map(String::from),
        value: None,
        bounds: Some(Bounds {
            x: 0.0,
            y: 0.0,
            width: size.0,
            height: size.1,
        }),
        state: NodeState {
            enabled: true,
            selected: false,
            checked: None,
            expanded: None,
            hidden: false,
        },
        children: children.iter().copied().map(NodeId).collect(),
    }
}

fn inspector_with_audit_findings() -> impl View {
    let model = Model::new();
    model.available.set(ChannelSet::all());
    model.apply_tree(TreeUpdate {
        revision: 0,
        root: NodeId(1),
        focus: None,
        full: true,
        changed: vec![
            node(1, "window", Some("Demo"), (800.0, 600.0), &[2, 3, 4, 5, 6]),
            // Missing label on an interactive button.
            node(2, "button", None, (60.0, 32.0), &[]),
            // Hit target below desktop 24pt minimum.
            node(3, "button", Some("Tiny"), (16.0, 16.0), &[]),
            // Duplicate interactive labels.
            node(4, "button", Some("Delete"), (80.0, 32.0), &[]),
            node(5, "button", Some("Delete"), (80.0, 32.0), &[]),
            // Missing role.
            node(6, "", Some("Orphan"), (80.0, 32.0), &[]),
        ],
        removed: Vec::new(),
    });
    let (sender, receiver) = connection::subscription_channel();
    with(ui::inspector(model, sender), receiver)
}

#[waterui::test(inspector_with_audit_findings, theme = hydrolysis_m3::Material3::defaults(), viewport = (1000, 844), offscreen)]
fn audit_pane_lists_findings_and_reveals_nodes_in_tree(app: &mut OffscreenApp) {
    // Sidebar row shows the section title and live finding count badge (5 findings).
    app.query().role(Role::LIST_ITEM).label("Audit 5").tap();

    let audit_header = Selector::new().role(Role::HEADER).label("Audit");
    assert!(
        app.wait_for_existence(&audit_header, TIMEOUT),
        "selecting Audit from the sidebar never opened the audit pane"
    );

    for expected in [
        "Missing role",
        "Missing label",
        "Small hit target",
        "Duplicate label",
    ] {
        let finding = Selector::new().label(expected);
        assert!(
            app.wait_for_existence(&finding, TIMEOUT),
            "expected audit finding `{expected}` to appear in the Audit pane"
        );
    }

    // Activating Reveal on a finding jumps to the View tree pane.
    let reveal_buttons = app.query().role(Role::BUTTON).label("Reveal").all();
    let first_reveal = reveal_buttons
        .iter()
        .next()
        .expect("expected Reveal buttons for audit findings")
        .clone();
    first_reveal.tap(app);

    let tree_header = Selector::new().role(Role::HEADER).label("View tree");
    assert!(
        app.wait_for_existence(&tree_header, TIMEOUT),
        "tapping Reveal should switch to the View tree pane"
    );
}
