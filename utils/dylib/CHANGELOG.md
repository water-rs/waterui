# Changelog

All notable changes to `waterui-dylib` are documented in this file.

## [Unreleased]

## [0.6.0](https://github.com/water-rs/waterui/compare/waterui-dylib-v0.5.1...waterui-dylib-v0.6.0) - 2026-12-12

### Added

- *(facade)* expose view transitions, waterui::transition feature, animation demo, and skill docs
- *(facade)* add standalone math and map-gpu features
- *(haptics)* [**breaking**] gate haptic feedback behind haptics and add ViewExt::sensory_feedback
- add erased-dispatch debug build strategy
- *(backend-core)* NativeBackend and the facade's feature export
- *(facade)* prune unselected control and navigation APIs
- *(facade)* forward optional control capabilities
- *(hydrolysis)* [**breaking**] render offscreen through cherenkov-cpu
- *(widgets)* author WidgetKit widgets through #[waterui::widget]
- *(dialog)* semantic Dialog API, composed card, Scrim token
- *(graphics)* portable effect description behind a GPU-free `effects` feature
- *(waterui)* [**breaking**] keep media in the facade default and make video opt-in
- *(waterui)* [**breaking**] take media and video out of the facade default

### Fixed

- *(hydrolysis,text,features)* wire canvas feature for svg/gpu/cpu, fix nested layout memo thrashing, and cache syntect grammars
- *(dylib)* forward camera feature in waterui-dylib
- *(dylib)* align all feature list and guard feature-table symmetry
- *(graphics)* [**breaking**] render through Vulkan only on Linux and Android
- [**breaking**] put remote fetching behind a feature so a hello-world links no HTTP client ([#1161](https://github.com/water-rs/waterui/pull/1161))

### Other

- restore tokio feature symmetry across core, internal, and dylib
- inherit workspace rust-version across all members
- *(features)* [**breaking**] rename facade media feature to image and align video
- [**breaking**] take jiff date/time types with reactive text! formatting and relative time
- *(release)* register crates in release-plz, rename apple-availability, and tighten feature gates
- *(backend-core,apple,hydrolysis)* bound erased reachability and realize provided payloads
- gate optional form, link, avatar, and cpu-time deps
- *(graphics)* make native GLES support explicit
- keep the Windows all-features pass off dynamic linking
- [**breaking**] stop shipping the inspector in default feature sets

## [0.5.0](https://github.com/water-rs/waterui/compare/waterui-dylib-v0.4.1...waterui-dylib-v0.5.0) - 2026-09-20

### Other

- move the water CLI to water-rs/cli

## [0.4.0](https://github.com/water-rs/waterui/compare/waterui-dylib-v0.3.0...waterui-dylib-v0.4.0) - 2026-09-11

### Added

- *(waterui)* expose standalone components through the facade
- *(waterui)* forward the markdown-math feature through the facade

## [0.3.0] - 2026-08-25

- Updated the dynamic-link anchor to the WaterUI 0.3 internal package contract.
