# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.1](https://github.com/water-rs/waterui/compare/mcp-v0.7.0...mcp-v0.7.1) - 2026-12-23

### Fixed

- *(mcp)* include overflowing popup windows in screenshots

### Other

- expose scroll_up, sideways scroll, scroll_by, and scroll_into_view

## [0.6.0](https://github.com/water-rs/waterui/compare/mcp-v0.5.1...mcp-v0.6.0) - 2026-12-12

### Added

- *(backend-core)* [**breaking**] offscreen session generalizing waterui-testing's RuntimeDriver
- *(controls)* [**breaking**] require an action before Button implements View
- *(api)* add accessors to public structs ahead of private fields
- [**breaking**] mark evolving public types #[non_exhaustive] and enforce it with clippy
- *(controls)* declare a text field's content type for autofill
- *(hydrolysis)* bring Hydrolysis in-tree with an affected-only CI gate
- *(mcp)* drop_files tool and OS file drops in waterui-testing ([#1361](https://github.com/water-rs/waterui/pull/1361))

### Fixed

- declare widget capabilities in framework consumers
- *(mcp)* route every node-anchored pointer kind through the clip chain
- *(testing)* resolve pointer taps through the node's clip chain
- *(testing)* make press_named_key a full key stroke

### Other

- *(release)* point split crates at crates.io and re-enable Layer 2 release
- *(release)* wave 1 — publish Layer 1 framework and engine crates for 0.6.0
- restore binding(impl Into<T>), Binding::container, and typed constructors
- *(reactive)* [**breaking**] adopt nami Binding::new, typed binding(), and writable equal_to
- *(testing)* [**breaking**] share Query and Selector filters and move expectations onto Query
- resolve the Cargo 1.100 manifest lints ([#4581](https://github.com/water-rs/waterui/pull/4581))
- *(api)* consume owned values instead of cloning through accessors
- *(cli)* upgrade the CLI's outdated dependencies
- *(hydrolysis)* move tests off waterui-testing and hydrolysis-m3
- *(mcp)* record waterui-controls as a feature-only dependency
- release v0.5.2

## [0.5.2](https://github.com/water-rs/waterui/compare/mcp-v0.5.1...mcp-v0.5.2) - 2026-09-22

### Other

- updated the following local packages: waterui, waterui-testing

## [0.5.0](https://github.com/water-rs/waterui/compare/mcp-v0.4.1...mcp-v0.5.0) - 2026-09-20

### Added

- *(testing)* [**breaking**] split the test harness into a semantic pipeline and a styled rendered pipeline
- *(mcp)* close the testing-surface parity gaps
- *(cli)* launcher icons for self-drawn desktop targets
- [**breaking**] close the issue #134-#148 audit sweep
- derive identifiable from id fields
- integrate assets, media, and runtime updates
- introduce GPU texture filtering utility and image example, refactor media components
- *(README)* update header layout and add badges for improved visibility and branding
- *(README)* add WaterUI logo and update header for improved branding
- Enhance window management and hot reload functionality
- Revamp README and enhance Android hot reload functionality
- Enhance local development mode for WaterUI
- enhance Dockerfile and documentation for improved build and configuration
- *(cli)* enhance Android backend integration with improved logging and automation

### Fixed

- *(deps)* keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))
- fix repository rule violations and refresh documentation
- update documentation links in README.md
- remove outdated contribution guidelines from README
- update README and Cargo.toml files to specify README.md for all components
- add placeholder crate to work around missing workspace member in old commit; update waterui version in README
- update documentation to reflect Android View terminology for consistency
- correct spelling errors and improve comments across the codebase

### Other

- Revert "fix(deps): keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))" ([#1129](https://github.com/water-rs/waterui/pull/1129))
- move the water CLI to water-rs/cli
- step through animations on the virtual frame clock
- water mcp serves the app headless to an agent on stdio ([#700](https://github.com/water-rs/waterui/pull/700))
- serve a mounted OffscreenApp to an agent over MCP ([#692](https://github.com/water-rs/waterui/pull/692))
- Update README.md
- rewrite the README around the official logo
- prefer arrays for fixed collections
- rewrite root README
- Make reactivity precise across renderers
- fix a typo (so you now know i'm a human)
- Add AI policy and autonomous-agent guidance
- Move roadmap and changelog into docs
- Fix cargo doc warnings
- Prepare dev for release automation
- Fix CI fontconfig deps and README doctests
- Clean reactive view composition anti-patterns
- Remove on_demand and add needs_redraw
- Enhance video, chart, and locale platform support
- Remove hot reload functionality in favor of preview system
- Move static assets to R2 CDN and add PID-based window capture
- Add preview system and refactor core APIs
- update licenses to include Apache 2.0 and MIT, and update README badge
- Release 0.2.0
- Bump waterui version to 0.2 in documentation across multiple components
- Add waterui-color, waterui-str, and waterui-url crates with comprehensive documentation
- Update README and FFI components for consistency and clarity
- Remove AGENT.md and enhance FFI bindings for events and gestures
- Remove terminal backend mention from README.md
- Update documentation and add CMake checks for Apple builds
- Make Suspense/hot reload use thread-safe executor
- update FFI header regeneration instructions and enhance README content
