//! The dialog look of the theme contract: what a theme returns for a
//! self-drawn modal dialog card ([`DialogLook`]).

use waterui_controls::button::ButtonStyle;
use waterui_core::Environment;
use waterui_core::layout::Alignment;
use waterui_graphics::color::Color;
use waterui_graphics::color::token::{Accent, Error, Foreground, MutedForeground, Scrim, Surface};
use waterui_layout::padding::EdgeInsets;
use waterui_shape::background::Glass;
use waterui_text::font::{Body, Font, FontWeight, Headline};

/// How a dialog card arranges its action buttons.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum DialogActionsLayout {
    /// Buttons size to their labels in a single horizontal row aligned by
    /// `alignment` (for example, trailing text actions).
    Row {
        /// Horizontal alignment of the action row inside the dialog card.
        alignment: Alignment,
    },
    /// Equal-width full-row buttons: placed side-by-side when the dialog has at
    /// most `max_horizontal` actions (typically 2), and stacked vertically at
    /// full card width otherwise.
    EqualSlots {
        /// Maximum action count placed side-by-side before stacking vertically.
        max_horizontal: usize,
        /// Minimum height of each action button in logical points.
        button_min_height: f32,
    },
}

/// Visual and layout tokens used by Hydrolysis's self-drawn dialog card.
///
/// Style packages return a [`DialogLook`] from
/// [`WidgetTheme::dialog`](super::WidgetTheme::dialog) so Hydrolysis dialogs
/// match the active design system. [`DialogLook::default`] supplies neutral
/// baseline values built from standard theme color tokens.
#[derive(Debug, Clone)]
pub struct DialogLook {
    /// Full-window dimming backdrop color behind the dialog card.
    pub scrim_color: Color,
    /// Container surface fill color when [`Self::background_glass`] is `None`.
    pub container_color: Color,
    /// Optional glass backdrop replacing the solid [`Self::container_color`] fill.
    pub background_glass: Option<Glass>,
    /// Headline font used when a supporting message is present (and as the
    /// fallback when [`Self::title_only_font`] is `None`).
    pub title_font: Font,
    /// Optional title font used when the dialog has no supporting message.
    pub title_only_font: Option<Font>,
    /// Supporting message font.
    pub message_font: Font,
    /// Whether a title-only dialog (no supporting message) centers its title
    /// horizontally inside the header area.
    pub center_title_only: bool,
    /// Headline text color.
    pub title_color: Color,
    /// Supporting message text color.
    pub message_color: Color,
    /// Label color for the emphasized confirmation action (or emphasized cancel
    /// action when [`Self::emphasize_cancel_with_destructive`] applies).
    pub primary_action_color: Color,
    /// Label color for destructive actions.
    pub destructive_action_color: Color,
    /// Label color for non-primary, non-destructive actions (such as cancel).
    pub default_action_color: Color,
    /// Button chrome style for the emphasized action.
    pub primary_action_style: ButtonStyle,
    /// Button chrome style for destructive actions.
    pub destructive_action_style: ButtonStyle,
    /// Button chrome style for non-primary, non-destructive actions.
    pub default_action_style: ButtonStyle,
    /// Font weight for non-emphasized dialog action labels.
    pub action_label_weight: FontWeight,
    /// Whether the cancel action becomes the emphasized primary button when
    /// paired with a destructive action.
    pub emphasize_cancel_with_destructive: bool,
    /// Container corner radius in logical points.
    pub corner_radius: f32,
    /// Outer margin kept between the dialog card and the viewport edges.
    pub viewport_padding: EdgeInsets,
    /// Inner padding around the dialog contents.
    pub content_padding: EdgeInsets,
    /// Additional horizontal inset applied to the title and message block
    /// inside [`Self::content_padding`], allowing bottom capsule buttons to sit
    /// concentrically closer to the card's outer corners.
    pub header_horizontal_inset: f32,
    /// Minimum card width in logical points.
    pub min_width: f32,
    /// Maximum card width in logical points.
    pub max_width: f32,
    /// Vertical spacing between headline and supporting message text.
    pub content_spacing: f32,
    /// Extra top spacing above the action area.
    pub actions_top_padding: f32,
    /// Spacing between adjacent action buttons.
    pub actions_spacing: f32,
    /// Layout strategy for the action buttons inside the dialog card.
    pub actions_layout: DialogActionsLayout,
    /// Primary (key) drop shadow color.
    pub shadow_color: Color,
    /// Primary (key) drop shadow blur radius in logical points (`0.0` disables).
    pub shadow_radius: f32,
    /// Primary (key) drop shadow vertical offset in logical points.
    pub shadow_offset_y: f32,
    /// Secondary (ambient) drop shadow color.
    pub ambient_shadow_color: Color,
    /// Secondary (ambient) drop shadow blur radius in logical points (`0.0` disables).
    pub ambient_shadow_radius: f32,
    /// Secondary (ambient) drop shadow vertical offset in logical points.
    pub ambient_shadow_offset_y: f32,
}

impl Default for DialogLook {
    fn default() -> Self {
        Self {
            scrim_color: Color::new(Scrim),
            container_color: Color::new(Surface),
            background_glass: None,
            title_font: Font::from(Headline),
            title_only_font: None,
            message_font: Font::from(Body),
            center_title_only: false,
            title_color: Color::new(Foreground),
            message_color: Color::new(MutedForeground),
            primary_action_color: Color::new(Accent),
            destructive_action_color: Color::new(Error),
            default_action_color: Color::new(Foreground),
            primary_action_style: ButtonStyle::Plain,
            destructive_action_style: ButtonStyle::Plain,
            default_action_style: ButtonStyle::Plain,
            action_label_weight: FontWeight::Normal,
            emphasize_cancel_with_destructive: false,
            // Neutral defaults so a build without a style package still draws
            // a readable, well-proportioned dialog card.
            corner_radius: 12.0,
            viewport_padding: EdgeInsets::all(24.0),
            content_padding: EdgeInsets::all(20.0),
            header_horizontal_inset: 0.0,
            min_width: 260.0,
            max_width: 480.0,
            content_spacing: 12.0,
            actions_top_padding: 8.0,
            actions_spacing: 8.0,
            actions_layout: DialogActionsLayout::Row {
                alignment: Alignment::Trailing,
            },
            shadow_color: Color::srgb(0, 0, 0).with_opacity(0.0),
            shadow_radius: 0.0,
            shadow_offset_y: 0.0,
            ambient_shadow_color: Color::srgb(0, 0, 0).with_opacity(0.0),
            ambient_shadow_radius: 0.0,
            ambient_shadow_offset_y: 0.0,
        }
    }
}

/// Default framework dialog look used until a style package overrides
/// [`WidgetTheme::dialog`](super::WidgetTheme::dialog).
#[must_use]
pub fn default_dialog_look(_env: &Environment) -> DialogLook {
    DialogLook::default()
}
