//! Markdown headings publish `Role::Heading` and images publish their alt text
//! (or are hidden as decorative when alt is empty), in both `RichText` and
//! `FlowMarkdown`.
#![cfg(feature = "flow-markdown")]

use waterui::widget::{RichText, flow_markdown};
use waterui_testing::{AccessKitRole, Role, TestStyle, TreeSnapshot, UiBuilder};

const HEADING_ROLE: Role = Role::new(AccessKitRole::Heading);

fn find_role(tree: &TreeSnapshot, label: &str) -> Option<Role> {
    tree.nodes()
        .values()
        .find_map(|node| (node.label() == Some(label)).then_some(node.role()))
}

#[waterui::test(viewport = (600, 500))]
fn rich_text_publishes_heading_roles(ui: UiBuilder) {
    const DOC: &str = "# Setup\n\n## Pipeline\n\n### Details\n\nBody paragraph.";

    let app = ui.mount(|| RichText::from_markdown(DOC));
    let tree = app.tree();

    assert_eq!(find_role(tree, "Setup"), Some(HEADING_ROLE));
    assert_eq!(find_role(tree, "Pipeline"), Some(HEADING_ROLE));
    assert_eq!(find_role(tree, "Details"), Some(HEADING_ROLE));
    assert_eq!(find_role(tree, "Body paragraph."), Some(Role::LABEL));
}

#[waterui::test(viewport = (600, 500))]
fn flow_markdown_publishes_heading_roles(ui: UiBuilder) {
    const DOC: &str = "# Overview\n\n#### Deep Section\n\nPlain text.";

    let app = ui.mount(|| flow_markdown(DOC));
    let tree = app.tree();

    assert_eq!(find_role(tree, "Overview"), Some(HEADING_ROLE));
    assert_eq!(find_role(tree, "Deep Section"), Some(HEADING_ROLE));
    assert_eq!(find_role(tree, "Plain text."), Some(Role::LABEL));
}

#[waterui::test(theme = TestStyle::new(), viewport = (600, 500))]
fn rich_text_task_list_renders_non_interactive_checkboxes(ui: UiBuilder) {
    const DOC: &str = "- [x] Ship release\n- [ ] Write changelog\n- Plain bullet\n";

    let mut app = ui.mount_offscreen(|| RichText::from_markdown(DOC));
    app.settle();

    let done = app
        .query()
        .role(Role::CHECKBOX)
        .label("Ship release")
        .checked(true)
        .single();
    assert!(!done.node().enabled(), "task checkbox must be disabled");
    let done_bounds = done.bounds();

    let pending = app
        .query()
        .role(Role::CHECKBOX)
        .label("Write changelog")
        .checked(false)
        .single();
    assert!(!pending.node().enabled(), "task checkbox must be disabled");
    let pending_bounds = pending.bounds();

    assert_eq!(
        app.query().role(Role::CHECKBOX).all().len(),
        2,
        "only task items should produce checkbox nodes"
    );

    // No raw bracket markers leak into text labels, and task items do not carry bullet dots.
    let tree = app.tree();
    let bullet_count = tree
        .nodes()
        .values()
        .filter(|node| node.label() == Some("• "))
        .count();
    assert_eq!(
        bullet_count, 1,
        "only the non-task list item should render a bullet marker"
    );
    assert!(
        tree.nodes().values().all(|node| {
            node.label()
                .is_none_or(|label| !label.contains("[x]") && !label.contains("[ ]"))
        }),
        "task markers must render as checkboxes rather than literal brackets"
    );

    // Clicking either checkbox must not change its checked state.
    let (done_x, done_y) = done_bounds.center();
    app.tap_at(done_x, done_y);
    let (pending_x, pending_y) = pending_bounds.center();
    app.tap_at(pending_x, pending_y);
    app.settle();

    app.query()
        .role(Role::CHECKBOX)
        .label("Ship release")
        .checked(true)
        .assert_exists();
    app.query()
        .role(Role::CHECKBOX)
        .label("Write changelog")
        .checked(false)
        .assert_exists();
}

#[waterui::test(viewport = (600, 500))]
fn flow_markdown_task_list_renders_non_interactive_checkboxes(ui: UiBuilder) {
    const DOC: &str = "- [x] Verified\n- [ ] Unchecked\n";

    let mut app = ui.mount(|| flow_markdown(DOC));

    let checked = app
        .query()
        .role(Role::CHECKBOX)
        .label("Verified")
        .checked(true)
        .single();
    assert!(!checked.node().enabled());

    let unchecked = app
        .query()
        .role(Role::CHECKBOX)
        .label("Unchecked")
        .checked(false)
        .single();
    assert!(!unchecked.node().enabled());
}

#[cfg(feature = "image")]
mod images {
    use waterui::widget::{RichText, flow_markdown};
    use waterui_testing::{Role, UiBuilder};

    #[waterui::test(viewport = (600, 500))]
    fn rich_text_images_publish_alt_text_and_hide_decorative(ui: UiBuilder) {
        const DOC: &str = "![Diagram of the pipeline](https://example.com/p.png)\n\n![](https://example.com/d.png)";

        let mut app = ui.mount(|| RichText::from_markdown(DOC));
        app.query()
            .role(Role::IMAGE)
            .label("Diagram of the pipeline")
            .assert_exists();

        let image_nodes = app.query().role(Role::IMAGE).all();
        assert_eq!(
            image_nodes.len(),
            1,
            "decorative image with empty alt must be hidden from assistive technology"
        );
    }

    #[waterui::test(viewport = (600, 500))]
    fn flow_markdown_images_publish_alt_text_and_hide_decorative(ui: UiBuilder) {
        const DOC: &str =
            "![Architecture overview](https://example.com/a.png)\n\n![](https://example.com/d.png)";

        let mut app = ui.mount(|| flow_markdown(DOC));
        app.query()
            .role(Role::IMAGE)
            .label("Architecture overview")
            .assert_exists();

        let image_nodes = app.query().role(Role::IMAGE).all();
        assert_eq!(
            image_nodes.len(),
            1,
            "decorative image with empty alt must be hidden from assistive technology"
        );
    }
}
