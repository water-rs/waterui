//! Render and virtualization checks for the `edge_complex_list` example.

use edge_complex_list_example::demo;
use waterui_testing::SemanticApp;

#[waterui::test(demo, viewport = (800, 600))]
fn mixed_image_and_variable_height_rows_render_and_scroll(app: &mut SemanticApp) {
    app.query().label("Asset #0").assert_exists();
    app.query().label("Release #1").assert_exists();
    app.query().label("Digest #2").assert_exists();
    app.query().label("Metric #3").assert_exists();

    let before = app.snapshot();
    assert!(before.width() > 0 && before.height() > 0);

    app.query().label("Metric #3").scroll_into_view();
    app.query().scroll_down();

    let after = app.snapshot();
    assert_ne!(
        before.rgba8(),
        after.rgba8(),
        "scrolling mixed-content list should advance visible content"
    );
}
