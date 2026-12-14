# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.1](https://github.com/water-rs/waterui/compare/catalog-v0.6.0...catalog-v0.6.1) - 2026-12-14

### Other

- updated the following local packages: waterui

## [0.6.0](https://github.com/water-rs/waterui/compare/catalog-v0.0.0...catalog-v0.6.0) - 2026-12-12

### Added

- *(graphics)* [**breaking**] upgrade wgpu and naga to 31.0.1
- *(catalog)* cover every rendering entry and build the gallery on the cases
- *(catalog)* graphics, date, avatar, table and web view cases
- *(catalog)* dialog, snackbar host and colour picker cases
- *(catalog)* standard #[preview] cases for the enabled rendering components

### Fixed

- *(catalog)* synthesize AV1 sample video on Linux for software decoding
- *(catalog)* gate module features and keep examples/gallery scoped

### Other

- *(hydrolysis-style)* [**breaking**] extend DialogLook for glass surfaces, viewport margins, and equal-width actions
- cli, testing: add water preview --all gallery and catalog coverage
