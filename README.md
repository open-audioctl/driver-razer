<p align="center">
  <img src="docs/assets/logo.svg" alt="open-audioctl/driver-razer" width="640">
</p>

[![CI](https://github.com/open-audioctl/driver-razer/actions/workflows/ci.yml/badge.svg)](https://github.com/open-audioctl/driver-razer/actions/workflows/ci.yml)
[![License: MITNC-1.1](https://img.shields.io/badge/License-MITNC--1.1-blue.svg)](LICENSE)
[![Contract](https://img.shields.io/badge/Contract-v1.0-0ea5e9.svg)](https://github.com/open-audioctl/contract)
[![MSRV](https://img.shields.io/badge/MSRV-1.100.1-orange.svg)](rust-toolchain.toml)

`open-audioctl` driver for Razer audio devices, with a portable protocol library in `protocol/`.

> [!WARNING]
> **Firmware Update Disclaimer**: Firmware flashing (earbuds, USB dongle, and charging case) is experimental and provided **strictly at your own risk**. The authors and contributors are **not responsible for bricked, corrupted, or otherwise damaged hardware**. Whenever possible, we strongly recommend updating firmware using the official **Razer Audio** app or **Razer Firmware Updater**.

## Quick Start

### Arch Linux (AUR)

```bash
yay -S open-audioctl-driver-razer
```

This pulls in `open-audioctl` automatically, installs the driver binary, `/usr/share/open-audioctl/drivers/razer.toml`, and the `uaccess` udev rule under `/usr/lib/udev/rules.d/70-open-audioctl-driver-razer.rules`.

### Ubuntu / Debian (`.deb`)

Download the `.deb` package for Ubuntu 24.04+ / Debian 13+ from [GitHub Releases](https://github.com/open-audioctl/driver-razer/releases/latest) (requires `open-audioctl`):

```bash
curl -fLO https://github.com/open-audioctl/daemon/releases/download/v1.2.0/open-audioctl_1.2.0-1_amd64.deb
curl -fLO https://github.com/open-audioctl/driver-razer/releases/download/v1.2.0/open-audioctl-driver-razer_1.2.0-1_amd64.deb
sudo apt install ./open-audioctl_1.2.0-1_amd64.deb ./open-audioctl-driver-razer_1.2.0-1_amd64.deb
```

Reconnect the USB dongle or charging case after installing so the `uaccess` udev rule applies to the hidraw device.

## Supported Models

| Model | Connections | Features |
|---|---|---|
| Razer Hammerhead V3 HyperSpeed (`hammerhead-v3-hyperspeed`) | USB dongle (`1532:0a61`), Bluetooth, USB charging case (`1532:0a63`) | ANC and ambient sound, 10-band EQ and presets, Do Not Disturb, wear detection, touch gestures, voice prompts, power saving, wireless mode switching and recovery, and firmware updates |

## Firmware Update Targets

- **USB Auto** checks both firmware images before writing, then updates the earbuds followed by the USB dongle. The charging case has its own update.
- **Bluetooth Auto** updates the earbuds only.
- **Charging case** requires explicit selection and confirmation. The driver checks the case report descriptor before writing.

Firmware versions use three components (`major.minor.patch`).

## Documentation

- [Development, CLI & Advanced Configuration](docs/development.md) — building from source, udev ACL troubleshooting, CLI/fixture usage, proxy configuration, custom local artwork, and verification commands.

## License

This project is licensed under MITNC-1.1 (`LicenseRef-MITNC-1.1`). See [LICENSE](LICENSE).
