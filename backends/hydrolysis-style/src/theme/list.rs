//! The list look of the theme contract (water-rs/waterui#1434): what a theme
//! returns for a list ([`ListLook`]).
//!
//! Hydrolysis measures, places and hit-tests a list from the look's
//! [`ListMetrics`] and records its row, separator and lifted-row surfaces,
//! and the dismiss background revealed by a swipe, from the look's parts.
//! The move and delete controls are [`Chrome`]s, realized like every other
//! chrome. A swipe or a reorder drag moves the row's layer and the dismiss
//! background's one [`Driven`](super::Driven) value as live operands, so
//! neither records a row again; the look's [`ListGestures`] say how far and
//! how a row travels.

use std::rc::Rc;

use cherenkov_record::Recorder;
use kurbo::Rect;
use waterui_animation::animation::Animation;
use waterui_controls::list::ListStyle;
use waterui_core::layout::LayoutDirection;

use super::look::record_at_rest;
use super::look::{Custom, CustomPart, DrivenSet};
use super::{Chrome, ListMetrics};

/// What Hydrolysis asks a theme's [`list`](super::WidgetTheme::list) look
/// for: everything structural about one list.
///
/// A spec change requests the look again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListSpec {
    direction: LayoutDirection,
    style: ListStyle,
}

/// Layout metrics for a key/value [`ListRowConfig`](waterui_controls::list::ListRowConfig).
///
/// The enclosing list already supplies row insets, so these metrics govern only
/// the internal spacing between the row's label and value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListRowLayoutMetrics {
    /// Horizontal gap between the label and value in inline row layout.
    pub inline_spacing: f32,
    /// Vertical gap between the label and value in detail row layout.
    pub detail_spacing: f32,
}

impl Default for ListRowLayoutMetrics {
    fn default() -> Self {
        Self {
            inline_spacing: 12.0,
            detail_spacing: 6.0,
        }
    }
}

impl ListSpec {
    /// The spec of a list laid out `direction` with [`ListStyle::Automatic`].
    #[must_use]
    pub const fn new(direction: LayoutDirection) -> Self {
        Self {
            direction,
            style: ListStyle::Automatic,
        }
    }

    /// Sets the list's resolved presentation [`ListStyle`].
    #[must_use]
    pub const fn with_style(mut self, style: ListStyle) -> Self {
        self.style = style;
        self
    }

    /// The layout direction the list is laid out in.
    #[must_use]
    pub const fn direction(&self) -> LayoutDirection {
        self.direction
    }

    /// The list's resolved presentation style.
    #[must_use]
    pub const fn style(&self) -> ListStyle {
        self.style
    }
}

/// How a row's swipe and reorder drag are recognized and settle.
#[derive(Debug, Clone, PartialEq)]
pub struct ListGestures {
    /// The fraction of a row's width a swipe must cross, on release, to
    /// dismiss the row.
    pub swipe_threshold: f32,
    /// The fraction of a slot a reorder drag must cross to step the lifted
    /// row over its neighbour: `0.5` steps at the slot's midpoint.
    pub reorder_threshold: f32,
    /// The distance, in points, the pointer travels before a row drag is
    /// recognized; a row can be tapped at all only because a press shorter
    /// than this is no drag.
    pub slop: f32,
    /// The animation a released swipe springs back with, and the rows a
    /// reorder drag displaces slide with.
    pub settle: Animation,
}

/// The swipe-to-dismiss background of a list row.
#[derive(Clone)]
struct DismissBackground {
    part: Rc<dyn CustomPart<f64>>,
}

/// Which rows in a list draw a bottom separator hairline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ListSeparatorMode {
    /// Draw separators under every row.
    #[default]
    All,
    /// Draw separators between rows of the same section, omitting each section's final row.
    WithinSection,
    /// Draw no row separators.
    None,
}

/// Layout and chrome geometry for one list presentation style.
///
/// Supplied by [`WidgetTheme::list`](super::WidgetTheme::list) on [`ListLook`]
/// via [`ListLook::style_metrics`] so each style package owns its own insets,
/// radii, section spacing, row-height floor, and separator policy for every
/// [`ListStyle`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListStyleMetrics {
    /// Horizontal outer inset applied to each row's visual rect and section card.
    pub outer_horizontal_inset: f32,
    /// Corner radius of a row, section card, or selection pill.
    pub corner_radius: f32,
    /// Vertical gap inserted above non-first sections.
    pub inter_section_gap: f32,
    /// Vertical gap left below each row (for example, compact sidebar pills).
    pub row_gap: f32,
    /// Default minimum row height when `ListMinRowHeight` is unset; `None` uses
    /// [`ListMetrics::one_line_row_height`].
    pub default_min_row_height: Option<f32>,
    /// Which rows draw a bottom separator hairline.
    pub separators: ListSeparatorMode,
}

impl Default for ListStyleMetrics {
    fn default() -> Self {
        Self::plain()
    }
}

impl ListStyleMetrics {
    /// Edge-to-edge plain list geometry with separators under every row.
    #[must_use]
    pub const fn plain() -> Self {
        Self {
            outer_horizontal_inset: 0.0,
            corner_radius: 0.0,
            inter_section_gap: 0.0,
            row_gap: 0.0,
            default_min_row_height: None,
            separators: ListSeparatorMode::All,
        }
    }

    /// Baseline style metrics for `style`, used as the fallback when a theme
    /// has not supplied explicit [`ListLook::style_metrics`] yet.
    #[must_use]
    pub const fn default_for(style: ListStyle) -> Self {
        match style {
            ListStyle::Inset => Self {
                outer_horizontal_inset: 16.0,
                corner_radius: 6.0,
                inter_section_gap: 0.0,
                row_gap: 0.0,
                default_min_row_height: None,
                separators: ListSeparatorMode::WithinSection,
            },
            ListStyle::Grouped => Self {
                outer_horizontal_inset: 0.0,
                corner_radius: 0.0,
                inter_section_gap: 12.0,
                row_gap: 0.0,
                default_min_row_height: None,
                separators: ListSeparatorMode::WithinSection,
            },
            ListStyle::InsetGrouped => Self {
                outer_horizontal_inset: 16.0,
                corner_radius: 12.0,
                inter_section_gap: 12.0,
                row_gap: 0.0,
                default_min_row_height: None,
                separators: ListSeparatorMode::WithinSection,
            },
            ListStyle::Sidebar => Self {
                outer_horizontal_inset: 8.0,
                corner_radius: 8.0,
                inter_section_gap: 8.0,
                row_gap: 2.0,
                default_min_row_height: Some(36.0),
                separators: ListSeparatorMode::None,
            },
            // `ListStyle::Automatic`, `ListStyle::Plain`, and future variants default to plain chrome.
            _ => Self::plain(),
        }
    }
}

/// How a list looks and how its rows move.
///
/// The look holds the list's [`ListMetrics`], optional [`ListStyleMetrics`],
/// the parts that draw its backdrop, section cards, rows, selected rows,
/// separators and the row a reorder drag lifts, the [`Chrome`] of each
/// control a row shows while the list is edited, and the [`ListGestures`]
/// of a row.
///
/// The backdrop, section-card, row, selected-row, separator and lifted-row
/// parts draw in the widget's own space and record once per frame they are
/// listed in, at rest: they hold no live state of their own, and a swipe or a
/// reorder moves the whole row layer they are part of. The dismiss background
/// is the one live part: its value is the swipe's progress.
#[derive(Clone)]
pub struct ListLook {
    metrics: ListMetrics,
    style_metrics: Option<ListStyleMetrics>,
    gestures: ListGestures,
    backdrop: Option<Rc<dyn CustomPart<()>>>,
    section_card: Option<Rc<dyn CustomPart<()>>>,
    row: Rc<dyn CustomPart<()>>,
    selected_row: Option<Rc<dyn CustomPart<()>>>,
    separator: Rc<dyn CustomPart<()>>,
    alternate_row: Option<Rc<dyn CustomPart<()>>>,
    lifted_row: Option<Rc<dyn CustomPart<()>>>,
    dismiss: Option<DismissBackground>,
    move_up: Chrome,
    move_down: Chrome,
    delete: Chrome,
}

impl core::fmt::Debug for ListLook {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ListLook")
            .field("metrics", &self.metrics)
            .field("style_metrics", &self.style_metrics)
            .field("gestures", &self.gestures)
            .field("backdrop", &self.backdrop.is_some())
            .field("section_card", &self.section_card.is_some())
            .field("selected_row", &self.selected_row.is_some())
            .field("alternate_row", &self.alternate_row.is_some())
            .field("lifted_row", &self.lifted_row.is_some())
            .field("dismiss", &self.dismiss.is_some())
            .finish_non_exhaustive()
    }
}

impl ListLook {
    /// A list measured by `metrics` whose rows `row` draws over each row's
    /// frame and whose `separator` draws over the line closing a row.
    /// `move_up` and `move_down` are the two halves of a row's move control
    /// and `delete` its delete control, each a chrome over its own rect.
    #[must_use]
    pub fn new<R, S>(
        metrics: ListMetrics,
        gestures: ListGestures,
        row: Custom<(), R>,
        separator: Custom<(), S>,
        controls: ListControls,
    ) -> Self
    where
        R: DrivenSet<()> + 'static,
        R::Live: 'static,
        S: DrivenSet<()> + 'static,
        S::Live: 'static,
    {
        let ListControls {
            move_up,
            move_down,
            delete,
        } = controls;
        Self {
            metrics,
            style_metrics: None,
            gestures,
            backdrop: None,
            section_card: None,
            row: Rc::new(row),
            selected_row: None,
            separator: Rc::new(separator),
            alternate_row: None,
            lifted_row: None,
            dismiss: None,
            move_up,
            move_down,
            delete,
        }
    }

    /// Sets the style-specific layout geometry and separator policy for this list.
    #[must_use]
    pub const fn style_metrics(mut self, metrics: ListStyleMetrics) -> Self {
        self.style_metrics = Some(metrics);
        self
    }

    /// Draws the list viewport's backdrop surface behind all sections and rows.
    #[must_use]
    pub fn backdrop<D>(mut self, part: Custom<(), D>) -> Self
    where
        D: DrivenSet<()> + 'static,
        D::Live: 'static,
    {
        self.backdrop = Some(Rc::new(part));
        self
    }

    /// Draws one container surface behind each visible section's contiguous rows
    /// (for example, a rounded inset-grouped card or bordered grouped band).
    #[must_use]
    pub fn section_card<D>(mut self, part: Custom<(), D>) -> Self
    where
        D: DrivenSet<()> + 'static,
        D::Live: 'static,
    {
        self.section_card = Some(Rc::new(part));
        self
    }

    /// Draws the selection highlight for a selected row over its frame.
    ///
    /// When unset, Hydrolysis fills the row with `SelectionContainer` (or
    /// `UnemphasizedSelection` for [`ListStyle::Sidebar`]), rounded by
    /// [`ListStyleMetrics::corner_radius`].
    #[must_use]
    pub fn selected_row<D>(mut self, part: Custom<(), D>) -> Self
    where
        D: DrivenSet<()> + 'static,
        D::Live: 'static,
    {
        self.selected_row = Some(Rc::new(part));
        self
    }

    /// Draws every second row with `part` in place of the plain row part:
    /// zebra striping.
    #[must_use]
    pub fn alternate_row<D>(mut self, part: Custom<(), D>) -> Self
    where
        D: DrivenSet<()> + 'static,
        D::Live: 'static,
    {
        self.alternate_row = Some(Rc::new(part));
        self
    }

    /// Draws the row a reorder drag lifts with `part`, over the row's frame
    /// and beneath its content: the lifted treatment.
    #[must_use]
    pub fn lifted_row<D>(mut self, part: Custom<(), D>) -> Self
    where
        D: DrivenSet<()> + 'static,
        D::Live: 'static,
    {
        self.lifted_row = Some(Rc::new(part));
        self
    }

    /// Draws the background a swipe uncovers behind the row with `part`,
    /// over the row's slot.
    ///
    /// The part's value is the swipe's progress toward the dismiss
    /// threshold: `-1.0..=1.0`, negative while the row travels toward the
    /// physical left edge, so the part can anchor its icon on the side the
    /// row is uncovering. It follows the finger with no animation and
    /// springs back with the look's [`ListGestures::settle`].
    #[must_use]
    pub fn swipe_background<D>(mut self, part: Custom<f64, D>) -> Self
    where
        D: DrivenSet<f64> + 'static,
        D::Live: 'static,
    {
        self.dismiss = Some(DismissBackground {
            part: Rc::new(part),
        });
        self
    }

    /// The list's measures.
    #[must_use]
    pub const fn metrics(&self) -> ListMetrics {
        self.metrics
    }

    /// Style-specific layout geometry and separator policy supplied by the theme.
    #[must_use]
    pub const fn get_style_metrics(&self) -> Option<ListStyleMetrics> {
        self.style_metrics
    }

    /// Whether the look draws a list viewport backdrop.
    #[must_use]
    pub const fn has_backdrop(&self) -> bool {
        self.backdrop.is_some()
    }

    /// Whether the look draws a container surface behind each section's rows.
    #[must_use]
    pub const fn has_section_card(&self) -> bool {
        self.section_card.is_some()
    }

    /// Whether the look draws a custom highlight for selected rows.
    #[must_use]
    pub const fn has_selected_row(&self) -> bool {
        self.selected_row.is_some()
    }

    /// How a row's swipe and reorder drag are recognized and settle.
    #[must_use]
    pub const fn gestures(&self) -> &ListGestures {
        &self.gestures
    }

    /// The chrome of the move control's upper half.
    #[must_use]
    pub const fn move_up(&self) -> &Chrome {
        &self.move_up
    }

    /// The chrome of the move control's lower half.
    #[must_use]
    pub const fn move_down(&self) -> &Chrome {
        &self.move_down
    }

    /// The chrome of the delete control.
    #[must_use]
    pub const fn delete(&self) -> &Chrome {
        &self.delete
    }

    /// Whether the look draws a swipe's uncovered background.
    #[must_use]
    pub const fn has_swipe_background(&self) -> bool {
        self.dismiss.is_some()
    }

    /// Records the list backdrop over `frame`, when the look has one.
    #[doc(hidden)]
    pub fn record_backdrop(&self, recorder: &mut Recorder, frame: Rect) {
        if let Some(part) = &self.backdrop {
            record_at_rest(&**part, recorder, frame);
        }
    }

    /// Records a section container surface over `frame`, when the look has one.
    #[doc(hidden)]
    pub fn record_section_card(&self, recorder: &mut Recorder, frame: Rect) {
        if let Some(part) = &self.section_card {
            record_at_rest(&**part, recorder, frame);
        }
    }

    /// Records the row at `index` over `frame`: the alternate part on every
    /// second row when the look has one.
    #[doc(hidden)]
    pub fn record_row(&self, recorder: &mut Recorder, frame: Rect, index: usize) {
        let part = match &self.alternate_row {
            Some(alternate) if index % 2 == 1 => alternate,
            _ => &self.row,
        };
        record_at_rest(&**part, recorder, frame);
    }

    /// Records a selected row's highlight over `frame`, when the look has one.
    #[doc(hidden)]
    pub fn record_selected_row(&self, recorder: &mut Recorder, frame: Rect) {
        if let Some(part) = &self.selected_row {
            record_at_rest(&**part, recorder, frame);
        }
    }

    /// Records the lifted treatment over `frame`, when the look has one.
    #[doc(hidden)]
    pub fn record_lifted_row(&self, recorder: &mut Recorder, frame: Rect) {
        if let Some(part) = &self.lifted_row {
            record_at_rest(&**part, recorder, frame);
        }
    }

    /// Records a separator over `frame`.
    #[doc(hidden)]
    pub fn record_separator(&self, recorder: &mut Recorder, frame: Rect) {
        record_at_rest(&*self.separator, recorder, frame);
    }

    /// The swipe's dismiss background part, when the look has one.
    #[doc(hidden)]
    #[must_use]
    pub fn dismiss_part(&self) -> Option<&Rc<dyn CustomPart<f64>>> {
        self.dismiss.as_ref().map(|dismiss| &dismiss.part)
    }
}

/// The three controls a row shows while its list is edited: the two halves
/// of the move control and the delete control, each a [`Chrome`] over its
/// own rect.
#[derive(Debug, Clone)]
pub struct ListControls {
    /// The move control's upper half: steps the row up.
    pub move_up: Chrome,
    /// The move control's lower half: steps the row down.
    pub move_down: Chrome,
    /// The delete control.
    pub delete: Chrome,
}
