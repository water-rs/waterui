# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0](https://github.com/water-rs/waterui/compare/waterui-inspector-app-v0.6.0...waterui-inspector-app-v0.7.0) - 2026-12-23

### Added

- *(inspector)* attribute frame layout cost to views
- *(inspector)* highlight selected node in running app
- *(devtools)* include audit pane preview
- *(inspector)* filter logs by structured fields and propagate semantic ids
- *(devtools)* add preview entry points for inspector panes
- *(inspector)* add accessibility audit pane

## [0.6.0](https://github.com/water-rs/waterui/compare/waterui-inspector-app-v0.5.2...waterui-inspector-app-v0.6.0) - 2026-12-12

### Added

- *(layout)* add EdgeSet single edges, BitOr, and ViewExt::padding_on
- *(color)* [**breaking**] accept color signals and tokens across color modifiers
- *(list)* [**breaking**] make list rows plain views with list_row_deletable and list_row_insets
- *(app)* [**breaking**] declare and title windows on App::new without a state binding
- *(core)* [**breaking**] run ViewExt::task on appear and cancel on disappear
- *(core)* [**breaking**] branches dispatch statically through OneOfN
- *(layout)* [**breaking**] order EdgeInsets edges as [top, leading, bottom, trailing]
- *(api)* add accessors to public structs ahead of private fields
- [**breaking**] mark evolving public types #[non_exhaustive] and enforce it with clippy
- *(hydrolysis)* bring Hydrolysis in-tree with an affected-only CI gate

### Fixed

- drop unused shape imports shadowed by prelude
- declare widget capabilities in framework consumers
- *(inspector)* keep the redacting Debug for the client's connection target
- identify inspector sidebar rows by section and keep gpu-allocator on windows 0.62
- *(cli)* keep inspector clients on the developer host
- *(inspector)* drive the split selection through a sidebar List
- repin satellites to migrated heads; patch all registry waterkit crates to 123b0581

### Other

- *(release)* point split crates at crates.io and re-enable Layer 2 release
- *(core)* [**breaking**] update nami and rename StateList to BindingList
- restore binding(impl Into<T>), Binding::container, and typed constructors
- *(reactive)* [**breaking**] adopt nami Binding::new, typed binding(), and writable equal_to
- *(prelude)* [**breaking**] export StateList and SignalCollection in prelude
- *(theme)* [**breaking**] remove duplicate color token keys, theme_color alias, and Background enum
- *(testing)* [**breaking**] share Query and Selector filters and move expectations onto Query
- *(text)* [**breaking**] rename Text::sub_headline() to subheadline()
- rows keep their view type
- *(navigation)* [**breaking**] route-based navigation with typed pages and tab sets
- *(app)* [**breaking**] application entry points keep the root view's type
- *(layout)* [**breaking**] containers keep their children's types up to the backend
- [**breaking**] make the fields of non_exhaustive public structs private
- *(api)* consume owned values instead of cloning through accessors
- [**breaking**] migrate workspace to nami snapshot API

## [0.5.2](https://github.com/water-rs/waterui/compare/waterui-inspector-app-v0.5.1...waterui-inspector-app-v0.5.2) - 2026-09-22

### Other

- updated the following local packages: waterui

## [0.5.0](https://github.com/water-rs/waterui/compare/waterui-inspector-app-v0.1.2...waterui-inspector-app-v0.5.0) - 2026-09-20

### Added

- *(testing)* [**breaking**] split the test harness into a semantic pipeline and a styled rendered pipeline

### Fixed

- *(deps)* keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))

### Other

- drop dev-dependencies orphaned by the test moves; restore a trailing newline
- Revert "fix(deps): keep dev-deps on unreleased satellites out of published manifests ([#1124](https://github.com/water-rs/waterui/pull/1124))" ([#1129](https://github.com/water-rs/waterui/pull/1129))
- move the water CLI to water-rs/cli

## [0.1.2](https://github.com/water-rs/waterui/compare/waterui-inspector-app-v0.1.1...waterui-inspector-app-v0.1.2) - 2026-09-11

### Other

- *(backends)* consume hydrolysis-m3 0.2.0 from crates.io and drop the in-tree copy ([#550](https://github.com/water-rs/waterui/pull/550))

## [0.1.1](https://github.com/water-rs/waterui/compare/waterui-inspector-app-v0.1.0...waterui-inspector-app-v0.1.1) - 2026-09-11

### Other

- updated the following local packages: waterui-inspector-protocol, waterui, waterui-icons-lucide, waterui-controls
