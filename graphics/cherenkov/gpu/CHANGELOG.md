# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.1](https://github.com/water-rs/waterui/compare/cherenkov-gpu-v0.1.0...cherenkov-gpu-v0.1.1) - 2026-12-23

### Fixed

- *(android)* open shared Vulkan devices with import and tile features together

### Other

- *(deps)* share runtime dependencies across the CLI and renderers
- *(cherenkov-gpu)* specialize solid rectangle fills under sharp clips
- *(cherenkov-gpu)* specialize source-over spans under rectangular clips
- *(cherenkov-gpu)* shorten the Android device opening summary
- *(cherenkov-gpu)* report DXC output when a shader is invalid
- release v0.6.0
