//! The Core Animation animations still running under the session's host, at
//! the session's current time.

use cocoa_ui::objc2_foundation::NSString;
use objc2_quartz_core::{CAAnimation, CALayer, CAMediaTiming as _};

/// What is still animating under a layer tree.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct InFlight {
    /// An animation that ends at a finite time has not reached it.
    pub(super) finite: bool,
    /// An animation repeats forever.
    pub(super) perpetual: bool,
}

/// The time `animation` stops being active, in its layer's time, or `None`
/// when it never does.
fn end(animation: &CAAnimation) -> Option<f64> {
    let repeat_duration = animation.repeatDuration();
    let repeat_count = f64::from(animation.repeatCount());
    let active = if repeat_duration > 0.0 {
        repeat_duration
    } else {
        let cycle = animation.duration() * if animation.autoreverses() { 2.0 } else { 1.0 };
        cycle * repeat_count.max(1.0) / f64::from(animation.speed())
    };
    active.is_finite().then(|| animation.beginTime() + active)
}

/// Collects what is in flight under `layer` into `in_flight`.
fn visit(layer: &CALayer, in_flight: &mut InFlight) {
    // `CACurrentMediaTime` converted into the layer's time: under the host's
    // `speed = 0` root this is the session's pumped offset.
    let now = layer.convertTime_fromLayer(objc2_quartz_core::CACurrentMediaTime(), None);
    for key in layer.animationKeys().map_or_default(|keys| keys.to_vec()) {
        let key: &NSString = &key;
        // SAFETY: `key` was just listed by the same layer on the main thread.
        let Some(animation) = (unsafe { layer.animationForKey(key) }) else {
            continue;
        };
        let end = end(&animation);
        match end {
            None => in_flight.perpetual = true,
            Some(end) if now < end => in_flight.finite = true,
            Some(_) => {}
        }
    }
    // SAFETY: reading a live layer's sublayers on the main thread.
    for sublayer in unsafe { layer.sublayers() }.map_or_default(|layers| layers.to_vec()) {
        visit(&sublayer, in_flight);
    }
}

/// What is in flight under `root`.
pub(super) fn in_flight(root: &CALayer) -> InFlight {
    let mut in_flight = InFlight::default();
    visit(root, &mut in_flight);
    in_flight
}
