# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0](https://github.com/water-rs/waterui/compare/waterui-icons-lucide-v0.6.0...waterui-icons-lucide-v0.7.0) - 2026-12-23

### Fixed

- *(icons)* preserve relative moveto origins in Lucide paths

## [0.6.0](https://github.com/water-rs/waterui/compare/waterui-icons-lucide-v0.5.1...waterui-icons-lucide-v0.6.0) - 2026-12-12

### Added

- *(icons)* mirror directional icons under RTL layout

### Fixed

- *(icons)* treat SVG viewBox size as ideal rather than maximum
- *(icons-lucide)* document icons that exist

### Other

- inherit workspace rust-version across all members
- suppress decorative glyph/SVG internals and expose labeled Image nodes
- *(icon)* [**breaking**] unify icon packs on Icon, .foreground, and IconSize
- *(icons)* make svg and webfont dependencies optional
- resolve the Cargo 1.100 manifest lints ([#4581](https://github.com/water-rs/waterui/pull/4581))

## [0.5.0](https://github.com/water-rs/waterui/compare/waterui-icons-lucide-v0.1.2...waterui-icons-lucide-v0.5.0) - 2026-09-20

### Other

- release v0.5.0

## [0.1.2](https://github.com/water-rs/waterui/compare/waterui-icons-lucide-v0.1.1...waterui-icons-lucide-v0.1.2) - 2026-09-11

### Other

- updated the following local packages: waterui-icon

## [0.1.1](https://github.com/water-rs/waterui/compare/waterui-icons-lucide-v0.1.0...waterui-icons-lucide-v0.1.1) - 2026-09-11

### Fixed

- *(icons)* vendor the material and lucide data so builds are offline and deterministic
