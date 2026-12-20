//! Render and virtualization checks for the `edge_complex_list` example.

use edge_complex_list_example::demo;
use waterui_testing::{OffscreenApp, Role};

#[waterui::test(demo, viewport = (800, 600), theme = hydrolysis_m3::Material3::defaults(), offscreen)]
fn mixed_image_and_variable_height_rows_render_and_scroll(app: &mut OffscreenApp) {
    app.query().label("Asset #0").assert_exists();
    app.query().label("Release #1").assert_exists();
    app.query().label("Digest #2").assert_exists();
    app.query().label("Metric #3").assert_exists();

    let before = app.snapshot();
    assert!(before.width() > 0 && before.height() > 0);

    let rows = app.query().role(Role::LIST_ITEM).all();
    rows[3].scroll_into_view(app);
    app.query().role(Role::LIST).scroll_down();
    let scroll_y = app
        .query()
        .role(Role::LIST)
        .single()
        .node()
        .scroll_y()
        .expect("rendered list reports its scroll offset");
    assert!(scroll_y > 0.0, "scrolling must advance the list");

    let after = app.snapshot();
    assert_ne!(
        before.rgba8(),
        after.rgba8(),
        "scrolling mixed-content list should advance visible content"
    );
}
