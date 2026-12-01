//! Two-dimensional displacement vectors and affine transforms.

use waterui_animation::Angle;
#[cfg(doc)]
use waterui_core::layout::Point;

/// Two-dimensional displacement vector (e.g. velocity, gravity, wind, offset).
///
/// Distinct from [`Point`], which represents an absolute position. A `Vec2`
/// encodes a delta and is the natural input for physics-style modifiers such
/// as `gravity(...)` and `wind(...)` on a particle system.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Vec2 {
    /// Displacement along the x axis.
    pub dx: f32,
    /// Displacement along the y axis.
    pub dy: f32,
}

impl Vec2 {
    /// Constructs a [`Vec2`] with the given components.
    #[must_use]
    pub const fn new(dx: f32, dy: f32) -> Self {
        Self { dx, dy }
    }

    /// The zero vector.
    pub const ZERO: Self = Self { dx: 0.0, dy: 0.0 };
}

impl From<(f32, f32)> for Vec2 {
    fn from((dx, dy): (f32, f32)) -> Self {
        Self { dx, dy }
    }
}

impl From<[f32; 2]> for Vec2 {
    fn from([dx, dy]: [f32; 2]) -> Self {
        Self { dx, dy }
    }
}

/// 2D affine transform stored as a row-major 2x3 matrix.
///
/// The transform maps a point `(x, y)` to:
///
/// ```text
/// x' = a * x + c * y + e
/// y' = b * x + d * y + f
/// ```
///
/// Layout matches the canonical 6-coefficient ordering used by `kurbo` and the
/// HTML Canvas 2D context, so a transform built here can be losslessly handed to
/// a 2D rendering backend.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct Affine2 {
    /// Scale on the x axis.
    pub a: f32,
    /// Shear on the y axis (i.e. y component of the transformed x basis).
    pub b: f32,
    /// Shear on the x axis (i.e. x component of the transformed y basis).
    pub c: f32,
    /// Scale on the y axis.
    pub d: f32,
    /// Translation on the x axis.
    pub e: f32,
    /// Translation on the y axis.
    pub f: f32,
}

impl Affine2 {
    /// Identity transform: leaves any point unchanged.
    pub const IDENTITY: Self = Self {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        e: 0.0,
        f: 0.0,
    };

    /// Constructs an affine transform from raw coefficients.
    #[must_use]
    pub const fn new(
        scale_x: f32,
        shear_y: f32,
        shear_x: f32,
        scale_y: f32,
        translate_x: f32,
        translate_y: f32,
    ) -> Self {
        Self {
            a: scale_x,
            b: shear_y,
            c: shear_x,
            d: scale_y,
            e: translate_x,
            f: translate_y,
        }
    }

    /// Pure translation by `(tx, ty)`.
    #[must_use]
    pub const fn translate(tx: f32, ty: f32) -> Self {
        Self {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            e: tx,
            f: ty,
        }
    }

    /// Non-uniform scale around the origin.
    #[must_use]
    pub const fn scale(sx: f32, sy: f32) -> Self {
        Self {
            a: sx,
            b: 0.0,
            c: 0.0,
            d: sy,
            e: 0.0,
            f: 0.0,
        }
    }

    /// Rotation around the origin by `angle`.
    #[must_use]
    pub fn rotate(angle: Angle) -> Self {
        let (s, c) = angle.sin_cos();
        Self {
            a: c,
            b: s,
            c: -s,
            d: c,
            e: 0.0,
            f: 0.0,
        }
    }
}

impl From<[f32; 6]> for Affine2 {
    fn from(coefficients: [f32; 6]) -> Self {
        Self {
            a: coefficients[0],
            b: coefficients[1],
            c: coefficients[2],
            d: coefficients[3],
            e: coefficients[4],
            f: coefficients[5],
        }
    }
}

impl From<Affine2> for [f32; 6] {
    fn from(t: Affine2) -> Self {
        [t.a, t.b, t.c, t.d, t.e, t.f]
    }
}

nami::impl_constant!(Vec2, Affine2);

#[cfg(test)]
mod tests {
    use nami::Signal as _;
    use waterui_animation::Angle;

    use super::{Affine2, Vec2};

    #[test]
    fn vec2_constructors_conversions_and_signal() {
        assert_eq!(Vec2::ZERO, Vec2::new(0.0, 0.0));
        assert_eq!(Vec2::from((3.0, -4.0)), Vec2::new(3.0, -4.0));
        assert_eq!(Vec2::from([1.5, 2.5]), Vec2::new(1.5, 2.5));
        assert_eq!(Vec2::new(5.0, 6.0).snapshot(), Vec2::new(5.0, 6.0));
    }

    #[test]
    fn affine2_constructors_conversions_and_signal() {
        let raw = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0];
        let affine = Affine2::from(raw);
        assert_eq!(affine, Affine2::new(1.0, 2.0, 3.0, 4.0, 5.0, 6.0));
        assert_eq!(<[f32; 6]>::from(affine), raw);
        assert_eq!(affine.snapshot(), affine);

        assert_eq!(
            Affine2::translate(10.0, -20.0),
            Affine2::new(1.0, 0.0, 0.0, 1.0, 10.0, -20.0)
        );
        assert_eq!(
            Affine2::scale(2.0, 3.0),
            Affine2::new(2.0, 0.0, 0.0, 3.0, 0.0, 0.0)
        );

        let quarter = Affine2::rotate(Angle::QUARTER);
        assert!(quarter.a.abs() < 1e-6);
        assert!((quarter.b - 1.0).abs() < 1e-6);
        assert!((quarter.c + 1.0).abs() < 1e-6);
        assert!(quarter.d.abs() < 1e-6);
        assert_eq!((quarter.e, quarter.f), (0.0, 0.0));
    }
}
