//! A mesh gradient whose colours and control points follow signals.

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use nami::map::map;
use nami::{Computed, Signal, SignalExt};
use waterui_color::{Color, WorkingColor};
use waterui_core::layout::{Point, Rect, UnitPoint};
use waterui_core::reactive::signal::IntoComputed;
use waterui_core::{Environment, View, contract_violation};

use super::paint::resolve_colors;
use crate::canvas::{Canvas, MeshGradient as CanvasMeshGradient};

/// A mesh gradient over a `columns` × `rows` grid of vertices whose colours,
/// control points and interpolation follow signals.
///
/// The vertices are row-major in unit space, `(0, 0)` at the top-left. Until
/// [`points`](Self::points) says otherwise they sit on an even grid, the
/// first at the top-left corner and the last at the bottom-right.
///
/// Vertex colours resolve in the view's [`Environment`], and any change to
/// the colour scheme or to a signal replaces the gradient's paint in the
/// recorded canvas in place without rebuilding the view.
///
/// # Layout Behavior
///
/// A mesh gradient is a greedy view: it expands to fill all available space
/// on both axes. Constrain it with `.frame()` or use it as a background.
pub struct MeshGradient {
    columns: u32,
    rows: u32,
    colors: Computed<Vec<Color>>,
    points: Computed<Vec<UnitPoint>>,
    smooths_colors: Computed<bool>,
}

impl fmt::Debug for MeshGradient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeshGradient")
            .field("columns", &self.columns)
            .field("rows", &self.rows)
            .finish_non_exhaustive()
    }
}

impl MeshGradient {
    /// A mesh gradient over an even `columns` × `rows` grid whose vertex
    /// colours, row-major, follow `colors`.
    ///
    /// Colours are eased across each patch; see
    /// [`smooths_colors`](Self::smooths_colors).
    ///
    /// A grid with fewer than two vertices on a side is a contract
    /// violation: the grid has two vertices on that side.
    #[must_use]
    pub fn new<C>(columns: u32, rows: u32, colors: C) -> Self
    where
        C: Signal + 'static,
        C::Output: IntoIterator<Item = Color>,
    {
        let (columns, rows) = if columns >= 2 && rows >= 2 {
            (columns, rows)
        } else {
            contract_violation!(
                "mesh gradients need at least a 2x2 grid of vertices, got {columns}x{rows}; a side with fewer than two vertices has two"
            );
            (columns.max(2), rows.max(2))
        };
        Self {
            columns,
            rows,
            colors: Computed::new(map(colors, |colors: C::Output| {
                colors.into_iter().collect::<Vec<_>>()
            })),
            points: nami::constant(even_grid(columns, rows)).computed(),
            smooths_colors: nami::constant(true).computed(),
        }
    }

    /// Places the vertices at the unit-space control points `points`
    /// delivers, row-major.
    #[must_use]
    pub fn points<P>(mut self, points: P) -> Self
    where
        P: Signal + 'static,
        P::Output: IntoIterator<Item = UnitPoint>,
    {
        self.points = Computed::new(map(points, |points: P::Output| {
            points.into_iter().collect::<Vec<_>>()
        }));
        self
    }

    /// Whether colours are eased across each patch (`t * t * (3 - 2t)` on
    /// both patch coordinates) rather than blended bilinearly. On by default:
    /// easing hides the grid's seams.
    #[must_use]
    pub fn smooths_colors(mut self, smooths: impl IntoComputed<bool>) -> Self {
        self.smooths_colors = smooths.into_computed();
        self
    }

    /// Resolves this mesh's vertex colours and control points in `env` into a
    /// live unit-space [`CanvasMeshGradient`].
    #[must_use]
    pub fn resolve(&self, env: &Environment) -> Computed<CanvasMeshGradient> {
        let columns = self.columns;
        let rows = self.rows;
        let colors = resolve_colors(&self.colors, env);
        colors
            .zip(&self.points)
            .zip(&self.smooths_colors)
            .map(move |((colors, points), smooths_colors)| {
                build_unit_mesh(columns, rows, points, colors, smooths_colors)
            })
            .computed()
    }
}

/// One transparent patch over the unit square, used when a runtime vertex or
/// colour list violates the grid contract.
fn empty_unit_mesh(smooths_colors: bool) -> CanvasMeshGradient {
    CanvasMeshGradient::new(
        1,
        1,
        vec![
            Point::new(0.0, 0.0),
            Point::new(1.0, 0.0),
            Point::new(0.0, 1.0),
            Point::new(1.0, 1.0),
        ],
        vec![WorkingColor::TRANSPARENT; 4],
    )
    .smooths_colors(smooths_colors)
}

fn sanitize_unit_point(unit: UnitPoint) -> Point {
    let finite = |value: f32, axis: &str| {
        if value.is_finite() {
            value
        } else {
            contract_violation!("mesh gradient vertex.{axis} must be finite; 0 is used");
            0.0
        }
    };
    Point::new(finite(unit.x, "x"), finite(unit.y, "y"))
}

fn build_unit_mesh(
    columns: u32,
    rows: u32,
    points: Vec<UnitPoint>,
    colors: Vec<WorkingColor>,
    smooths_colors: bool,
) -> CanvasMeshGradient {
    if columns < 2 || rows < 2 {
        contract_violation!(
            "mesh gradients need at least a 2x2 grid of vertices, got {columns}x{rows}; the mesh is one transparent patch"
        );
        return empty_unit_mesh(smooths_colors);
    }
    let vertices = columns as usize * rows as usize;
    if points.len() != vertices {
        contract_violation!(
            "mesh gradients require exactly columns*rows control points, got {} for {vertices}; the mesh is one transparent patch",
            points.len()
        );
        return empty_unit_mesh(smooths_colors);
    }
    if colors.len() != vertices {
        contract_violation!(
            "mesh gradients require exactly columns*rows colours, got {} for {vertices}; the mesh is one transparent patch",
            colors.len()
        );
        return empty_unit_mesh(smooths_colors);
    }
    let points = points.into_iter().map(sanitize_unit_point).collect();
    let colors = colors
        .into_iter()
        .map(|color| {
            if color
                .components
                .iter()
                .all(|component| component.is_finite())
            {
                color
            } else {
                contract_violation!(
                    "mesh gradient vertex colour must be finite, got {color:?}; transparent is used"
                );
                WorkingColor::TRANSPARENT
            }
        })
        .collect();
    CanvasMeshGradient::new(columns - 1, rows - 1, points, colors).smooths_colors(smooths_colors)
}

/// Where vertex `index` of `count` sits along an even grid axis, in `[0, 1]`.
#[expect(
    clippy::cast_precision_loss,
    reason = "grid indices are far below 2^24, where every u32 is an exact f32"
)]
fn grid_fraction(index: u32, count: u32) -> f32 {
    index as f32 / (count - 1) as f32
}

/// Row-major unit-space points of an even `columns` × `rows` grid.
fn even_grid(columns: u32, rows: u32) -> Vec<UnitPoint> {
    (0..rows)
        .flat_map(|row| {
            (0..columns).map(move |column| {
                UnitPoint::new(grid_fraction(column, columns), grid_fraction(row, rows))
            })
        })
        .collect()
}

impl View for MeshGradient {
    fn body(self, env: &Environment) -> impl View {
        let unit = self.resolve(env);
        Canvas::new(move |cx| {
            let size = cx.size();
            let mesh = size
                .zip(&unit)
                .map(|(size, unit)| {
                    let points = unit
                        .points()
                        .iter()
                        .map(|point| Point::new(point.x * size.width, point.y * size.height))
                        .collect();
                    CanvasMeshGradient::new(
                        unit.columns(),
                        unit.rows(),
                        points,
                        unit.colors().to_vec(),
                    )
                    .smooths_colors(unit.get_smooths_colors())
                })
                .computed();
            cx.fill(size.map(Rect::from_size), mesh);
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nami::Binding;
    use waterui_color::{ColorScheme, Working};

    fn working(color: WorkingColor) -> Color {
        Color::new(Working(color))
    }

    #[test]
    fn the_default_grid_is_even_and_spans_the_unit_square() {
        assert_eq!(
            even_grid(3, 2),
            vec![
                UnitPoint::new(0.0, 0.0),
                UnitPoint::new(0.5, 0.0),
                UnitPoint::new(1.0, 0.0),
                UnitPoint::new(0.0, 1.0),
                UnitPoint::new(0.5, 1.0),
                UnitPoint::new(1.0, 1.0),
            ]
        );
    }

    #[test]
    fn the_paint_follows_its_signals() {
        let colors = Binding::container(vec![working(WorkingColor::BLACK); 4]);
        let points = Binding::container(even_grid(2, 2));
        let smooths = Binding::bool(true);
        let resolved = MeshGradient::new(2, 2, colors.clone())
            .points(points.clone())
            .smooths_colors(smooths.clone())
            .resolve(&Environment::new());
        assert!(resolved.snapshot().get_smooths_colors());

        colors.set(vec![working(WorkingColor::WHITE); 4]);
        points.set(vec![
            UnitPoint::TOP_LEADING,
            UnitPoint::TOP_TRAILING,
            UnitPoint::BOTTOM_LEADING,
            UnitPoint::CENTER,
        ]);
        smooths.set(false);
        let mesh = resolved.snapshot();
        assert!(
            mesh.colors()
                .iter()
                .all(|color| *color == WorkingColor::WHITE)
        );
        assert_eq!(mesh.points()[3], Point::new(0.5, 0.5));
        assert!(!mesh.get_smooths_colors());
    }

    #[test]
    fn theme_token_mesh_recolours_on_scheme_change() {
        use waterui::theme::color::{Accent, Surface};

        let scheme = Binding::container(ColorScheme::Light);
        let mut env = Environment::new();
        waterui::theme::install_color_scheme(&mut env, scheme.computed());
        waterui::theme::install_color_signal::<Accent>(
            &mut env,
            scheme
                .map(|mode| match mode {
                    ColorScheme::Light => WorkingColor::WHITE,
                    ColorScheme::Dark => WorkingColor::BLACK,
                })
                .computed(),
        );
        waterui::theme::install_color_signal::<Surface>(
            &mut env,
            scheme
                .map(|mode| match mode {
                    ColorScheme::Light => WorkingColor::BLACK,
                    ColorScheme::Dark => WorkingColor::WHITE,
                })
                .computed(),
        );

        let resolved = MeshGradient::new(
            2,
            2,
            [Accent.into(), Surface.into(), Surface.into(), Accent.into()],
        )
        .resolve(&env);
        assert_eq!(resolved.snapshot().colors()[0], WorkingColor::WHITE);
        assert_eq!(resolved.snapshot().colors()[1], WorkingColor::BLACK);

        scheme.set(ColorScheme::Dark);

        assert_eq!(resolved.snapshot().colors()[0], WorkingColor::BLACK);
        assert_eq!(resolved.snapshot().colors()[1], WorkingColor::WHITE);
    }

    #[test]
    fn body_lowers_to_a_canvas_leaf_scaling_vertices_to_the_box() {
        use crate::backend::{CanvasSession, CanvasView, SceneFrame};
        use crate::draw::{Command, Instant, MeshColorInterpolation, Paint as DrawPaint};
        use crate::scene::resources::tests::null_resources;

        let env = Environment::new();
        let body = MeshGradient::new(2, 2, vec![working(WorkingColor::WHITE); 4])
            .body(&env)
            .body(&env);
        let native = Box::new(body) as Box<dyn core::any::Any>;
        let mut leaf = *native
            .downcast::<CanvasView>()
            .expect("MeshGradient::body lowers through Canvas to CanvasView");

        let (table, _events) = null_resources();
        let mut session = CanvasSession::new();
        let frame = SceneFrame {
            width: 300.0,
            height: 200.0,
            time: Instant::now(),
        };
        let mut content =
            crate::draw::Content::record(&crate::draw::LayoutSize::new(), |recorder| {
                leaf.record(&mut session, recorder, &table, frame);
            });
        let snapshot = content.snapshot();
        let [Command::Fill { paint, .. }] = snapshot.commands() else {
            panic!(
                "expected one fill command, got {:?}",
                snapshot.commands().len()
            );
        };
        let DrawPaint::Mesh(mesh) = paint else {
            panic!("expected a mesh paint, got {paint:?}");
        };
        assert_eq!((mesh.columns(), mesh.rows()), (1, 1));
        assert_eq!(
            mesh.interpolation_mode(),
            MeshColorInterpolation::Smoothstep
        );
        assert_eq!(
            mesh.points()[3],
            crate::draw::kurbo::Point::new(300.0, 200.0)
        );
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "exactly columns*rows colours")
    )]
    fn a_short_colour_list_is_a_transparent_patch() {
        let resolved = MeshGradient::new(2, 2, vec![working(WorkingColor::BLACK); 3])
            .resolve(&Environment::new());
        let mesh = resolved.snapshot();
        assert_eq!((mesh.columns(), mesh.rows()), (1, 1));
        assert!(
            mesh.colors()
                .iter()
                .all(|color| *color == WorkingColor::TRANSPARENT)
        );
    }

    #[test]
    #[cfg_attr(debug_assertions, should_panic(expected = "at least a 2x2 grid"))]
    fn a_one_column_grid_has_two_columns() {
        let resolved = MeshGradient::new(1, 2, vec![working(WorkingColor::BLACK); 4])
            .resolve(&Environment::new());
        assert_eq!(resolved.snapshot().points().len(), 4);
    }
}
