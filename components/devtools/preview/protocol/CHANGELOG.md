# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0](https://github.com/water-rs/waterui/compare/preview-protocol-v0.6.0...preview-protocol-v0.7.0) - 2026-12-23

### Added

- *(preview)* support locale and safe-area overrides per render

## [0.6.0](https://github.com/water-rs/waterui/compare/preview-protocol-v0.5.1...preview-protocol-v0.6.0) - 2026-12-12

### Added

- *(apple)* run the macOS preview on the offscreen session
- *(preview)* add Display P3 color tagging, --hdr capture protocol, and 10-bit PQ HEVC video
- *(preview)* add hardware-encoded MP4 video recording for scenarios and preview tests
- *(preview)* support --theme glass, --color-scheme, and uniform scale
- *(api)* add accessors to public structs ahead of private fields
- [**breaking**] mark evolving public types #[non_exhaustive] and enforce it with clippy
- *(core)* [**breaking**] captures wait for content views owe through a ContentLedger
- [**breaking**] port in-tree consumers to the Cherenkov engine API

### Fixed

- *(cli)* read the remaining process environment through Host
- *(cli)* harden the Android preview pipeline

### Other

- *(preview-protocol)* order the input-event module
- *(preview)* import Size and ScenarioSample in preview scenario code
- [**breaking**] make the fields of non_exhaustive public structs private
- *(api)* consume owned values instead of cloning through accessors
- *(api)* finish moving call sites onto the struct accessors
- remove the Apple preview support app
- *(cli)* drop dead Host dir arms and an unused registry helper
- fix the review findings on the windowless preview entry
- windowless in-process preview entry for AppKit

## [0.5.0](https://github.com/water-rs/waterui/compare/preview-protocol-v0.1.2...preview-protocol-v0.5.0) - 2026-09-20

### Other

- release v0.5.0

## [0.1.1](https://github.com/water-rs/waterui/compare/preview-protocol-v0.1.0...preview-protocol-v0.1.1) - 2026-09-11

### Other

- update Cargo.toml dependencies
