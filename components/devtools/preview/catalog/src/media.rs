//! Video, the camera preview and the map.

use waterui::map::{Annotation, Coordinate, Map, Region};
use waterui::media::camera::{CameraSession, camera_preview};
use waterui::prelude::*;
use waterui::preview;
use waterui::reactive::binding;
use waterui::video::{video, video_player};

/// The sample the video crate's own documentation plays.
const SAMPLE_VIDEO: &str =
    "https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/BigBuckBunny.mp4";

/// The `video` case `sample`.
#[preview(component = waterui::catalog::video, variant = "sample")]
pub fn video_sample() -> impl View {
    video(SAMPLE_VIDEO).size(320.0, 180.0)
}

/// The `video_player` case `sample`.
#[preview(component = waterui::catalog::video_player, variant = "sample")]
pub fn video_player_sample() -> impl View {
    video_player(SAMPLE_VIDEO).size(320.0, 180.0)
}

/// The `camera_preview` case `front`.
#[preview(component = waterui::catalog::camera_preview, variant = "front")]
pub fn camera_preview_front() -> impl View {
    camera_preview(CameraSession::front()).size(240.0, 320.0)
}

/// The `map` case `annotated`.
///
/// # Panics
/// Never: Lisbon's coordinate is in range.
#[preview(component = waterui::catalog::map, variant = "annotated")]
pub fn map_annotated() -> impl View {
    let lisbon = Coordinate::from_degrees(38.7223, -9.1393).expect("Lisbon is a valid coordinate");
    Map::new(&binding(Region::new(lisbon, 0.1, 0.1)))
        .annotations(vec![Annotation::new("lisbon", lisbon, "Lisboa")])
        .size(320.0, 240.0)
}
