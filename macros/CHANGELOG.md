# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0](https://github.com/water-rs/waterui/compare/macros-v0.6.0...macros-v0.7.0) - 2026-12-23

### Fixed

- *(skill)* align examples with WaterUI lints and preserve field diagnostics

### Other

- *(deps)* share syn 3 across macro consumers and update serialization dependencies

## [0.5.0](https://github.com/water-rs/waterui/compare/macros-v0.3.1...macros-v0.5.0) - 2026-09-20

### Added

- *(testing)* [**breaking**] split the test harness into a semantic pipeline and a styled rendered pipeline
- [**breaking**] #[state] marks owned types as extractors over .state()

### Fixed

- *(deps)* keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))
- *(preview)* gate waterui_preview_* exports on debug_assertions
- *(cli)* install the app's translation catalog at every generated boundary
- *(macros)* reject empty, positional and raw-identifier text! placeholders

### Other

- Revert "fix(deps): keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))" ([#1129](https://github.com/water-rs/waterui/pull/1129))
- stop the nightly matrix from repeating feature-independent work
- move the water CLI to water-rs/cli
- Merge pull request #770 from water-rs/fix/text-macro-placeholders
- merge main (0.4.1 release commits) back into dev
- *(deps)* move the requirements the extraction left behind ([#557](https://github.com/water-rs/waterui/pull/557))

## [0.3.1](https://github.com/water-rs/waterui/compare/macros-v0.3.0...macros-v0.3.1) - 2026-09-11

### Other

- *(backends)* consume hydrolysis-m3 0.2.0 from crates.io and drop the in-tree copy ([#550](https://github.com/water-rs/waterui/pull/550))

## [0.3.0](https://github.com/water-rs/waterui/compare/macros-v0.2.1...macros-v0.3.0) - 2026-08-25

### Changed

- Updated generated views and asset macros for the 0.3 package graph and signal-aware public APIs.

## [0.2.1](https://github.com/water-rs/waterui/compare/macros-v0.2.0...macros-v0.2.1) - 2025-12-14

### Fixed

- update README and Cargo.toml files to specify README.md for all components
- update waterui version to 0.2 in templates and documentation

## [0.2.0](https://github.com/water-rs/waterui/releases/tag/macros-v0.2.0) - 2025-12-13

### Added

- Enhance window management and hot reload functionality
- Revamp README and enhance Android hot reload functionality
- Enhance local development mode for WaterUI
- enhance Dockerfile and documentation for improved build and configuration
- _(cli)_ enhance Android backend integration with improved logging and automation
- _(android)_ Enhance project creation and packaging
- Add Markdown support for rich text rendering and enhance entry point documentation
- Implement Android backend components and runtime
- enhance deployment workflow and add rustdoc integration; update README and introduce roadmap
- update dependencies with versioning and improve documentation clarity
- add counter example to README and enhance tutorial book with tests
- _(cli)_ add WaterUI CLI for project management

### Fixed

- update documentation to reflect Android View terminology for consistency
- correct spelling errors and improve comments across the codebase
- _(docs)_ resolve doc test compilation errors

### Other

- Bump waterui-macros version to 0.2.0
- Bump waterui version to 0.2 in documentation across multiple components
- Bump versions for multiple components to 0.2.0 and introduce waterui-macros crate
- Add waterui-color, waterui-str, and waterui-url crates with comprehensive documentation
- Update README and FFI components for consistency and clarity
- Remove AGENT.md and enhance FFI bindings for events and gestures
- Remove terminal backend mention from README.md
- Update documentation and add CMake checks for Apple builds
- Make Suspense/hot reload use thread-safe executor
- update FFI header regeneration instructions and enhance README content
- Support multi-platform packaging
- Remove example files for FormBuilder and #[form] macro
- Refactor layout documentation and examples for clarity and completeness
- Refactor and enhance documentation for WaterUI components
- Refactor and enhance components and utilities
- Refactor layout components and improve documentation
- Break change in FFI: new vtable-based array API
- update README with enhanced descriptions, quick start guide, and roadmap; improve layout section
- Update README.md
- update README to clarify framework features and demo; remove outdated sections
- Refactor documentation and examples across components for clarity and consistency
- Refactor dependencies in Cargo.toml to use workspace references for waterui-str and nami.
- Completely rewrite README.md with modern WaterUI patterns
- Update README files for clarity and consistency across components
- Add more lints and fix all warnings
- Refine project and Migrate to Rust 2024
- Redesign modifier and add some convenient initializer for components
- Refactor our project
- Reorganize crates, merge main crate and core crate. Better async view support
