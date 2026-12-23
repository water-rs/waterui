# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.1](https://github.com/water-rs/waterui/compare/media-v0.6.0...media-v0.6.1) - 2026-12-23

### Other

- updated the following local packages: waterui-frame-rate, waterui-macros, waterui-text, waterui-accessibility, waterui-capture, waterui-interaction, waterui-layout, waterui-graphics, waterui-graphics, waterui-controls, waterui-core, waterui-url, waterui-video

## [0.6.0](https://github.com/water-rs/waterui/compare/media-v0.5.1...media-v0.6.0) - 2026-12-12

### Added

- *(graphics)* [**breaking**] upgrade wgpu and naga to 31.0.1
- *(backend-core)* [**breaking**] offscreen session generalizing waterui-testing's RuntimeDriver
- *(text,controls)* [**breaking**] accept arbitrary signals in IntoText, IntoLabel, and a11y_label
- *(media)* add CameraPreview view and CameraSession controller
- *(media)* publish Image role by default on Photo and LivePhoto with .decorative()
- *(media)* [**breaking**] expose Media directly in MediaPicker with multi-select and PickerStatus
- *(assets)* [**breaking**] accept asset handles directly in photo, video, and include_web!
- *(interaction)* [**breaking**] use Duration for LongPressGesture and report held time
- *(controls)* [**breaking**] accept IntoLabel in Slider, Stepper, and MediaPicker
- *(testing)* [**breaking**] accept Result in waterui::test and erase UiBuilder style
- *(testing)* [**breaking**] make UiBuilder environment configuration additive
- *(layout)* [**breaking**] unify Lazy stacks into ScrollView-aware VStack/HStack::for_each
- *(media)* add Photo placeholder, on_failure, status binding, and Environment cache
- *(graphics)* give backend, style and GpuContent contract types their owners' paths
- *(api)* add accessors to public structs ahead of private fields
- [**breaking**] mark evolving public types #[non_exhaustive] and enforce it with clippy
- *(core)* [**breaking**] captures wait for content views owe through a ContentLedger
- [**breaking**] port in-tree consumers to the Cherenkov engine API
- *(waterui)* [**breaking**] keep media in the facade default and make video opt-in

### Fixed

- *(deps)* enable zenwave/rustls-ring for non-Apple targets
- *(video)* [**breaking**] remove Video::loops and honour PlaybackSession RepeatMode
- resolve iOS/Android/test compilation, default LivePhoto::resizable to false, and import qualified paths
- *(components)* report contract violations instead of crashing a release app
- *(core)* [**breaking**] give handler extraction a failure path
- *(media)* build the e2e semantics test with the video feature
- queue nested watcher notifications instead of re-entering handlers
- repin satellites to migrated heads; patch all registry waterkit crates to 123b0581

### Other

- *(deps)* [**breaking**] drop upstream git patches and update suiteki, shaderloom, wgpu-external-frame, and waterkit
- inherit workspace rust-version across all members
- *(core)* [**breaking**] update nami and rename StateList to BindingList
- *(reactive)* [**breaking**] unify IntoComputed into IntoSignal and bound IntoSignalF32 by 'static
- seal SceneFrame fields, carry scale factor, and expose Cx::scale_factor
- restore binding(impl Into<T>), Binding::container, and typed constructors
- *(graphics)* [**breaking**] decouple engine crates from facade and bump cherenkov to 0.1.0
- *(core)* [**breaking**] move signal helpers and serial dispatch out of waterui-core
- *(graphics)* [**breaking**] replace SceneView, Picture and SceneContent with concrete backend contracts
- *(media)* update README to match Volume, muted, MediaFilter, and Photo pipeline
- *(video)* [**breaking**] unify video ContentMode with waterui_layout::ContentMode and add resizable
- *(reactive)* [**breaking**] adopt nami Binding::new, typed binding(), and writable equal_to
- *(interaction)* [**breaking**] pass typed event payloads to gesture, hover and key handlers
- *(prelude)* [**breaking**] export StateList and SignalCollection in prelude
- *(prelude)* [**breaking**] rename media events and replace media glob export
- *(testing)* [**breaking**] share Query and Selector filters and move expectations onto Query
- *(deps)* upgrade zenwave to 0.12.0 to match waterkit
- [**breaking**] remove SceneViewMergeToParent and default-path AnyView in components
- *(components)* remove default-path AnyView::new
- *(core)* extract accessibility and interaction crates
- *(media)* gate MediaPicker and its UI dependencies behind media-picker
- *(core)* [**breaking**] move capture, resources, and bootstrap out of waterui-core
- [**breaking**] scope engine realizations as hooks and backend methods
- *(media)* read the reactive image's typed fixed container
- *(core)* [**breaking**] read the stretch axis from realized nodes
- *(deps)* consume waterkit 0.3
- *(graphics)* [**breaking**] rename GpuContentView to GpuView
- resolve the Cargo 1.100 manifest lints ([#4581](https://github.com/water-rs/waterui/pull/4581))
- *(media)* settle Photo on the image's status()
- [**breaking**] make the fields of non_exhaustive public structs private
- Photo reports Loaded only once the frame is registered
- [**breaking**] move to waterkit 0.2
- *(hydrolysis)* move tests off waterui-testing and hydrolysis-m3
- pin cherenkov to 8d00976 and unify the codec graph
- rustfmt the gated media and ffi code
- extract SerialDispatch and LatestDispatch into waterui-core
- [**breaking**] migrate workspace to nami snapshot API

## [0.5.0](https://github.com/water-rs/waterui/compare/media-v0.3.2...media-v0.5.0) - 2026-09-20

### Added

- *(testing)* [**breaking**] split the test harness into a semantic pipeline and a styled rendered pipeline

### Fixed

- *(deps)* keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))
- *(testing)* wait for in-flight work while settling; queue presses for transients
- declare stretch_axis on composite views before body resolution ([#952](https://github.com/water-rs/waterui/pull/952))

### Other

- Revert "fix(deps): keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))" ([#1129](https://github.com/water-rs/waterui/pull/1129))
- consume waterkit from crates.io instead of the kit gitlink ([#942](https://github.com/water-rs/waterui/pull/942))

## [0.3.2](https://github.com/water-rs/waterui/compare/media-v0.3.1...media-v0.3.2) - 2026-09-11

### Added

- *(media)* let a photo preserve its aspect ratio inside the frame it is given ([#542](https://github.com/water-rs/waterui/pull/542))

### Other

- *(backends)* consume hydrolysis-m3 0.2.0 from crates.io and drop the in-tree copy ([#550](https://github.com/water-rs/waterui/pull/550))
- Merge remote-tracking branch 'gh/main' into agent/merge-release-0.4

## [0.3.1](https://github.com/water-rs/waterui/compare/media-v0.3.0...media-v0.3.1) - 2026-09-11

### Fixed

- *(web)* restore the wasm32 build of the hydrolysis web runner and check it in CI
- *(testing)* install self-drawn realizations in the test harness env
- *(release)* verify registry-only package graph

### Other

- *(deps)* delete dependencies nothing imports
- ship the licence texts in every published crate
- prepare WaterUI 0.3 release versions

## [0.3.0](https://github.com/water-rs/waterui/compare/media-v0.2.1...media-v0.3.0) - 2026-08-25

### Changed

- Renamed video aspect-ratio behavior to `ContentMode` and aligned media realization with native Apple and WaterKit/GPU backends.

## [0.2.1](https://github.com/water-rs/waterui/compare/media-v0.2.0...media-v0.2.1) - 2025-12-14

### Fixed

- update README and Cargo.toml files to specify README.md for all components

## [0.2.0](https://github.com/water-rs/waterui/releases/tag/media-v0.2.0) - 2025-12-13

### Added

- Enhance window management and hot reload functionality
- _(media-picker)_ add media picker example with photo, video, and live photo selection
- Add mac screenshot image and improve markdown example
- _(android)_ add support for multiple architectures and clean jniLibs
- Update dependencies and enhance backend configurations
- Update media components with enhanced MediaPicker support and new features
- Refactor Photo component and enhance hot reload functionality
- Revamp README and enhance Android hot reload functionality
- Enhance video component functionality and interrupt handling
- Enhance panic reporting and logging in hot reload system
- Introduce StretchAxis for layout management
- Enhance local development mode for WaterUI
- enhance Dockerfile and documentation for improved build and configuration
- _(cli)_ enhance Android backend integration with improved logging and automation
- _(android)_ Enhance project creation and packaging
- Add Markdown support for rich text rendering and enhance entry point documentation
- Implement Android backend components and runtime
- Add image handling capabilities with new Image struct and integrate into Photo component
- enhance deployment workflow and add rustdoc integration; update README and introduce roadmap
- update dependencies with versioning and improve documentation clarity
- add counter example to README and enhance tutorial book with tests
- Enhance form components with new derive macros and examples
- _(ffi)_ enhance FFI bindings with new types and conversions for media and form components
- _(cli)_ add WaterUI CLI for project management

### Fixed

- update documentation to reflect Android View terminology for consistency
- correct spelling errors and improve comments across the codebase
- Refactor reactive system for nami API updates
- _(docs)_ resolve doc test compilation errors
- Update code block syntax in documentation for clarity
- Make FFI around waterui-media compiled

### Other

- Bump waterui version to 0.2 in documentation across multiple components
- Bump versions for multiple components to 0.2.0 and introduce waterui-macros crate
- Refactor layout tests to use approximate equality for floating-point comparisons
- _(media-picker)_ enhance media selection handling and error management
- Add waterui-color, waterui-str, and waterui-url crates with comprehensive documentation
- streamline media picker and loading state management
- Refactor Native Component and Improve Error Handling
- Enhance documentation and improve code clarity across multiple modules
- Refactor and clean up code across multiple components
- Refactor layout components and improve documentation
- Update README and FFI components for consistency and clarity
- Clean up project structure and enhance CLI functionality
- Remove AGENT.md and enhance FFI bindings for events and gestures
- Update components to utilize StretchAxis for layout management
- Remove terminal backend mention from README.md
- Update documentation and add CMake checks for Apple builds
- Make Suspense/hot reload use thread-safe executor
- update FFI header regeneration instructions and enhance README content
- simplify volume binding and toggle handling in video and accordion components
- Support multi-platform packaging
- Improve code formatting and readability across multiple files
- Update component imports to use waterui_core and streamline module structure
- Remove example files for FormBuilder and #[form] macro
- replace all .unwrap() to .expect()
- Refactor layout documentation and examples for clarity and completeness
- Refactor and enhance documentation for WaterUI components
- Use f32 for any layout relate variable (which is more efficiency)
- Refactor and enhance components and utilities
- Refactor layout components and improve documentation
- Break change in FFI: new vtable-based array API
- update README with enhanced descriptions, quick start guide, and roadmap; improve layout section
- Update README.md
- update README to clarify framework features and demo; remove outdated sections
- Refactor documentation and examples across components for clarity and consistency
- Make compiler happy
- Update Cargo.toml members and improve documentation in various modules
- Refactor dependencies in Cargo.toml to use workspace references for waterui-str and nami.
- Add URL utility crate & cleanup the book structure
- Remove unused SecureField configuration and add Url struct with conversion implementations
- Completely rewrite README.md with modern WaterUI patterns
- Update README files for clarity and consistency across components
- Refactor WaterUI to integrate nami for reactive state management
- Add more lints and docs
- Add more lints and fix all warnings
- Remove unfinished FFI modules from main branch
- New reactive API
- Add Uniffi scaffolding and FFI support for form components
- Use uniffi for FFI binding
- Refine project and Migrate to Rust 2024
- Redesign modifier and add some convenient initializer for components
- Refactor our project
- Reorganize crates, merge main crate and core crate. Better async view support
