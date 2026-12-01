//! Deterministic environment setup for Hydrolysis-backed tests.

use std::path::PathBuf;

use waterui_core::Environment;

/// Installs the framework default colour and font tokens required by
/// Hydrolysis rendering, underneath any entries the environment already
/// carries.
///
/// This goes through the same assembly the runtimes use
/// (`crate::theme::install_theme_tokens`) with no style. It is deliberately
/// *not* a [`crate::Style`]: it carries no widget theme, so tests that mount
/// widgets on the rendered runtime must still supply a real style.
pub fn install_theme(env: &mut Environment) {
    crate::theme::install_theme_tokens(env, None, waterui_controls::theme::ColorScheme::Light);
}

/// Returns the root directory Hydrolysis's own test artifacts are written
/// under.
///
/// `WATERUI_TEST_ARTIFACTS_DIR` wins when set — that is the directory CI
/// uploads after a test run — and otherwise artifacts land in a stable
/// temp-directory location.
#[must_use]
pub fn artifacts_root() -> PathBuf {
    std::env::var_os("WATERUI_TEST_ARTIFACTS_DIR").map_or_else(
        || std::env::temp_dir().join("waterui-testing-artifacts"),
        PathBuf::from,
    )
}

/// Returns the directory one logical test case's artifacts live in, inside
/// `suite`.
#[must_use]
pub fn artifact_case_dir(suite: &str, case: &str) -> PathBuf {
    artifacts_root().join(suite).join(case)
}

/// Builds the canonical PNG path for a named snapshot stage of one case.
///
/// The path is the layout `waterui-testing`'s `TestArtifacts` writes into,
/// so an artifact CI collects keeps its `suite/case/stage.png` shape
/// regardless of which crate wrote it.
#[must_use]
pub fn artifact_snapshot_path(suite: &str, case: &str, stage: &str) -> PathBuf {
    artifact_case_dir(suite, case).join(format!("{stage}.png"))
}

/// A toggle control with no parts, 10 by 20 points and 3 points from its
/// label: what a test style's toggles measure, place and hit-test as.
#[must_use]
pub fn plain_toggle_control() -> crate::theme::ToggleControl {
    crate::theme::ToggleControl::new(
        kurbo::Size::new(10.0, 20.0),
        crate::theme::Motion::uniform(waterui_animation::animation::Animation::linear(
            std::time::Duration::from_millis(100),
        )),
    )
    .label_spacing(3.0)
}

/// A chrome drawing nothing: a clear square surface and a state layer with no
/// feedback, over a 15 millisecond linear motion.
#[must_use]
pub fn plain_chrome() -> crate::theme::Chrome {
    use crate::theme::Surface;
    use crate::theme::{Chrome, CornerShape, FocusIndicator, Motion, PressFeedback, StateLayer};
    Chrome::new(
        Surface::clear(CornerShape::radius(0.0)),
        StateLayer::new(waterui_graphics::Color::new(
            waterui_controls::theme::color::Foreground,
        )),
        PressFeedback::new(),
        FocusIndicator::Tint,
        Motion::uniform(waterui_animation::animation::Animation::linear(
            std::time::Duration::from_millis(15),
        )),
    )
}

/// The measures of a test style's navigation chrome: 64 point bars and a
/// 40 point back button.
#[must_use]
#[cfg(waterui_feature = "navigation")]
pub const fn plain_navigation_metrics() -> crate::theme::NavigationMetrics {
    crate::theme::NavigationMetrics {
        automatic_bar_height: 64.0,
        inline_bar_height: 64.0,
        medium_bar_height: 112.0,
        large_bar_height: 152.0,
        inline_title_height: 28.0,
        medium_title_height: 36.0,
        large_title_height: 36.0,
        title_leading_inset: 16.0,
        title_trailing_inset: 16.0,
        large_title_bottom_inset: 28.0,
        horizontal_inset: 4.0,
        item_spacing: 0.0,
        search_height: 56.0,
        search_vertical_inset: 4.0,
        back_button_size: 40.0,
        back_button_leading_inset: 4.0,
        back_button_top_inset: 12.0,
    }
}

/// The page transition of a test style: 450 milliseconds on the standard
/// easing.
#[must_use]
#[cfg(waterui_feature = "navigation")]
pub const fn plain_navigation_motion() -> crate::theme::NavigationMotion {
    crate::theme::NavigationMotion {
        transition_duration: std::time::Duration::from_millis(450),
        transition_easing: waterui_animation::easing::EasingCurve::bezier(0.2, 0.0, 0.0, 1.0),
        shared_axis_slide_distance: 30.0,
        fade_through_threshold: 0.35,
    }
}

/// A navigation look measured by [`plain_navigation_metrics`], drawing
/// nothing: what a test style's navigation chrome measures, places and
/// hit-tests as.
#[must_use]
#[cfg(waterui_feature = "navigation")]
pub fn plain_navigation_look() -> crate::theme::NavigationBarLook {
    crate::theme::NavigationBarLook::new(
        plain_navigation_metrics(),
        plain_navigation_motion(),
        plain_chrome(),
        crate::theme::Custom::new((), |_recorder, _frame, ()| {}),
    )
}

/// The measures of a test style's tab bars: 48 points high, items at least
/// 48 points wide.
#[must_use]
#[cfg(waterui_feature = "navigation")]
pub const fn plain_tabs_metrics() -> crate::theme::TabsMetrics {
    crate::theme::TabsMetrics {
        bar_height: 48.0,
        button_min_width: 48.0,
        button_horizontal_inset: 16.0,
        icon_label_spacing: 4.0,
        icon_size: 24.0,
    }
}

/// The motion of a test style's tab highlights: 15 milliseconds, linear.
#[must_use]
#[cfg(waterui_feature = "navigation")]
pub fn plain_tabs_motion() -> crate::theme::Motion {
    crate::theme::Motion::uniform(waterui_animation::animation::Animation::linear(
        std::time::Duration::from_millis(15),
    ))
}

/// A tabs look measured by [`plain_tabs_metrics`], drawing nothing: what a
/// test style's tab containers measure, place and hit-test as.
#[must_use]
#[cfg(waterui_feature = "navigation")]
pub fn plain_tabs_look() -> crate::theme::TabsLook {
    use crate::theme::Custom;
    crate::theme::TabsLook::new(
        plain_tabs_metrics(),
        Custom::new((), |_recorder, _frame, ()| {}),
        Custom::new((), |_recorder, _frame, ()| {}),
        plain_tabs_motion(),
        |_item, _selected| plain_chrome(),
    )
}

/// A stepper look with ends 14 by 14 points, 4 points apart and 8 points from
/// the label, drawing nothing: what a test style's steppers measure, place
/// and hit-test as.
#[must_use]
pub fn plain_stepper_look() -> crate::theme::StepperLook {
    crate::theme::StepperLook::new(plain_chrome(), plain_chrome(), kurbo::Size::new(14.0, 14.0))
        .spacing(4.0)
        .label_spacing(8.0)
}

/// The measures of a test style's menus: 56 point rows, 12 points of vertical
/// padding, 16 of horizontal, at least 112 points wide and at most 320.
#[must_use]
#[cfg(waterui_feature = "menu")]
pub const fn plain_menu_layout() -> crate::theme::MenuLayout {
    crate::theme::MenuLayout {
        row_height: 56.0,
        horizontal_padding: 16.0,
        vertical_padding: 12.0,
        min_width: 112.0,
        max_width: 320.0,
        width_per_char: 8.5,
        separator_horizontal_inset: 16.0,
        separator_thickness: 1.0,
    }
}

/// A menu look measured by [`plain_menu_layout`], drawing nothing.
///
/// Its panel is clear, with 4-point corners and no elevation. It is what a
/// test style's picker popups, text context menus and popup windows measure,
/// place and hit-test as.
#[must_use]
#[cfg(waterui_feature = "menu")]
pub fn plain_menu_look() -> crate::theme::MenuLook {
    use crate::theme::{CornerShape, Custom, Surface};
    crate::theme::MenuLook::new(
        plain_menu_layout(),
        Surface::clear(CornerShape::radius(4.0)),
        Custom::new((), |_recorder, _frame, ()| {}),
    )
}

/// A list look drawing nothing.
///
/// Rows are at least 56 points tall inset 16 by 10 points, with 16-point
/// separator insets, a 20-point move control, a 26-point delete control and
/// section headers 48 and footers 40 points tall. A swipe dismisses at half the row's width, a reorder drag steps at
/// half a slot, a drag begins after 8 points and rows settle over 15
/// milliseconds.
#[must_use]
#[cfg(waterui_feature = "list")]
pub fn plain_list_look() -> crate::theme::ListLook {
    use crate::theme::{Custom, ListControls, ListGestures, ListLook, ListMetrics};
    ListLook::new(
        ListMetrics {
            one_line_row_height: 56.0,
            horizontal_inset: 16.0,
            vertical_inset: 10.0,
            divider_leading_inset: 16.0,
            divider_trailing_inset: 16.0,
            move_control_width: 20.0,
            delete_control_width: 26.0,
            trailing_control_spacing: 6.0,
            trailing_control_vertical_inset: 6.0,
            section_header_height: 48.0,
            section_footer_height: 40.0,
        },
        ListGestures {
            swipe_threshold: 0.5,
            reorder_threshold: 0.5,
            slop: 8.0,
            settle: waterui_animation::animation::Animation::linear(
                std::time::Duration::from_millis(15),
            ),
        },
        Custom::new((), |_recorder, _frame, ()| {}),
        Custom::new((), |_recorder, _frame, ()| {}),
        ListControls {
            move_up: plain_chrome(),
            move_down: plain_chrome(),
            delete: plain_chrome(),
        },
    )
    .style_metrics(crate::theme::ListStyleMetrics::plain())
}

/// A table look drawing nothing: columns at least 72 points wide, padded 32
/// points, cells inset 16 points vertically, a header 56 points tall and
/// rows 52 points tall.
#[must_use]
#[cfg(waterui_feature = "table")]
pub fn plain_table_look() -> crate::theme::TableLook {
    use crate::theme::{Custom, TableLook, TableMetrics};
    TableLook::new(
        TableMetrics {
            min_column_width: 72.0,
            cell_horizontal_padding: 32.0,
            cell_vertical_inset: 16.0,
            header_height: 56.0,
            row_height: 52.0,
            outline_width: 1.0,
        },
        Custom::new((), |_recorder, _frame, ()| {}),
        Custom::new((), |_recorder, _frame, ()| {}),
        Custom::new((), |_recorder, _frame, ()| {}),
        Custom::new((), |_recorder, _frame, ()| {}),
    )
}

/// A badge look drawing nothing: a 6-point dot and a 16-point count pill
/// padded 4 points, in the default font and white.
#[must_use]
pub fn plain_badge_look() -> crate::theme::BadgeLook {
    use crate::theme::{BadgeLook, BadgeMetrics, Custom};
    BadgeLook::new(
        BadgeMetrics {
            small_size: 6.0,
            large_size: 16.0,
            large_horizontal_padding: 4.0,
            small_offset_x: 6.0,
            small_offset_y: 6.0,
            large_offset_x: 12.0,
            large_offset_y: 14.0,
        },
        waterui_text::font::Font::default(),
        waterui_graphics::Color::srgb(255, 255, 255),
        Custom::new((), |_recorder, _frame, ()| {}),
        Custom::new((), |_recorder, _frame, ()| {}),
    )
}

/// A scroll indicator look drawing nothing: a thumb 2.5 points thick, 6.5
/// while dragged, inset 1.5 points from the edge, at least 12 points long,
/// taking a drag in a 12-point gutter.
#[must_use]
pub fn plain_scroll_indicator_look() -> crate::theme::ScrollIndicatorLook {
    use crate::theme::{Custom, ScrollIndicatorLook};
    ScrollIndicatorLook::new(2.5, 6.5, Custom::new((), |_recorder, _frame, ()| {}))
        .edge_inset(1.5)
        .min_extent(12.0)
        .gutter(12.0)
}

/// A menu picker look drawing nothing: a field at least 72 by 28 points,
/// inset 8 by 6 points with 18 points for the indicator, 8 points below its
/// label and 4 points above the popup it opens.
#[must_use]
pub fn plain_menu_picker_look() -> crate::theme::MenuPickerLook {
    crate::theme::MenuPickerLook::new(
        plain_chrome(),
        crate::theme::MenuPickerLayout {
            min_width: 72.0,
            min_height: 28.0,
            horizontal_inset: 8.0,
            vertical_inset: 6.0,
            label_spacing: 8.0,
            indicator_space: 18.0,
            popup_gap: 4.0,
        },
    )
}

/// A radio group look drawing nothing: indicators 16 points square and
/// 8 points from their labels, in rows 8 points apart, in a group at least
/// 72 by 28 points inset 8 by 6 points.
#[must_use]
pub fn plain_radio_group_look() -> crate::theme::RadioGroupLook {
    use crate::theme::{Motion, RadioGroupLook, RadioLayout, ToggleControl};
    RadioGroupLook::new(
        ToggleControl::new(
            kurbo::Size::new(16.0, 16.0),
            Motion::uniform(waterui_animation::animation::Animation::linear(
                std::time::Duration::from_millis(1),
            )),
        )
        .label_spacing(8.0),
        RadioLayout {
            min_width: 72.0,
            min_height: 28.0,
            horizontal_inset: 8.0,
            vertical_inset: 6.0,
            label_spacing: 8.0,
            row_spacing: 8.0,
        },
    )
}

/// A wheel picker look drawing nothing: a 5-row drum whose row height and
/// minimum width scale with `spec.size()`, with 16-point horizontal insets and
/// 6-point label spacing and selection-band inset.
#[must_use]
#[cfg(waterui_feature = "picker")]
pub fn plain_wheel_picker_look(spec: &crate::theme::PickerSpec) -> crate::theme::WheelPickerLook {
    use crate::theme::{WheelPickerLayout, WheelPickerLook};
    use waterui_controls::ControlSize;
    let (row_height, min_width) = match spec.size() {
        ControlSize::ExtraSmall => (24.0, 120.0),
        ControlSize::Small => (28.0, 144.0),
        ControlSize::Large => (36.0, 192.0),
        ControlSize::ExtraLarge => (40.0, 216.0),
        _ => (32.0, 168.0),
    };
    WheelPickerLook::new(
        plain_chrome(),
        plain_chrome().pointer_only(),
        WheelPickerLayout {
            min_width,
            row_height,
            visible_rows: 5,
            horizontal_inset: 16.0,
            label_spacing: 6.0,
            highlight_inset: 6.0,
        },
    )
}

/// A segmented look drawing nothing: what a test style's segmented pickers
/// measure, place and hit-test as.
///
/// Its row is at least 28 points tall, its labels are padded 8 by 6 points
/// in segments at least 58 points wide, 8 points below the heading, in the
/// default font and foreground.
#[must_use]
#[cfg(waterui_feature = "picker")]
pub fn plain_segmented_look() -> crate::theme::SegmentedLook {
    use crate::theme::{Motion, SegmentLabel, SegmentedLayout, SegmentedLook};
    SegmentedLook::new(
        SegmentedLayout {
            row_height: 28.0,
            label_padding: kurbo::Vec2::new(8.0, 6.0),
            minimum_segment_width: 58.0,
            minimum_width: 72.0,
            label_spacing: 8.0,
            reach: 0.0,
        },
        SegmentLabel::new(
            waterui_text::font::Font::default(),
            waterui_graphics::Color::new(waterui_controls::theme::color::Foreground),
        ),
        Motion::uniform(waterui_animation::animation::Animation::linear(
            std::time::Duration::from_millis(15),
        )),
    )
}

/// A text field look over `container` and `metrics`.
///
/// Its floating label moves by a 15 ms linear motion, and its caret, selection
/// and placeholder are plain: what a test style's fields measure, place and
/// hit-test as.
#[must_use]
pub fn plain_text_field_look(
    container: crate::theme::Chrome,
    metrics: crate::theme::InputFieldMetrics,
) -> crate::theme::TextFieldLook {
    use crate::theme::{Caret, FloatingLabel, Label, TextCaretMotion, TextFieldLook, ValueMotion};
    use cherenkov_record::Paint;
    use std::time::Duration;
    use waterui_animation::animation::Animation;
    use waterui_graphics::color::Srgb;
    let label = FloatingLabel::new(
        Label::new(),
        ValueMotion::Follow(Animation::linear(Duration::from_millis(15))),
    )
    .scale(0.75)
    .top(4.0);
    let caret = Caret::new(
        Paint::Solid(Srgb::new(0.12, 0.14, 0.18).resolve()),
        TextCaretMotion {
            fade_cycle_duration: Duration::from_millis(1_060),
            frame_interval: Duration::from_millis(530),
            min_opacity: 0.2,
        },
    );
    let selection = Paint::Solid(Srgb::new(0.20, 0.45, 0.90).resolve().with_alpha(0.28));
    TextFieldLook::new(container, metrics, label, caret, selection)
        .placeholder(Label::new().color(waterui_graphics::Color::srgb(0, 0, 0)))
}

/// The metrics a test style's fields lay out by.
#[must_use]
pub const fn plain_input_metrics() -> crate::theme::InputFieldMetrics {
    crate::theme::InputFieldMetrics {
        label_height: 14.0,
        min_width: 100.0,
        min_height: 32.0,
        horizontal_inset: 8.0,
        vertical_inset: 6.0,
    }
}

mod test_style {
    #[cfg(waterui_feature = "table")]
    use crate::theme::TableLook;
    #[cfg(waterui_feature = "list")]
    use crate::theme::{ListLook, ListSpec};
    #[cfg(waterui_feature = "navigation")]
    use crate::theme::{NavigationBarLook, NavigationSpec};
    use std::time::Duration;

    #[cfg(waterui_feature = "picker")]
    use crate::theme::RadioGroupLook;
    use crate::theme::{
        BadgeLook, ButtonLook, ButtonSpec, Chrome, CornerShape, FocusIndicator, HitRegion,
        IndicatorLook, Label, LinearProgressLook, Motion, PressFeedback, ProgressControl,
        ProgressSpec, ScrollIndicatorLook, StateLayer, Surface, WidgetTheme,
    };
    #[cfg(waterui_feature = "toggle")]
    use crate::theme::{CheckboxLook, SwitchDrag, SwitchLook, ToggleSpec};
    #[cfg(waterui_feature = "slider")]
    use crate::theme::{DragMapping, Knob, SliderLayout, SliderLook, SliderSpec};
    #[cfg(waterui_feature = "menu")]
    use crate::theme::{MenuLook, MenuSpec};
    #[cfg(any(waterui_feature = "picker", waterui_feature = "date-picker"))]
    use crate::theme::{MenuPickerLook, PickerSpec};
    #[cfg(waterui_feature = "stepper")]
    use crate::theme::{StepperLook, StepperSpec};
    #[cfg(waterui_feature = "navigation")]
    use crate::theme::{TabsLook, TabsSpec};
    #[cfg(any(
        waterui_feature = "text-field",
        waterui_feature = "secure-field",
        waterui_feature = "date-picker",
        waterui_feature = "color-picker"
    ))]
    use crate::theme::{TextFieldLook, TextFieldSpec};
    use waterui_animation::animation::Animation;
    use waterui_core::Environment;
    use waterui_graphics::color::Color;

    type TokenInstaller = std::sync::Arc<dyn Fn(&mut Environment) + Send + Sync>;
    #[cfg(waterui_feature = "list")]
    type ListLookOverride =
        std::sync::Arc<dyn Fn(&ListSpec, &Environment) -> ListLook + Send + Sync>;

    /// The smallest [`crate::Style`] a rendered mount can run under.
    ///
    /// `TestStyle` exists for tests whose subject is the backend's own
    /// machinery — layout, dispatch, scroll, accessibility — rather than a
    /// style package's chrome: its metrics are coherent (a button lays out,
    /// a field proposes a floor) so widgets take real frames, and its draw
    /// calls record nothing so no pixel depends on it. A test asserting a
    /// style package's metrics or paint belongs with that package instead.
    ///
    /// `install_tokens` is a no-op by default; a test that probes the token
    /// layer supplies its own installer through [`Self::with_token_installer`]
    /// instead of re-implementing [`WidgetTheme`].
    #[derive(Clone)]
    pub struct TestStyle {
        token_installer: Option<TokenInstaller>,
        #[cfg(waterui_feature = "list")]
        list_look: Option<ListLookOverride>,
    }

    impl TestStyle {
        /// The minimal style: framework-default tokens only.
        #[must_use]
        pub fn new() -> Self {
            Self {
                token_installer: None,
                #[cfg(waterui_feature = "list")]
                list_look: None,
            }
        }

        /// A minimal style that additionally runs `install` during
        /// `install_tokens` — the seam a token-layer probe hooks.
        #[must_use]
        pub fn with_token_installer(
            install: impl Fn(&mut Environment) + Send + Sync + 'static,
        ) -> Self {
            Self {
                token_installer: Some(std::sync::Arc::new(install)),
                #[cfg(waterui_feature = "list")]
                list_look: None,
            }
        }

        /// Override the [`ListLook`] returned by [`WidgetTheme::list`].
        #[cfg(waterui_feature = "list")]
        #[must_use]
        pub fn with_list_look(
            mut self,
            list: impl Fn(&ListSpec, &Environment) -> ListLook + Send + Sync + 'static,
        ) -> Self {
            self.list_look = Some(std::sync::Arc::new(list));
            self
        }
    }

    impl Default for TestStyle {
        fn default() -> Self {
            Self::new()
        }
    }

    impl core::fmt::Debug for TestStyle {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("TestStyle").finish_non_exhaustive()
        }
    }

    impl crate::Style for TestStyle {
        fn install_tokens(&self, env: &mut Environment) {
            if let Some(install) = &self.token_installer {
                install(env);
            }
        }
    }

    impl WidgetTheme for TestStyle {
        /// A button with no visible chrome: a clear surface, a state layer
        /// with no opacity in any state and no press feedback, so a test
        /// sees the button's content and layout alone.
        fn button(&self, _spec: &ButtonSpec, _env: &Environment) -> ButtonLook {
            let chrome = Chrome::new(
                Surface::clear(CornerShape::radius(0.0)),
                StateLayer::new(Color::new(waterui_controls::theme::color::Foreground)),
                PressFeedback::new(),
                FocusIndicator::Tint,
                Motion::uniform(Animation::linear(Duration::from_millis(15))),
            )
            // The theme's `touch_delay`.
            .hit(HitRegion::NONE.press_delay(Duration::from_millis(150)));
            ButtonLook::new(chrome, Label::new())
                .padding(1.0, 2.0)
                .minimum_size(kurbo::Size::new(123.0, 45.0))
        }

        #[cfg(waterui_feature = "toggle")]
        fn switch(&self, spec: &ToggleSpec, _env: &Environment) -> SwitchLook {
            SwitchLook::new(
                super::plain_toggle_control(),
                SwitchDrag::new(6.0, spec.direction()),
            )
        }

        #[cfg(waterui_feature = "toggle")]
        fn checkbox(&self, _spec: &ToggleSpec, _env: &Environment) -> CheckboxLook {
            CheckboxLook::new(super::plain_toggle_control())
                .with_mixed(super::plain_toggle_control())
        }

        #[cfg(waterui_feature = "stepper")]
        fn stepper(&self, _spec: &StepperSpec, _env: &Environment) -> StepperLook {
            super::plain_stepper_look()
        }

        #[cfg(any(
            waterui_feature = "text-field",
            waterui_feature = "secure-field",
            waterui_feature = "date-picker",
            waterui_feature = "color-picker"
        ))]
        fn text_field(&self, _spec: &TextFieldSpec, _env: &Environment) -> TextFieldLook {
            super::plain_text_field_look(super::plain_chrome(), super::plain_input_metrics())
        }

        #[cfg(waterui_feature = "menu")]
        fn menu(&self, _spec: &MenuSpec, _env: &Environment) -> MenuLook {
            super::plain_menu_look()
        }

        #[cfg(any(waterui_feature = "picker", waterui_feature = "date-picker"))]
        fn menu_picker(&self, _spec: &PickerSpec, _env: &Environment) -> MenuPickerLook {
            super::plain_menu_picker_look()
        }

        #[cfg(waterui_feature = "picker")]
        fn radio_group(&self, _spec: &PickerSpec, _env: &Environment) -> RadioGroupLook {
            super::plain_radio_group_look()
        }

        #[cfg(waterui_feature = "picker")]
        fn segmented_picker(
            &self,
            _spec: &crate::theme::SegmentedSpec,
            _env: &Environment,
        ) -> crate::theme::SegmentedLook {
            super::plain_segmented_look()
        }

        #[cfg(waterui_feature = "picker")]
        fn wheel_picker(
            &self,
            spec: &PickerSpec,
            _env: &Environment,
        ) -> crate::theme::WheelPickerLook {
            super::plain_wheel_picker_look(spec)
        }

        #[cfg(waterui_feature = "slider")]
        fn slider(&self, _spec: &SliderSpec, _env: &Environment) -> SliderLook {
            SliderLook::new(
                SliderLayout {
                    row_height: 44.0,
                    track_inset: 12.0,
                    label_inset: 12.0,
                    label_gap: 8.0,
                    minimum_track: 72.0,
                    label_spacing: Some(6.0),
                },
                Knob {
                    size: kurbo::Size::new(4.0, 44.0),
                    hit: HitRegion::NONE,
                },
                DragMapping::Absolute,
                Motion::uniform(Animation::linear(Duration::from_millis(15))),
            )
        }

        /// A bar with no parts: a 72 wide, 8 tall track inset 8 from each
        /// side, below a label band 18 tall and 10 away and above a value
        /// label 6 away.
        fn linear_progress(&self, _spec: &ProgressSpec, _env: &Environment) -> LinearProgressLook {
            LinearProgressLook::new(
                ProgressControl::new(
                    kurbo::Size::new(72.0, 8.0),
                    Motion::uniform(Animation::linear(Duration::from_millis(15))),
                ),
                8.0,
            )
            .label_band(18.0, 10.0)
            .value_label_band(6.0)
        }

        /// A 32 square with no parts.
        fn circular_progress(&self, _spec: &ProgressSpec, _env: &Environment) -> IndicatorLook {
            IndicatorLook::new(ProgressControl::new(
                kurbo::Size::new(32.0, 32.0),
                Motion::uniform(Animation::linear(Duration::from_millis(15))),
            ))
        }

        /// A 48 square with no parts.
        fn loading_indicator(&self, _spec: &ProgressSpec, _env: &Environment) -> IndicatorLook {
            IndicatorLook::new(ProgressControl::new(
                kurbo::Size::new(48.0, 48.0),
                Motion::uniform(Animation::linear(Duration::from_millis(15))),
            ))
        }

        #[cfg(waterui_feature = "navigation")]
        fn navigation_bar(&self, _spec: &NavigationSpec, _env: &Environment) -> NavigationBarLook {
            super::plain_navigation_look()
        }

        #[cfg(waterui_feature = "navigation")]
        fn tabs(&self, _spec: &TabsSpec, _env: &Environment) -> TabsLook {
            super::plain_tabs_look()
        }

        fn scroll_indicator(&self, _env: &Environment) -> ScrollIndicatorLook {
            super::plain_scroll_indicator_look()
        }

        fn badge(&self, _env: &Environment) -> BadgeLook {
            super::plain_badge_look()
        }

        #[cfg(waterui_feature = "list")]
        fn list(&self, spec: &ListSpec, env: &Environment) -> ListLook {
            if let Some(override_fn) = &self.list_look {
                return override_fn(spec, env);
            }
            super::plain_list_look()
                .style_metrics(crate::theme::ListStyleMetrics::default_for(spec.style()))
        }

        #[cfg(waterui_feature = "table")]
        fn table(&self, _env: &Environment) -> TableLook {
            super::plain_table_look()
        }

        fn code(&self, env: &Environment) -> crate::theme::CodeLook {
            crate::theme::default_code_look(env)
        }
    }
}

pub use test_style::TestStyle;
