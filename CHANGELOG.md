# Changelog

This project follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and uses [Semantic Versioning](https://semver.org/).

## [1.2.0] - 2027-01-01

### Changed
- Distinguish Hammerhead V3 HyperSpeed receivers, charging cases and Bluetooth headsets. Other Hammerhead generations and renamed devices no longer match.

## [1.1.2] - 2026-12-31

### Fixed
- `Cargo.lock` SDK patch entries for `--locked` CI and `.deb` release builds.

## [1.1.1] - 2026-12-31

### Fixed
- Release version metadata (`Cargo.toml`, `PKGBUILD`, `CHANGELOG.md`).

## [1.1.0] - 2026-12-31

### Added
- 15-language embedded localization catalogs (`en`, `ru`, `zh-CN`, `zh-TW`, `ja`, `ko`, `ar`, `es`, `fr`, `de`, `pt`, `it`, `tr`, `pl`, `uk`).

## [1.0.0] - 2026-12-31

### Added

- Hammerhead V3 HyperSpeed controls over USB HID and BLE, including equalizer and route recovery.
- Earbud and dongle firmware update paths with a separate charging-case action and scoped udev access.
