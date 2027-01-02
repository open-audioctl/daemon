# Changelog

This changelog follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [1.2.2] - 2027-01-02

### Added
- Recommend FIFINE AM8 microphone controls and BM66PRO lighting from verified USB evidence, including standalone client discovery.

## [1.2.1] - 2027-01-01

### Fixed
- Skip disconnected Bluetooth devices when starting drivers.

## [1.2.0] - 2027-01-01
### Changed
- Use `open-audioctl suggest` to inspect support and driver diagnostics. `open-audioctl session` keeps one D-Bus sender for interactive clients. Existing commands and the 1.0 driver interface remain compatible.

## [1.1.2] - 2026-12-31

### Fixed
- `Cargo.lock` SDK patch entries for `--locked` CI/packaging builds and `clippy::items_after_test_module` in `daemon/src/lib.rs`.

## [1.1.1] - 2026-12-31

### Fixed
- Formatting (`rustfmt`) and release version metadata (`Cargo.toml`, `PKGBUILD`, `CHANGELOG.md`).

## [1.1.0] - 2026-12-31

### Added
- 15-language localization catalogs (`en`, `ru`, `zh-CN`, `zh-TW`, `ja`, `ko`, `ar`, `es`, `fr`, `de`, `pt`, `it`, `tr`, `pl`, `uk`) for `system.audio`.
- `LANGUAGE` environment variable precedence in session locale resolution for daemon and CLI.

## [1.0.0] - 2026-12-31

### Added

- Session D-Bus daemon with driver discovery, process supervision, and system audio integration.
- Command-line client for device snapshots, controls, actions, and offline driver queries.
- Arch packaging and transactional user-local installation.
