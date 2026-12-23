# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.0](https://github.com/water-rs/waterui/compare/waterui-ts-v0.6.0...waterui-ts-v0.7.0) - 2026-12-23

### Added

- *(ts)* cover typography, label icons, ranges, sections, secure entry, and dialogs in JSX catalog
- *(ts)* add JSX a11yRole and a11yState modifiers

### Other

- *(deps)* share object 0.41.1 across artifact readers

## [0.6.0](https://github.com/water-rs/waterui/compare/waterui-ts-v0.0.0...waterui-ts-v0.6.0) - 2026-12-12

### Added

- *(text,controls)* [**breaking**] accept arbitrary signals in IntoText, IntoLabel, and a11y_label
- *(form)* add PickerStyle::Wheel, ambient picker_style, and cross-platform Radio groups
- *(toggle)* add mixed state for checkboxes
- *(a11y)* add AccessibilityChildren::Combine across Apple, Hydrolysis, and TS
- *(layout)* [**breaking**] align stack and ScrollView constructors with builders
- *(style)* [**breaking**] inherit caster clip silhouette on Shadow and animate Shadow and Border metrics
- *(widget)* [**breaking**] replace Accordion with backend-realized Disclosure
- *(table)* [**breaking**] redesign Table as row-major with identity, selection, sorting and view cells
- *(badge)* [**breaking**] unify Badge and Tab::badge on BadgeValue
- *(shape)* [**breaking**] make RoundedRectangle take points and unify rounded corner shapes
- *(list)* [**breaking**] make list rows plain views with list_row_deletable and list_row_insets
- *(app)* [**breaking**] declare and title windows on App::new without a state binding
- *(color)* unify theme color tokens and Tint in waterui-color
- *(ts)* [**breaking**] treat runtime strings as verbatim and support localized interpolation
- *(testing)* [**breaking**] make UiBuilder environment configuration additive
- *(ts)* [**breaking**] project TsType and TsProps fields and unit variants as camelCase by default
- *(controls)* [**breaking**] require an action before Button implements View
- *(link,webview)* [**breaking**] accept IntoComputed<Url> for URL inputs
- *(ts)* [**breaking**] accept sRGB hex colours and generate typed Theme interface
- *(layout)* [**breaking**] order EdgeInsets edges as [top, leading, bottom, trailing]
- *(theme)* add tertiary, disabled and unemphasized-selection color tokens
- *(api)* add accessors to public structs ahead of private fields
- *(navigation)* [**breaking**] key Tabs by a reactive view collection
- [**breaking**] mark evolving public types #[non_exhaustive] and enforce it with clippy

### Fixed

- *(deps)* enable zenwave/rustls-ring for non-Apple targets
- *(hydrolysis)* [**breaking**] assemble host environment before app factory and add SystemColorScheme
- *(ts)* re-render <For> rows when a retained key's item changes
- *(ts)* localize a11yLabel and a11yValue through TextContent
- *(ts)* [**breaking**] require by on <For> typings whenever item type is not a Key
- *(components)* report contract violations instead of crashing a release app
- *(meta)* retain Apple tooling records in archives
- *(ts)* make the OTA state write durable on Windows
- *(ts)* give the OTA schema types public constructors
- *(ts)* renew a cell's watch after an inbound apply
- *(ts)* the order illustrations render under a style
- *(ts)* install the test session's runtime in the mounted view's environment
- *(ts)* carry the host catalog across the colour, signal and session splits
- *(ts)* read nami's snapshot and project the working colour

### Other

- inherit workspace rust-version across all members
- *(core)* [**breaking**] update nami and rename StateList to BindingList
- restore binding(impl Into<T>), Binding::container, and typed constructors
- *(core)* [**breaking**] move signal helpers and serial dispatch out of waterui-core
- *(ts)* extract disabled modifier helper to keep apply concise
- *(facade)* sink ts catalog and components into waterui-ts
- *(reactive)* [**breaking**] adopt nami Binding::new, typed binding(), and writable equal_to
- *(prelude)* [**breaking**] export StateList and SignalCollection in prelude
- *(interaction)* [**breaking**] remove gesture aliases and require NonZeroU32 for TapGesture::repeat
- *(webview)* [**breaking**] derive #[js_api] TypeScript types from TsType schema
- *(features)* [**breaking**] rename facade media feature to image and align video
- *(ts)* [**breaking**] remove <Suspense> from JSX catalog until createResource exists
- [**breaking**] take typed Locale in TranslationCatalog, unify parser, list locales
- *(ts)* [**breaking**] export only authoring API from waterui module and move plumbing to waterui/runtime
- *(deps)* upgrade zenwave to 0.12.0 to match waterkit
- *(navigation)* [**breaking**] route-based navigation with typed pages and tab sets
- observe allocation and chain order through the response rule
- [**breaking**] make the fields of non_exhaustive public structs private
- *(api)* finish moving call sites onto the struct accessors
- *(cli)* upgrade the CLI's outdated dependencies
- carry TS metadata as .wmeta directory records, not symbols
- remove the Apple preview support app
