//! Animation, easing, frame-rate voting, and angle primitives for `WaterUI`.

#![no_std]
extern crate alloc;

mod angle;
pub mod animation;
pub mod easing;
pub mod frame_rate;

pub use angle::Angle;
pub use animation::{
    Animatable, Animation, AnimationExt, AnimationTrack, ChangeAnimation, FrameRate, FrameRateVote,
    NoAnimation, Repeat,
};
pub use easing::{
    CubicBezier, EasingCurve, Interpolatable, Playback, SETTLE_TOLERANCE, Spring, Timing,
};
