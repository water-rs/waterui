# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0](https://github.com/water-rs/waterui/compare/text-v0.6.0...text-v0.7.0) - 2026-12-23

### Added

- *(waterui-text)* [**breaking**] accept integer line limits and explicit unlimited lines

### Other

- *(graphics)* upgrade parley and fontique to 0.14

## [0.5.0](https://github.com/water-rs/waterui/compare/text-v0.4.1...text-v0.5.0) - 2026-09-20

### Added

- *(testing)* [**breaking**] split the test harness into a semantic pipeline and a styled rendered pipeline
- *(text)* add a monospaced font design as a semantic slot

### Fixed

- *(deps)* keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))
- *(text)* [**breaking**] a size override drops the previous face's typography metrics
- *(text)* map markdown headings to the descending platform type scale
- *(macros)* reject empty, positional and raw-identifier text! placeholders

### Other

- drop dev-dependencies orphaned by the test moves; restore a trailing newline
- restore the semantic coverage the harness migration dropped
- Revert "fix(deps): keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))" ([#1129](https://github.com/water-rs/waterui/pull/1129))
- Merge pull request #770 from water-rs/fix/text-macro-placeholders
- reorder suiteki imports ahead of waterui_*
- [**breaking**] replace waterui-str with the extracted suiteki crate
- merge main (0.4.1 release commits) back into dev

## [0.4.1](https://github.com/water-rs/waterui/compare/text-v0.4.0...text-v0.4.1) - 2026-09-11

### Other

- *(backends)* consume hydrolysis-m3 0.2.0 from crates.io and drop the in-tree copy ([#550](https://github.com/water-rs/waterui/pull/550))

## [0.4.0](https://github.com/water-rs/waterui/compare/text-v0.3.0...text-v0.4.0) - 2026-09-11

### Added

- *(text)* define the default type scale once
- *(text)* share one font collection through the environment

### Fixed

- *(text)* draw Code from theme tokens and follow the colour scheme

### Other

- *(release)* make workspace-internal dev-dependencies path-only
- *(text)* move Code into waterui-text so components can claim fences without depending on the root crate

## [0.3.0](https://github.com/water-rs/waterui/compare/text-v0.2.2...text-v0.3.0) - 2026-08-25

### Added

- Added locale-aware CJK and RTL behavior, precise reactive text formatting, and reusable shaping caches.

## [0.2.2](https://github.com/water-rs/waterui/compare/text-v0.2.1...text-v0.2.2) - 2025-12-14

### Fixed

- update README and Cargo.toml files to specify README.md for all components

## [0.2.1](https://github.com/water-rs/waterui/compare/text-v0.2.0...text-v0.2.1) - 2025-12-14

### Fixed

- add placeholder crate to work around missing workspace member in old commit; update waterui version in README

### Other

- update licenses to include Apache 2.0 and MIT, and update README badge
- Release 0.2.0
