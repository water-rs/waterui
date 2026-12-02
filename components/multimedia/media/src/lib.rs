#![doc = include_str!("../README.md")]
//! # `WaterUI` Media Components
//!
//! This crate provides media handling and display components for the `WaterUI` framework.
//! It includes support for images, videos, and Live Photos with a reactive, configurable API.
//!
//! ## Components
//!
//! - [`Photo`]: Display static images with customizable placeholders
//! - `Video`: Video sources that can be used with `VideoPlayer` (feature: `video`)
//! - `VideoPlayer`: Video playback with reactive volume control (feature: `video`)
//! - `LivePhoto`: Live media display with paired still and motion resources (feature: `video`)
//! - [`Media`]: Unified enum for different media types
//!
//! ## Features
//!
//! - **Reactive**: All components integrate with `WaterUI`'s reactive system
//! - **Configurable**: Built using `WaterUI`'s configuration pattern
//! - **Media Picker**: Platform-native media selection (feature: `media-picker`)
//! - **Type Safety**: Strong typing with URLs and media sources
//!
//! ## Examples
//!
//! ### Basic Photo
//! ```rust
//! use waterui_media::{Photo, url::Url};
//!
//! let url = Url::parse("https://waterui.dev/favicon.ico").unwrap();
//! let _photo = Photo::new(url);
//! ```
//!
//! ### Video with Controls
//!
//! Video playback (`Video`, `VideoPlayer`, `LivePhoto`) is behind the `video`
//! feature; the remaining examples in this section assume it is enabled.
//!
//! ```rust
//! # #[cfg(feature = "video")] fn demo() {
//! use waterui_media::{url::Url, video, video_player};
//!
//! let url = Url::parse("https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/BigBuckBunny.mp4").unwrap();
//! let _video = video::video(url.clone());
//! let _player = video_player(url);
//! # }
//! ```
//!
//! ### Unified Media Type
//! ```rust
//! use waterui_media::{Media, url::Url};
//!
//! let image = Media::Image(Url::parse("https://waterui.dev/favicon.ico").unwrap());
//! assert!(matches!(image, Media::Image(_)));
//! ```

extern crate alloc;

/// Live camera preview view and session controller.
#[cfg(feature = "camera")]
pub mod camera;
/// Live Photo components and types.
///
/// This module provides the [`LivePhoto`] component for displaying paired still
/// and motion resources, including Apple Live Photos and Android Motion Photos.
#[cfg(feature = "video")]
pub mod live;
/// Photo components and types.
///
/// This module provides the [`Photo`] component for displaying static images
/// with customizable placeholder views.
pub mod photo;

/// Media picker functionality for platform-native media selection.
#[cfg(all(feature = "media-picker", feature = "std"))]
pub mod media_picker;
/// Video components and types re-exported from `waterui-video`.
#[cfg(feature = "video")]
pub mod video {
    pub use waterui_video::video::*;
}
#[cfg(feature = "camera")]
pub use camera::{
    CameraFacing, CameraOrientation, CameraPreview, CameraPreviewConfig, CameraSession,
    CameraSessionState, IntoCameraSource, IntoContentMode, camera_preview,
};
#[cfg(all(feature = "media-picker", feature = "std"))]
pub use media_picker::{MediaPicker, PickerStatus};
#[cfg(feature = "video")]
pub use {
    live::{LivePhoto, LivePhotoEvent},
    video::{
        SubtitleSelection, Video, VideoConfig, VideoEvent, VideoPlayer, VideoPlayerConfig, Volume,
    },
    waterui_video::{
        Delivery, MediaItem, MediaItemId, PlaybackError, PlaybackPhase, PlaybackSession,
        PlayerController, Playlist, RepeatMode, SubtitleTrack, video_player,
    },
};
pub use {
    photo::{
        FailureSlot, IntoPhotoSource, Photo, PhotoCache, PhotoEvent, PhotoSource, PhotoStatus,
        PlaceholderSlot, ResolvePhotoUrl, photo,
    },
    waterui_image::Image,
};

/// Re-export the stable [`Filter`] trait from `filtrate-core` for
/// GPU-accelerated image filters.
pub use filtrate_core::Filter;

/// URL types for working with media resources
pub mod url;
pub use url::Url;

#[cfg(feature = "video")]
use waterui_core::OneOf3;
use waterui_core::reactive::impl_constant;
use waterui_core::{Environment, View};

#[cfg(feature = "video")]
use crate::live::LivePhotoSource;

/// A unified media type that can represent different kinds of media content.
///
/// This enum automatically chooses the appropriate component when used as a View:
/// - [`Media::Image`] renders as a [`Photo`] component
/// - `Media::Video` renders as a `VideoPlayer` component (requires `video`)
/// - `Media::LivePhoto` renders as a `LivePhoto` component (requires `video`)
///
/// # Examples
///
/// ```rust
/// use waterui_media::{Media, url::Url};
/// # #[cfg(feature = "video")] use waterui_media::live::LivePhotoSource;
///
/// let image = Media::Image(Url::parse("https://waterui.dev/favicon.ico").unwrap());
/// assert!(matches!(image, Media::Image(_)));
/// # #[cfg(feature = "video")] {
/// let video = Media::Video(Url::parse("https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/BigBuckBunny.mp4").unwrap());
/// let live_photo = Media::LivePhoto(LivePhotoSource::new(
///     Url::parse("https://waterui.dev/favicon.ico").unwrap(),
///     Url::parse("https://commondatastorage.googleapis.com/gtv-videos-bucket/sample/BigBuckBunny.mp4").unwrap(),
/// ));
/// assert!(matches!(video, Media::Video(_)));
/// assert!(matches!(live_photo, Media::LivePhoto(_)));
/// # }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Media {
    /// An image from a URL that will be displayed using the [`Photo`] component.
    Image(Url),
    /// A Live Photo with image and video components that will be displayed using the [`LivePhoto`] component.
    #[cfg(feature = "video")]
    LivePhoto(LivePhotoSource),
    /// A video from a URL that will be displayed using the [`VideoPlayer`] component.
    #[cfg(feature = "video")]
    Video(Url),
}

impl_constant!(Media);
#[cfg(feature = "video")]
impl_constant!(LivePhotoSource);

impl View for Media {
    fn body(self, _env: &Environment) -> impl View {
        #[cfg(feature = "video")]
        match self {
            Self::Image(url) => OneOf3::A(Photo::new(url)),
            Self::LivePhoto(live) => OneOf3::B(LivePhoto::new(live)),
            Self::Video(url) => OneOf3::C(waterui_video::video_player(url)),
        }
        #[cfg(not(feature = "video"))]
        match self {
            Self::Image(url) => Photo::new(url),
        }
    }
}
