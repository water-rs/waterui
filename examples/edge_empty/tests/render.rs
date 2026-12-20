//! Render and semantic checks for the `edge_empty` example.

use edge_empty_example::demo;
use waterui_testing::OffscreenApp;

#[waterui::test(demo, viewport = (800, 600), theme = hydrolysis_m3::Material3::defaults(), offscreen)]
fn empty_containers_preserve_siblings_and_render(app: &mut OffscreenApp) {
    app.query().label("Edge Empty").assert_exists();
    app.query().label("[before]").assert_exists();
    app.query().label("[after]").assert_exists();
    app.query().label("above").assert_exists();
    app.query().label("below").assert_exists();
    app.query().label("framed").assert_exists();
    app.query().label("siblings remain intact").assert_exists();
    app.query().label("annotated").assert_exists();

    let snapshot = app.snapshot();
    assert!(snapshot.width() > 0 && snapshot.height() > 0);
}
