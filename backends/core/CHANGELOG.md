# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.1](https://github.com/water-rs/waterui/compare/waterui-backend-core-v0.6.0...waterui-backend-core-v0.6.1) - 2026-12-23

### Other

- updated the following local packages: waterui-macros, waterui-meta, waterui-animation, waterui-signal, waterui-text, waterui-accessibility, waterui-capture, waterui-capture, waterui-interaction, waterui-layout, waterui-graphics, waterui-controls, waterui-resources, waterui-navigation, waterui-webview, waterui-inspector-runtime, waterui-core, waterui-locale, waterui-structural-transition, waterui-shape, waterui-video, waterui-media, waterui-form, waterui-map

## [0.6.0](https://github.com/water-rs/waterui/compare/waterui-backend-core-v0.5.2...waterui-backend-core-v0.6.0) - 2026-12-12

### Added

- *(window)* [**breaking**] add titlebar visibility, separator style, and window_drag_region
- *(testing,preview)* make semantic preview driver generic over MountedSession
- *(preview)* one preview host over every backend's mounted session
- *(apple)* mount sessions from a MountRequest and rasterize at its scale
- *(backend-core)* OffscreenMount, the contract a preview host mounts sessions through
- *(backend-core)* [**breaking**] offscreen session generalizing waterui-testing's RuntimeDriver
- *(core)* generate the component catalog from the NativeBackend realization list
- *(runtime)* add opt-in Tokio runtime support
- *(media)* add CameraPreview view and CameraSession controller
- *(layout)* add ResizableSplit container with draggable dividers
- *(layout)* add Pager with page snapping and page indicator
- *(window)* add creation-time present_mode and color_space policies
- *(controls)* add cross-platform .tooltip(...) view modifier
- *(a11y)* add live regions, AccessibilityAnnouncer, Status/Alert roles, and accessible snackbar
- *(a11y)* add hint, custom-action, and adjustable modifiers
- *(layout)* add ViewExt::report_size for committed placement read-back
- *(backends)* lift Apple SfSymbol into waterui-backend-core and realize in hydrolysis
- *(text)* [**breaking**] delegate Code to NativeBackend and WidgetTheme with Body font scaling
- *(widget)* [**breaking**] replace Accordion with backend-realized Disclosure
- *(core)* [**breaking**] add Angle type across rotation, gradient, shape, filter, transition, and gesture APIs
- *(runtime)* [**breaking**] add in-window modal sheet presentation
- *(interaction)* [**breaking**] use Duration for LongPressGesture and report held time
- *(table)* [**breaking**] redesign Table as row-major with identity, selection, sorting and view cells
- *(badge)* [**breaking**] unify Badge and Tab::badge on BadgeValue
- *(list)* [**breaking**] make list rows plain views with list_row_deletable and list_row_insets
- *(app)* [**breaking**] declare and title windows on App::new without a state binding
- *(core)* [**breaking**] run ViewExt::task on appear and cancel on disappear
- *(controls)* [**breaking**] require an action before Button implements View
- *(graphics)* route ShaderPaintView through NativeBackend and Paint::Shader
- *(graphics)* classify refresh rate across backends with app vote
- add erased-dispatch debug build strategy
- *(controls)* add custom button and toggle styles
- *(apple)* add AppleContent and AppleView for native view embedding
- *(layout)* [**breaking**] lazy containers keep their item view type
- *(core)* [**breaking**] Dynamic carries its content type
- *(backend-core)* NativeBackend and the facade's feature export
- *(animation)* [**breaking**] one curve and spring evaluator shared by core and the engine
- *(api)* add accessors to public structs ahead of private fields
- *(layout)* report actual scroll position from ScrollController
- [**breaking**] mark evolving public types #[non_exhaustive] and enforce it with clippy
- *(backend-core)* [**breaking**] fire an installed host wake on the FrameSignals pending-request edge
- *(apple)* jump a far list request to its approach row, clamp every flight frame
- *(hydrolysis)* [**breaking**] animate programmatic scrolls along the request's curve
- *(backend-core)* WidgetTheme::register_backdrop_shaders
- *(graphics)* [**breaking**] record scenes into cherenkov-record and gate the engine behind features ([#1767](https://github.com/water-rs/waterui/pull/1767))
- *(hydrolysis)* touch-drag scrolling and fling for Android
- *(graphics)* [**breaking**] retire the GPU surface and drawing context for engine content
- *(interaction)* [**breaking**] per-state styling, selected controls and a focus ring
- *(scroll)* ScrollHandle::new takes the report_offset binding
- *(scroll)* write ScrollView::report_offset end to end
- *(backend-core)* [**breaking**] value indicator metrics carry a minimum bubble size
- *(backend-core)* [**breaking**] pass the control size to the slider draw hooks
- *(backend-core)* [**breaking**] slider size-aware metrics and value indicator hooks
- *(controls)* [**breaking**] slider sizes and value indicator; ControlSize shared by buttons and sliders
- *(backend-core)* [**breaking**] tab metrics carry the icon-label spacing
- *(backend-core)* [**breaking**] tab state layers know their item layout
- *(backend-core)* [**breaking**] tab bar items can lay out horizontally
- *(ffi)* carry the anchored overlay placed edge
- *(gesture)* route the pressing pointer button through the engine and FFI
- anchored overlay, a view presented next to its anchor with flip and window clamp
- *(backend-core)* expose the long-press slop
- *(backend-core)* [**breaking**] carry the icon-only presentation through the button contract

### Fixed

- *(backend-core)* use NavigationView::into_content in navigation Parent impls
- *(backend-core)* [**breaking**] align NativeBackend scene and picture cfg gates with cpu and canvas
- *(backend-core)* update scroll dispatch trace expectations for ScrollSubtreeEnv
- *(list)* [**breaking**] delegate Row to NativeBackend without duplicate row insets
- *(core)* fix CI test Angle assertions and iOS unused import
- *(backend-core)* return tab content directly in TabsLayout Parent impl
- *(backend-core)* remove redundant DragEvent clone in gesture test
- resolve iOS/Android/test compilation, default LivePhoto::resizable to false, and import qualified paths
- forward StyleSlot across Hooked decorators and add NavigationView::map_toolbar
- *(hydrolysis,core)* scope backend-core dep by target and import qualified paths
- *(window)* satisfy clippy, rustdoc, and typed window test checks
- *(core)* [**breaking**] give handler extraction a failure path
- *(core)* report contract violations in core, the facade and the backend contracts instead of panicking
- *(hydrolysis)* honour the log level water run --logs sets
- *(backend-core)* [**breaking**] deliver gesture events through the target's window-to-local transform
- *(hydrolysis)* drain Android redraw requests and verify host wakes
- *(hydrolysis)* [**breaking**] split draw_tabs_bar into surface and divider calls
- *(cherenkov-record)* last write wins across transactions and live bindings
- *(hydrolysis)* [**breaking**] keep a touch drag scrolling while lazy rows measure
- *(scroll)* apply the membership shift inside rebind, before the clamp
- *(hydrolysis)* anchor list membership changes by translation and claim scroll ownership only on real movement
- *(hydrolysis)* settle a scroll request's outcome before anchoring, and share one claim model between runs and flings
- *(hydrolysis)* track programmatic scroll runs by outcome, not offset
- *(gesture)* pick the top group among recognizers accepting the pressed button
- address Rust 1.99 clippy drift across the workspace
- *(android)* allow already-const thread_local! initializers on emulated TLS
- *(gesture)* forget an exclusive gesture's elapsed suppression window
- *(backend-core)* keep armed recognizers through mid-emit target truncation ([#1317](https://github.com/water-rs/waterui/pull/1317))

### Other

- *(backend-core)* [**breaking**] share the input event vocabulary across backends
- support erased-dispatch in backend-core and icon tests
- *(reactive)* [**breaking**] unify IntoComputed into IntoSignal and bound IntoSignalF32 by 'static
- restore binding(impl Into<T>), Binding::container, and typed constructors
- [**breaking**] make AppParts and WindowParts fields private with accessors
- add Quit::terminate to skip on_quit_request
- *(core)* [**breaking**] extract animation_system and Angle into waterui-animation
- *(core)* [**breaking**] move signal helpers and serial dispatch out of waterui-core
- *(core)* [**breaking**] move Affine2, Vec2, and AutomaticLayoutDirection into waterui-layout
- *(graphics)* [**breaking**] replace SceneView, Picture and SceneContent with concrete backend contracts
- add ShapeExt::stroke and shape-aware Border
- accept gradients in shape fills and add ViewExt::mask
- add AppPhase and App::on_phase_change lifecycle hook
- *(backends)* drop waterui reverse dependencies from waterui-apple and hydrolysis
- *(facade)* sink runtime modules into waterui-backend-core
- *(backends)* [**breaking**] remove waterui reverse dependencies from waterui-backend-core and hydrolysis-style
- *(sheet)* [**breaking**] project Sheet content through backend child slot without AnyView
- *(core)* [**breaking**] relocate DEP_WATERUI_FEATURES links anchor from waterui facade to waterui-core
- *(backend-core)* reuse tests::reached helper in avatar fallback test
- *(avatar)* [**breaking**] realize Avatar through NativeBackend
- *(components)* [**breaking**] eliminate avoidable AnyView erasure in Icon, Label, and AnchoredOverlay
- *(backend-core)* [**breaking**] generalize slotted parent style interception via HookableParent
- *(style)* [**breaking**] realize .floating() through NativeBackend metadata
- *(link)* [**breaking**] delegate Link to NativeBackend and remove LinkTarget
- *(snackbar)* import inline module paths via use
- *(snackbar)* [**breaking**] delegate snackbar presentation to NativeBackend
- *(card)* [**breaking**] realize Card through NativeBackend and WidgetTheme
- *(graphics)* [**breaking**] use associated Params on GpuContent and remove Box<dyn GpuContent>
- *(backend-core)* construct GestureObserver::new in gesture engine tests
- *(reactive)* [**breaking**] adopt nami Binding::new, typed binding(), and writable equal_to
- *(api)* [**breaking**] enforce struct-shape rule on ScrollPositionReport, menu, SnackbarAction, and OutOfRange
- *(graphics)* [**breaking**] split GpuView authoring builder from backend GpuContentLeaf
- *(backend-core)* remove redundant explicit link target in dynamic.rs
- *(window)* [**breaking**] make Window and App builder-only with WindowHandle state
- *(interaction)* [**breaking**] remove gesture aliases and require NonZeroU32 for TapGesture::repeat
- *(interaction)* import symbols at module top for #4458 review
- *(interaction)* [**breaking**] remove GesturePoint in favour of layout::Point
- *(avatar)* [**breaking**] unify dynamic_range vocabulary and remove color_space
- *(core)* [**breaking**] unify extractors onto a single State environment channel
- *(core)* remove entry and move Dynamic::connect to DynamicNode
- [**breaking**] remove SceneViewMergeToParent and default-path AnyView in components
- *(release)* register crates in release-plz, rename apple-availability, and tighten feature gates
- *(core)* [**breaking**] finalize plugin, semantics, and capture contracts
- *(controls,form,testing)* unify TextFieldConfig, MultiDatePicker BTreeSet, and fix testing rustdoc
- fix reachability workflow triggers, host tool target, and capture_binder marker
- *(backend-core)* update window-with-toolbar trace after opt-in overlays
- *(backend-core)* keep Hooked static paths off AnyView and RealizeDyn
- *(backend-core,apple,hydrolysis)* bound erased reachability and realize provided payloads
- *(core)* extract accessibility and interaction crates
- *(webview)* replace Environment-injected WebViewController with compile-time NativeBackend contract
- *(capture)* [**breaking**] require typed OffscreenRenderer on NativeBackend
- parameterize NavigationSplitLayout over ChildSlot
- *(graphics)* [**breaking**] parameterize GpuView over GpuContent
- provide type-safe SfSymbol and remove SystemIcon
- *(window)* [**breaking**] preserve Window::toolbar view type through static dispatch
- *(controls)* [**breaking**] keep control and label view types through backend dispatch
- *(reachability)* add .wreach gate on minimal release app
- *(window)* [**breaking**] preserve window content types across runtime opens
- *(graphics)* [**breaking**] FilteredView keeps its content's type
- [**breaking**] context menu preview and accessory keep their view types
- rows keep their view type
- [**breaking**] scope engine realizations as hooks and backend methods
- *(core)* [**breaking**] hooks are a type-level backend decorator
- *(navigation)* [**breaking**] route-based navigation with typed pages and tab sets
- *(core)* [**breaking**] Metadata keeps its content's type
- *(layout)* [**breaking**] containers keep their children's types up to the backend
- *(core)* [**breaking**] payload children keep their view type up to the backend
- *(hydrolysis)* [**breaking**] build children without layout normalization
- *(backend-core)* [**breaking**] backend-provided components and the divider payload
- *(backend-core)* [**breaking**] remove ViewDispatcher
- *(apple)* realize views through NativeBackend
- *(backend-core)* compare mid-run scroll offsets within tolerance
- *(layout)* route scroll and safe-area requests through accessors
- [**breaking**] make the fields of non_exhaustive public structs private
- *(api)* finish moving call sites onto the struct accessors
- *(scroll)* satisfy all-targets clippy in position tests
- *(hydrolysis)* [**breaking**] move the widget theme contract into Hydrolysis
- UIScrollView deceleration and rubber-band overscroll on Apple systems
- animate a widget's press progress back on release
- *(backend-core)* remove the dead dirty-set API from FrameSignals
- *(backend-core)* key animation slots by renderer owner identity only
- *(scroll)* share the far-row approach between backends, read the current row from the offset
- *(hydrolysis)* share the press-consuming teardown
- *(agents)* reflect the in-tree backends and keep AGENTS.md maintainer-only
- *(backend-core)* [**breaking**] carry InteractionState on WidgetInteractionState
- *(backend-core)* keep the long-press slop summary to one line
- [**breaking**] migrate workspace to nami snapshot API

## [0.5.2](https://github.com/water-rs/waterui/compare/waterui-backend-core-v0.5.1...waterui-backend-core-v0.5.2) - 2026-09-22

### Other

- updated the following local packages: waterui

## [0.5.0](https://github.com/water-rs/waterui/compare/waterui-backend-core-v0.1.2...waterui-backend-core-v0.5.0) - 2026-09-20

### Added

- *(backend-core)* add per-segment minimum width to PickerMetrics
- *(backend-core)* pass item position to segmented picker state layer
- *(backend-core)* [**breaking**] add a shadow primitive to DrawContext ([#655](https://github.com/water-rs/waterui/pull/655))

### Other

- *(backend-core)* redefine BadgeMetrics offsets as edge-anchored
- move the water CLI to water-rs/cli

## [0.1.2](https://github.com/water-rs/waterui/compare/waterui-backend-core-v0.1.1...waterui-backend-core-v0.1.2) - 2026-09-11

### Other

- update Cargo.toml dependencies

## [0.1.1](https://github.com/water-rs/waterui/compare/waterui-backend-core-v0.1.0...waterui-backend-core-v0.1.1) - 2026-09-11

### Other

- updated the following local packages: waterui-core, waterui-graphics, waterui-layout, waterui-text, waterui, waterui-controls, waterui-form
