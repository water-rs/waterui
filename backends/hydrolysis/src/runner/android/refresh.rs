//! Shared `ANativeWindow` lease and display refresh-rate negotiation for the
//! Android Cherenkov bands (`gpu` and `cpu`).

use ndk::native_window::{ChangeFrameRateStrategy, FrameRateCompatibility, NativeWindow};
use waterui_frame_rate::{DisplayCapabilities, FrameRate, resolve};

/// An attachment and its display's peak and content-category rates.
pub(super) struct WindowLease {
    pub(super) window: NativeWindow,
    /// Positive and finite; the JNI boundary rejects anything else.
    pub(super) refresh: DisplayRefresh,
}

/// Display capabilities supplied by the platform at attachment.
#[derive(Clone, Copy)]
pub struct DisplayRefresh {
    pub peak: f32,
    pub normal: f32,
    pub high: f32,
}

#[derive(Default, PartialEq, Eq)]
pub struct RefreshDemand {
    pub rate: Option<FrameRate>,
}

impl DisplayRefresh {
    pub(super) fn requested(self, demand: &RefreshDemand) -> (f32, FrameRateCompatibility) {
        let Some(vote) = demand.rate else {
            return (0.0, FrameRateCompatibility::Default);
        };
        let steps = [self.normal, self.high];
        let rate = resolve(vote, DisplayCapabilities::discrete(self.peak, &steps));
        let compatibility = if vote.is_fixed() {
            FrameRateCompatibility::FixedSource
        } else {
            FrameRateCompatibility::Default
        };
        (rate, compatibility)
    }
}

/// Writes `demand` onto `lease`'s native window through Android's frame-rate API.
/// An idle demand writes a rate of 0, clearing the request and returning the
/// surface to the system's choice.
pub(super) fn apply_frame_rate(lease: &WindowLease, demand: &RefreshDemand) -> Result<(), String> {
    let (rate, compatibility) = lease.refresh.requested(demand);
    // `ANativeWindow_setFrameRateWithChangeStrategy` is API 31. The
    // framework floor is API 33, so the symbol is a direct link.
    lease
        .window
        .set_frame_rate_with_change_strategy(
            rate,
            compatibility,
            ChangeFrameRateStrategy::OnlyIfSeamless,
        )
        .map_err(|error| {
            format!(
                "hydrolysis android: ANativeWindow_setFrameRateWithChangeStrategy({rate}) failed: {error}"
            )
        })
}
