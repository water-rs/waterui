# Changelog

All notable changes to `waterui-internal` are documented in this file.

## [Unreleased]

## [0.6.1](https://github.com/water-rs/waterui/compare/waterui-internal-v0.6.0...waterui-internal-v0.6.1) - 2026-12-23

### Added

- *(list)* add row swipe actions on Apple and Hydrolysis
- *(controls,apple,hydrolysis)* add TextFieldStyle::Plain borderless style

### Other

- *(deps)* share object 0.41.1 across artifact readers

## [0.6.0](https://github.com/water-rs/waterui/compare/waterui-internal-v0.5.1...waterui-internal-v0.6.0) - 2026-12-12

### Added

- *(window)* [**breaking**] add titlebar visibility, separator style, and window_drag_region
- *(menu)* add StandardMenu slots and shared macOS HIG menu bar assembly
- *(macros)* [**breaking**] tie #[preview] cases to catalog components
- *(core)* generate the component catalog from the NativeBackend realization list
- *(facade)* expose view transitions, waterui::transition feature, animation demo, and skill docs
- *(runtime)* add opt-in Tokio runtime support
- *(text,controls)* [**breaking**] accept arbitrary signals in IntoText, IntoLabel, and a11y_label
- *(core,list)* support per-element StateList::bindings() in ForEach and adopt nami collection signals
- *(media)* add CameraPreview view and CameraSession controller
- *(interaction)* add ViewExt::on_hover(bool) and OnEvent::hover
- *(layout)* add EdgeSet single edges, BitOr, and ViewExt::padding_on
- *(core)* add keyed restartable ViewExt::task_for
- *(facade)* add standalone math and map-gpu features
- *(text)* add ViewExt::font subtree default font modifier
- *(preview)* emit module-unique symbols and .wmeta records from #[preview]
- *(markdown)* render task list items as disabled checkbox toggles
- *(hotkey)* expose system-wide global keyboard shortcuts via waterui::hotkey
- *(controls)* add cross-platform .tooltip(...) view modifier
- *(canvas)* add surface input and IME caret callbacks ([#5292](https://github.com/water-rs/waterui/pull/5292))
- *(a11y)* add live regions, AccessibilityAnnouncer, Status/Alert roles, and accessible snackbar
- *(form)* add PickerStyle::Wheel, ambient picker_style, and cross-platform Radio groups
- *(navigation)* [**breaking**] replace SheetDismiss with unified Dismiss extractor
- *(controls)* make ControlSize ambient and available on every control
- *(text)* add selectable text via Text::selectable and ViewExt::text_selectable
- *(a11y)* add hint, custom-action, and adjustable modifiers
- *(controls)* add Button::keyboard_shortcut and Shortcut::matches
- *(layout)* add ViewExt::report_size for committed placement read-back
- *(prelude)* export everyday traits, shapes, animation, and key types
- *(layout)* return AspectRatio from aspect_ratio with content_mode builder
- *(text)* [**breaking**] delegate Code to NativeBackend and WidgetTheme with Body font scaling
- *(drag-drop)* [**breaking**] derive Transferable and accept IntoDragPayload
- *(scroll)* [**breaking**] scroll ScrollView and List to items by identity
- *(layout)* [**breaking**] align stack and ScrollView constructors with builders
- *(components)* [**breaking**] collapse TextField, Map, and FilePicker constructor ladders
- *(drag-drop)* [**breaking**] deliver local DropInfo and accept extractors in on_enter and on_exit
- *(media)* [**breaking**] expose Media directly in MediaPicker with multi-select and PickerStatus
- *(widgets)* [**breaking**] align widget vocabulary with main WaterUI API
- *(style)* [**breaking**] inherit caster clip silhouette on Shadow and animate Shadow and Border metrics
- *(widget)* [**breaking**] replace Accordion with backend-realized Disclosure
- *(dialog)* [**breaking**] introduce DialogTheme plugin and remove Material constants from facade dialog
- *(view)* [**breaking**] accept signals and alignment tokens in ViewExt sizing shortcuts
- *(canvas)* [**breaking**] add ImageSource::decode and remove facade image_decode
- *(snackbar)* [**breaking**] accept ViewBuilder in Snackbar::icon without Clone
- *(core)* [**breaking**] add Angle type across rotation, gradient, shape, filter, transition, and gesture APIs
- *(assets)* [**breaking**] accept asset handles directly in photo, video, and include_web!
- *(list)* [**breaking**] carry item identity in on_delete and on_move
- *(runtime)* [**breaking**] add in-window modal sheet presentation
- *(interaction)* [**breaking**] use Duration for LongPressGesture and report held time
- *(table)* [**breaking**] redesign Table as row-major with identity, selection, sorting and view cells
- *(color)* [**breaking**] accept color signals and tokens across color modifiers
- *(window)* [**breaking**] drive app-declared secondary windows from their state binding
- *(controls)* [**breaking**] share ButtonRole across buttons, commands, and dialog actions
- *(badge)* [**breaking**] unify Badge and Tab::badge on BadgeValue
- *(shape)* [**breaking**] make RoundedRectangle take points and unify rounded corner shapes
- *(list)* [**breaking**] make list rows plain views with list_row_deletable and list_row_insets
- *(app)* [**breaking**] declare and title windows on App::new without a state binding
- *(color)* unify theme color tokens and Tint in waterui-color
- *(core)* [**breaking**] run ViewExt::task on appear and cancel on disappear
- *(ts)* [**breaking**] treat runtime strings as verbatim and support localized interpolation
- *(haptics)* [**breaking**] gate haptic feedback behind haptics and add ViewExt::sensory_feedback
- *(testing)* [**breaking**] make UiBuilder environment configuration additive
- *(layout)* [**breaking**] unify Lazy stacks into ScrollView-aware VStack/HStack::for_each
- *(ts)* [**breaking**] project TsType and TsProps fields and unit variants as camelCase by default
- *(view)* [**breaking**] make scale take one factor and add scale_xy
- *(controls)* [**breaking**] require an action before Button implements View
- *(link,webview)* [**breaking**] accept IntoComputed<Url> for URL inputs
- *(ts)* [**breaking**] accept sRGB hex colours and generate typed Theme interface
- *(navigation)* [**breaking**] rename ViewExt::title to navigation_title
- *(text)* [**breaking**] accept any language token via CodeLanguage in Code::new and code()
- *(media)* add Photo placeholder, on_failure, status binding, and Environment cache
- *(graphics)* route ShaderPaintView through NativeBackend and Paint::Shader
- *(graphics)* classify refresh rate across backends with app vote
- add erased-dispatch debug build strategy
- *(controls)* add custom button and toggle styles
- *(core)* [**breaking**] Dynamic carries its content type
- *(core)* [**breaking**] branches dispatch statically through OneOfN
- *(backend-core)* NativeBackend and the facade's feature export
- *(facade)* prune unselected control and navigation APIs
- *(facade)* forward optional control capabilities
- *(background)* keep a glass's full shape and expose it
- *(hydrolysis)* [**breaking**] render offscreen through cherenkov-cpu
- *(list)* [**breaking**] reject a selection over a list with no tagged row
- *(shape)* morph shapes in shape space and draw them through Canvas
- *(core)* add contract_violation!, panicking in debug and logging in release
- *(graphics)* draw AnimatedMeshGradient through Canvas
- *(list)* [**breaking**] select List::content rows by the app's own values
- *(hydrolysis)* [**breaking**] declarative progress looks
- *(list)* [**breaking**] let a Section hold a reactive collection
- *(theme)* a subtree sets the tint its controls draw with
- *(layout)* [**breaking**] order EdgeInsets edges as [top, leading, bottom, trailing]
- *(graphics)* [**breaking**] expose waterui_graphics::canvas as waterui::canvas
- *(theme)* add tertiary, disabled and unemphasized-selection color tokens
- re-export the types a custom Transition names
- *(layout)* [**breaking**] add response geometry to the layout contract
- *(api)* add accessors to public structs ahead of private fields
- *(hydrolysis)* resizable iPad scenes
- *(apple)* [**breaking**] lower the deployment floor to 26 and gate the navigation policy on OS 27
- *(widgets)* author WidgetKit widgets through #[waterui::widget]
- *(navigation)* [**breaking**] key Tabs by a reactive view collection
- *(snackbar)* report dismissal reasons
- *(core)* [**breaking**] migrate to nami 0.13's Collection and List API
- [**breaking**] mark evolving public types #[non_exhaustive] and enforce it with clippy
- *(core)* [**breaking**] captures wait for content views owe through a ContentLedger
- build anchored overlay content per presentation
- *(window)* support per-window icons
- *(waterui)* add cancellable window close requests
- *(dialog)* semantic Dialog API, composed card, Scrim token
- *(hydrolysis)* render previews on Android through Hydrolysis
- *(controls)* [**breaking**] add MenuItem::CloseWindow
- *(hydrolysis)* blur behind a Material window on X11 and Wayland
- *(hydrolysis)* blur behind a Material window on Windows
- *(controls)* [**breaking**] type shortcut keys as a character or a W3C named key
- *(hydrolysis)* [**breaking**] animate programmatic scrolls along the request's curve
- *(waterui)* .material_group() groups the backdrop materials of a subtree
- *(window)* realize a Material window background at the window
- *(layout)* [**breaking**] add the keyboard safe-area region
- *(app)* add App::state for application-scoped handlers
- *(app)* cooperative app termination hooks and Quit menu item
- add structural view transition contracts and native bindings
- *(graphics)* portable effect description behind a GPU-free `effects` feature
- scope native resource resolution to application environments
- [**breaking**] port in-tree consumers to the Cherenkov engine API
- *(graphics)* [**breaking**] record scenes into cherenkov::Recorder with engine-owned resources
- *(waterui)* [**breaking**] keep media in the facade default and make video opt-in
- *(waterui)* [**breaking**] take media and video out of the facade default
- *(window)* [**breaking**] make the window background reactive
- *(window)* [**breaking**] make the window style reactive
- *(interaction)* [**breaking**] per-state styling, selected controls and a focus ring
- *(window)* [**breaking**] maximize, stacking level, attention requests and resize increments
- *(window)* add monitor placement and activation policy ([#1319](https://github.com/water-rs/waterui/pull/1319))
- *(app)* [**breaking**] allow zero windows and add an explicit last-window policy ([#1316](https://github.com/water-rs/waterui/pull/1316))
- *(drag_drop)* [**breaking**] typed drag payloads chosen by the drop handler's argument type
- *(key)* unconsumed keys bubble to on_key_press handlers; TextField::on_submit
- an anchored overlay reports the edge it was placed on and plays out its exit
- *(window)* give a window its desktop identity (X11 WM_CLASS, Wayland app_id)
- [**breaking**] propagate shadow silhouette through FFI and Floating
- [**breaking**] a shadow carries its caster's silhouette as a shape
- anchored overlay, a view presented next to its anchor with flip and window clamp
- *(views)* [**breaking**] watchers receive the CollectionChange a notification touched
- *(list)* per-row insets and an environment minimum row height
- *(menu)* context menu preview and accessory, destructive and subtitled commands
- *(list)* framework-owned selection binding

### Fixed

- *(hydrolysis,text,features)* wire canvas feature for svg/gpu/cpu, fix nested layout memo thrashing, and cache syntect grammars
- *(hydrolysis)* [**breaking**] assemble host environment before app factory and add SystemColorScheme
- *(view)* drop redundant clone in a11y unit test
- *(ts)* re-render <For> rows when a retained key's item changes
- *(link)* address review items on LinkConfig, Apple native tests, and link a11y gating
- *(list)* [**breaking**] delegate Row to NativeBackend without duplicate row insets
- *(card)* drop non_exhaustive on CardConfig, gate hwui helper, hide prelude shims
- *(widgets)* rename used underscore binding in widgets_glob test
- *(sheet)* fix iOS delegate safety, Apple async dismissal lifetime, and sheet surface sizing
- *(table)* address review findings on row-major Table
- *(list)* avoid unused waterui_core::env::with import without list feature
- *(view)* remove unused spawn_local import after #5019
- *(ts)* localize a11yLabel and a11yValue through TextContent
- *(ts)* [**breaking**] require by on <For> typings whenever item type is not a Key
- resolve iOS/Android/test compilation, default LivePhoto::resizable to false, and import qualified paths
- forward StyleSlot across Hooked decorators and add NavigationView::map_toolbar
- *(tests)* assert With<(), DismissContextMenu> in context menu slot test
- *(window)* satisfy clippy, rustdoc, and typed window test checks
- restore the transition tests' Metadata import and format
- satisfy clippy on Rust 1.100
- *(inspector)* let the endpoint configuration choose how an inspector is launched
- *(theme)* re-derive colour tokens for a subtree's colour scheme
- *(view)* resolve .on_change handlers in their modifier chain's environment
- *(a11y)* [**breaking**] merge nested accessibility state scopes field by field
- *(core)* forward the content's stretch axis through installed plugins
- *(markdown)* keep a link inside the paragraph's flowing text
- *(apple)* stop a rounded Border from clipping its content
- *(lazy)* scroll Lazy::hstack along x
- *(suspense)* cancel the loading future when the view unmounts
- *(waterui)* when(..) rebuilds the active branch only on a branch change
- *(macros)* derive(Identifiable) names the trait by absolute path
- *(view)* interaction_state's view no longer borrows the binding it reports into
- *(apple)* run iOS menu commands through the extraction contract
- *(facade)* gate the ReportExtraction import on std
- *(deps)* open URLs through waterkit-deeplink instead of robius-open
- *(core)* [**breaking**] give handler extraction a failure path
- *(core)* report contract violations in core, the facade and the backend contracts instead of panicking
- *(graphics)* [**breaking**] render through Vulkan only on Linux and Android
- *(meta)* retain Apple tooling records in archives
- *(widgets)* validate snapshot bridging and extension packaging
- *(inspector)* generate authentication tokens from OS entropy
- *(inspector)* hand the launched CLI its token through the environment
- *(hydrolysis)* keep a hidden tap and the dialog scrim out of focus
- *(inspector)* keep only the redacting Debug impls after the dev merge
- *(inspector)* redact existing runtime credential diagnostics
- *(ts)* carry the host catalog across the colour, signal and session splits
- *(dialog)* start-align the card's title and message
- *(window)* fail fast on an invalid icon; keep the icon doc to this tree's backends
- *(waterui)* keep the close-request future erasure and doc lints clean
- *(dialog)* title on the headline slot, localized acknowledgement, labelled card
- *(waterui)* await waterkit's async impact haptic
- *(hydrolysis)* blur behind a Material window on macOS
- *(hydrolysis)* honour Window::closable on the title bar and on close requests
- *(hydrolysis)* track programmatic scroll runs by outcome, not offset
- *(app)* bind same-typed App::state values in call order
- *(app)* drop a quit question its own hook made stale
- *(hydrolysis)* await on_terminate before Windows ends the session
- *(apple)* place the macOS context-menu accessory inside the native menu
- *(ts-schema)* carry metadata through a section directory on Windows
- *(apple)* reconcile imported feature and fixture contracts
- *(core)* capture lazy view collection snapshots
- address Rust 1.99 clippy drift across the workspace
- *(runtime)* read WorkingColor components in window background test
- *(waterui)* create overlay and snackbar managers per window build
- *(core)* annotate the interaction_state doctest's closure type
- *(android)* allow already-const thread_local! initializers on emulated TLS
- *(drag_drop)* move the payload into the Map signal
- *(drag_drop)* infer the payload type from the draggable value
- queue nested watcher notifications instead of re-entering handlers
- *(assets)* emit bundle and preview metadata in every build profile
- repin satellites to migrated heads; patch all registry waterkit crates to 123b0581
- [**breaking**] the host supplies the monitored executor's refresh rate
- [**breaking**] put remote fetching behind a feature so a hello-world links no HTTP client ([#1161](https://github.com/water-rs/waterui/pull/1161))

### Other

- restore tokio feature symmetry across core, internal, and dylib
- inherit workspace rust-version across all members
- support erased-dispatch in backend-core and icon tests
- *(core)* [**breaking**] update nami and rename StateList to BindingList
- *(reactive)* [**breaking**] unify IntoComputed into IntoSignal and bound IntoSignalF32 by 'static
- sync origin/main and use Binding::f32 in padding_on test
- fix Binding type inference in focus and report_size doctests
- restore binding(impl Into<T>), Binding::container, and typed constructors
- *(graphics)* [**breaking**] decouple engine crates from facade and bump cherenkov to 0.1.0
- *(core)* [**breaking**] extract animation_system and Angle into waterui-animation
- *(core)* [**breaking**] move signal helpers and serial dispatch out of waterui-core
- *(core)* [**breaking**] move Dismiss into waterui-interaction
- add ShapeExt::stroke and shape-aware Border
- add ListStyle attribute and remove SidebarContent
- accept gradients in shape fills and add ViewExt::mask
- add AppPhase and App::on_phase_change lifecycle hook
- *(facade)* sink ts catalog and components into waterui-ts
- *(facade)* sink runtime modules into waterui-backend-core
- *(facade)* sink haptic and widget control-flow modules into foundation crates
- *(backends)* [**breaking**] remove waterui reverse dependencies from waterui-backend-core and hydrolysis-style
- *(style)* [**breaking**] remove legacy FloatingStyle shims from waterui
- *(runtime)* [**breaking**] remove legacy DialogTheme shim from waterui
- *(sheet)* [**breaking**] project Sheet content through backend child slot without AnyView
- *(core)* [**breaking**] relocate DEP_WATERUI_FEATURES links anchor from waterui facade to waterui-core
- *(avatar)* [**breaking**] realize Avatar through NativeBackend
- *(foundations)* [**breaking**] sink appearance, interaction, and control contracts out of waterui-internal
- *(style)* [**breaking**] tighten Shadow, Scale, Rotation, Offset, and NavigationView struct representations
- *(components)* [**breaking**] eliminate avoidable AnyView erasure in Icon, Label, and AnchoredOverlay
- *(snackbar)* [**breaking**] remove legacy SnackbarTheme compatibility shim
- *(style)* fix floating doc comments and deduplicate legacy look builder
- *(card)* [**breaking**] remove legacy CardTheme and CardStyleTokens from waterui
- *(style)* [**breaking**] realize .floating() through NativeBackend metadata
- *(link)* [**breaking**] delegate Link to NativeBackend and remove LinkTarget
- *(waterui)* [**breaking**] move macro glue re-exports under __private
- *(runtime)* [**breaking**] move self-drawn Dialog, Sheet, and Divider compositions out of waterui
- *(snackbar)* [**breaking**] delegate snackbar presentation to NativeBackend
- *(card)* [**breaking**] realize Card through NativeBackend and WidgetTheme
- *(angle)* [**breaking**] remove temporary Step 1 Angle compatibility shims
- *(style)* [**breaking**] use TabStyle and NavigationSplitStyle enums and public Progress::style
- *(style)* [**breaking**] switch Shadow::new to radius signal and drop four-arg shim
- *(icon)* [**breaking**] unify icon packs on Icon, .foreground, and IconSize
- *(interaction)* [**breaking**] remove Step 1 event compatibility shims
- *(a11y)* [**breaking**] remove temporary a11y_state_signal shim and narrow AccessibilityState::expanded
- *(reactive)* [**breaking**] adopt nami Binding::new, typed binding(), and writable equal_to
- *(text)* [**breaking**] resolve Snackbar, Window, accessibility, and Command subtitle via IntoText
- *(api)* [**breaking**] enforce struct-shape rule on ScrollPositionReport, menu, SnackbarAction, and OutOfRange
- *(facade)* format prelude export list
- *(interaction)* [**breaking**] pass typed event payloads to gesture, hover and key handlers
- *(accessibility)* [**breaking**] unify reactive a11y_state, a11y_hidden, and boolean state builders
- *(prelude)* [**breaking**] rename grid row helper to grid_row and drop list row from prelude
- *(layout)* [**breaking**] remove bare tuple EdgeInsets conversion and add axis builders
- *(macros)* [**breaking**] unify Project derive on nami with field visibility
- *(text)* [**breaking**] remove temporary Text::size compatibility shim
- *(runtime)* [**breaking**] remove FullScreenOverlayManager in favour of modal sheet presentation
- *(prelude)* [**breaking**] export StateList and SignalCollection in prelude
- *(text)* [**breaking**] rename font and avatar size modifiers to font_size and side
- *(prelude)* [**breaking**] rename media events and replace media glob export
- *(view)* [**breaking**] remove temporary on_long_press_gesture shim
- *(window)* [**breaking**] make Window and App builder-only with WindowHandle state
- *(interaction)* [**breaking**] remove gesture aliases and require NonZeroU32 for TapGesture::repeat
- *(list)* [**breaking**] remove legacy ListItem wrapper and ListItemSink::push
- *(interaction)* import symbols at module top for #4458 review
- *(theme)* [**breaking**] remove duplicate color token keys, theme_color alias, and Background enum
- *(background)* import nami signal types at top of file
- *(graphics)* [**breaking**] validate ShaderPaint WGSL and parameters
- *(graphics)* [**breaking**] resolve Gradient stops reactively with UnitPoint anchors and unify mesh gradients
- *(avatar)* [**breaking**] unify dynamic_range vocabulary and remove color_space
- *(controls)* [**breaking**] restrict Shortcut named keys to armable ShortcutNamedKey
- *(list)* [**breaking**] remove ListSection from prelude and restrict its constructors to crate
- *(runtime)* [**breaking**] make SnackbarManager and FullScreenOverlayManager constructors private
- *(text)* [**breaking**] unify boolean trait modifiers and add Text::strikethrough
- *(core)* [**breaking**] unify extractors onto a single State environment channel
- *(webview)* [**breaking**] derive #[js_api] TypeScript types from TsType schema
- *(features)* [**breaking**] rename facade media feature to image and align video
- scope unused_imports expectations to individual macro gate tests
- gate re-exported macros on their required features
- [**breaking**] take jiff date/time types with reactive text! formatting and relative time
- *(ts)* [**breaking**] remove <Suspense> from JSX catalog until createResource exists
- *(ts)* rename hex colour test locals to satisfy clippy::similar_names
- *(core)* remove entry and move Dynamic::connect to DynamicNode
- *(navigation)* import text and NavigationView in title shadowing test
- [**breaking**] remove SceneViewMergeToParent and default-path AnyView in components
- *(waterui)* fix ErrorView and snackbar host unit tests
- *(release)* register crates in release-plz, rename apple-availability, and tighten feature gates
- *(core)* [**breaking**] finalize plugin, semantics, and capture contracts
- *(waterui)* polish prelude exports, ErrorView/Suspense/Host ergonomics, and drop dead tree
- *(window)* [**breaking**] make snackbar and full-screen overlay hosts opt-in
- *(core,skills)* fix skill snippets and import AppMenuBar paths
- *(core,apple)* parameterize App menu bar declaration over AppMenuBar
- *(apple)* skip menu bar installation when App declares none
- *(components)* remove default-path AnyView::new
- *(backend-core,apple,hydrolysis)* bound erased reachability and realize provided payloads
- *(core)* extract accessibility and interaction crates
- *(capture)* [**breaking**] require typed OffscreenRenderer on NativeBackend
- remove default-path AnyView erasure in Dialog, Snackbar, FullScreenOverlayManager, TreeView, and RichText
- *(error)* clone formatted message in doctests
- *(core)* unify error views and remove environment AnyView factories in error and suspense
- provide type-safe SfSymbol and remove SystemIcon
- *(window)* [**breaking**] preserve Window::toolbar view type through static dispatch
- *(markdown)* extract RichText and FlowMarkdown into waterui-markdown
- *(inspector)* extract runtime server into waterui-inspector-runtime
- *(graphics)* gate text, input, and image decoders behind features
- gate optional form, link, avatar, and cpu-time deps
- *(layout)* move Divider out of waterui-layout to drop waterui-color
- *(view)* remove redundant explicit link targets
- *(core)* [**breaking**] move capture, resources, and bootstrap out of waterui-core
- *(core)* remove ActionObject, ConfigurableView, ViewConfiguration and stale docs
- *(controls)* [**breaking**] keep control and label view types through backend dispatch
- *(window)* [**breaking**] preserve window content types across runtime opens
- [**breaking**] context menu preview and accessory keep their view types
- *(list)* [**breaking**] list rows keep their view type
- *(core)* [**breaking**] erased content is never a default type parameter
- rows keep their view type
- [**breaking**] scope engine realizations as hooks and backend methods
- *(core)* [**breaking**] hooks are a type-level backend decorator
- *(navigation)* [**breaking**] route-based navigation with typed pages and tab sets
- *(app)* [**breaking**] application entry points keep the root view's type
- *(core)* [**breaking**] Metadata keeps its content's type
- follow the typed Dynamic in the floating shadow test and the extractor snapshot
- read typed containers and OneOf2 branches through their erased bodies
- *(layout)* [**breaking**] containers keep their children's types up to the backend
- *(core)* [**breaking**] read the stretch axis from realized nodes
- *(core)* [**breaking**] strict metadata everywhere, OnChange as a composite over Retain
- format the moved transition paths
- *(core)* [**breaking**] move structural transitions out of waterui-core
- *(graphics)* [**breaking**] rename GpuContentView to GpuView
- *(core)* [**breaking**] remove Native fallbacks
- *(hydrolysis)* make Inspector runtime opt-in
- *(facade)* compile the include_web! expansion test only off Apple
- *(graphics)* [**breaking**] make the scene and picture types internal and drop the engine re-exports
- *(list)* [**breaking**] give erased selection tags their own type
- read AnchorPlacement through its accessors in the doctests
- [**breaking**] make the fields of non_exhaustive public structs private
- *(graphics)* make native GLES support explicit
- build the macOS test and lint legs at Apple deployment target 27
- *(api)* consume owned values instead of cloning through accessors
- *(api)* finish moving call sites onto the struct accessors
- *(cli)* upgrade the CLI's outdated dependencies
- remove the leftover ESP-IDF target gates
- *(window)* drop the request-kind wording from the focus machine
- *(window)* drop WindowHandle::raise and keep focus as the one request
- hold the realized window weakly in the focus hook
- let a handle raise or focus its mapped window
- carry TS metadata as .wmeta directory records, not symbols
- re-export ContentLedger from the facade
- draw a macOS split sidebar's selection as the source-list grey pill
- *(dialog)* make the module example compile (fixes #2528)
- drop the redundant binding clone in the overlay builder test
- read the overlay probe binding through Signal::snapshot
- bridge the browser's <video> element as the web video player
- *(list)* disabled rows are inert to selection
- *(waterui)* simplify the window close-request machine
- update Android backend guidance and refresh captured fixtures
- Revert "docs: a material group shares one capture per material and appearance"
- a material group shares one capture per material and appearance
- *(layout)* state the FFI animation gap on scroll requests
- *(app)* resolve MenuItem::Quit into a command once, in the framework
- state that Material is ignorable metadata the mainline backends realize
- *(window)* state the per-backend contract of a Material window background
- state the Material contract for HWUI, blur-behind-less compositors and windows
- state the Material contract every backend realizes
- *(app)* runners get Quit from the termination machine
- describe approved iOS context menu presentation
- [**breaking**] stop shipping the inspector in default feature sets
- [**breaking**] make the media stack opt-in
- [**breaking**] make waterui::gradient the graphics gradient views
- *(window)* assert resolved backgrounds in linear Display P3
- rustfmt the gated media and ffi code
- fix the three rustdoc warnings in waterui-internal ([#1360](https://github.com/water-rs/waterui/pull/1360))
- *(window)* state that conditional_window ends with its host window ([#1359](https://github.com/water-rs/waterui/pull/1359))
- *(ffi)* cover Floating's state-driven shadows and bridge Selected/InteractionReport
- *(deps)* measure the runtime guard with web-time instead of minstant
- *(window)* mark res_name as code
- add instance_name for the X11 WM_CLASS instance part
- *(ffi)* share one modifier-bits conversion between key and surface input
- extract SerialDispatch and LatestDispatch into waterui-core
- document order-independent .state installs
- *(floating)* compare the clip and silhouette shape kinds by value
- install handler state on an ancestor of the handler's view
- [**breaking**] migrate workspace to nami snapshot API
- *(task)* document when the local executor becomes available

## [0.5.0](https://github.com/water-rs/waterui/compare/waterui-internal-v0.4.1...waterui-internal-v0.5.0) - 2026-09-20

### Added

- *(theme)* add the Error and ErrorForeground colour slots
- *(view)* add ViewExt::muted() for the muted-foreground token
- *(style)* carry the shadow caster's corner radius in Shadow
- *(webview)* include_web! mounts a web frontend through the asset origin
- *(assets)* [**breaking**] include_bundle! generates its mount and reports it through artifact metadata
- *(a11y)* [**breaking**] add a value channel to accessibility nodes
- *(text)* add a monospaced font design as a semantic slot

### Fixed

- *(accordion)* publish the header as a single activatable button
- gate facade asset re-exports by target like the assets runtime
- *(when)* resolve plain bool conditions statically
- *(layout)* draw Divider as a hairline in the Border token colour
- *(clippy)* scope install() const expectation to Apple targets ([#987](https://github.com/water-rs/waterui/pull/987))
- *(testing)* install the self-drawn video realization on every host
- *(layout)* declare the View bound on every view-taking generic
- *(cli)* install the app's translation catalog at every generated boundary

### Other

- Merge pull request #1028 from water-rs/fix/948-error-token
- Merge remote-tracking branch 'origin/dev' into feat/edge-insets-sugar
- Merge remote-tracking branch 'origin/dev' into feat/view-muted
- Merge pull request #974 from water-rs/fix/test-video-realization
- *(layout)* [**breaking**] drop the SafeAreaInsets contract
- Merge pull request #814 from water-rs/feat/preview-debug-gate
- Merge pull request #829 from water-rs/fix/list-stretch-axis
- Merge pull request #775 from water-rs/feat/glass-background
- Merge pull request #799 from water-rs/fix/video-gpu-opt-in
- Merge pull request #781 from water-rs/feat/link-target
- Merge pull request #776 from water-rs/fix/must-use-query-window
- *(focus)* cover Focused binding semantics and runtime ui_focus arbitration
- reorder suiteki imports ahead of waterui_*
- merge dev into refactor/suiteki-switch
- [**breaking**] replace waterui-str with the extracted suiteki crate
- Merge pull request #635 from water-rs/feat/a11y-value-channel-457
- *(deps)* move the requirements the extraction left behind ([#557](https://github.com/water-rs/waterui/pull/557))

## [0.4.1](https://github.com/water-rs/waterui/compare/waterui-internal-v0.4.0...waterui-internal-v0.4.1) - 2026-09-11

### Added

- *(media)* let a photo preserve its aspect ratio inside the frame it is given ([#542](https://github.com/water-rs/waterui/pull/542))

## [0.4.0](https://github.com/water-rs/waterui/compare/waterui-internal-v0.3.0...waterui-internal-v0.4.0) - 2026-09-11

### Added

- *(text)* define the default type scale once
- *(waterui)* expose standalone components through the facade
- *(math)* speak the formula instead of announcing its MathML
- *(markdown)* make fenced code claimable and route FlowMarkdown through Code
- *(rich-text)* typeset Markdown math instead of dropping it

### Fixed

- *(web)* restore the wasm32 build of the hydrolysis web runner and check it in CI
- *(waterui-internal)* hoist a test helper above the statements it follows
- *(markdown)* make FlowMarkdownConfig a constant signal
- *(animation)* [**breaking**] merge the duplicate AnimationExt into one system-default trait
- *(release)* close package rehearsal gaps
- *(release)* verify registry-only package graph

### Other

- *(deps)* take the outstanding independent dependency releases
- Merge pull request #428 from water-rs/agent/kit-dialog-wasm-clippy-413
- *(wasm)* lint the wasm32 lane instead of only compiling it
- Merge pull request #275 from water-rs/agent/clippy-all-features-scope/20260902-131826
- *(text)* move Code into waterui-text so components can claim fences without depending on the root crate
- [**breaking**] depend on the self-drawn component crates directly
- [**breaking**] put syntect, pulldown-cmark, ICU formatters, bcrypt and regex behind features
- *(deps)* delete dependencies nothing imports
- [**breaking**] let the composition root install self-drawn realizations
- ship the licence texts in every published crate
- prepare WaterUI 0.3 release versions

## [0.3.0] - 2026-08-25

- Aligned the facade implementation and feature graph with the WaterUI 0.3 public release cohort.
