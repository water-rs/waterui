# Changelog

All notable changes to `waterui-testing` are documented in this file.

## [Unreleased]

## [0.7.1](https://github.com/water-rs/waterui/compare/waterui-testing-v0.7.0...waterui-testing-v0.7.1) - 2026-12-23

### Added

- *(testing)* add golden snapshot baseline comparison
- *(cli)* build and run portable water bench artifacts

### Fixed

- *(mcp)* include overflowing popup windows in screenshots

### Other

- *(deps)* share sysinfo 0.40.5 across the CLI, testing and benchmarks
- add element-level long_press and secondary_click
- expose scroll_up, sideways scroll, scroll_by, and scroll_into_view

## [0.6.0](https://github.com/water-rs/waterui/compare/waterui-testing-v0.5.1...waterui-testing-v0.6.0) - 2026-12-12

### Added

- *(testing,preview)* make semantic preview driver generic over MountedSession
- *(backend-core)* [**breaking**] offscreen session generalizing waterui-testing's RuntimeDriver
- *(core,list)* support per-element StateList::bindings() in ForEach and adopt nami collection signals
- *(media)* add CameraPreview view and CameraSession controller
- *(layout)* add ResizableSplit container with draggable dividers
- *(layout)* add Pager with page snapping and page indicator
- *(facade)* add standalone math and map-gpu features
- *(graphics)* support child accessibility elements on Canvas
- *(form)* expose validation errors through AccessibilityState
- *(navigation)* [**breaking**] replace SheetDismiss with unified Dismiss extractor
- *(controls)* make ControlSize ambient and available on every control
- *(text)* [**breaking**] delegate Code to NativeBackend and WidgetTheme with Body font scaling
- *(testing)* add track_caller attribution and selector diagnostics
- *(layout)* [**breaking**] align stack and ScrollView constructors with builders
- *(widget)* [**breaking**] replace Accordion with backend-realized Disclosure
- *(canvas)* [**breaking**] add ImageSource::decode and remove facade image_decode
- *(core)* [**breaking**] add Angle type across rotation, gradient, shape, filter, transition, and gesture APIs
- *(runtime)* [**breaking**] add in-window modal sheet presentation
- *(window)* [**breaking**] drive app-declared secondary windows from their state binding
- *(controls)* [**breaking**] share ButtonRole across buttons, commands, and dialog actions
- *(shape)* [**breaking**] make RoundedRectangle take points and unify rounded corner shapes
- *(list)* [**breaking**] make list rows plain views with list_row_deletable and list_row_insets
- *(testing)* [**breaking**] accept Result in waterui::test and erase UiBuilder style
- *(app)* [**breaking**] declare and title windows on App::new without a state binding
- *(testing)* [**breaking**] make UiBuilder environment configuration additive
- *(testing)* [**breaking**] queue PerfRun::query interactions for the measured frame
- *(view)* [**breaking**] make scale take one factor and add scale_xy
- *(controls)* [**breaking**] require an action before Button implements View
- *(preview)* add hardware-encoded MP4 video recording for scenarios and preview tests
- *(hydrolysis)* present cherenkov-cpu frames on winit desktop windows
- add erased-dispatch debug build strategy
- *(controls)* [**breaking**] separate input metadata and prune secure fields
- *(hydrolysis)* [**breaking**] list, table, badge and scroll indicator return looks
- *(hydrolysis)* [**breaking**] navigation bar and tabs looks
- *(hydrolysis)* [**breaking**] draw menus, menu pickers and radio groups from looks
- *(hydrolysis)* [**breaking**] declare the text field look
- *(hydrolysis)* [**breaking**] draw the segmented picker from a SegmentedLook
- *(hydrolysis)* [**breaking**] render offscreen through cherenkov-cpu
- *(graphics)* give backend, style and GpuContent contract types their owners' paths
- *(graphics)* place a Canvas paint through a transform
- *(list)* [**breaking**] reject a selection over a list with no tagged row
- *(shape)* morph shapes in shape space and draw them through Canvas
- *(graphics)* Cx::text takes StyledStr directly
- *(graphics)* draw AnimatedMeshGradient through Canvas
- *(hydrolysis)* [**breaking**] declare the stepper look
- *(list)* [**breaking**] select List::content rows by the app's own values
- *(hydrolysis)* [**breaking**] declarative progress looks
- *(list)* [**breaking**] let a Section hold a reactive collection
- *(apple)* draw canvas text with Core Text
- *(hydrolysis)* lay canvas text out with the session's text engine
- *(hydrolysis)* [**breaking**] declare the slider look
- *(hydrolysis)* [**breaking**] declare the switch and checkbox looks
- *(graphics)* give Canvas its own CanvasView leaf
- *(hydrolysis)* [**breaking**] declarative button look on live chrome operands
- *(api)* add accessors to public structs ahead of private fields
- *(core)* [**breaking**] migrate to nami 0.13's Collection and List API
- [**breaking**] mark evolving public types #[non_exhaustive] and enforce it with clippy
- *(core)* [**breaking**] captures wait for content views owe through a ContentLedger
- *(controls)* declare a text field's content type for autofill
- *(core)* [**breaking**] report view render failures as RenderError
- *(testing)* add touch-scroll plumbing for scroll-surface tests
- *(graphics)* [**breaking**] record scenes into cherenkov-record and gate the engine behind features ([#1767](https://github.com/water-rs/waterui/pull/1767))
- *(hydrolysis)* bring Hydrolysis in-tree with an affected-only CI gate
- [**breaking**] port in-tree consumers to the Cherenkov engine API
- *(mcp)* drop_files tool and OS file drops in waterui-testing ([#1361](https://github.com/water-rs/waterui/pull/1361))
- *(app)* [**breaking**] allow zero windows and add an explicit last-window policy ([#1316](https://github.com/water-rs/waterui/pull/1316))
- *(backend-core)* [**breaking**] value indicator metrics carry a minimum bubble size
- *(backend-core)* [**breaking**] pass the control size to the slider draw hooks
- *(backend-core)* [**breaking**] slider size-aware metrics and value indicator hooks
- *(controls)* [**breaking**] slider sizes and value indicator; ControlSize shared by buttons and sliders
- *(backend-core)* [**breaking**] tab metrics carry the icon-label spacing
- *(backend-core)* [**breaking**] tab bar items can lay out horizontally
- *(testing)* drive list arrow-key navigation through the accessibility tree
- *(backend-core)* [**breaking**] carry the icon-only presentation through the button contract

### Fixed

- *(hydrolysis)* clip sheet surface, scroll overflow, and support interactive detent dragging
- *(testing)* enable waterui toggle feature
- *(graphics)* strip bidi isolates in Canvas accessibility text
- *(testing)* use Binding::u64 in canvas accessibility test
- *(hydrolysis)* [**breaking**] assemble host environment before app factory and add SystemColorScheme
- *(testing)* keep element handles valid while their node exists in the tree
- *(list)* forward WidgetTheme::list_row_metrics in ErasedStyle and import Accent/Role via use
- *(sheet)* fix iOS delegate safety, Apple async dismissal lifetime, and sheet surface sizing
- *(testing)* migrate unstyled_mount_app_panics_without_theme to App::new(env).window(...)
- *(testing)* a capture renders again when its frame loses the GPU device
- *(hydrolysis)* keep the caret blink out of the settle queries
- *(graphics)* [**breaking**] scene content says whether its next frame is finite or perpetual
- *(hydrolysis)* [**breaking**] create the engine with its GPU generation and end windows that cannot render
- *(hydrolysis)* [**breaking**] return GPU acquisition failures instead of panicking
- *(hydrolysis)* count animations the engine runs as settle work
- *(testing)* apply incremental accessibility updates onto the tree
- *(hydrolysis)* sample looks on the frame clock and honour change animations
- *(hydrolysis)* [**breaking**] render through a software adapter when no GPU is available
- *(testing)* import TabItemGeometry in the token probe theme
- *(hydrolysis)* [**breaking**] let the style place the tab indicator
- *(hydrolysis)* build the app inside run so startup events reach the log
- *(hydrolysis)* publish a tap gesture's activation in the accessibility tree
- *(ts)* install the test session's runtime in the mounted view's environment
- *(testing)* declare font platforms for iOS and Android test binaries
- *(hydrolysis)* disabled list rows cannot be selected
- *(toggle)* stretch only a switch with a visible label
- *(hydrolysis)* load the fonts a web page's visitor reads first
- *(testing)* stop tree queries from advancing a gliding scroll
- *(hydrolysis)* [**breaking**] split draw_tabs_bar into surface and divider calls
- *(hydrolysis)* import ContentType only with accessibility, and format
- *(testing)* scope declared fonts to the package under test and keep CLI hosts on staged fonts
- *(testing)* resolve the package under test's declared crate-local fonts
- *(hydrolysis)* host subtrees on inherited safe-area contexts
- *(hydrolysis)* resolve safe-area review findings on touch and context
- *(hydrolysis)* acquire the surface texture after the engine render
- *(hydrolysis)* rebuild the GPU frame profiler with the window's device state
- *(hydrolysis)* resolve test fonts via system discovery and strict family checks
- preserve scene sources during engine recovery
- address Rust 1.99 clippy drift across the workspace
- *(testing)* port the token_probe theme stub to the cutover draw API
- *(testing)* align snapshot and perf helpers with the hydrolysis frame API
- *(testing)* keep vello_scene_layers as the mirrored counter name
- *(testing)* resolve every element pointer entry through the clip chain
- *(testing)* resolve pointer taps through the node's clip chain
- *(testing)* mount the app's own Window in the rendered runtime
- migrate list_selection and focus tests to snapshot/with_mut
- *(layout)* resolve inverted frame constraints min-wins instead of panicking
- *(testing)* make press_named_key a full key stroke
- [**breaking**] the host supplies the monitored executor's refresh rate

### Other

- cli, testing: add water preview --all gallery and catalog coverage
- *(core)* [**breaking**] update nami and rename StateList to BindingList
- seal SceneFrame fields, carry scale factor, and expose Cx::scale_factor
- restore binding(impl Into<T>), Binding::container, and typed constructors
- [**breaking**] make AppParts and WindowParts fields private with accessors
- *(graphics)* [**breaking**] decouple engine crates from facade and bump cherenkov to 0.1.0
- *(core)* [**breaking**] move Affine2, Vec2, and AutomaticLayoutDirection into waterui-layout
- *(graphics)* [**breaking**] replace SceneView, Picture and SceneContent with concrete backend contracts
- remove 0.6.0 style migration fallbacks and sync external style pins
- *(hydrolysis-style)* [**breaking**] require WidgetTheme::code implementation
- *(avatar)* [**breaking**] realize Avatar through NativeBackend
- *(card)* [**breaking**] remove legacy CardTheme and CardStyleTokens from waterui
- *(style)* [**breaking**] realize .floating() through NativeBackend metadata
- *(runtime)* [**breaking**] move self-drawn Dialog, Sheet, and Divider compositions out of waterui
- *(snackbar)* [**breaking**] delegate snackbar presentation to NativeBackend
- *(card)* [**breaking**] realize Card through NativeBackend and WidgetTheme
- *(graphics)* [**breaking**] use associated Params on GpuContent and remove Box<dyn GpuContent>
- *(text-field)* disambiguate Str bindings for generic TextField::new
- *(reactive)* [**breaking**] adopt nami Binding::new, typed binding(), and writable equal_to
- *(interaction)* [**breaking**] pass typed event payloads to gesture, hover and key handlers
- *(graphics)* [**breaking**] split GpuView authoring builder from backend GpuContentLeaf
- *(controls)* [**breaking**] resolve ToggleStyle from environment instead of compile target
- *(prelude)* [**breaking**] export StateList and SignalCollection in prelude
- *(text)* [**breaking**] rename font and avatar size modifiers to font_size and side
- *(window)* [**breaking**] make Window and App builder-only with WindowHandle state
- *(interaction)* [**breaking**] remove gesture aliases and require NonZeroU32 for TapGesture::repeat
- *(testing)* [**breaking**] remove TestHost and reuse painter across UiBuilder mounts
- merge origin/main and update NodeSnapshot test helper
- *(testing)* [**breaking**] share Query and Selector filters and move expectations onto Query
- *(testing)* fix Result and plain UiBuilder wording in skills and tests
- *(text)* [**breaking**] unify boolean trait modifiers and add Text::strikethrough
- *(core)* [**breaking**] unify extractors onto a single State environment channel
- wire --hdr and --video --hdr across Apple, Hydrolysis, and testing
- import external types and macros with use
- preserve Display P3 and ExtendedLinearDisplayP3 HDR in Apple and Hydrolysis captures
- *(testing)* fold FLIP diff and HTML gallery into waterui-testing and remove waterui-conformance
- [**breaking**] remove SceneViewMergeToParent and default-path AnyView in components
- *(release)* register crates in release-plz, rename apple-availability, and tighten feature gates
- *(controls,form,testing)* unify TextFieldConfig, MultiDatePicker BTreeSet, and fix testing rustdoc
- *(core,apple)* parameterize App menu bar declaration over AppMenuBar
- *(window)* [**breaking**] preserve Window::toolbar view type through static dispatch
- *(core)* [**breaking**] move capture, resources, and bootstrap out of waterui-core
- *(window)* [**breaking**] preserve window content types across runtime opens
- clean up imports and list row type annotations
- [**breaking**] scope engine realizations as hooks and backend methods
- *(core)* [**breaking**] hooks are a type-level backend decorator
- *(app)* [**breaking**] application entry points keep the root view's type
- *(graphics)* [**breaking**] rename GpuContentView to GpuView
- remove legacy WidgetInteractionState and WidgetTheme getters ([#4631](https://github.com/water-rs/waterui/pull/4631))
- resolve the Cargo 1.100 manifest lints ([#4581](https://github.com/water-rs/waterui/pull/4581))
- lock hydrolysis-m3 at the text field look
- lock hydrolysis-m3 at the menu and radio looks
- *(testing)* show a theme expression that exists
- *(testing)* run the GPU-device harness tests only with the GPU painter
- *(graphics)* cover canvas edits mid-animation and the frame clock
- *(graphics)* render the canvas through waterui-testing
- observe allocation and chain order through the response rule
- [**breaking**] make the fields of non_exhaustive public structs private
- *(api)* consume owned values instead of cloning through accessors
- *(api)* finish moving call sites onto the struct accessors
- *(testing)* settle without waiting on repeat-forever animations
- *(waterui-testing)* surface the AccessKit placeholder on NodeSnapshot
- *(hydrolysis)* [**breaking**] move the widget theme contract into Hydrolysis
- expect the Android-only thread_local lint false positive
- remove the Apple preview support app
- animate a widget's press progress back on release
- *(transitions)* use the backend test style for slot semantics
- *(hydrolysis)* move tests off waterui-testing and hydrolysis-m3
- bound in-runtime waits in pumped frames
- *(hydrolysis)* split host- and engine-presented surfaces cleanly
- *(hydrolysis)* register the installed Roboto in the device-replacement scene test
- *(hydrolysis)* drop unused adapter parameter from HydrolysisRenderer::new
- *(shape)* observe the morph clock from mount to unmount
- *(testing)* port the scene-view test content to the recorder contract
- *(testing)* derive clipped-row scroll distances from measured geometry
- [**breaking**] migrate workspace to nami snapshot API
- *(testing)* compare chained frame bounds as one size
- pin hydrolysis to the list-selection r2 head
- *(list)* accessibility-tree coverage for list selection
- release v0.5.2

## [0.5.2](https://github.com/water-rs/waterui/compare/waterui-testing-v0.5.1...waterui-testing-v0.5.2) - 2026-09-22

### Other

- updated the following local packages: waterui

## [0.5.1](https://github.com/water-rs/waterui/compare/waterui-testing-v0.5.0...waterui-testing-v0.5.1) - 2026-09-22

### Other

- update Cargo.toml dependencies

## [0.5.0](https://github.com/water-rs/waterui/compare/waterui-testing-v0.4.1...waterui-testing-v0.5.0) - 2026-09-20

### Added

- *(testing)* styled builder mount_app honours viewport, flavor and scale factor
- *(testing)* a styled builder's semantic mount installs the style's tokens
- *(testing)* [**breaking**] split the test harness into a semantic pipeline and a styled rendered pipeline
- [**breaking**] #[state] marks owned types as extractors over .state()
- *(mcp)* close the testing-surface parity gaps
- *(a11y)* add the Dialog accessibility role ([#653](https://github.com/water-rs/waterui/pull/653))

### Fixed

- *(deps)* keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))
- *(testing)* wait for in-flight work while settling; queue presses for transients
- *(testing)* stop settling on live producers and hold the clock while pacing
- *(preview)* wait for parked local work before a one-shot render
- *(testing)* settle waits on tasks parked on wall-clock I/O
- *(map)* install the GPU map realization in the semantics e2e
- *(testing)* install the self-drawn video realization on every host
- *(testing)* make Query must_use so a builder chain cannot be a no-op

### Other

- drop dev-dependencies orphaned by the test moves; restore a trailing newline
- *(testing)* one semantic mount path behind both builders
- Revert "fix(deps): keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))" ([#1129](https://github.com/water-rs/waterui/pull/1129))
- *(testing)* pass the device-loss handle in the scene-view render test
- *(snapshot)* hand hydrolysis the offscreen surface's device-loss handle
- isolate layout unit tests from rendering backends ([#966](https://github.com/water-rs/waterui/pull/966))
- step through animations on the virtual frame clock
- Merge pull request #695 from water-rs/agent/focus-tests-687
- serve a mounted OffscreenApp to an agent over MCP ([#692](https://github.com/water-rs/waterui/pull/692))
- mount a whole App on the application runtime ([#683](https://github.com/water-rs/waterui/pull/683))

## [0.4.1](https://github.com/water-rs/waterui/compare/waterui-testing-v0.4.0...waterui-testing-v0.4.1) - 2026-09-11

### Other

- *(backends)* consume hydrolysis 0.2.0 from crates.io and drop the in-tree copy ([#553](https://github.com/water-rs/waterui/pull/553))

## [0.4.0](https://github.com/water-rs/waterui/compare/waterui-testing-v0.3.0...waterui-testing-v0.4.0) - 2026-09-11

### Added

- *(graphics)* [**breaking**] give SceneContent an intrinsic size
- give GpuView a backend-neutral input event vocabulary

### Fixed

- *(testing)* install a complete theme under ui() by default
- *(hydrolysis)* choose the scene engine from the adapter
- *(testing)* install self-drawn realizations in the test harness env
- *(release)* close package rehearsal gaps

### Other

- *(deps)* take the outstanding independent dependency releases
- *(canvas)* consume waterui-canvas 0.1.0 from crates.io and drop the in-tree copy
- *(release)* make workspace-internal dev-dependencies path-only
- [**breaking**] depend on the self-drawn component crates directly
- *(deps)* turn off default features nothing in the workspace uses
- [**breaking**] own WPE input adaptation in waterui-browser-wpe
- [**breaking**] ungate Scene2D from the GPU stack and drop its Vello escape hatches
- ship the licence texts in every published crate
- prepare WaterUI 0.3 release versions
- prepare WaterUI 0.3 release guidance
- prepare publishable dependency graph

## [0.3.0] - 2026-08-25

- Added Hydrolysis accessibility-tree queries, interactions, condition-based waits, and offscreen rendering coverage.
