//! The widget chrome half of the theme contract: [`WidgetTheme`] and the
//! token tables, state snapshots and presentation plugins it names.

use cherenkov_record::{BlendSpace, MaterialRegistry};
use core::time::Duration;
use nami::signal::IntoComputed;
use waterui_animation::animation::Animation;
use waterui_controls::card::CardStyle;
use waterui_core::handler::SharedAction;
use waterui_core::plugin::Plugin;
use waterui_core::{Binding, Computed, Environment, Signal};
use waterui_shape::background::Glass;

/// Publishes whether an interactive subtree owns keyboard focus.
#[derive(Debug, Clone)]
pub struct InteractionFocusBinding {
    focused: Binding<bool>,
    escape_action: Option<SharedAction>,
}

impl InteractionFocusBinding {
    /// Creates a focus observer backed by component-owned state.
    #[must_use]
    pub fn new(focused: &Binding<bool>) -> Self {
        Self {
            focused: focused.clone(),
            escape_action: None,
        }
    }

    /// Handles Escape while this interactive subtree owns keyboard focus.
    #[must_use]
    pub fn escape_action(mut self, action: SharedAction) -> Self {
        self.escape_action = Some(action);
        self
    }

    /// Returns the component-owned focus state.
    #[must_use]
    pub const fn focused(&self) -> &Binding<bool> {
        &self.focused
    }

    /// Returns the configured Escape action.
    #[must_use]
    pub const fn escape_action_handle(&self) -> Option<&SharedAction> {
        self.escape_action.as_ref()
    }
}

impl Plugin for InteractionFocusBinding {}

/// Marks a subtree as a modal interaction scope.
#[derive(Debug, Clone)]
pub struct ModalInteraction {
    active: Computed<bool>,
    close_on_escape: bool,
    escape_action: SharedAction,
}

impl ModalInteraction {
    /// Creates a modal scope with an optional Escape-key action.
    #[must_use]
    pub fn new(close_on_escape: bool, escape_action: SharedAction) -> Self {
        Self {
            active: Computed::constant(true),
            close_on_escape,
            escape_action,
        }
    }

    /// Controls whether the modal scope currently traps interaction.
    #[must_use]
    pub fn active(mut self, active: impl IntoComputed<bool>) -> Self {
        self.active = active.into_computed();
        self
    }

    /// Whether this modal scope currently traps interaction.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.snapshot()
    }

    /// Whether Escape should dispatch the modal action.
    #[must_use]
    pub const fn close_on_escape(&self) -> bool {
        self.close_on_escape
    }

    /// Dispatches the modal Escape action.
    pub fn handle_escape(&self, env: &waterui_core::Environment) {
        self.escape_action.run(env);
    }
}

impl Plugin for ModalInteraction {}

/// Maximum number of press ripple waves tracked concurrently per widget.
/// Motion policy for interactive widget chrome.
#[derive(Debug, Clone, PartialEq)]
pub struct InteractionMotion {
    hover_opacity: f32,
    focus_opacity: f32,
    pressed_opacity: f32,
    dragged_opacity: f32,
    hover_enter: Animation,
    hover_exit: Animation,
    focus_enter: Animation,
    focus_exit: Animation,
    press_fade_in: Animation,
    press_fade_out: Animation,
    press_grow: Animation,
    press_shape: Animation,
    minimum_press_duration: Duration,
    touch_delay: Duration,
}

impl InteractionMotion {
    /// Creates an inert interaction motion with zero state-layer opacities,
    /// zero-duration linear animations, and zero press/touch delays.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            hover_opacity: 0.0,
            focus_opacity: 0.0,
            pressed_opacity: 0.0,
            dragged_opacity: 0.0,
            hover_enter: Animation::linear(Duration::ZERO),
            hover_exit: Animation::linear(Duration::ZERO),
            focus_enter: Animation::linear(Duration::ZERO),
            focus_exit: Animation::linear(Duration::ZERO),
            press_fade_in: Animation::linear(Duration::ZERO),
            press_fade_out: Animation::linear(Duration::ZERO),
            press_grow: Animation::linear(Duration::ZERO),
            press_shape: Animation::linear(Duration::ZERO),
            minimum_press_duration: Duration::ZERO,
            touch_delay: Duration::ZERO,
        }
    }

    /// Sets the hover state-layer opacity.
    #[must_use]
    pub const fn with_hover_opacity(mut self, opacity: f32) -> Self {
        self.hover_opacity = opacity;
        self
    }

    /// Sets the focus state-layer opacity.
    #[must_use]
    pub const fn with_focus_opacity(mut self, opacity: f32) -> Self {
        self.focus_opacity = opacity;
        self
    }

    /// Sets the pressed state-layer opacity.
    #[must_use]
    pub const fn with_pressed_opacity(mut self, opacity: f32) -> Self {
        self.pressed_opacity = opacity;
        self
    }

    /// Sets the dragged state-layer opacity.
    #[must_use]
    pub const fn with_dragged_opacity(mut self, opacity: f32) -> Self {
        self.dragged_opacity = opacity;
        self
    }

    /// Sets the animation used when hover appears.
    #[must_use]
    pub const fn with_hover_enter(mut self, animation: Animation) -> Self {
        self.hover_enter = animation;
        self
    }

    /// Sets the animation used when hover disappears.
    #[must_use]
    pub const fn with_hover_exit(mut self, animation: Animation) -> Self {
        self.hover_exit = animation;
        self
    }

    /// Sets the animation used when focus appears.
    #[must_use]
    pub const fn with_focus_enter(mut self, animation: Animation) -> Self {
        self.focus_enter = animation;
        self
    }

    /// Sets the animation used when focus disappears.
    #[must_use]
    pub const fn with_focus_exit(mut self, animation: Animation) -> Self {
        self.focus_exit = animation;
        self
    }

    /// Sets the animation used when the press layer fades in.
    #[must_use]
    pub const fn with_press_fade_in(mut self, animation: Animation) -> Self {
        self.press_fade_in = animation;
        self
    }

    /// Sets the animation used when the press layer fades out.
    #[must_use]
    pub const fn with_press_fade_out(mut self, animation: Animation) -> Self {
        self.press_fade_out = animation;
        self
    }

    /// Sets the animation used when the pressed ripple grows from origin to final size.
    #[must_use]
    pub const fn with_press_grow(mut self, animation: Animation) -> Self {
        self.press_grow = animation;
        self
    }

    /// Sets the animation used for physical-press shape morphs in both directions.
    #[must_use]
    pub const fn with_press_shape(mut self, animation: Animation) -> Self {
        self.press_shape = animation;
        self
    }

    /// Sets the minimum amount of time a press must remain visible.
    #[must_use]
    pub const fn with_minimum_press_duration(mut self, duration: Duration) -> Self {
        self.minimum_press_duration = duration;
        self
    }

    /// Sets the touch delay before showing a press ripple.
    #[must_use]
    pub const fn with_touch_delay(mut self, duration: Duration) -> Self {
        self.touch_delay = duration;
        self
    }

    /// Hover state-layer opacity.
    #[must_use]
    pub const fn hover_opacity(&self) -> f32 {
        self.hover_opacity
    }

    /// Focus state-layer opacity.
    #[must_use]
    pub const fn focus_opacity(&self) -> f32 {
        self.focus_opacity
    }

    /// Pressed state-layer opacity.
    #[must_use]
    pub const fn pressed_opacity(&self) -> f32 {
        self.pressed_opacity
    }

    /// Dragged state-layer opacity.
    #[must_use]
    pub const fn dragged_opacity(&self) -> f32 {
        self.dragged_opacity
    }

    /// Animation used when hover appears.
    #[must_use]
    pub const fn hover_enter(&self) -> &Animation {
        &self.hover_enter
    }

    /// Animation used when hover disappears.
    #[must_use]
    pub const fn hover_exit(&self) -> &Animation {
        &self.hover_exit
    }

    /// Animation used when focus appears.
    #[must_use]
    pub const fn focus_enter(&self) -> &Animation {
        &self.focus_enter
    }

    /// Animation used when focus disappears.
    #[must_use]
    pub const fn focus_exit(&self) -> &Animation {
        &self.focus_exit
    }

    /// Animation used when the press layer fades in.
    #[must_use]
    pub const fn press_fade_in(&self) -> &Animation {
        &self.press_fade_in
    }

    /// Animation used when the press layer fades out.
    #[must_use]
    pub const fn press_fade_out(&self) -> &Animation {
        &self.press_fade_out
    }

    /// Animation used when the pressed ripple grows from origin to final size.
    #[must_use]
    pub const fn press_grow(&self) -> &Animation {
        &self.press_grow
    }

    /// Animation used for physical-press shape morphs in both directions.
    #[must_use]
    pub const fn press_shape(&self) -> &Animation {
        &self.press_shape
    }

    /// Minimum amount of time a press must remain visible.
    #[must_use]
    pub const fn minimum_press_duration(&self) -> Duration {
        self.minimum_press_duration
    }

    /// Touch delay before showing a press ripple.
    #[must_use]
    pub const fn touch_delay(&self) -> Duration {
        self.touch_delay
    }
}

impl Default for InteractionMotion {
    fn default() -> Self {
        Self::new()
    }
}

/// Motion policy for text input carets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextCaretMotion {
    fade_cycle_duration: Duration,
    frame_interval: Duration,
    min_opacity: f32,
}

impl TextCaretMotion {
    /// Creates text caret blink motion settings.
    #[must_use]
    pub const fn new(
        fade_cycle_duration: Duration,
        frame_interval: Duration,
        min_opacity: f32,
    ) -> Self {
        Self {
            fade_cycle_duration,
            frame_interval,
            min_opacity,
        }
    }

    /// Sets the full fade cycle duration.
    #[must_use]
    pub const fn with_fade_cycle_duration(mut self, duration: Duration) -> Self {
        self.fade_cycle_duration = duration;
        self
    }

    /// Sets the time between caret animation redraws.
    #[must_use]
    pub const fn with_frame_interval(mut self, interval: Duration) -> Self {
        self.frame_interval = interval;
        self
    }

    /// Sets the minimum opacity at the dimmest point of the fade cycle.
    #[must_use]
    pub const fn with_min_opacity(mut self, opacity: f32) -> Self {
        self.min_opacity = opacity;
        self
    }

    /// Full fade cycle duration.
    #[must_use]
    pub const fn fade_cycle_duration(&self) -> Duration {
        self.fade_cycle_duration
    }

    /// Time between caret animation redraws.
    #[must_use]
    pub const fn frame_interval(&self) -> Duration {
        self.frame_interval
    }

    /// Minimum opacity at the dimmest point of the fade cycle.
    #[must_use]
    pub const fn min_opacity(&self) -> f32 {
        self.min_opacity
    }
}

impl Default for TextCaretMotion {
    fn default() -> Self {
        Self::new(
            Duration::from_millis(1_060),
            Duration::from_millis(530),
            0.2,
        )
    }
}

/// Text input layout metrics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct InputFieldMetrics {
    label_height: f32,
    min_width: f32,
    min_height: f32,
    horizontal_inset: f32,
    vertical_inset: f32,
}

impl InputFieldMetrics {
    /// Create text input layout metrics.
    #[must_use]
    pub const fn new(
        label_height: f32,
        min_width: f32,
        min_height: f32,
        horizontal_inset: f32,
        vertical_inset: f32,
    ) -> Self {
        Self {
            label_height,
            min_width,
            min_height,
            horizontal_inset,
            vertical_inset,
        }
    }

    /// Sets the height reserved for the input label.
    #[must_use]
    pub const fn with_label_height(mut self, height: f32) -> Self {
        self.label_height = height;
        self
    }

    /// Sets the minimum input field width.
    #[must_use]
    pub const fn with_min_width(mut self, width: f32) -> Self {
        self.min_width = width;
        self
    }

    /// Sets the minimum input field height.
    #[must_use]
    pub const fn with_min_height(mut self, height: f32) -> Self {
        self.min_height = height;
        self
    }

    /// Sets the horizontal text inset.
    #[must_use]
    pub const fn with_horizontal_inset(mut self, inset: f32) -> Self {
        self.horizontal_inset = inset;
        self
    }

    /// Sets the vertical text inset.
    #[must_use]
    pub const fn with_vertical_inset(mut self, inset: f32) -> Self {
        self.vertical_inset = inset;
        self
    }

    /// Height reserved for the input label.
    #[must_use]
    pub const fn label_height(&self) -> f32 {
        self.label_height
    }

    /// Minimum input field width.
    #[must_use]
    pub const fn min_width(&self) -> f32 {
        self.min_width
    }

    /// Minimum input field height.
    #[must_use]
    pub const fn min_height(&self) -> f32 {
        self.min_height
    }

    /// Horizontal text inset.
    #[must_use]
    pub const fn horizontal_inset(&self) -> f32 {
        self.horizontal_inset
    }

    /// Vertical text inset.
    #[must_use]
    pub const fn vertical_inset(&self) -> f32 {
        self.vertical_inset
    }
}

impl Default for InputFieldMetrics {
    fn default() -> Self {
        Self::new(0.0, 0.0, 0.0, 0.0, 0.0)
    }
}

/// Layout metrics for lists.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListMetrics {
    one_line_row_height: f32,
    horizontal_inset: f32,
    vertical_inset: f32,
    divider_leading_inset: f32,
    divider_trailing_inset: f32,
    move_control_width: f32,
    delete_control_width: f32,
    trailing_control_spacing: f32,
    trailing_control_vertical_inset: f32,
    section_header_height: f32,
    section_footer_height: f32,
}

/// Row metrics for lists.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListRowMetrics {
    /// Minimum one-line row height.
    pub one_line_row_height: f32,
    /// Horizontal content inset.
    pub horizontal_inset: f32,
    /// Vertical content inset.
    pub vertical_inset: f32,
}

impl ListRowMetrics {
    /// Create list row layout metrics.
    #[must_use]
    pub const fn new(one_line_row_height: f32, horizontal_inset: f32, vertical_inset: f32) -> Self {
        Self {
            one_line_row_height,
            horizontal_inset,
            vertical_inset,
        }
    }
}

/// Divider metrics for lists.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListDividerMetrics {
    /// Divider leading inset.
    pub leading_inset: f32,
    /// Divider trailing inset.
    pub trailing_inset: f32,
}

impl ListDividerMetrics {
    /// Create list divider layout metrics.
    #[must_use]
    pub const fn new(leading_inset: f32, trailing_inset: f32) -> Self {
        Self {
            leading_inset,
            trailing_inset,
        }
    }
}

/// Trailing control metrics for lists.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListTrailingControlMetrics {
    /// Width of the row move affordance.
    pub move_width: f32,
    /// Width of the row delete affordance.
    pub delete_width: f32,
    /// Gap between trailing row affordances.
    pub spacing: f32,
    /// Vertical inset for trailing row affordances.
    pub vertical_inset: f32,
}

impl ListTrailingControlMetrics {
    /// Create list trailing control layout metrics.
    #[must_use]
    pub const fn new(
        move_width: f32,
        delete_width: f32,
        spacing: f32,
        vertical_inset: f32,
    ) -> Self {
        Self {
            move_width,
            delete_width,
            spacing,
            vertical_inset,
        }
    }
}

impl ListMetrics {
    /// Create list layout metrics.
    #[must_use]
    pub const fn new(
        row: ListRowMetrics,
        divider: ListDividerMetrics,
        trailing_controls: ListTrailingControlMetrics,
        sections: ListSectionMetrics,
    ) -> Self {
        Self {
            one_line_row_height: row.one_line_row_height,
            horizontal_inset: row.horizontal_inset,
            vertical_inset: row.vertical_inset,
            divider_leading_inset: divider.leading_inset,
            divider_trailing_inset: divider.trailing_inset,
            move_control_width: trailing_controls.move_width,
            delete_control_width: trailing_controls.delete_width,
            trailing_control_spacing: trailing_controls.spacing,
            trailing_control_vertical_inset: trailing_controls.vertical_inset,
            section_header_height: sections.header_height,
            section_footer_height: sections.footer_height,
        }
    }

    /// Sets the minimum one-line row height.
    #[must_use]
    pub const fn with_one_line_row_height(mut self, height: f32) -> Self {
        self.one_line_row_height = height;
        self
    }

    /// Sets the horizontal content inset.
    #[must_use]
    pub const fn with_horizontal_inset(mut self, inset: f32) -> Self {
        self.horizontal_inset = inset;
        self
    }

    /// Sets the vertical content inset.
    #[must_use]
    pub const fn with_vertical_inset(mut self, inset: f32) -> Self {
        self.vertical_inset = inset;
        self
    }

    /// Sets the divider leading inset.
    #[must_use]
    pub const fn with_divider_leading_inset(mut self, inset: f32) -> Self {
        self.divider_leading_inset = inset;
        self
    }

    /// Sets the divider trailing inset.
    #[must_use]
    pub const fn with_divider_trailing_inset(mut self, inset: f32) -> Self {
        self.divider_trailing_inset = inset;
        self
    }

    /// Sets the width of the row move affordance.
    #[must_use]
    pub const fn with_move_control_width(mut self, width: f32) -> Self {
        self.move_control_width = width;
        self
    }

    /// Sets the width of the row delete affordance.
    #[must_use]
    pub const fn with_delete_control_width(mut self, width: f32) -> Self {
        self.delete_control_width = width;
        self
    }

    /// Sets the gap between trailing row affordances.
    #[must_use]
    pub const fn with_trailing_control_spacing(mut self, spacing: f32) -> Self {
        self.trailing_control_spacing = spacing;
        self
    }

    /// Sets the vertical inset for trailing row affordances.
    #[must_use]
    pub const fn with_trailing_control_vertical_inset(mut self, inset: f32) -> Self {
        self.trailing_control_vertical_inset = inset;
        self
    }

    /// Sets the height reserved above a row that opens a titled section.
    #[must_use]
    pub const fn with_section_header_height(mut self, height: f32) -> Self {
        self.section_header_height = height;
        self
    }

    /// Sets the height reserved below the last row of a section that has a footer.
    #[must_use]
    pub const fn with_section_footer_height(mut self, height: f32) -> Self {
        self.section_footer_height = height;
        self
    }

    /// Minimum one-line row height.
    #[must_use]
    pub const fn one_line_row_height(&self) -> f32 {
        self.one_line_row_height
    }

    /// Horizontal content inset.
    #[must_use]
    pub const fn horizontal_inset(&self) -> f32 {
        self.horizontal_inset
    }

    /// Vertical content inset.
    #[must_use]
    pub const fn vertical_inset(&self) -> f32 {
        self.vertical_inset
    }

    /// Divider leading inset.
    #[must_use]
    pub const fn divider_leading_inset(&self) -> f32 {
        self.divider_leading_inset
    }

    /// Divider trailing inset.
    #[must_use]
    pub const fn divider_trailing_inset(&self) -> f32 {
        self.divider_trailing_inset
    }

    /// Width of the row move affordance.
    #[must_use]
    pub const fn move_control_width(&self) -> f32 {
        self.move_control_width
    }

    /// Width of the row delete affordance.
    #[must_use]
    pub const fn delete_control_width(&self) -> f32 {
        self.delete_control_width
    }

    /// Gap between trailing row affordances.
    #[must_use]
    pub const fn trailing_control_spacing(&self) -> f32 {
        self.trailing_control_spacing
    }

    /// Vertical inset for trailing row affordances.
    #[must_use]
    pub const fn trailing_control_vertical_inset(&self) -> f32 {
        self.trailing_control_vertical_inset
    }

    /// Height reserved above a row that opens a titled section.
    #[must_use]
    pub const fn section_header_height(&self) -> f32 {
        self.section_header_height
    }

    /// Height reserved below the last row of a section that has a footer.
    #[must_use]
    pub const fn section_footer_height(&self) -> f32 {
        self.section_footer_height
    }
}

impl Default for ListMetrics {
    fn default() -> Self {
        Self::new(
            ListRowMetrics::new(0.0, 0.0, 0.0),
            ListDividerMetrics::new(0.0, 0.0),
            ListTrailingControlMetrics::new(0.0, 0.0, 0.0, 0.0),
            ListSectionMetrics::new(0.0, 0.0),
        )
    }
}

/// Section chrome metrics for lists.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ListSectionMetrics {
    /// Height reserved above a row that opens a titled section.
    pub header_height: f32,
    /// Height reserved below the last row of a section that has a footer.
    pub footer_height: f32,
}

impl ListSectionMetrics {
    /// Create list section chrome metrics.
    #[must_use]
    pub const fn new(header_height: f32, footer_height: f32) -> Self {
        Self {
            header_height,
            footer_height,
        }
    }
}

/// Layout metrics for badges.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BadgeMetrics {
    small_size: f32,
    large_size: f32,
    large_horizontal_padding: f32,
    small_offset_x: f32,
    small_offset_y: f32,
    large_offset_x: f32,
    large_offset_y: f32,
}

impl BadgeMetrics {
    /// Create badge layout metrics.
    #[must_use]
    pub const fn new(
        small_size: f32,
        large_size: f32,
        large_horizontal_padding: f32,
        small_offset_x: f32,
        small_offset_y: f32,
        large_offset_x: f32,
        large_offset_y: f32,
    ) -> Self {
        Self {
            small_size,
            large_size,
            large_horizontal_padding,
            small_offset_x,
            small_offset_y,
            large_offset_x,
            large_offset_y,
        }
    }

    /// Sets the diameter of a small dot badge.
    #[must_use]
    pub const fn with_small_size(mut self, size: f32) -> Self {
        self.small_size = size;
        self
    }

    /// Sets the height and minimum width of a large labeled badge.
    #[must_use]
    pub const fn with_large_size(mut self, size: f32) -> Self {
        self.large_size = size;
        self
    }

    /// Sets the horizontal padding inside a large labeled badge.
    #[must_use]
    pub const fn with_large_horizontal_padding(mut self, padding: f32) -> Self {
        self.large_horizontal_padding = padding;
        self
    }

    /// Sets the horizontal edge offset for a small dot badge.
    #[must_use]
    pub const fn with_small_offset_x(mut self, offset: f32) -> Self {
        self.small_offset_x = offset;
        self
    }

    /// Sets the vertical edge offset for a small dot badge.
    #[must_use]
    pub const fn with_small_offset_y(mut self, offset: f32) -> Self {
        self.small_offset_y = offset;
        self
    }

    /// Sets the horizontal edge offset for a large labeled badge.
    #[must_use]
    pub const fn with_large_offset_x(mut self, offset: f32) -> Self {
        self.large_offset_x = offset;
        self
    }

    /// Sets the vertical edge offset for a large labeled badge.
    #[must_use]
    pub const fn with_large_offset_y(mut self, offset: f32) -> Self {
        self.large_offset_y = offset;
        self
    }

    /// Diameter of a small dot badge.
    #[must_use]
    pub const fn small_size(&self) -> f32 {
        self.small_size
    }

    /// Height and minimum width of a large labeled badge.
    #[must_use]
    pub const fn large_size(&self) -> f32 {
        self.large_size
    }

    /// Horizontal padding inside a large labeled badge.
    #[must_use]
    pub const fn large_horizontal_padding(&self) -> f32 {
        self.large_horizontal_padding
    }

    /// Inset of the badge's leading edge from the content's trailing edge for
    /// a small badge. Renderers place the badge's leading edge at
    /// `trailing_edge - small_offset_x` in left-to-right layout and mirror it
    /// to the leading edge in right-to-left layout.
    #[must_use]
    pub const fn small_offset_x(&self) -> f32 {
        self.small_offset_x
    }

    /// Downward overlap of the badge's bottom edge past the content's top edge
    /// for a small badge: the badge's bottom sits at `top + small_offset_y`.
    #[must_use]
    pub const fn small_offset_y(&self) -> f32 {
        self.small_offset_y
    }

    /// Inset of the badge's leading edge from the content's trailing edge for
    /// a large badge; mirrors to the leading edge in right-to-left layout.
    #[must_use]
    pub const fn large_offset_x(&self) -> f32 {
        self.large_offset_x
    }

    /// Downward overlap of the badge's bottom edge past the content's top edge
    /// for a large badge: the badge's bottom sits at `top + large_offset_y`.
    #[must_use]
    pub const fn large_offset_y(&self) -> f32 {
        self.large_offset_y
    }
}

impl Default for BadgeMetrics {
    fn default() -> Self {
        Self::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
    }
}

/// Layout metrics for backend-rendered tables.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TableMetrics {
    min_column_width: f32,
    cell_horizontal_padding: f32,
    cell_vertical_inset: f32,
    header_height: f32,
    row_height: f32,
    outline_width: f32,
}

impl TableMetrics {
    /// Creates table layout metrics.
    #[must_use]
    pub const fn new(
        min_column_width: f32,
        cell_horizontal_padding: f32,
        cell_vertical_inset: f32,
        header_height: f32,
        row_height: f32,
        outline_width: f32,
    ) -> Self {
        Self {
            min_column_width,
            cell_horizontal_padding,
            cell_vertical_inset,
            header_height,
            row_height,
            outline_width,
        }
    }

    /// Sets the minimum table column width.
    #[must_use]
    pub const fn with_min_column_width(mut self, width: f32) -> Self {
        self.min_column_width = width;
        self
    }

    /// Sets the horizontal padding added to measured cell content.
    #[must_use]
    pub const fn with_cell_horizontal_padding(mut self, padding: f32) -> Self {
        self.cell_horizontal_padding = padding;
        self
    }

    /// Sets the vertical inset used when placing header and row cell content.
    #[must_use]
    pub const fn with_cell_vertical_inset(mut self, inset: f32) -> Self {
        self.cell_vertical_inset = inset;
        self
    }

    /// Sets the header row height.
    #[must_use]
    pub const fn with_header_height(mut self, height: f32) -> Self {
        self.header_height = height;
        self
    }

    /// Sets the data row height.
    #[must_use]
    pub const fn with_row_height(mut self, height: f32) -> Self {
        self.row_height = height;
        self
    }

    /// Sets the table outline width.
    #[must_use]
    pub const fn with_outline_width(mut self, width: f32) -> Self {
        self.outline_width = width;
        self
    }

    /// Minimum table column width.
    #[must_use]
    pub const fn min_column_width(&self) -> f32 {
        self.min_column_width
    }

    /// Horizontal padding added to measured cell content.
    #[must_use]
    pub const fn cell_horizontal_padding(&self) -> f32 {
        self.cell_horizontal_padding
    }

    /// Inset used when placing header and row cell content.
    #[must_use]
    pub const fn cell_vertical_inset(&self) -> f32 {
        self.cell_vertical_inset
    }

    /// Header row height.
    #[must_use]
    pub const fn header_height(&self) -> f32 {
        self.header_height
    }

    /// Data row height.
    #[must_use]
    pub const fn row_height(&self) -> f32 {
        self.row_height
    }

    /// Table outline width.
    #[must_use]
    pub const fn outline_width(&self) -> f32 {
        self.outline_width
    }
}

impl Default for TableMetrics {
    fn default() -> Self {
        Self::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
    }
}

/// The widget chrome a style package supplies to Hydrolysis.
///
/// Hydrolysis measures, places, hit-tests, records and animates every widget
/// from the declarative look its [`WidgetTheme`] returns. Custom parts that
/// engine chrome primitives cannot express record into a `cherenkov-record`
/// [`Recorder`](cherenkov_record::Recorder), the render-target-neutral
/// vocabulary every Hydrolysis render target consumes, so a theme never names
/// a render engine. A theme becomes a runnable style by also implementing
/// [`Style`](crate::Style).
pub trait WidgetTheme {
    /// Declare the theme's backdrop materials in `registry`: both the
    /// backdrop shaders ([`MaterialShader`] keys, each with its
    /// [`BackdropShaderSource`]) and the capture classes ([`CaptureClass`]
    /// keys, each with its [`MaterialCapture`] group parameters) that the
    /// theme's chrome names when it records a backdrop material with
    /// [`Recorder::backdrop_material`](cherenkov_record::Recorder::backdrop_material).
    ///
    /// [`MaterialShader`]: cherenkov_record::MaterialShader
    /// [`BackdropShaderSource`]: cherenkov_record::BackdropShaderSource
    /// [`CaptureClass`]: cherenkov_record::CaptureClass
    /// [`MaterialCapture`]: cherenkov_record::MaterialCapture
    ///
    /// The theme also registers here a [`ContainerRecipe`] for each shader
    /// whose members under one `.material_group()` scope are drawn as one
    /// container: the backend resolves such a group through the recipe,
    /// which names the group's capture class from all its members and
    /// gives each member its effect, instead of grouping the members by
    /// the class each recorded.
    ///
    /// [`ContainerRecipe`]: cherenkov_record::ContainerRecipe
    ///
    /// The contract a backend that realizes materials follows: it calls this
    /// once, before it draws any chrome, and keeps the registry; it registers
    /// every backdrop shader and content shader with each engine it attaches
    /// and creates material groups from the capture classes, or from the
    /// class a container recipe resolves. The theme holds no engine handles.
    /// The default registers nothing, which is right for a theme that records
    /// neither backdrop materials nor content effects.
    fn register_backdrop_shaders(&self, _registry: &mut MaterialRegistry) {}

    /// The space the window surface stores and composites in: every level
    /// that declares no space of its own blends in it. A theme whose
    /// design tokens are specified as blends of encoded sRGB values, as
    /// Material's translucent state layers and disabled containers are,
    /// returns [`BlendSpace::SrgbEncoded`] so a 4% overlay lands where the
    /// specification puts it. Content that must blend linearly — images,
    /// video, GPU content — records as a linear island inside it.
    ///
    /// Hydrolysis applies it to the window surface once, when it mounts the
    /// theme. The default is [`BlendSpace::Linear`].
    fn blend_space(&self) -> BlendSpace {
        BlendSpace::Linear
    }

    /// The look of `glass` behind content; `None` draws no glass (the
    /// default).
    ///
    /// Hydrolysis requests the look once for each `.background(Glass…)` the
    /// first time it draws it, in the environment the content resolves in,
    /// and realizes it: the outline is `glass`'s shape — the rectangle
    /// family, a capsule, a circle, an ellipse or a custom path — on the
    /// content's frame, following the frame as it changes, and the [`GlassLook`](super::GlassLook) states what
    /// fills it. The look's [`Backdrop`](super::Backdrop) is recorded behind
    /// the content as a backdrop material, with the border and the
    /// elevation as a [`Surface`](super::Surface) records them, in the
    /// nearest enclosing `.material_group()` scope — two glass backgrounds
    /// under one scope share one capture, and outside every scope each is
    /// a group of its own. The material's shape and effect, the border and
    /// the elevation are live operands, so a frame or input change records
    /// nothing.
    ///
    /// The glass takes no part in hit testing: it never intercepts a tap,
    /// so the content and the views beneath it receive their input as if
    /// there were no glass, and it takes no keyboard focus. A glass that is
    /// [`interactive`](Glass::is_interactive) shows
    /// press feedback through its [`Driven`](super::Driven) values, which
    /// read the interaction state and the press point: a primary press
    /// inside the content's frame sets `PRESSED` and the press point
    /// while it is held — whichever view the press goes to, a button inside
    /// the content included — and moves the point with the pointer. A glass
    /// that is not interactive reads the inputs at rest.
    ///
    /// The tint is [`Glass::tint_color`](Glass::tint_color),
    /// a live [`Color`](waterui_graphics::color::Color) the look resolves through `env` (`Color::resolve`);
    /// the backend does nothing with it.
    ///
    /// Material-bearing parts need the theme's shaders and capture classes
    /// registered by [`Self::register_backdrop_shaders`].
    fn glass_background(&self, _glass: &Glass, _env: &Environment) -> Option<super::GlassLook> {
        None
    }

    /// The look of a desktop client-side titlebar.
    ///
    /// Hosts use this only where the platform refuses server-side
    /// decorations. The default follows the shared surface and foreground
    /// tokens, so existing style packages remain source-compatible.
    fn titlebar(&self, _spec: &super::TitlebarSpec, _env: &Environment) -> super::TitlebarLook {
        super::TitlebarLook::default()
    }

    /// The look of a button: a `Button`, an icon-only button and a menu
    /// trigger.
    ///
    /// Hydrolysis measures, places, hit-tests, records and animates the
    /// button from the returned look, and requests it again only when
    /// `spec` changes; everything else reaches the look through its
    /// [`Driven`](super::Driven) values. A button inside a composed
    /// control's [`Chrome`](super::Chrome) plugin takes that chrome, with
    /// no padding, no minimum size and its label unstyled; a button on a
    /// floating surface keeps this look's state-layer tokens, press
    /// feedback, focus indicator, motion and hit region over the floating
    /// style's container, colours and metrics.
    fn button(&self, spec: &super::ButtonSpec, env: &Environment) -> super::ButtonLook;

    /// The look of a switch toggle.
    ///
    /// Hydrolysis measures, places, hit-tests, records and animates the
    /// switch from the returned look, and requests it again only when `spec`
    /// changes; everything else reaches the look through its
    /// [`Driven`](super::Driven) values, which read the toggle's `bool`, so a
    /// toggle, hover, press or drag moves live operands and records nothing.
    /// The look's [`SwitchDrag`](super::SwitchDrag) maps a drag of the knob
    /// to the value it settles on.
    #[cfg(waterui_feature = "toggle")]
    fn switch(&self, spec: &super::ToggleSpec, env: &Environment) -> super::SwitchLook;

    /// The look of a checkbox toggle, requested and realized like
    /// [`Self::switch`] but taking taps only.
    #[cfg(waterui_feature = "toggle")]
    fn checkbox(&self, spec: &super::ToggleSpec, env: &Environment) -> super::CheckboxLook;

    /// The look of a stepper.
    ///
    /// Hydrolysis measures, places, hit-tests and records the stepper from
    /// the returned look, and requests it again only when `spec` changes;
    /// everything else reaches the look through its ends'
    /// [`Chrome`](super::Chrome) values, so a press, a hover or a value
    /// change moves live operands and records nothing. An end at the limit
    /// of the stepper's range is disabled.
    #[cfg(waterui_feature = "stepper")]
    fn stepper(&self, spec: &super::StepperSpec, env: &Environment) -> super::StepperLook;

    /// The look of a text field, and of a secure field.
    ///
    /// Hydrolysis measures, places and records the field from the returned
    /// look, and requests it again only when `spec` changes; everything else
    /// reaches the look through its [`Chrome`](super::Chrome) and
    /// [`Driven`](super::Driven) values, so a hover, a focus change or the
    /// label floating moves live operands and records nothing.
    #[cfg(any(
        waterui_feature = "text-field",
        waterui_feature = "secure-field",
        waterui_feature = "date-picker",
        waterui_feature = "color-picker"
    ))]
    fn text_field(&self, spec: &super::TextFieldSpec, env: &Environment) -> super::TextFieldLook;

    /// The look of every menu presentation: the picker popup, the text
    /// context menu and the popup window a menu button opens.
    ///
    /// Hydrolysis measures, places and hit-tests a menu from the returned
    /// look's layout and records its panel, separators and selected row
    /// from its parts, and requests it again only when `spec` changes.
    #[cfg(waterui_feature = "menu")]
    fn menu(&self, spec: &super::MenuSpec, env: &Environment) -> super::MenuLook;

    /// The look of a menu picker's field.
    ///
    /// Hydrolysis measures, places, hit-tests and records the field from
    /// the returned look, and requests it again only when `spec` changes;
    /// the popup the field opens is the [`menu`](Self::menu) look.
    #[cfg(any(waterui_feature = "picker", waterui_feature = "date-picker"))]
    fn menu_picker(&self, spec: &super::PickerSpec, env: &Environment) -> super::MenuPickerLook;

    /// The look of a radio group: the indicator each item draws and the
    /// measures the group is laid out by.
    ///
    /// Each item's indicator is live over whether the item is selected, so
    /// a selection change moves the operands of the two items it touches
    /// and records nothing.
    #[cfg(waterui_feature = "picker")]
    fn radio_group(&self, spec: &super::PickerSpec, env: &Environment) -> super::RadioGroupLook;

    /// The look of a segmented picker.
    ///
    /// Hydrolysis measures, places, hit-tests, records and animates the
    /// picker from the returned look, and requests it again only when
    /// `spec` changes; everything else reaches the look through its
    /// [`Driven`](super::Driven) values, which read the picker's
    /// [`SegmentedValue`](super::SegmentedValue) or each segment's
    /// [`Segment`](super::Segment), so a selection change, a hover, a press
    /// or a drag moves live operands and records nothing.
    #[cfg(waterui_feature = "picker")]
    fn segmented_picker(
        &self,
        spec: &super::SegmentedSpec,
        env: &Environment,
    ) -> super::SegmentedLook;

    /// The look of a wheel picker drum: its drum container [`Chrome`](super::Chrome),
    /// centered selection band [`Chrome`](super::Chrome), layout measures, and
    /// row label styles.
    #[cfg(waterui_feature = "picker")]
    fn wheel_picker(&self, spec: &super::PickerSpec, env: &Environment) -> super::WheelPickerLook;

    /// Return how the slider of `spec` looks and responds, as plain data
    /// (water-rs/waterui#1434): the measures it is laid out by, its track,
    /// fill, knob and value indicator as parts over the normalized value,
    /// the motion of that value and how a drag maps to it. Hydrolysis
    /// measures, places, hit-tests, records and animates the slider from
    /// the look alone.
    #[cfg(waterui_feature = "slider")]
    fn slider(&self, spec: &super::SliderSpec, env: &Environment) -> super::SliderLook;

    /// The look of a linear progress indicator, determinate or not.
    ///
    /// Hydrolysis measures, places, records and animates the indicator from
    /// the returned look, and requests it again only when `spec` changes;
    /// the value reaches the look through its [`Driven`](super::Driven)
    /// values, which follow it through the look's value motion. An
    /// indeterminate indicator's motion is the look's repeating values and
    /// rotating parts, which the engine runs.
    fn linear_progress(
        &self,
        spec: &super::ProgressSpec,
        env: &Environment,
    ) -> super::LinearProgressLook;
    /// The look of a circular progress indicator, determinate or not.
    fn circular_progress(
        &self,
        spec: &super::ProgressSpec,
        env: &Environment,
    ) -> super::IndicatorLook;
    /// The look of a loading indicator: an indeterminate indicator that says
    /// work is under way, with no reading to fill.
    fn loading_indicator(
        &self,
        spec: &super::ProgressSpec,
        env: &Environment,
    ) -> super::IndicatorLook;

    /// The look of the navigation chrome: every navigation bar, the back
    /// button of a pushed page and of a collapsed split, and the page
    /// transition's motion.
    ///
    /// Hydrolysis measures, places and hit-tests the chrome from the
    /// returned look and requests it again only when `spec` changes; the
    /// back button's chrome moves live operands on a press, a hover or a
    /// focus change and records nothing.
    #[cfg(waterui_feature = "navigation")]
    fn navigation_bar(
        &self,
        spec: &super::NavigationSpec,
        env: &Environment,
    ) -> super::NavigationBarLook;

    /// The look of a tab container: its bar's surface and divider, the
    /// item layout and measures, the highlight of the selected item and
    /// each item's chrome.
    ///
    /// Hydrolysis measures, places, hit-tests and records the bar from the
    /// returned look and requests it again only when `spec` changes; a
    /// selection change moves the highlight's operands and records nothing.
    #[cfg(waterui_feature = "navigation")]
    fn tabs(&self, spec: &super::TabsSpec, env: &Environment) -> super::TabsLook;

    /// The look of the thumb a scrolling surface draws.
    ///
    /// Hydrolysis sizes and places the thumb from the returned look's
    /// geometry and records it from its part.
    fn scroll_indicator(&self, env: &Environment) -> super::ScrollIndicatorLook;

    /// The look of a badge: a small dot for a count of zero, a count pill
    /// for anything else.
    fn badge(&self, env: &Environment) -> super::BadgeLook;

    /// The look of a list.
    ///
    /// Hydrolysis measures, places and hit-tests a list from the returned
    /// look's metrics, records its rows, separators and dismiss background
    /// from its parts, realizes its controls' chrome and moves a row under
    /// a swipe or a reorder drag as a live operand, and requests the look
    /// again only when `spec` changes.
    #[cfg(waterui_feature = "list")]
    fn list(&self, spec: &super::ListSpec, env: &Environment) -> super::ListLook;

    /// Layout metrics for a key/value list row (`row(...)` / `detail_row(...)`).
    #[cfg(waterui_feature = "list")]
    fn list_row_metrics(&self, _env: &Environment) -> super::ListRowLayoutMetrics {
        super::ListRowLayoutMetrics::default()
    }

    /// The look of a table.
    #[cfg(waterui_feature = "table")]
    fn table(&self, env: &Environment) -> super::TableLook;

    /// The look of a disclosure control and its expandable content layout.
    fn disclosure(&self, spec: &super::DisclosureSpec, env: &Environment) -> super::DisclosureLook {
        super::disclosure::default_disclosure_look(spec, env)
    }

    /// The look of a card container for `style`.
    fn card(&self, style: CardStyle, env: &Environment) -> super::CardLook {
        super::card::default_card_look(style, env)
    }

    /// The look of snackbar overlays presented by a snackbar host.
    fn snackbar(&self, env: &Environment) -> super::SnackbarLook {
        super::snackbar::default_snackbar_look(env)
    }

    /// The look of `.tooltip(...)` hover/focus overlays.
    fn tooltip(&self, env: &Environment) -> super::TooltipLook {
        super::tooltip::default_tooltip_look(env)
    }

    /// The look of a `.floating()` surface and the tokens semantic controls
    /// adopt when placed inside it.
    fn floating(&self, env: &Environment) -> super::FloatingLook {
        super::floating::default_floating_look(env)
    }

    /// The look of a self-drawn modal dialog card.
    fn dialog(&self, env: &Environment) -> super::DialogLook {
        super::dialog::default_dialog_look(env)
    }

    /// The look of a self-drawn modal sheet surface.
    fn sheet(&self, env: &Environment) -> super::SheetLook {
        super::sheet::default_sheet_look(env)
    }

    /// The look of an avatar: default dimensions, container backdrop, and
    /// monogram typography.
    fn avatar(&self, env: &Environment) -> super::AvatarLook {
        super::avatar::default_avatar_look(env)
    }

    /// The look of a pager's page indicator dots and page-snapping motion.
    fn pager_indicator(&self, env: &Environment) -> super::PagerIndicatorLook {
        super::pager::default_pager_indicator_look(env)
    }

    /// The look of a syntax-highlighted code block.
    fn code(&self, env: &Environment) -> super::CodeLook;

    /// The look of a draggable divider in a [`ResizableSplit`](waterui_layout::ResizableSplit).
    fn split_divider(
        &self,
        style: waterui_layout::SplitDividerStyle,
        env: &Environment,
    ) -> super::SplitDividerLook {
        super::resizable_split::default_split_divider_look(style, env)
    }
}

#[cfg(test)]
mod tests {
    use core::time::Duration;
    use waterui_animation::animation::Animation;

    use super::{
        BadgeMetrics, InputFieldMetrics, InteractionMotion, ListDividerMetrics, ListMetrics,
        ListRowMetrics, ListSectionMetrics, ListTrailingControlMetrics, TableMetrics,
        TextCaretMotion,
    };

    #[test]
    fn interaction_motion_default_builders_and_getters() {
        let default_motion = InteractionMotion::default();
        assert_eq!(default_motion, InteractionMotion::new());
        assert!((default_motion.hover_opacity() - 0.0).abs() < f32::EPSILON);
        assert_eq!(default_motion.minimum_press_duration(), Duration::ZERO);
        assert_eq!(default_motion.touch_delay(), Duration::ZERO);

        let fast = Animation::linear(Duration::from_millis(25));
        let slow = Animation::linear(Duration::from_millis(120));
        let built = InteractionMotion::new()
            .with_hover_opacity(0.08)
            .with_focus_opacity(0.12)
            .with_pressed_opacity(0.16)
            .with_dragged_opacity(0.20)
            .with_hover_enter(fast.clone())
            .with_hover_exit(slow.clone())
            .with_focus_enter(fast.clone())
            .with_focus_exit(slow.clone())
            .with_press_fade_in(fast.clone())
            .with_press_fade_out(slow.clone())
            .with_press_grow(slow.clone())
            .with_press_shape(fast.clone())
            .with_minimum_press_duration(Duration::from_millis(90))
            .with_touch_delay(Duration::from_millis(45));

        assert!((built.hover_opacity() - 0.08).abs() < f32::EPSILON);
        assert!((built.focus_opacity() - 0.12).abs() < f32::EPSILON);
        assert!((built.pressed_opacity() - 0.16).abs() < f32::EPSILON);
        assert!((built.dragged_opacity() - 0.20).abs() < f32::EPSILON);
        assert_eq!(built.hover_enter(), &fast);
        assert_eq!(built.hover_exit(), &slow);
        assert_eq!(built.focus_enter(), &fast);
        assert_eq!(built.focus_exit(), &slow);
        assert_eq!(built.press_fade_in(), &fast);
        assert_eq!(built.press_fade_out(), &slow);
        assert_eq!(built.press_grow(), &slow);
        assert_eq!(built.press_shape(), &fast);
        assert_eq!(built.minimum_press_duration(), Duration::from_millis(90));
        assert_eq!(built.touch_delay(), Duration::from_millis(45));
    }

    #[test]
    fn metric_and_caret_builders_round_trip() {
        let caret = TextCaretMotion::default()
            .with_fade_cycle_duration(Duration::from_millis(900))
            .with_frame_interval(Duration::from_millis(450))
            .with_min_opacity(0.15);
        assert_eq!(caret.fade_cycle_duration(), Duration::from_millis(900));
        assert_eq!(caret.frame_interval(), Duration::from_millis(450));
        assert!((caret.min_opacity() - 0.15).abs() < f32::EPSILON);

        let input = InputFieldMetrics::default()
            .with_label_height(16.0)
            .with_min_width(120.0)
            .with_min_height(44.0)
            .with_horizontal_inset(10.0)
            .with_vertical_inset(8.0);
        assert!((input.label_height() - 16.0).abs() < f32::EPSILON);
        assert!((input.min_width() - 120.0).abs() < f32::EPSILON);
        assert!((input.min_height() - 44.0).abs() < f32::EPSILON);
        assert!((input.horizontal_inset() - 10.0).abs() < f32::EPSILON);
        assert!((input.vertical_inset() - 8.0).abs() < f32::EPSILON);

        let list = ListMetrics::new(
            ListRowMetrics::new(48.0, 16.0, 8.0),
            ListDividerMetrics::new(12.0, 4.0),
            ListTrailingControlMetrics::new(20.0, 24.0, 6.0, 5.0),
            ListSectionMetrics::new(32.0, 28.0),
        )
        .with_one_line_row_height(52.0)
        .with_horizontal_inset(18.0)
        .with_vertical_inset(9.0)
        .with_divider_leading_inset(14.0)
        .with_divider_trailing_inset(6.0)
        .with_move_control_width(22.0)
        .with_delete_control_width(26.0)
        .with_trailing_control_spacing(8.0)
        .with_trailing_control_vertical_inset(7.0)
        .with_section_header_height(36.0)
        .with_section_footer_height(30.0);
        assert!((list.one_line_row_height() - 52.0).abs() < f32::EPSILON);
        assert!((list.horizontal_inset() - 18.0).abs() < f32::EPSILON);
        assert!((list.vertical_inset() - 9.0).abs() < f32::EPSILON);
        assert!((list.divider_leading_inset() - 14.0).abs() < f32::EPSILON);
        assert!((list.divider_trailing_inset() - 6.0).abs() < f32::EPSILON);
        assert!((list.move_control_width() - 22.0).abs() < f32::EPSILON);
        assert!((list.delete_control_width() - 26.0).abs() < f32::EPSILON);
        assert!((list.trailing_control_spacing() - 8.0).abs() < f32::EPSILON);
        assert!((list.trailing_control_vertical_inset() - 7.0).abs() < f32::EPSILON);
        assert!((list.section_header_height() - 36.0).abs() < f32::EPSILON);
        assert!((list.section_footer_height() - 30.0).abs() < f32::EPSILON);
        assert!((ListMetrics::default().one_line_row_height() - 0.0).abs() < f32::EPSILON);

        let badge = BadgeMetrics::default()
            .with_small_size(6.0)
            .with_large_size(16.0)
            .with_large_horizontal_padding(4.0)
            .with_small_offset_x(5.0)
            .with_small_offset_y(7.0)
            .with_large_offset_x(11.0)
            .with_large_offset_y(13.0);
        assert!((badge.small_size() - 6.0).abs() < f32::EPSILON);
        assert!((badge.large_size() - 16.0).abs() < f32::EPSILON);
        assert!((badge.large_horizontal_padding() - 4.0).abs() < f32::EPSILON);
        assert!((badge.small_offset_x() - 5.0).abs() < f32::EPSILON);
        assert!((badge.small_offset_y() - 7.0).abs() < f32::EPSILON);
        assert!((badge.large_offset_x() - 11.0).abs() < f32::EPSILON);
        assert!((badge.large_offset_y() - 13.0).abs() < f32::EPSILON);

        let table = TableMetrics::default()
            .with_min_column_width(72.0)
            .with_cell_horizontal_padding(32.0)
            .with_cell_vertical_inset(16.0)
            .with_header_height(56.0)
            .with_row_height(52.0)
            .with_outline_width(1.0);
        assert!((table.min_column_width() - 72.0).abs() < f32::EPSILON);
        assert!((table.cell_horizontal_padding() - 32.0).abs() < f32::EPSILON);
        assert!((table.cell_vertical_inset() - 16.0).abs() < f32::EPSILON);
        assert!((table.header_height() - 56.0).abs() < f32::EPSILON);
        assert!((table.row_height() - 52.0).abs() < f32::EPSILON);
        assert!((table.outline_width() - 1.0).abs() < f32::EPSILON);
    }
}
