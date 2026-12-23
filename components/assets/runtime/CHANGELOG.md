# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.1](https://github.com/water-rs/waterui/compare/assets-v0.6.0...assets-v0.6.1) - 2026-12-23

### Other

- updated the following local packages: waterui-resources, waterui-core, waterui-url, waterui-assets-core, waterui-video, waterui-media

## [0.6.0](https://github.com/water-rs/waterui/compare/assets-v0.5.1...assets-v0.6.0) - 2026-12-12

### Added

- *(canvas)* [**breaking**] add ImageSource::decode and remove facade image_decode
- *(assets)* [**breaking**] accept asset handles directly in photo, video, and include_web!
- scope native resource resolution to application environments
- *(waterui)* [**breaking**] keep media in the facade default and make video opt-in
- *(waterui)* [**breaking**] take media and video out of the facade default

### Fixed

- *(nightly)* fix cherenkov-bench teardown, Apple native/parity, chromium app state, and Windows test fixtures
- *(core)* [**breaking**] give handler extraction a failure path
- *(hydrolysis)* load an application's own fonts on Android

### Other

- inherit workspace rust-version across all members
- restore binding(impl Into<T>), Binding::container, and typed constructors
- *(reactive)* [**breaking**] adopt nami Binding::new, typed binding(), and writable equal_to
- *(core)* [**breaking**] move capture, resources, and bootstrap out of waterui-core
- *(core)* [**breaking**] read the stretch axis from realized nodes
- rustfmt the gated media and ffi code

## [0.5.0](https://github.com/water-rs/waterui/compare/assets-v0.1.2...assets-v0.5.0) - 2026-09-20

### Fixed

- declare stretch_axis on composite views before body resolution ([#952](https://github.com/water-rs/waterui/pull/952))

### Other

- *(assets)* apply rustfmt ordering to waterui-assets re-exports
- *(assets)* extract waterui-assets-core lightweight crate

## [0.1.2](https://github.com/water-rs/waterui/compare/assets-v0.1.1...assets-v0.1.2) - 2026-09-11

### Other

- Merge remote-tracking branch 'gh/main' into agent/merge-release-0.4

## [0.1.1](https://github.com/water-rs/waterui/compare/assets-v0.1.0...assets-v0.1.1) - 2026-09-11

### Other

- updated the following local packages: waterui-core, waterui-media, waterui-video
