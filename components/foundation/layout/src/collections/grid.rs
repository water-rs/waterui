//! A two-dimensional layout that arranges views in columns and rows.

use alloc::{vec, vec::Vec};
use core::num::NonZeroUsize;
use nami::{Computed, Signal, SignalExt, collection::Collection};
use num_traits::ToPrimitive;
use waterui_contract::contract_violation;
use waterui_core::{
    Environment, View, backend::ChildSlot, layout::LayoutInvalidationCallback, view::ViewSequence,
    views::ForEach,
};
use waterui_signal::IntoSignalF32;

use crate::{
    Layout, LayoutError, LazyContainer, PlacedSubview, PlacementInput, Point, ProposalSize, Rect,
    Size, StretchAxis, SubView, SubviewPlacement, UnitPoint, ViewDimensions,
    container::FixedContainer,
    scroll::Axis as ScrollAxis,
    stack::{Alignment, HorizontalAlignment, VerticalAlignment},
};

/// Cached measurement for a child during layout
struct ChildMeasurement {
    dimensions: ViewDimensions,
    /// The proposal that produced `dimensions`; it is the proposal the child
    /// is recursively placed with.
    proposal: ProposalSize,
}

struct GridMeasurement {
    measurements: Vec<ChildMeasurement>,
    column_widths: Vec<f32>,
    row_heights: Vec<f32>,
    total_width: f32,
    total_height: f32,
}

/// The core layout engine for a `Grid`.
#[derive(Debug, Clone)]
pub struct GridLayout {
    columns: NonZeroUsize,
    spacing: Computed<Size>,
    alignment: Alignment,
}

impl GridLayout {
    /// Creates a new `GridLayout` with the specified columns, spacing, and alignment.
    #[must_use]
    pub fn new(columns: NonZeroUsize, spacing: Size, alignment: Alignment) -> Self {
        Self {
            columns,
            spacing: Computed::constant(spacing),
            alignment,
        }
    }

    /// Returns the number of columns in this grid layout.
    #[must_use]
    pub const fn columns(&self) -> NonZeroUsize {
        self.columns
    }

    /// Returns the horizontal (`width`) and vertical (`height`) spacing signal.
    #[must_use]
    pub fn spacing(&self) -> Computed<Size> {
        self.spacing.clone()
    }

    /// Returns the alignment used for children inside their grid cells.
    #[must_use]
    pub const fn alignment(&self) -> Alignment {
        self.alignment
    }

    fn measure_grid(
        &self,
        proposed_width: Option<f32>,
        children: &[&dyn SubView],
    ) -> GridMeasurement {
        let num_columns = self.columns.get();
        let num_rows = children.len().div_ceil(num_columns);
        let spacing = self.spacing.snapshot();

        let constrained_width = proposed_width
            .filter(|width| width.is_finite())
            .map(|width| width.max(0.0));

        let mut column_widths = constrained_width.map_or_else(
            || vec![0.0; num_columns],
            |width| vec![grid_column_width(self.columns, width, spacing.width); num_columns],
        );

        if constrained_width.is_none() {
            for (index, child) in children.iter().enumerate() {
                let intrinsic_size = child.measure(ProposalSize::new(None, None)).size;
                if intrinsic_size.width.is_finite() {
                    let column_index = index % num_columns;
                    column_widths[column_index] =
                        column_widths[column_index].max(intrinsic_size.width.max(0.0));
                }
            }
        }

        let measurements: Vec<ChildMeasurement> = children
            .iter()
            .enumerate()
            .map(|(index, child)| {
                let column_index = index % num_columns;
                let child_proposal = ProposalSize::new(Some(column_widths[column_index]), None);
                ChildMeasurement {
                    dimensions: child.measure(child_proposal),
                    proposal: child_proposal,
                }
            })
            .collect();

        let row_heights: Vec<f32> = measurements
            .chunks(num_columns)
            .map(|row_children| {
                row_children
                    .iter()
                    .map(|measurement| measurement.dimensions.size.height)
                    .filter(|height| height.is_finite())
                    .fold(0.0, f32::max)
            })
            .collect();

        let total_height = row_heights.iter().sum::<f32>()
            + spacing.height * usize_to_f32(num_rows.saturating_sub(1));

        let total_width = constrained_width.map_or_else(
            || {
                let used_columns = children.len().min(num_columns);
                let total_spacing = spacing.width * usize_to_f32(used_columns.saturating_sub(1));
                column_widths.iter().take(used_columns).sum::<f32>() + total_spacing
            },
            |width| width.max(0.0),
        );

        GridMeasurement {
            measurements,
            column_widths,
            row_heights,
            total_width,
            total_height,
        }
    }
}

#[allow(clippy::cast_precision_loss)]
impl Layout for GridLayout {
    /// A grid relays the union of its children's stretch claims. It has no
    /// main axis of its own, so axis-relative claims resolve the way they do
    /// for its cells: `MainAxis` claims nothing, `CrossAxis` fills
    /// horizontally.
    fn stretch_axis(&self, children: &[StretchAxis]) -> StretchAxis {
        crate::stack::axisless_stretch_union(children)
    }

    fn size_that_fits(&self, proposal: ProposalSize, children: &[&dyn SubView]) -> Size {
        // An empty grid has no rows, so its height collapses — but it still
        // answers the proposal width like a populated one.
        let measurement = self.measure_grid(proposal.width, children);
        Size::new(measurement.total_width, measurement.total_height)
    }

    /// The grid block anchored top-leading, where `place` starts its rows.
    /// The grid's alignment aligns cells inside their cells; it never moves
    /// the block.
    fn resolve_extent(
        &self,
        input: PlacementInput,
        _children: &[&dyn SubView],
    ) -> Result<Rect, LayoutError> {
        Ok(input.bounds.align(input.extent()?, UnitPoint::TOP_LEADING))
    }

    fn place(
        &self,
        bounds: Rect,
        proposal: ProposalSize,
        children: &[&dyn SubView],
    ) -> Vec<SubviewPlacement> {
        if children.is_empty() {
            return vec![];
        }

        let num_columns = self.columns.get();
        let spacing = self.spacing.snapshot();
        let measurement = self.measure_grid(proposal.width, children);

        let mut placements = Vec::with_capacity(children.len());
        let mut cursor_y = bounds.y();

        for (row_index, row_measurements) in
            measurement.measurements.chunks(num_columns).enumerate()
        {
            let row_height = measurement
                .row_heights
                .get(row_index)
                .copied()
                .unwrap_or(0.0);
            let mut cursor_x = bounds.x();

            for (column_index, child_measurement) in row_measurements.iter().enumerate() {
                let column_width = measurement
                    .column_widths
                    .get(column_index)
                    .copied()
                    .unwrap_or(0.0);
                let cell_frame = Rect::new(
                    Point::new(cursor_x, cursor_y),
                    Size::new(column_width, row_height),
                );
                let child_frame =
                    align_child_in_cell(cell_frame, &child_measurement.dimensions, self.alignment);
                placements.push(SubviewPlacement::new(
                    child_frame,
                    child_measurement.proposal,
                ));

                cursor_x += column_width + spacing.width;
            }

            cursor_y += row_height + spacing.height;
        }

        placements
    }

    fn explicit_horizontal(
        &self,
        alignment: HorizontalAlignment,
        _bounds: Rect,
        children: &[PlacedSubview<'_>],
    ) -> Option<f32> {
        if alignment == self.alignment.horizontal() {
            return children
                .iter()
                .filter_map(|child| child.explicit_horizontal(alignment))
                .min_by(f32::total_cmp);
        }
        None
    }

    fn explicit_vertical(
        &self,
        alignment: VerticalAlignment,
        _bounds: Rect,
        children: &[PlacedSubview<'_>],
    ) -> Option<f32> {
        if alignment == VerticalAlignment::LastBaseline {
            return children
                .iter()
                .filter_map(|child| child.explicit_vertical(alignment))
                .max_by(f32::total_cmp);
        }
        if alignment == VerticalAlignment::FirstBaseline || alignment == self.alignment.vertical() {
            return children
                .iter()
                .filter_map(|child| child.explicit_vertical(alignment))
                .min_by(f32::total_cmp);
        }
        None
    }

    fn watch_invalidation(
        &self,
        invalidate: LayoutInvalidationCallback,
    ) -> Vec<nami::watcher::BoxWatcherGuard> {
        vec![nami::Signal::watch(&self.spacing, move |_| invalidate())]
    }
}

fn usize_to_f32(value: usize) -> f32 {
    value
        .to_f32()
        .expect("GridLayout: index must be representable as f32")
}

#[allow(clippy::cast_precision_loss)]
fn grid_column_width(columns: NonZeroUsize, total_width: f32, horizontal_spacing: f32) -> f32 {
    let num_columns = columns.get();
    let total_spacing = horizontal_spacing * usize_to_f32(num_columns.saturating_sub(1));
    ((total_width.max(0.0) - total_spacing) / usize_to_f32(num_columns)).max(0.0)
}

fn align_child_in_cell(
    cell_frame: Rect,
    dimensions: &ViewDimensions,
    alignment: Alignment,
) -> Rect {
    let child_width = if dimensions.size.width.is_infinite() {
        cell_frame.width()
    } else {
        dimensions.size.width
    };
    let child_height = if dimensions.size.height.is_infinite() {
        cell_frame.height()
    } else {
        dimensions.size.height
    };

    let child_size = Size::new(child_width, child_height);
    let mut adjusted_dimensions = dimensions.clone();
    adjusted_dimensions.size = child_size;

    let horizontal = alignment.horizontal();
    let target_x = if horizontal == HorizontalAlignment::Leading {
        0.0
    } else if horizontal == HorizontalAlignment::Trailing {
        cell_frame.width()
    } else if horizontal == HorizontalAlignment::Center {
        cell_frame.width() * 0.5
    } else {
        adjusted_dimensions
            .horizontal(horizontal)
            .clamp(0.0, child_size.width)
    };
    let child_x = cell_frame.x() + target_x
        - adjusted_dimensions
            .horizontal(horizontal)
            .clamp(0.0, child_size.width);

    let vertical = alignment.vertical();
    let target_y = if vertical == VerticalAlignment::Top {
        0.0
    } else if vertical == VerticalAlignment::Bottom {
        cell_frame.height()
    } else if vertical == VerticalAlignment::Center {
        cell_frame.height() * 0.5
    } else {
        adjusted_dimensions
            .vertical(vertical)
            .clamp(0.0, child_size.height)
    };
    let child_y = cell_frame.y() + target_y
        - adjusted_dimensions
            .vertical(vertical)
            .clamp(0.0, child_size.height);

    Rect::new(Point::new(child_x, child_y), child_size)
}

/// Virtualization configuration resolved from a [`GridLayout`] inside a
/// [`LazyContainer`](crate::container::LazyContainer).
#[derive(Debug, Clone)]
pub struct LazyGridConfig {
    /// Number of columns per row.
    pub columns: NonZeroUsize,
    /// Horizontal (`width`) and vertical (`height`) spacing between cells.
    pub spacing: Computed<Size>,
    /// Alignment of each cell inside its grid cell bounds.
    pub alignment: Alignment,
}

impl LazyGridConfig {
    /// Resolves and sanitizes `(horizontal_spacing, vertical_spacing)` from the spacing signal.
    #[must_use]
    pub fn resolved_spacing(&self) -> (f32, f32) {
        let spacing = self.spacing.snapshot();
        let sanitize = |value: f32, axis: &str| {
            if value.is_finite() && value >= 0.0 {
                value
            } else {
                contract_violation!(
                    "virtualized grid {axis} spacing {value} must be finite and non-negative; using 0.0"
                );
                0.0
            }
        };
        (
            sanitize(spacing.width, "horizontal"),
            sanitize(spacing.height, "vertical"),
        )
    }

    /// Computes the equal width of each column for a container width and horizontal spacing.
    #[must_use]
    pub fn column_width(&self, total_width: f32, horizontal_spacing: f32) -> f32 {
        grid_column_width(self.columns, total_width, horizontal_spacing)
    }

    /// Places a cell at `column_index` in a row starting at `row_origin`.
    #[must_use]
    pub fn place_cell(
        &self,
        column_index: usize,
        row_origin: Point,
        column_width: f32,
        row_height: f32,
        horizontal_spacing: f32,
        dimensions: &ViewDimensions,
    ) -> Rect {
        let cell_x =
            row_origin.x + usize_to_f32(column_index) * (column_width + horizontal_spacing);
        let cell_frame = Rect::new(
            Point::new(cell_x, row_origin.y),
            Size::new(column_width, row_height),
        );
        align_child_in_cell(cell_frame, dimensions, self.alignment)
    }
}

/// Resolves a layout to a [`LazyGridConfig`] when it is a [`GridLayout`].
#[must_use]
pub fn lazy_grid_config(layout: &dyn Layout) -> Option<LazyGridConfig> {
    (layout as &dyn core::any::Any)
        .downcast_ref::<GridLayout>()
        .map(|grid| LazyGridConfig {
            columns: grid.columns,
            spacing: grid.spacing.clone(),
            alignment: grid.alignment,
        })
}

/// Resolves a layout to a virtualized grid configuration only when
/// `virtualize_axes` permits vertical scrolling.
#[must_use]
pub fn lazy_grid_config_for(
    layout: &dyn Layout,
    virtualize_axes: Option<ScrollAxis>,
) -> Option<LazyGridConfig> {
    let virtualize_axes = virtualize_axes?;
    if !virtualize_axes.allows_vertical() {
        return None;
    }
    lazy_grid_config(layout)
}

//=============================================================================
// 2. View DSL (Grid and GridRow)
//=============================================================================

/// A data-carrying struct that represents a single row in a `Grid`.
/// It does not implement `View` itself; it is consumed by the `Grid`.
///
/// A row holds at most as many views as the grid has columns; a shorter row
/// leaves its trailing cells empty.
#[derive(Debug)]
pub struct GridRow<S> {
    pub(crate) contents: S,
}

impl<S: ViewSequence> GridRow<S> {
    /// Creates a new `GridRow` with the given contents.
    pub const fn new(contents: S) -> Self {
        Self { contents }
    }
}

/// The rows of a [`Grid`]: a tuple, an array or a `Vec` of [`GridRow`]s.
pub trait GridRows: 'static {
    /// How many rows there are.
    fn row_count(&self) -> usize;

    /// How many cells the rows hold, before padding.
    fn cell_count(&self) -> usize;

    /// Appends each row's cells to `cells`, the row at `first_index` first,
    /// each row but the grid's last followed by empty cells up to the next
    /// multiple of `columns`.
    fn push_rows<S: ChildSlot>(self, first_index: usize, grid: GridShape, cells: &mut Vec<S>);
}

/// The number of columns and rows a [`Grid`] lays its cells out in.
#[derive(Debug, Clone, Copy)]
pub struct GridShape {
    columns: usize,
    rows: usize,
}

impl<S: ViewSequence> GridRow<S> {
    /// Appends the row's cells, then the empty cells that close it unless
    /// it is the grid's last row.
    ///
    /// `GridLayout` assigns cells to rows by position, so each row's
    /// children are followed by empty cells up to the next row boundary: a
    /// short row leaves its trailing cells empty and the next row still
    /// starts in column 0 (docs/layout-spec.md §5). The last row needs no
    /// padding, since no row follows it.
    fn push_cells<C: ChildSlot>(self, index: usize, grid: GridShape, cells: &mut Vec<C>) {
        let len = self.contents.len();
        if len > grid.columns {
            // The overflow wraps onto further rows of its own, which the
            // padding below closes, so later rows keep their cells.
            contract_violation!(
                "GridRow {index} has {len} cells but the grid has {} columns",
                grid.columns
            );
        }
        self.contents.push_slots(cells);
        if index + 1 < grid.rows {
            let padding = len.next_multiple_of(grid.columns) - len;
            cells.extend(core::iter::repeat_with(|| C::from_view(())).take(padding));
        }
    }
}

impl<S: ViewSequence> GridRows for Vec<GridRow<S>> {
    fn row_count(&self) -> usize {
        self.len()
    }

    fn cell_count(&self) -> usize {
        self.iter().map(|row| row.contents.len()).sum()
    }

    fn push_rows<C: ChildSlot>(self, first_index: usize, grid: GridShape, cells: &mut Vec<C>) {
        for (offset, row) in self.into_iter().enumerate() {
            row.push_cells(first_index + offset, grid, cells);
        }
    }
}

impl<S: ViewSequence, const N: usize> GridRows for [GridRow<S>; N] {
    fn row_count(&self) -> usize {
        N
    }

    fn cell_count(&self) -> usize {
        self.iter().map(|row| row.contents.len()).sum()
    }

    fn push_rows<C: ChildSlot>(self, first_index: usize, grid: GridShape, cells: &mut Vec<C>) {
        for (offset, row) in self.into_iter().enumerate() {
            row.push_cells(first_index + offset, grid, cells);
        }
    }
}

macro_rules! impl_grid_rows {
    ($($ty:ident),*) => {
        #[allow(non_snake_case, unused_variables, unused_mut, unused_assignments)]
        impl<$($ty: ViewSequence),*> GridRows for ($(GridRow<$ty>,)*) {
            fn row_count(&self) -> usize {
                let rows: &[&str] = &[$(stringify!($ty)),*];
                rows.len()
            }

            fn cell_count(&self) -> usize {
                let ($($ty,)*) = self;
                0 $(+ $ty.contents.len())*
            }

            fn push_rows<C: ChildSlot>(self, first_index: usize, grid: GridShape, cells: &mut Vec<C>) {
                let ($($ty,)*) = self;
                let mut index = first_index;
                $(
                    $ty.push_cells(index, grid, cells);
                    index += 1;
                )*
            }
        }
    };
}

waterui_core::tuples!(impl_grid_rows);

/// A grid's rows as the one sequence of cells its layout places.
#[derive(Debug)]
struct GridCells<R> {
    rows: R,
    columns: usize,
}

impl<R: GridRows> ViewSequence for GridCells<R> {
    fn len(&self) -> usize {
        // An upper bound: rows are padded to whole rows of `columns`.
        self.rows.cell_count() + self.rows.row_count() * self.columns
    }

    fn push_slots<S: ChildSlot>(self, slots: &mut Vec<S>) {
        let grid = GridShape {
            columns: self.columns,
            rows: self.rows.row_count(),
        };
        self.rows.push_rows(0, grid, slots);
    }
}

/// A view that arranges content in rows and columns.
///
/// ![Grid](https://raw.githubusercontent.com/water-rs/waterui/dev/docs/illustrations/grid.svg)
///
/// Use a `Grid` to create a two-dimensional layout. You define the number of columns,
/// and the grid automatically arranges your content into rows.
///
/// ```rust
/// # use waterui::prelude::*;
/// # fn table() -> impl View {
/// grid(2, [
///     grid_row((text("A1"), text("A2"))),
///     grid_row((text("B1"), text("B2"))),
/// ])
/// # }
/// ```
///
/// Customize spacing and alignment:
///
/// ```rust
/// # use waterui::layout::grid::{Grid, GridRow};
/// # use waterui::prelude::*;
/// # use waterui::text::Text;
/// # fn gallery(rows: Vec<GridRow<(Text, Text, Text)>>) -> impl View {
/// Grid::new(3, rows)
///     .spacing(16.0)
///     .alignment(Alignment::Leading)
/// # }
/// ```
///
/// The grid sizes columns equally based on available width, and row heights
/// are determined by the tallest item in each row.
#[derive(Debug)]
pub struct Grid<R> {
    layout: GridLayout,
    rows: R,
    horizontal_spacing: Computed<f32>,
    vertical_spacing: Computed<f32>,
    virtualize_axes: Option<ScrollAxis>,
}

fn non_zero_columns(columns: usize) -> NonZeroUsize {
    NonZeroUsize::new(columns).unwrap_or_else(|| {
        contract_violation!("Grid columns must be greater than 0; using 1 column");
        NonZeroUsize::MIN
    })
}

impl<R: GridRows> Grid<R> {
    /// Creates a new Grid.
    ///
    /// - `columns`: The number of columns in the grid. Must be greater than 0;
    ///   0 is a contract violation — a debug build panics, a release build
    ///   logs it and uses 1 column.
    /// - `rows`: A tuple, array or `Vec` of [`GridRow`]s.
    pub fn new(columns: usize, rows: R) -> Self {
        let columns = non_zero_columns(columns);
        let default_spacing = Computed::constant(8.0);
        Self {
            layout: GridLayout::new(
                columns,
                Size::new(8.0, 8.0), // Default spacing
                Alignment::Center,   // Default alignment
            ),
            rows,
            horizontal_spacing: default_spacing.clone(),
            vertical_spacing: default_spacing,
            virtualize_axes: None,
        }
    }
}

impl<C, F, V> Grid<ForEach<C, F, V>>
where
    C: Collection + Clone,
    C::Item: Clone,
    F: 'static + Fn(C::Item) -> V,
    V: View,
{
    /// Creates a reactive, virtualized grid by iterating over `data` and
    /// generating each cell with `builder`.
    ///
    /// Cells take their identity from `data`: an array or static slice
    /// identifies each cell by its index, and a reactive `List` of
    /// `Identifiable` items by each item's id. Inside a vertical
    /// [`ScrollView`](crate::scroll::ScrollView), cells virtualize by row
    /// unless [`eager`](Self::eager) is called.
    pub fn for_each(columns: usize, data: C, builder: F) -> Self {
        let columns = non_zero_columns(columns);
        let default_spacing = Computed::constant(8.0);
        Self {
            layout: GridLayout::new(
                columns,
                Size::new(8.0, 8.0), // Default spacing
                Alignment::Center,   // Default alignment
            ),
            rows: ForEach::new(data, builder),
            horizontal_spacing: default_spacing.clone(),
            vertical_spacing: default_spacing,
            virtualize_axes: Some(ScrollAxis::Vertical),
        }
    }

    /// Opts out of viewport virtualization and materializes every cell
    /// eagerly even when enclosed by a vertical
    /// [`ScrollView`](crate::scroll::ScrollView).
    #[must_use]
    pub const fn eager(mut self) -> Self {
        self.virtualize_axes = None;
        self
    }
}

impl<R> Grid<R> {
    fn sync_spacing(&mut self) {
        let horizontal = self.horizontal_spacing.clone();
        let vertical = self.vertical_spacing.clone();
        self.layout.spacing = horizontal
            .zip(&vertical)
            .map(|(width, height)| Size::new(width, height))
            .computed();
    }

    /// Sets the horizontal and vertical spacing for the grid.
    ///
    /// Accepts any numeric literal or signal of f32. Signal changes invalidate
    /// only this grid's native layout.
    #[must_use]
    pub fn spacing(mut self, spacing: impl IntoSignalF32) -> Self {
        let spacing = spacing.into_signal_f32().computed();
        self.horizontal_spacing = spacing.clone();
        self.vertical_spacing = spacing.clone();
        self.layout.spacing = spacing
            .map(|spacing| Size::new(spacing, spacing))
            .computed();
        self
    }

    /// Sets the horizontal spacing between columns in the grid.
    ///
    /// Accepts any numeric literal or signal of f32, preserving the current
    /// vertical spacing.
    #[must_use]
    pub fn horizontal_spacing(mut self, spacing: impl IntoSignalF32) -> Self {
        self.horizontal_spacing = spacing.into_signal_f32().computed();
        self.sync_spacing();
        self
    }

    /// Sets the vertical spacing between rows in the grid.
    ///
    /// Accepts any numeric literal or signal of f32, preserving the current
    /// horizontal spacing.
    #[must_use]
    pub fn vertical_spacing(mut self, spacing: impl IntoSignalF32) -> Self {
        self.vertical_spacing = spacing.into_signal_f32().computed();
        self.sync_spacing();
        self
    }

    /// Sets the alignment for children within their cells. An [`Alignment`] or one of the
    /// tokens (`Leading`, `TopTrailing`, `Center`, …).
    #[must_use]
    pub fn alignment(mut self, alignment: impl Into<Alignment>) -> Self {
        self.layout.alignment = alignment.into();
        self
    }

    crate::alignment::two_dimensional_alignment_methods!();
}

impl<R: GridRows> View for Grid<R> {
    fn body(self, _env: &Environment) -> impl View {
        let columns = self.layout.columns.get();
        FixedContainer::new(
            self.layout,
            GridCells {
                rows: self.rows,
                columns,
            },
        )
    }
}

impl<C, F, V> View for Grid<ForEach<C, F, V>>
where
    C: Collection + Clone,
    C::Item: Clone,
    F: 'static + Fn(C::Item) -> V,
    V: View,
{
    fn body(self, env: &Environment) -> impl View {
        let virtualize_axes = self.virtualize_axes.and_then(|axes| {
            env.get::<ScrollAxis>()
                .and_then(|scroll_axis| scroll_axis.intersect(axes))
        });
        LazyContainer::new(self.layout, self.rows).virtualize(virtualize_axes)
    }
}

/// Creates a new grid with the specified number of columns and rows.
///
/// This is a convenience function that creates a `Grid` with default spacing and alignment.
///
/// # Panics
///
/// Panics if `columns` is 0.
pub fn grid<R: GridRows>(columns: usize, rows: R) -> Grid<R> {
    Grid::new(columns, rows)
}

/// Creates a new grid row containing the specified views.
///
/// This is a convenience function for creating `GridRow` instances.
pub const fn grid_row<S: ViewSequence>(contents: S) -> GridRow<S> {
    GridRow::new(contents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LayoutError, ResolvedExtent, StretchAxis};
    use core::num::NonZeroUsize;

    struct MockSubView {
        size: Size,
    }

    impl SubView for MockSubView {
        fn resolve_extent(
            &self,
            bounds: Rect,
            proposal: ProposalSize,
        ) -> Result<ResolvedExtent, LayoutError> {
            ResolvedExtent::centred(bounds, self.measure(proposal).size)
        }
        fn measure(&self, _proposal: ProposalSize) -> ViewDimensions {
            ViewDimensions::new(self.size)
        }
        fn stretch_axis(&self) -> StretchAxis {
            StretchAxis::None
        }
        fn priority(&self) -> i32 {
            0
        }
    }

    struct StretchingSubView {
        size: Size,
    }

    impl SubView for StretchingSubView {
        fn resolve_extent(
            &self,
            bounds: Rect,
            proposal: ProposalSize,
        ) -> Result<ResolvedExtent, LayoutError> {
            ResolvedExtent::centred(bounds, self.measure(proposal).size)
        }
        fn measure(&self, _proposal: ProposalSize) -> ViewDimensions {
            ViewDimensions::new(self.size)
        }
        fn stretch_axis(&self) -> StretchAxis {
            StretchAxis::Both
        }
        fn priority(&self) -> i32 {
            0
        }
    }

    #[test]
    #[cfg_attr(
        debug_assertions,
        should_panic(expected = "Grid columns must be greater than 0")
    )]
    fn a_zero_column_grid_uses_one_column() {
        let grid = Grid::new(0, Vec::<GridRow<()>>::new());
        assert_eq!(grid.layout.columns.get(), 1);
    }

    #[test]
    fn grid_relays_live_child_stretch() {
        // A grid has no main axis of its own; §3 requires it to relay the
        // union of its children's stretch. A filling cell must therefore
        // stretch the grid's root frame to the window.
        let layout = GridLayout::new(
            NonZeroUsize::new(1).unwrap(),
            Size::zero(),
            Alignment::Center,
        );

        let child = StretchingSubView {
            size: Size::new(20.0, 10.0),
        };
        let children: Vec<&dyn SubView> = vec![&child];

        let proposal = ProposalSize::new(Some(100.0), Some(80.0));
        assert_eq!(
            layout.size_that_fits(proposal, &children),
            Size::new(100.0, 10.0),
            "the grid answers the proposal width and the row's intrinsic height"
        );

        let axes: Vec<StretchAxis> = children.iter().map(|child| child.stretch_axis()).collect();
        assert_eq!(
            layout.stretch_axis(&axes),
            StretchAxis::Both,
            "the union of the children's claims"
        );

        // The root is placed at its answer stretched on declared axes:
        // 100x10 stretched on both is the whole 100x80 window. Rows keep
        // their intrinsic height, so the cell still lands at (40,0,20,10).
        let placements = layout.place(
            Rect::new(Point::zero(), Size::new(100.0, 80.0)),
            proposal,
            &children,
        );
        assert_eq!(
            placements[0].frame,
            Rect::new(Point::new(40.0, 0.0), Size::new(20.0, 10.0))
        );
    }

    #[test]
    fn empty_grid_retains_finite_width() {
        // A grid answers the proposal width; with no cells there are no
        // rows, so the height collapses but the finite width survives.
        let layout = GridLayout::new(
            NonZeroUsize::new(2).unwrap(),
            Size::zero(),
            Alignment::Center,
        );
        let children: Vec<&dyn SubView> = vec![];

        for (proposal, expected) in [
            (ProposalSize::new(Some(0.0), Some(40.0)), Size::zero()),
            (
                ProposalSize::new(Some(100.0), Some(40.0)),
                Size::new(100.0, 0.0),
            ),
            (ProposalSize::UNSPECIFIED, Size::zero()),
        ] {
            assert_eq!(layout.size_that_fits(proposal, &children), expected);
            assert!(
                layout
                    .place(Rect::from_size(expected), proposal, &children)
                    .is_empty(),
                "an empty grid places no children"
            );
        }
    }

    #[test]
    fn test_grid_size_2x2() {
        let layout = GridLayout::new(
            NonZeroUsize::new(2).unwrap(),
            Size::new(10.0, 10.0),
            Alignment::Center,
        );

        let mut child1 = MockSubView {
            size: Size::new(50.0, 30.0),
        };
        let mut child2 = MockSubView {
            size: Size::new(50.0, 40.0),
        };
        let mut child3 = MockSubView {
            size: Size::new(50.0, 20.0),
        };
        let mut child4 = MockSubView {
            size: Size::new(50.0, 50.0),
        };

        let children: Vec<&dyn SubView> = vec![&mut child1, &mut child2, &mut child3, &mut child4];

        let size = layout.size_that_fits(ProposalSize::new(Some(200.0), None), &children);

        // Width is parent-proposed
        assert!((size.width - 200.0).abs() < f32::EPSILON);
        // Height: row1 max(30, 40) + spacing + row2 max(20, 50) = 40 + 10 + 50 = 100
        assert!((size.height - 100.0).abs() < f32::EPSILON);
    }

    #[test]
    fn test_grid_placement_bounded_proposal() {
        let layout = GridLayout::new(
            NonZeroUsize::new(2).unwrap(),
            Size::new(10.0, 10.0),
            Alignment::TopLeading,
        );

        let mut child1 = MockSubView {
            size: Size::new(40.0, 30.0),
        };
        let mut child2 = MockSubView {
            size: Size::new(40.0, 30.0),
        };

        let children: Vec<&dyn SubView> = vec![&mut child1, &mut child2];

        let bounds = Rect::new(Point::new(0.0, 0.0), Size::new(100.0, 100.0));
        let proposal = ProposalSize::new(Some(bounds.width()), Some(bounds.height()));
        let placements = layout.place(bounds, proposal, &children);

        // Column width: (100 - 10) / 2 = 45
        // Child 1 at (0, 0)
        assert!((placements[0].frame.x() - 0.0).abs() < f32::EPSILON);
        assert!((placements[0].frame.y() - 0.0).abs() < f32::EPSILON);

        // Child 2 at (45 + 10, 0) = (55, 0)
        assert!((placements[1].frame.x() - 55.0).abs() < f32::EPSILON);
        assert!((placements[1].frame.y() - 0.0).abs() < f32::EPSILON);
    }

    #[test]
    fn test_grid_intrinsic_width_when_unconstrained() {
        let layout = GridLayout::new(
            NonZeroUsize::new(2).unwrap(),
            Size::new(10.0, 10.0),
            Alignment::Center,
        );

        let mut child1 = MockSubView {
            size: Size::new(30.0, 20.0),
        };
        let mut child2 = MockSubView {
            size: Size::new(50.0, 25.0),
        };
        let mut child3 = MockSubView {
            size: Size::new(40.0, 35.0),
        };
        let mut child4 = MockSubView {
            size: Size::new(20.0, 30.0),
        };

        let children: Vec<&dyn SubView> = vec![&mut child1, &mut child2, &mut child3, &mut child4];

        let size = layout.size_that_fits(ProposalSize::new(None, None), &children);

        // Column 0 max width: max(30, 40) = 40
        // Column 1 max width: max(50, 20) = 50
        // Total width = 40 + 10 + 50 = 100
        assert!((size.width - 100.0).abs() < f32::EPSILON);
        // Row 0 max height = 25, row 1 max height = 35, plus one vertical spacing (10)
        assert!((size.height - 70.0).abs() < f32::EPSILON);
    }

    #[test]
    fn test_grid_placement_with_infinite_bounds_uses_intrinsic_width() {
        let layout = GridLayout::new(
            NonZeroUsize::new(2).unwrap(),
            Size::new(10.0, 10.0),
            Alignment::TopLeading,
        );

        let mut child1 = MockSubView {
            size: Size::new(40.0, 20.0),
        };
        let mut child2 = MockSubView {
            size: Size::new(20.0, 20.0),
        };

        let children: Vec<&dyn SubView> = vec![&mut child1, &mut child2];

        let bounds = Rect::new(Point::new(5.0, 7.0), Size::new(f32::INFINITY, 100.0));
        let proposal = ProposalSize::new(Some(f32::INFINITY), Some(100.0));
        let placements = layout.place(bounds, proposal, &children);

        assert_eq!(placements.len(), 2);
        assert!((placements[0].frame.x() - 5.0).abs() < f32::EPSILON);
        assert!((placements[0].frame.y() - 7.0).abs() < f32::EPSILON);
        assert!((placements[0].frame.width() - 40.0).abs() < f32::EPSILON);
        assert!((placements[1].frame.x() - 55.0).abs() < f32::EPSILON);
        assert!((placements[1].frame.y() - 7.0).abs() < f32::EPSILON);
        assert!((placements[1].frame.width() - 20.0).abs() < f32::EPSILON);
    }

    #[test]
    fn separate_horizontal_and_vertical_spacing_builders_update_both_forms() {
        use nami::Binding;
        use waterui_core::{AnyView, Native};

        let static_grid = grid(2, [grid_row(((), ())), grid_row(((), ()))])
            .horizontal_spacing(4.0)
            .vertical_spacing(12.0);
        assert_eq!(
            static_grid.layout.spacing().snapshot(),
            Size::new(4.0, 12.0)
        );

        // `.horizontal_spacing` preserves an earlier `.spacing` on the vertical axis.
        let overridden = grid(2, [grid_row(((), ()))])
            .spacing(16.0)
            .horizontal_spacing(4.0);
        assert_eq!(overridden.layout.spacing().snapshot(), Size::new(4.0, 16.0));

        // Reactive signals flow through both horizontal and vertical spacing builders.
        let h = Binding::f32(6.0);
        let v = Binding::f32(14.0);
        let reactive = Grid::for_each(3, [0_usize, 1, 2, 3], |_| ())
            .horizontal_spacing(h.clone())
            .vertical_spacing(v.clone());
        assert_eq!(reactive.layout.spacing().snapshot(), Size::new(6.0, 14.0));
        h.set(10.0);
        v.set(22.0);
        assert_eq!(reactive.layout.spacing().snapshot(), Size::new(10.0, 22.0));

        // Static form still produces a FixedContainer with GridLayout.
        let body = AnyView::new(
            static_grid
                .body(&Environment::new())
                .body(&Environment::new()),
        );
        assert!(
            body.downcast::<Native<FixedContainer<Vec<AnyView>>>>()
                .is_ok(),
            "static grid lowers to FixedContainer"
        );
    }

    #[test]
    fn lazy_grid_config_for_gates_by_scroll_axis() {
        let layout = GridLayout::new(
            NonZeroUsize::new(3).unwrap(),
            Size::new(4.0, 12.0),
            Alignment::TopLeading,
        );
        let vertical = lazy_grid_config_for(&layout, Some(ScrollAxis::Vertical))
            .expect("vertical scroll enables grid virtualization");
        assert_eq!(vertical.columns.get(), 3);
        assert_eq!(vertical.spacing.snapshot(), Size::new(4.0, 12.0));
        assert_eq!(vertical.alignment, Alignment::TopLeading);

        assert!(lazy_grid_config_for(&layout, Some(ScrollAxis::All)).is_some());
        assert!(lazy_grid_config_for(&layout, Some(ScrollAxis::Horizontal)).is_none());
        assert!(lazy_grid_config_for(&layout, None).is_none());
    }

    #[test]
    fn grid_for_each_virtualizes_only_inside_vertical_scroll_unless_eager() {
        use waterui_core::{AnyView, Native};

        let mut vertical_env = Environment::new();
        vertical_env.insert(ScrollAxis::Vertical);
        let mut horizontal_env = Environment::new();
        horizontal_env.insert(ScrollAxis::Horizontal);

        let virtualized = AnyView::new(
            Grid::for_each(3, [0_usize, 1, 2], |_| ())
                .horizontal_spacing(4.0)
                .vertical_spacing(12.0)
                .body(&vertical_env)
                .body(&vertical_env),
        )
        .downcast::<Native<LazyContainer<AnyView>>>()
        .expect("Grid::for_each lowers to LazyContainer")
        .into_inner();
        assert_eq!(virtualized.virtualize_axes(), Some(ScrollAxis::Vertical));
        let (layout, _) = virtualized.into_inner();
        let grid_cfg = lazy_grid_config(&*layout).expect("LazyContainer retains GridLayout");
        assert_eq!(grid_cfg.columns.get(), 3);
        assert_eq!(grid_cfg.spacing.snapshot(), Size::new(4.0, 12.0));

        let unscrolled = AnyView::new(
            Grid::for_each(3, [0_usize, 1, 2], |_| ())
                .body(&Environment::new())
                .body(&Environment::new()),
        )
        .downcast::<Native<LazyContainer<AnyView>>>()
        .expect("unscrolled Grid::for_each lowers to LazyContainer")
        .into_inner();
        assert_eq!(unscrolled.virtualize_axes(), None);

        let horizontal = AnyView::new(
            Grid::for_each(3, [0_usize, 1, 2], |_| ())
                .body(&horizontal_env)
                .body(&horizontal_env),
        )
        .downcast::<Native<LazyContainer<AnyView>>>()
        .expect("horizontal Grid::for_each lowers to LazyContainer")
        .into_inner();
        assert_eq!(horizontal.virtualize_axes(), None);

        let eager = AnyView::new(
            Grid::for_each(3, [0_usize, 1, 2], |_| ())
                .eager()
                .body(&vertical_env)
                .body(&vertical_env),
        )
        .downcast::<Native<LazyContainer<AnyView>>>()
        .expect("eager Grid::for_each lowers to LazyContainer")
        .into_inner();
        assert_eq!(eager.virtualize_axes(), None);

        // Direct LazyContainer::new(GridLayout, ...) defaults to vertical virtualization.
        let direct = LazyContainer::new(
            GridLayout::new(
                NonZeroUsize::new(4).unwrap(),
                Size::new(8.0, 8.0),
                Alignment::Center,
            ),
            waterui_core::views::ForEach::new([0_usize, 1], |_| ()),
        );
        assert_eq!(direct.virtualize_axes(), Some(ScrollAxis::Vertical));
    }
}
