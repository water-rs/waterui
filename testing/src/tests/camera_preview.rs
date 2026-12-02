use std::time::Duration;

use waterui::component::{CameraOrientation, CameraPreview, CameraSession, camera_preview};
use waterui::layout::ContentMode;
use waterui::reactive::binding;
use waterui_graphics::gpu::external::{ExternalFrameSource, FrameOutput};

use crate::{Role, ui};

struct NoopCameraSource;

impl ExternalFrameSource for NoopCameraSource {
    fn start(&mut self, _output: FrameOutput) {}

    fn is_opaque(&self) -> bool {
        true
    }
}

#[test]
fn camera_preview_semantic_exposes_image_role_and_reactive_attributes() {
    let mirrored = binding(false);
    let content_mode = binding(ContentMode::Fill);
    let orientation = binding(CameraOrientation::Automatic);
    let session = CameraSession::from_external_source(NoopCameraSource);

    let mut app = ui().mount({
        let mirrored = mirrored.clone();
        let content_mode = content_mode.clone();
        move || {
            camera_preview(&session)
                .content_mode(content_mode.clone())
                .mirrored(mirrored.clone())
                .orientation(orientation.clone())
        }
    });

    app.query()
        .role(Role::IMAGE)
        .label("Camera preview")
        .value("Idle, fill")
        .assert_exists();

    mirrored.set(true);
    assert!(
        app.query()
            .role(Role::IMAGE)
            .label("Camera preview")
            .value("Idle, fill, mirrored")
            .wait_for_existence(Duration::from_secs(2))
    );

    content_mode.set(ContentMode::Fit);
    assert!(
        app.query()
            .role(Role::IMAGE)
            .label("Camera preview")
            .value("Idle, fit, mirrored")
            .wait_for_existence(Duration::from_secs(2))
    );

    // General constructor `CameraPreview::new(&session)` also works.
    let session2 = CameraSession::front();
    let mut app2 = ui().mount(move || CameraPreview::new(&session2));
    app2.query()
        .role(Role::IMAGE)
        .label("Camera preview")
        .assert_exists();
}
