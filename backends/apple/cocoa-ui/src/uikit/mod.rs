//! `UIKit`, the user-interface framework of iOS.
//!
//! An iOS application is started with [`run`] and a set of
//! [`ApplicationHandlers`]. The system then connects a [`WindowScene`] for the
//! application's window, and the scene handler answers with the [`Window`] to
//! show in it, usually rooted in a [`ViewController`] whose [`HostView`] fills
//! the window.
//!
//! The application's `Info.plist` must name `SceneDelegate` as the delegate
//! class of its window scene configuration: that is the class through which
//! the system reaches the scene handler.
//!
//! ```no_run
//! use cocoa_ui::MainThreadMarker;
//! use cocoa_ui::uikit::{self, ApplicationHandlers, ViewController, Window, window_root};
//!
//! let mtm = MainThreadMarker::new().expect("main runs on the main thread");
//! uikit::run(
//!     mtm,
//!     ApplicationHandlers::new(|scene| {
//!         let window = Window::new(scene);
//!         let controller = ViewController::new(scene.main_thread(), window_root(scene.main_thread()));
//!         controller.host_view().set_layout_handler(|_view| {
//!             // Give the subviews their frames here.
//!         });
//!         window.set_root_view_controller(&controller);
//!         window.make_key_and_visible();
//!         window
//!     }),
//! );
//! ```

pub mod alert;
mod appearance;
mod application;
mod badge;
pub mod button;
mod calendar_view;
#[cfg(target_abi = "macabi")]
pub mod catalyst;
#[cfg(all(target_abi = "macabi", feature = "native-test"))]
#[doc(hidden)]
pub mod catalyst_menu;
#[cfg(target_abi = "macabi")]
mod catalyst_tracking;
mod color_view;
pub mod color_well;
mod context_menu;
mod date_picker;
pub mod disclosure;
pub mod drag_drop;
pub mod gesture;
mod menu_panel;
#[cfg(feature = "native-test")]
#[doc(hidden)]
pub mod native_test;
pub use color_well::ColorWell;
pub use context_menu::{
    ContextMenu, ContextMenuConfiguration, ContextMenuHandlers, preview_controller,
    targeted_preview,
};
pub use menu_panel::{ContextMenuPopover, PanelPalette, PanelSlot};
pub mod colors;
mod host_view;
pub mod image;
pub mod input_view;
mod key_commands;
pub mod keyboard;
mod keyboard_band;
pub use keyboard_band::KeyboardBand;
mod menu;
mod navigation;
mod pager;
pub use pointer::{CursorInteraction, PointerCursor, PointerInteraction};
mod resizable_split;
mod search_bar;
pub mod sheet;
mod split;
pub mod surface_view;
mod tabs;
mod tooltip;
mod trait_change;
pub mod view_controller;
mod window;

#[cfg(feature = "dialog")]
pub use alert::AlertController;
pub use appearance::{ColorSchemeObservation, DisplayScaleObservation, current_scheme};
pub use application::{
    ApplicationHandlers, ApplicationState, BackgroundTask, MenuBuilder, WindowScene,
    application_state, begin_background_task, request_main_menu_rebuild, run,
    set_main_menu_builder,
};
pub use badge::BadgeView;
pub use button::{Button, CocoaUiButton};
pub use calendar_view::CalendarView;
pub use color_view::ColorView;
pub use colors::UiColor;
pub use date_picker::{DatePicker, DatePickerMode};
pub use gesture::GestureAttachment;
pub use host_view::{HitTest, HostView, window_root};
pub use image::ImageView;
pub use sheet::{SheetController, SheetDetentSpec};
pub mod label;
pub use key_commands::KeyCommands;
pub use menu::{Menu, MenuAction, MenuButton, MenuElement, edit_menu};
mod picker;
mod pointer;
pub use picker::{Picker, WHEEL_ROW_HEIGHT};
pub mod toggle;
pub use label::Label;
mod slider;
pub mod text_field;
pub use slider::Slider;
mod progress;
pub use progress::Progress;
mod scroll;
pub use scroll::ScrollView;
mod stepper;
pub use menu::{elements, menu, menu_with_identifier};
pub use navigation::{
    BarButton, LargeTitle, NavBar, NavContentController, NavPage, NavSearch, NavigationController,
    SearchBarPlacement, SearchUpdater, bar_item, bar_item_accessibility_label, first_button,
    first_control, image_bar_item, mirror_enabled, title_bar_item,
};
pub use pager::PagerView;
pub use resizable_split::ResizableSplitView;
pub use search_bar::SearchBar;
pub use split::{ColumnWidth, SplitColumnController, SplitController};
pub mod table;
pub use crate::geometry::IndexPath;
pub use stepper::Stepper;
pub use table::{
    SectionKind, SwipeActionItem, SwipeActionsConfig, SwipeEdge, TableCell, TableHeaderFooterView,
    TableSource, TableStyle, TableView,
};
pub use tabs::{TabContentController, TabSpec, TabsController};
pub use text_field::{SecureField, TextField};
pub use tooltip::ToolTipInteraction;
#[cfg(feature = "native-test")]
pub use view_controller::AppearanceCounts;
pub use view_controller::ViewController;
pub(crate) use window::shared_application;
pub use window::{Window, application_is_active, main_screen_scale, window_of};
