//! The overscroll stretch a scroll node's inner layer draws with: HWUI's
//! stretch shader (`frameworks/base/libs/hwui/effects/StretchEffect.cpp`)
//! as filtrate's [`OverscrollStretch`], the inner layer's filter while the
//! stretch shows.
//!
//! HWUI evaluates the shader in the stretched node's own space, the
//! viewport's `[0, width] × [0, height]`. The inner layer runs its filter in
//! [`cherenkov_record::FilterSpace::Local`], so the filter carries only the
//! viewport's local origin and extent; the engine composes display scale and
//! ancestor transforms — including engine-run motion — at render time.
//!
//! One filter is registered per inner layer, on its first stretch, and is
//! kept while the layer lives: each later stretch only rewrites its
//! parameters, so a pull never waits for the filter's pipeline to build.
//! At rest the layer carries no filter, as a node HWUI draws without a
//! stretch is not composed through the shader.

use cherenkov_record::FilterId;
use nami::Binding;
use waterui_graphics::backend::filtrate::filters::OverscrollStretch;
use waterui_graphics::backend::{ParamGuards, Reactive};

use super::target::{FilterHandle, LayerTarget};

/// A stretch the inner layer draws: its viewport in the scroll node's
/// space and HWUI's stretch direction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ShownStretch {
    pub viewport: kurbo::Rect,
    pub direction: kurbo::Vec2,
}

impl ShownStretch {
    /// The filter's parameters when the scroll node's space maps to a target
    /// coordinate space through `transform`: `transform · translate(origin)`,
    /// the viewport's extent and the direction, in [`OverscrollStretch`]'s
    /// flattened order.
    #[expect(
        clippy::cast_possible_truncation,
        reason = "filtrate parameters are f32"
    )]
    pub(super) fn params_in(self, transform: kurbo::Affine) -> [f32; 10] {
        let frame = transform * kurbo::Affine::translate(self.viewport.origin().to_vec2());
        let [xx, xy, yx, yy, tx, ty] = frame.as_coeffs();
        [
            xx,
            xy,
            yx,
            yy,
            tx,
            ty,
            self.viewport.width(),
            self.viewport.height(),
            self.direction.x,
            self.direction.y,
        ]
        .map(|value| value as f32)
    }

    /// The filter's parameters in the inner layer's local frame: the viewport
    /// origin translation `[1, 0, 0, 1, x0, y0]`, the viewport's extent and
    /// the direction, in [`OverscrollStretch`]'s flattened order.
    pub(super) fn local_params(self) -> [f32; 10] {
        self.params_in(kurbo::Affine::IDENTITY)
    }
}

/// An inner layer's registered stretch filter and the parameter slots that
/// feed it.
pub(super) struct StretchFilter {
    /// The slots, in [`OverscrollStretch`]'s flattened order.
    slots: [Binding<f32>; 10],
    /// The values last written to `slots`.
    written: [f32; 10],
    filter: FilterHandle,
    _guards: ParamGuards,
}

impl std::fmt::Debug for StretchFilter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StretchFilter")
            .field("written", &self.written)
            .finish_non_exhaustive()
    }
}

impl StretchFilter {
    /// Registers the filter for `shown`; `None` when the backend rejected it,
    /// leaving the layer without the stretch.
    pub(super) fn new<T: LayerTarget<E>, E: crate::text::TextEngine>(
        host: &T::Host,
        shown: ShownStretch,
    ) -> Option<Self> {
        let written = shown.local_params();
        let slots = written.map(Binding::container);
        let mut guards = ParamGuards::default();
        let params: [Reactive; 10] = std::array::from_fn(|index| guards.bind(slots[index].clone()));
        let [xx, xy, yx, yy, tx, ty, width, height, stretch_x, stretch_y] = params;
        let filter = T::stretch_filter(
            host,
            OverscrollStretch {
                frame: [xx, xy, yx, yy, tx, ty],
                size: [width, height],
                stretch: [stretch_x, stretch_y],
            },
        )?;
        Some(Self {
            slots,
            written,
            filter,
            _guards: guards,
        })
    }

    /// Rewrites the parameters for `shown`; only the slots whose value changed
    /// notify the engine.
    pub(super) fn show(&mut self, shown: ShownStretch) {
        let params = shown.local_params();
        for ((slot, written), value) in self.slots.iter().zip(&mut self.written).zip(params) {
            if written.to_bits() != value.to_bits() {
                *written = value;
                slot.set(value);
            }
        }
    }

    pub(super) const fn id(&self) -> FilterId {
        self.filter.id()
    }

    /// The parameters last written, in [`OverscrollStretch`]'s order.
    #[cfg(test)]
    pub(super) const fn written(&self) -> [f32; 10] {
        self.written
    }
}

#[cfg(test)]
mod tests {
    use super::ShownStretch;

    /// The frame places the viewport's own `[0, width] × [0, height]` space
    /// at its origin inside the scroll node's local coordinates.
    #[test]
    fn the_frame_places_the_viewport_in_the_layers_local_space() {
        let shown = ShownStretch {
            viewport: kurbo::Rect::new(10.0, 20.0, 110.0, 220.0),
            direction: kurbo::Vec2::new(0.0, -0.02),
        };
        assert_eq!(
            shown.local_params(),
            [1.0, 0.0, 0.0, 1.0, 10.0, 20.0, 100.0, 200.0, 0.0, -0.02]
        );
    }
}
