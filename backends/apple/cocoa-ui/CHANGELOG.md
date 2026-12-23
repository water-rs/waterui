# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.1](https://github.com/water-rs/waterui/compare/cocoa-ui-v0.1.0...cocoa-ui-v0.1.1) - 2026-12-23

### Added

- *(hydrolysis)* support UIPointerEffect hover cursor on iPadOS
- *(list)* add row swipe actions on Apple and Hydrolysis
- *(controls,apple,hydrolysis)* add TextFieldStyle::Plain borderless style

### Fixed

- *(apple)* restore the release fixture and empty list parity
- *(apple)* keep controls accessible inside selected containers
- *(apple)* hide the native arrow on transparent menu triggers
- *(apple,webview)* run iOS WKWebView native trials in native_app with a scene window

### Other

- *(cocoa-ui)* use mach2 0.8.1 for the macOS process clock
