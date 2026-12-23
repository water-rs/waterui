# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.1](https://github.com/water-rs/waterui/compare/waterui-markdown-v0.6.0...waterui-markdown-v0.6.1) - 2026-12-23

### Other

- updated the following local packages: waterui-animation, waterui-text, waterui-accessibility, waterui-interaction, waterui-layout, waterui-controls, waterui-core, waterui-color, waterui-media

## [0.6.0](https://github.com/water-rs/waterui/compare/waterui-markdown-v0.0.0...waterui-markdown-v0.6.0) - 2026-12-12

### Added

- *(markdown)* render task list items as disabled checkbox toggles
- *(markdown)* publish heading roles with levels and image alt accessibility
- *(color)* unify theme color tokens and Tint in waterui-color
- *(text)* [**breaking**] accept any language token via CodeLanguage in Code::new and code()

### Fixed

- *(hydrolysis,text,features)* wire canvas feature for svg/gpu/cpu, fix nested layout memo thrashing, and cache syntect grammars
- *(markdown)* descend through tree-sitter section wrappers in FlowMarkdown
- *(markdown)* drive blockquote bar, divider, and inline code from theme tokens

### Other

- inherit workspace rust-version across all members
- *(core)* [**breaking**] update nami and rename StateList to BindingList
- *(reactive)* [**breaking**] unify IntoComputed into IntoSignal and bound IntoSignalF32 by 'static
- restore binding(impl Into<T>), Binding::container, and typed constructors
- *(core)* [**breaking**] extract animation_system and Angle into waterui-animation
- *(core)* [**breaking**] move signal helpers and serial dispatch out of waterui-core
- *(backends)* [**breaking**] remove waterui reverse dependencies from waterui-backend-core and hydrolysis-style
- *(prelude)* [**breaking**] export StateList and SignalCollection in prelude
- *(text)* [**breaking**] unify boolean trait modifiers and add Text::strikethrough
- *(window)* [**breaking**] make snackbar and full-screen overlay hosts opt-in
- *(components)* remove default-path AnyView::new
- *(markdown)* format push_slots after #4807 merge
- *(markdown)* extract RichText and FlowMarkdown into waterui-markdown
