# Changelog

All notable changes to `waterui-icon` are documented in this file.

## [Unreleased]

## [0.6.1](https://github.com/water-rs/waterui/compare/icon-v0.6.0...icon-v0.6.1) - 2026-12-23

### Other

- updated the following local packages: waterui-signal, waterui-text, waterui-accessibility, waterui-layout, waterui-core, waterui-shape

## [0.6.0](https://github.com/water-rs/waterui/compare/icon-v0.5.1...icon-v0.6.0) - 2026-12-12

### Added

- *(icons)* mirror directional icons under RTL layout
- *(color)* [**breaking**] accept color signals and tokens across color modifiers
- *(api)* add accessors to public structs ahead of private fields
- [**breaking**] mark evolving public types #[non_exhaustive] and enforce it with clippy

### Fixed

- *(hydrolysis,text,features)* wire canvas feature for svg/gpu/cpu, fix nested layout memo thrashing, and cache syntect grammars
- *(icons)* treat SVG viewBox size as ideal rather than maximum

### Other

- inherit workspace rust-version across all members
- support erased-dispatch in backend-core and icon tests
- *(reactive)* [**breaking**] unify IntoComputed into IntoSignal and bound IntoSignalF32 by 'static
- *(core)* [**breaking**] move signal helpers and serial dispatch out of waterui-core
- suppress decorative glyph/SVG internals and expose labeled Image nodes
- *(components)* [**breaking**] eliminate avoidable AnyView erasure in Icon, Label, and AnchoredOverlay
- *(icon)* [**breaking**] unify icon packs on Icon, .foreground, and IconSize
- *(text)* [**breaking**] rename font and avatar size modifiers to font_size and side
- provide type-safe SfSymbol and remove SystemIcon
- [**breaking**] make the fields of non_exhaustive public structs private

## [0.5.0](https://github.com/water-rs/waterui/compare/icon-v0.3.2...icon-v0.5.0) - 2026-09-20

### Other

- move the water CLI to water-rs/cli
- reorder suiteki imports ahead of waterui_*
- [**breaking**] replace waterui-str with the extracted suiteki crate

## [0.3.2](https://github.com/water-rs/waterui/compare/icon-v0.3.1...icon-v0.3.2) - 2026-09-11

### Other

- update Cargo.toml dependencies

## [0.3.1](https://github.com/water-rs/waterui/compare/icon-v0.3.0...icon-v0.3.1) - 2026-09-11

### Other

- updated the following local packages: waterui-core, waterui-graphics, waterui-svg, waterui-text

## [0.3.0](https://github.com/water-rs/waterui/compare/icon-v0.2.0...icon-v0.3.0) - 2026-08-25

- Defined platform-native and packaged icon-set behavior explicitly across supported backends.
