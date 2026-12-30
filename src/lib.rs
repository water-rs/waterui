#![doc = include_str!("README.md")]
extern crate alloc;
extern crate self as waterui;
mod appearance;
pub use appearance::{background, border, filter, floating, shape, style};
pub mod component;
mod interaction_support;
pub use interaction_support::{cursor, drag_drop, gesture, interaction};
#[cfg(feature = "haptics")]
pub use waterui_interaction::haptic;
#[cfg(feature = "hotkey")]
pub use waterui_interaction::hotkey;
mod runtime;
#[cfg(feature = "dialog")]
pub use runtime::dialog;
#[cfg(feature = "snackbar")]
pub use runtime::snackbar;
pub use runtime::{app, metadata, sheet, task, window};
pub use widget::error;
// Inspection is a TCP endpoint that also launches the inspector application on
// the developer's machine; a browser page can do neither, so on wasm the
// endpoint is absent rather than present and permanently unable to work.
#[cfg(all(feature = "inspector", not(target_arch = "wasm32")))]
pub use waterui_inspector_runtime as inspector;
/// Task management utilities and async support.
pub mod view;
/// Widget components for building complex UI elements.
pub mod widget;
#[doc(inline)]
pub use view::View;
pub use waterui_accessibility as accessibility;

/// The shared `waterui_meta_*` record emitters and codecs — `dir_static!`
/// lands its section and retention cfg at the invoking crate's profile —
/// re-exported for `#[preview]` and asset macro expansions into user code.
#[doc(hidden)]
pub use waterui_meta as __meta;

pub mod theme;
pub mod prelude {
    //! A collection of commonly used traits and types for easy importing.
    //!
    //! This module re-exports essential components from the library, allowing users to
    //! import them all at once with a single `use` statement. It includes traits for
    //! building views, handling signals, and working with colors and text.
    //!
    //! # Example
    //!
    //! ```rust
    //! use waterui::prelude::*;
    //!
    //! fn my_view() -> impl View {
    //!     // Your view implementation here
    //! }
    //! ```
    // Re-export core modules from super, excluding `background` to avoid conflict with layout::background
    #[cfg(feature = "effects")]
    pub use super::FilterViewExt;
    pub use super::app::{App, AppMenuBar, AppPhase, Windows};
    pub use super::env::Environment;
    #[cfg(feature = "form")]
    pub use super::form;
    #[cfg(feature = "haptics")]
    pub use super::haptic::{Feedback, Haptic, Intensity};
    #[cfg(feature = "hotkey")]
    pub use super::hotkey::{
        GlobalHotkey, GlobalShortcut, Hotkey, HotkeyError, HotkeyEvent, HotkeyKey, HotkeyModifiers,
    };
    #[cfg(feature = "locale-datetime")]
    pub use super::locale::LocalizedDateTimeExt;
    #[cfg(any(feature = "image", feature = "camera"))]
    pub use super::media;
    #[cfg(feature = "video")]
    pub use super::video;
    #[cfg(feature = "webview")]
    pub use super::webview;
    pub use super::window::{TitlebarSeparator, Window, WindowState, WindowTitleVisibility};
    pub use super::{
        Angle, AnimationExt, AnyView, Binding, Color, Computed, Dismiss, Identifiable, OneOf2,
        OneOf3, OneOf4, OneOf5, OneOf6, OneOf7, OneOf8, Project, Signal, SignalExt, State, Str,
        View, ViewExt, accessibility, animation, app, binding, color, component, cursor, drag_drop,
        env, error, filter, gesture, gradient, id, layout, locale, metadata, reactive, regional,
        shape, sheet, signal, style, task, text, widget, window,
    };

    #[cfg(feature = "flow-markdown")]
    pub use waterui_markdown::include_markdown;

    pub use super::color::*;
    #[cfg(feature = "dialog")]
    pub use super::dialog::{Dialog, DialogAction};
    pub use super::sheet::{Sheet, SheetDetent};
    #[cfg(feature = "snackbar")]
    pub use super::snackbar::{
        Snackbar, SnackbarDismissReason, SnackbarHost, SnackbarManager, SnackbarPosition,
    };

    pub use super::accessibility::{AccessibilityAnnouncer, LiveRegion};
    pub use super::border::Border;
    pub use super::component::badge::BadgeValue;
    pub use super::component::*;
    #[cfg(feature = "form")]
    pub use super::form::*;
    pub use super::layout::padding::*;
    pub use super::layout::*;
    #[cfg(feature = "navigation")]
    pub use super::navigation::{self, *};
    pub use super::reactive::collection::{
        BindingList, CollectionExt, ElementBindings, SignalCollection,
    };
    pub use super::style::*;
    pub use super::views::ForEach;
    pub use waterui_core::dynamic::{DynamicHandler, watch};

    pub use super::theme::{
        self, ColorScheme, ColorSettings, FontSettings, SystemColorScheme, Theme, Tint,
    };

    pub use super::AnimationFrame;
    pub use super::animation::Animation;
    pub use super::key::{Key, KeyHandling, KeyPress, Modifiers, NamedKey};
    pub use super::reactive::signal::IntoSignal;
    pub use super::shape::{Capsule, Circle, Rectangle, RoundedRectangle, ShapeExt};
    pub use super::{AnyTransition, Edge, PropertyTransition, ReduceMotion, Transition};
    pub use waterui_signal::IntoSignalF32;

    pub use super::text::{IntoText, TextConfig, TextSelectable, font, highlight, styled};

    #[cfg(feature = "link")]
    pub use super::component::link::{Link, link};
    #[cfg(feature = "list")]
    pub use super::component::list::{
        ForEachExt, IntoSwipeActions, List, ListContent, ListMinRowHeight, ListRowSwipeActions,
        ListStyle, Row, Section, SwipeAction, SwipeActions, SwipeEdge, detail_row, swipe_action,
    };
    #[cfg(feature = "menu")]
    pub use super::component::menu::{Command, CommandExt, Menu, MenuItem, StandardMenu};
    #[cfg(feature = "table")]
    pub use super::component::table::{
        SortDirection, SortableTableColumn, Table, TableColumn, TableSort, col, table,
    };
    pub use super::component::{Shortcut, ShortcutKey, ShortcutModifiers, ShortcutNamedKey};
    #[cfg(feature = "menu")]
    pub use super::metadata::context_menu::{ContextMenu, DismissContextMenu};
    pub use super::metadata::secure::DynamicRange;

    // Drag and drop extension traits and derive macro
    pub use super::drag_drop::{DropDestinationExt, IntoDragPayload, Transferable};

    #[cfg(feature = "avatar")]
    pub use super::widget::{Avatar, avatar};
    pub use super::widget::{
        Card, CardStyle, Disclosure, Divider, ErrorView, ResultExt, SuspendedView, Suspense, card,
        condition::when, disclosure, error_view, suspense,
    };
    #[cfg(feature = "flow-markdown")]
    pub use super::widget::{
        FlowAnimationPolicy, FlowAnimationPreset, FlowElementKind, FlowMarkdown, FlowStreamMode,
        FlowTablePolicy, flow_markdown,
    };

    // Gradient views and unified shape paint
    #[cfg(any(feature = "gpu", feature = "cpu"))]
    pub use super::gradient::FlowingGradient;
    pub use super::gradient::{AnimatedMeshGradient, AnimatedMeshGradientConfig};
    pub use super::gradient::{Gradient, GradientStops, MeshGradient};
    pub use super::graphics::{IntoPaint, Paint};

    // Background types (explicit to avoid module name conflict with layout::background)
    pub use super::background::{Glass, GlassStyle, Material};

    // Asset types
    #[cfg(all(feature = "assets", feature = "image", not(target_arch = "wasm32")))]
    pub use super::ImageAsset;
    #[cfg(all(feature = "assets", feature = "video", not(target_arch = "wasm32")))]
    pub use super::VideoAsset;
    #[cfg(feature = "assets")]
    pub use super::{AssetError, AssetKind, Data, asset, assets, include_bundle};
    #[cfg(all(feature = "assets", not(target_arch = "wasm32")))]
    pub use super::{
        AudioAsset, Bundle, DataAsset, FontAsset, LargeFile, LargeFileAsset, ResourceContext,
    };

    // Re-export macros. The UI-test attribute is `ui_test` here rather than
    // `test`: glob-importing a macro named `test` shadows the built-in `#[test]`
    // in every file that writes `use waterui::prelude::*`, and the resulting
    // error names neither the prelude nor the collision.
    #[cfg(feature = "form")]
    pub use waterui_macros::FormBuilder;
    #[cfg(any(feature = "ts", feature = "webview"))]
    pub use waterui_macros::TsType;
    #[cfg(feature = "ts")]
    pub use waterui_macros::{TsProps, tsx};
    pub use waterui_macros::{bench, catalog, preview, state, ui_test, view, view_builder};
    #[cfg(feature = "webview")]
    pub use waterui_macros::{eval, exec, exec_file, js_api, js_file};
}
pub use color::Color;
pub use component::badge::BadgeValue;
#[cfg(feature = "form")]
pub use form::FormBuilder;
#[cfg(feature = "effects")]
#[doc(inline)]
pub use view::FilterViewExt;
#[doc(inline)]
pub use view::ViewExt;
#[cfg(feature = "barcode")]
pub use waterui_barcode as barcode;
#[cfg(feature = "chart")]
pub use waterui_chart as chart;
#[cfg(feature = "form")]
pub use waterui_form as form;
#[cfg(feature = "canvas")]
pub use waterui_graphics::canvas;
pub use waterui_graphics::color;
pub use waterui_graphics::gradient;
#[cfg(feature = "gpu")]
pub use waterui_graphics::{GpuContent, GpuView, RedrawHandle};
#[cfg(any(feature = "gpu", feature = "cpu"))]
pub use waterui_graphics::{SHADER_MAX_PARAMS, ShaderError, ShaderPaintView};
pub use waterui_icon as icon;
#[cfg(feature = "particle")]
pub use waterui_particle as particle;
#[cfg(feature = "transition")]
pub use waterui_transition as transition;

#[cfg(feature = "assets")]
pub use waterui_assets as assets;
pub mod layout {
    //! Layout primitives re-exported from [`waterui_layout`], together with [`Divider`].
    pub use crate::widget::Divider;
    pub use waterui_layout::*;
}
pub use waterui_locale as locale;
pub use waterui_locale::regional;
#[cfg(any(feature = "ts", feature = "webview"))]
#[doc(inline)]
pub use waterui_macros::TsType;
/// The UI-test attribute, written qualified as `#[waterui::test(...)]`.
///
/// It is `ui_test` inside [`prelude`] so that a glob import of the prelude does
/// not shadow the built-in `#[test]`; this alias keeps the short spelling at the
/// path where it is actually written.
pub use waterui_macros::ui_test as test;
#[cfg(feature = "form")]
#[doc(inline)]
pub use waterui_macros::{FormBuilder, form};
#[doc(inline)]
pub use waterui_macros::{
    Identifiable, Transferable, bench, catalog, preview, state, text, view, view_builder,
};
#[cfg(feature = "ts")]
#[doc(inline)]
pub use waterui_macros::{TsProps, tsx};
#[cfg(feature = "webview")]
#[doc(inline)]
pub use waterui_macros::{eval, exec, exec_file, js_api, js_file};
#[cfg(feature = "widgets")]
#[doc(inline)]
pub use waterui_macros::{widget, widget_intent};
#[cfg(feature = "map")]
pub use waterui_map as map;
#[cfg(feature = "flow-markdown")]
pub use waterui_markdown as markdown;
#[cfg(feature = "flow-markdown")]
#[doc(inline)]
pub use waterui_markdown::include_markdown;
#[cfg(feature = "math")]
pub use waterui_math as math;
#[cfg(any(feature = "image", feature = "camera"))]
pub use waterui_media as media;
#[cfg(feature = "navigation")]
pub use waterui_navigation as navigation;
#[cfg(feature = "gpu")]
pub use waterui_svg as svg;
pub use waterui_text as text;
#[cfg(feature = "ts")]
pub use waterui_ts as ts;
#[cfg(feature = "ts")]
#[doc(hidden)]
pub use waterui_ts::schema as __ts_schema;
#[cfg(feature = "video")]
pub use waterui_video as video;
#[cfg(feature = "webview")]
pub use waterui_webview as webview;
#[cfg(all(not(feature = "ts"), feature = "webview"))]
#[doc(hidden)]
pub use waterui_webview::ts_schema as __ts_schema;
/// The `WidgetKit` widget authoring surface: the closed snapshot schema a
/// `#[waterui::widget]` function produces, dated per timeline entry, and the
/// restricted constructors that build it.
#[cfg(feature = "widgets")]
pub use waterui_widgets as widgets;

// Asset types re-exported for convenience
#[cfg(all(feature = "assets", feature = "image", not(target_arch = "wasm32")))]
pub use waterui_assets::ImageAsset;
#[cfg(all(feature = "assets", feature = "video", not(target_arch = "wasm32")))]
pub use waterui_assets::VideoAsset;
#[doc(inline)]
#[cfg(all(feature = "assets", not(target_arch = "wasm32")))]
pub use waterui_assets::{
    AssetError, AssetKind, AudioAsset, Bundle, Data, DataAsset, FontAsset, LargeFile,
    LargeFileAsset,
};
#[cfg(all(feature = "assets", target_arch = "wasm32"))]
pub use waterui_assets::{AssetError, AssetKind, Data};
/// `include_web!("web")` — the one-macro web frontend. Its expansion speaks
/// [`webview`](crate::webview)'s asset-origin API and serves a staged
/// [`Bundle`] resolved from the rendering environment's [`ResourceContext`], so
/// it is exported only when both features are on.
#[doc(inline)]
#[cfg(all(feature = "webview", feature = "assets"))]
pub use waterui_assets_macros::include_web;
#[doc(inline)]
#[cfg(feature = "assets")]
pub use waterui_assets_macros::{asset, assets, include_bundle};
pub use waterui_backend_core::ResourceContext;
pub use waterui_backend_core::animation_frame::{AnimationFrame, OnAnimationFrame};
/// The component catalog: one key per entry of the backend realization list.
pub use waterui_backend_core::catalog;
pub use waterui_url::Url;

#[doc(inline)]
#[cfg(feature = "capture")]
pub use waterui_capture::{CaptureHandle, CaptureScope, UnwiredCaptureError};
#[doc(inline)]
pub use waterui_capture::{
    ContentLedger, RenderError, RenderRequest, RenderResult, ViewRenderer, content_ledger,
    view_renderer,
};
/// Environment value extraction traits and handles.
pub mod extract {
    #[doc(inline)]
    pub use waterui_core::extract::*;
    #[doc(inline)]
    pub use waterui_interaction::Dismiss;
}

#[doc(inline)]
pub use waterui_animation::{
    Angle, Animatable, AnimationExt, AnimationTrack, animation,
    easing::{self, EasingCurve, Interpolatable},
};
#[doc(inline)]
pub use waterui_core::{
    AnyView, Error, OneOf2, OneOf3, OneOf4, OneOf5, OneOf6, OneOf7, OneOf8, Str,
    contract_violation,
    env::{self, Environment},
    extract::{Extractor, State},
    handler::{self, Handler, HandlerOnce},
    id::{self, Identifiable},
    raw_view,
    resolve::{self, AnyResolvable, Resolvable},
    views,
};
#[doc(inline)]
pub use waterui_interaction::{Dismiss, event, key};

// Selective re-exports only: `waterui::transition` holds the optional
// `waterui-transition` pixel-effects crate re-export.
pub use waterui_structural_transition::{
    AnyTransition, Edge, PropertyTransition, ReduceMotion, Transition, TransitionContext,
    TransitionFrame, TransitionGeometry, TransitionPhase, TransitionProperties, Transitioned,
};

/// Declarative and imperative haptic feedback primitives.
#[cfg(feature = "haptics")]
#[doc(inline)]
pub use haptic::{Feedback, Haptic, Intensity};

/// System-wide global keyboard shortcut registration.
#[cfg(feature = "hotkey")]
#[doc(inline)]
pub use hotkey::{
    GlobalHotkey, GlobalShortcut, Hotkey, HotkeyCapabilities, HotkeyError, HotkeyEvent, HotkeyKey,
    HotkeyModifiers,
};

pub use nami as reactive;
pub use nami::SignalExt;
#[doc(inline)]
pub use reactive::{Binding, Computed, Project, Signal, binding, signal};

pub use waterui_core::plugin::Plugin;
/// Graphics primitives including GPU rendering surface.
///
/// Re-exports the public authoring and surface contracts from
/// [`waterui_graphics`] without its internal backend-engine module
/// (`waterui_graphics::backend`), so low-level engine majors (`cherenkov*`,
/// `filtrate`) remain decoupled from the top-level `waterui` facade semver.
pub mod graphics {
    pub use waterui_graphics::animation;
    pub use waterui_graphics::canvas;
    pub use waterui_graphics::color;
    #[cfg(feature = "effects")]
    pub use waterui_graphics::filter_view;
    #[cfg(feature = "gpu")]
    pub use waterui_graphics::gpu;
    pub use waterui_graphics::gradient;
    #[cfg(any(feature = "canvas", feature = "gpu"))]
    pub use waterui_graphics::input;
    #[cfg(any(feature = "gpu", feature = "cpu"))]
    pub use waterui_graphics::offscreen;
    pub use waterui_graphics::paint;
    #[cfg(any(feature = "gpu", feature = "cpu"))]
    pub use waterui_graphics::shader_paint;

    #[cfg(any(feature = "gpu", feature = "cpu"))]
    pub use waterui_graphics::FlowingGradient;
    #[cfg(feature = "image")]
    pub use waterui_graphics::ImageDecodeError;
    #[cfg(feature = "gpu")]
    pub use waterui_graphics::WithEffect;
    pub use waterui_graphics::{
        ANIMATED_MESH_PALETTE_LEN, AnimatedMeshGradient, AnimatedMeshGradientConfig, Gradient,
        GradientStops, GradientType, MeshGradient,
    };
    pub use waterui_graphics::{
        Angle, Color, ColorScheme, Colorspace, CurrentColorScheme, WorkingColor,
    };
    #[cfg(feature = "effects")]
    pub use waterui_graphics::{
        AnyEffect, BackgroundReplace, BlendWithImage, Bloom, Blur, Brightness, BumpDistortion,
        ColorMatrix, Contrast, Convolution3x3, Convolution5x5, Crystallize, DepthAwareBlur,
        DisplacementTransitionToImage, DisplacementWarp, DotHalftone, EdgeWork, Exposure,
        FilterDescription, FilterSignal, FilterViewExt, Filtered, FilteredView, Gamma,
        GaussianBlur, Gloom, Grayscale, GuidedSmooth, HighlightsShadows, HueRotation, Invert,
        Kaleidoscope, LineHalftone, LutColorGrade, MaskedBlur, Median3x3, MirrorTile,
        MorphologyGradient, MorphologyMax, MorphologyMin, MotionBlur, OutputSize, ParamGuards,
        PerspectiveCorrection, PerspectiveTransform, PhotoEffectChrome, PhotoEffectFade,
        PhotoEffectInstant, PhotoEffectMono, PhotoEffectNoir, PhotoEffectProcess, PhotoEffectTonal,
        PhotoEffectTransfer, PinchDistortion, Pixellate, Prewitt, RadialTransitionToImage,
        Reactive, RenderTransfer, Saturation, Sepia, Sharpen, Sobel, SwipeTransitionToImage,
        TemperatureTint, TemporalDenoise, ToneCurve, TransitionToImage, TwirlDistortion,
        UnsharpMask, Vibrance, Vignette, VortexDistortion, WhitePoint, ZoomBlur,
        ZoomTransitionToImage,
    };
    #[cfg(feature = "gpu")]
    pub use waterui_graphics::{
        CaretQuery, Context, DeviceLoss, ExternalFrameSource, ExternalFrameStream,
        ExternalFrameView, Frame, FrameHook, FrameOutput, GpuContent, GpuContentHandle, GpuRuntime,
        GpuView, InputHandler, RedrawHandle, SharedGpuContext,
    };
    #[cfg(any(feature = "canvas", feature = "gpu"))]
    pub use waterui_graphics::{
        Code, GesturePhase, Key, Modifiers, NamedKey, ScrollPhase, ScrollUnit, SurfaceInputEvent,
        SurfacePointerButton,
    };
    pub use waterui_graphics::{ColorPaint, DirectPaint, GradientPaint, IntoPaint, Paint};
    #[cfg(any(feature = "gpu", feature = "cpu"))]
    pub use waterui_graphics::{OffscreenError, OffscreenImage, OffscreenRenderer, OffscreenSize};
    #[cfg(any(feature = "gpu", feature = "cpu"))]
    pub use waterui_graphics::{SHADER_MAX_PARAMS, ShaderError, ShaderPaintView, shader};
}

pub use tracing as log;

/// Internal helper macro for generating `#[preview]` export symbols and
/// `.wmeta` directory records.
///
/// Symbol format: `waterui_preview_{module_path}::{fn_name}`
/// Directory record name: `waterui_meta_preview_{module_path}::{fn_name}`
///
/// Both the export and the `.wmeta` record exist only under
/// `cfg(debug_assertions)` so a release build carries zero preview symbols,
/// metadata records, or view code.
/// Records the component catalog of the framework this crate builds against,
/// so `water preview --all` can report coverage of the crate's
/// `#[preview(component = …)]` cases. Invoke it once, at the crate root of a
/// crate that declares catalog cases; like previews, the record exists only
/// in debug builds.
#[macro_export]
macro_rules! catalog_cases {
    () => {
        #[cfg(debug_assertions)]
        const _: () = {
            const __WATERUI_CATALOG_PAYLOAD_LEN: usize =
                $crate::__meta::catalog::catalog_payload_len($crate::catalog::ALL);
            const __WATERUI_CATALOG_PAYLOAD: [u8; __WATERUI_CATALOG_PAYLOAD_LEN] =
                $crate::__meta::catalog::catalog_payload::<__WATERUI_CATALOG_PAYLOAD_LEN>(
                    $crate::catalog::ALL,
                );
            const __WATERUI_CATALOG_RECORD_NAME: &[u8] =
                $crate::__meta::catalog::CATALOG_META_NAME.as_bytes();
            const __WATERUI_CATALOG_ENTRY_LEN: usize =
                __WATERUI_CATALOG_RECORD_NAME.len() + __WATERUI_CATALOG_PAYLOAD_LEN + 2;

            $crate::__meta::dir_static! {
                #[allow(non_upper_case_globals)]
                static waterui_meta_catalog_record: [u8; __WATERUI_CATALOG_ENTRY_LEN] =
                    $crate::__meta::dir_entry::<__WATERUI_CATALOG_ENTRY_LEN>(
                        __WATERUI_CATALOG_RECORD_NAME,
                        &__WATERUI_CATALOG_PAYLOAD,
                    );
            }
        };
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __export_preview {
    ($fn_name:expr, $file:expr, $line:expr, $frame_size:expr, $component:expr, $variant:expr, $body:block) => {
        #[cfg(debug_assertions)]
        const _: () = {
            const __WATERUI_PREVIEW_SYMBOL: &str =
                ::core::concat!("waterui_preview_", ::core::module_path!(), "::", $fn_name);
            const __WATERUI_PREVIEW_RECORD_NAME: &[u8] = ::core::concat!(
                "waterui_meta_preview_",
                ::core::module_path!(),
                "::",
                $fn_name
            )
            .as_bytes();
            const __WATERUI_PREVIEW_FRAME_SIZE: ::core::option::Option<(f32, f32)> = $frame_size;
            const __WATERUI_PREVIEW_FIELDS: $crate::__meta::PreviewFields<'static> =
                $crate::__meta::PreviewFields::new(
                    __WATERUI_PREVIEW_SYMBOL,
                    $fn_name,
                    ::core::module_path!(),
                    $file,
                    $line,
                )
                .frame_size(__WATERUI_PREVIEW_FRAME_SIZE)
                .catalog($component, $variant);
            const __WATERUI_PREVIEW_PAYLOAD_LEN: usize =
                $crate::__meta::preview_payload_len(__WATERUI_PREVIEW_FIELDS);
            const __WATERUI_PREVIEW_PAYLOAD: [u8; __WATERUI_PREVIEW_PAYLOAD_LEN] =
                $crate::__meta::preview_payload::<__WATERUI_PREVIEW_PAYLOAD_LEN>(__WATERUI_PREVIEW_FIELDS);
            const __WATERUI_PREVIEW_ENTRY_LEN: usize =
                __WATERUI_PREVIEW_RECORD_NAME.len() + __WATERUI_PREVIEW_PAYLOAD_LEN + 2;

            $crate::__meta::dir_static! {
                #[allow(non_upper_case_globals)]
                static waterui_meta_preview_record: [u8; __WATERUI_PREVIEW_ENTRY_LEN] =
                    $crate::__meta::dir_entry::<__WATERUI_PREVIEW_ENTRY_LEN>(
                        __WATERUI_PREVIEW_RECORD_NAME,
                        &__WATERUI_PREVIEW_PAYLOAD,
                    );
            }

            #[doc(hidden)]
            #[unsafe(export_name = ::core::concat!("waterui_preview_", ::core::module_path!(), "::", $fn_name))]
            pub unsafe extern "C" fn __waterui_preview_entry() -> *mut () {
                $body
            }
        };
    };
}

#[doc(hidden)]
pub mod __private {
    #[cfg(all(feature = "webview", not(target_arch = "wasm32")))]
    pub use waterui_webview::__private::{serde, serde_json};

    /// Boxes a preview view into an erased raw pointer for the C preview entry
    /// point generated by `#[preview]`.
    #[must_use]
    pub fn box_preview_view(view: impl crate::View) -> *mut () {
        alloc::boxed::Box::into_raw(alloc::boxed::Box::new(crate::AnyView::new(view))).cast()
    }
}

/// Expands `waterui-ts` runtime conversions (`IntoJs` / `FromJs`) only when the
/// `ts` feature is enabled on `waterui`, so `#[derive(TsType)]` works cleanly
/// in `webview`-only crates without requiring the JS view runtime.
#[cfg(feature = "ts")]
#[doc(hidden)]
#[macro_export]
macro_rules! __with_ts_runtime {
    ($($item:tt)*) => {
        $($item)*
    };
}

/// No-op expansion when the `ts` feature is disabled.
#[cfg(not(feature = "ts"))]
#[doc(hidden)]
#[macro_export]
macro_rules! __with_ts_runtime {
    ($($item:tt)*) => {};
}

#[doc(hidden)]
pub use waterui_backend_core::{ApplicationResources, install_application_resources};

/// Configures a freshly-created environment with compile-time discovered app plugins.
///
/// This currently installs the runtime translation catalog generated from the caller's
/// `i18n/*.toml` files — or the directory `WATERUI_I18N_DIR` names when the caller is a
/// CLI-generated backend crate without an `i18n/` of its own. It is intended to be used
/// at environment creation boundaries such as backend entry points.
#[macro_export]
macro_rules! configure_environment {
    ($env:expr) => {{
        let mut __waterui_env = $env;
        $crate::Plugin::install($crate::ApplicationResources, &mut __waterui_env);
        $crate::Plugin::install($crate::catalog!(), &mut __waterui_env);
        __waterui_env
    }};
}

#[cfg(all(test, feature = "widgets"))]
mod widgets_glob_tests {
    use crate::prelude::*;
    use crate::widgets::*;

    #[test]
    fn widgets_root_globs_cleanly_alongside_prelude() {
        let _app_view = vstack((text("App"), spacer())).padding();
        let _now = Date::now();
        let timeline = {
            use crate::widgets::prelude::*;

            Timeline::new([TimelineEntry::new(
                Date::unix_timestamp(1_700_000_000.0),
                vstack((
                    text("Steps").headline(),
                    spacer(),
                    text(Date::now()).relative(),
                    image_system("figure.walk").a11y_label("Walking"),
                ))
                .padding()
                .background(Color::ACCENT),
            )])
        };
        assert_eq!(timeline.entries().len(), 1);
    }
}

#[cfg(all(test, feature = "haptics"))]
mod haptic_tests {
    #[test]
    fn facade_exports_haptic_vocabulary() {
        let _ = (
            core::any::type_name::<crate::Feedback>(),
            core::any::type_name::<crate::Haptic>(),
            core::any::type_name::<crate::Intensity>(),
            core::any::type_name::<crate::prelude::Feedback>(),
            core::any::type_name::<crate::prelude::Haptic>(),
            core::any::type_name::<crate::prelude::Intensity>(),
        );
    }
}

#[cfg(all(test, feature = "hotkey"))]
mod hotkey_tests {
    #[test]
    fn facade_exports_hotkey_vocabulary_and_shortcut_conversion() {
        let shortcut = crate::component::Shortcut::new(crate::component::ShortcutNamedKey::F12);
        let hotkey: crate::Hotkey = shortcut.into();
        assert_eq!(hotkey.modifiers(), crate::HotkeyModifiers::empty());
        let _ = (
            core::any::type_name::<crate::GlobalShortcut>(),
            core::any::type_name::<crate::GlobalHotkey>(),
            core::any::type_name::<crate::HotkeyError>(),
            core::any::type_name::<crate::prelude::GlobalShortcut>(),
        );
    }
}

/// `crate::ts` is the path the derives emit for expansions inside
/// `waterui-internal`; deriving here exercises that arm, so a typo in it
/// fails this crate's own tests.
#[cfg(all(test, feature = "ts"))]
mod ts_tests {
    use crate::Binding;
    use crate::ts::schema::{TsProps, contract_hash};

    /// Props crossing to a mounted TypeScript view.
    #[derive(TsProps)]
    struct SidebarProps {
        unread: Binding<u32>,
    }

    #[test]
    fn ts_props_derives_through_the_internal_crate_path() {
        assert_eq!(
            SidebarProps::CONTRACT_HASH,
            contract_hash(SidebarProps::ENCODED)
        );
    }
}

#[cfg(test)]
mod prelude_tests {
    use crate::prelude::*;

    #[derive(Clone, Identifiable)]
    struct Item {
        #[id]
        id: u64,
    }

    struct ManualItem(u64);

    impl Identifiable for ManualItem {
        type Id = u64;

        fn id(&self) -> Self::Id {
            self.0
        }
    }

    fn takes_identifiable<T: Identifiable>(_value: &T) {}
    fn takes_into_text(_value: impl IntoText) {}
    fn takes_into_signal(_value: impl IntoSignal<bool>) {}
    fn takes_into_signal_f32(_value: impl IntoSignalF32) {}

    #[test]
    fn prelude_exports_everyday_items_without_collisions() {
        let item = Item { id: 1 };
        let manual = ManualItem(2);
        takes_identifiable(&item);
        takes_identifiable(&manual);
        assert_eq!(item.id(), 1);
        assert_eq!(manual.id(), 2);
        takes_into_text("hello");
        takes_into_signal(false);
        takes_into_signal_f32(1.0);

        let anim = Animation::default();
        assert!(anim.is_default());
        let _ = (
            Circle.fill(Color::red()),
            Capsule.fill(Color::blue()),
            Rectangle.fill(Color::green()),
            RoundedRectangle::new(8.0).fill(Color::yellow()),
        );
        let press = KeyPress::new(
            Key::Named(NamedKey::Escape),
            crate::key::Code::Escape,
            Modifiers::empty(),
            false,
        );
        assert_eq!(*press.key(), Key::Named(NamedKey::Escape));
        assert_eq!(KeyHandling::Handled, KeyHandling::Handled);
        assert_eq!(AppPhase::default(), AppPhase::Active);
    }
}
