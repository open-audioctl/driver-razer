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
curl -fLO https://github.com/open-audioctl/daemon/releases/download/v1.1.2/open-audioctl_1.1.2-1_amd64.deb
curl -fLO https://github.com/open-audioctl/driver-razer/releases/download/v1.1.2/open-audioctl-driver-razer_1.1.2-1_amd64.deb
sudo apt install ./open-audioctl_1.1.2-1_amd64.deb ./open-audioctl-driver-razer_1.1.2-1_amd64.deb
```

### Building from source

From this repository, with sibling `contract/` and `driver-common/` repositories, configure the local SDK and build on Linux. Install the development packages for D-Bus, libudev, and OpenSSL, plus `pkg-config`.

```bash
../contract/scripts/export-sdk.sh --dev-config .
cargo build --locked --workspace
```

With the driver installed and the device connected, use the session daemon through `open-audioctl`.

```bash
open-audioctl refresh --json
open-audioctl list --json
open-audioctl show DEVICE_ID --json
```

Replace `DEVICE_ID` with the ID from `list`.

The package installs a udev rule that grants the active local session access to the matching hidraw nodes via `uaccess`. Reconnect the dongle or case after installation and check the node ACL with `getfacl` if access is denied. Run the daemon and driver as your session user. The driver checks the case report descriptor before writing.

## Supported Models

| Model | Connections | Features |
|---|---|---|
| Razer Hammerhead V3 HyperSpeed (`hammerhead-v3-hyperspeed`) | USB dongle (`1532:0a61`), Bluetooth, USB charging case (`1532:0a63`) | ANC and ambient sound, 10-band EQ and presets, Do Not Disturb, wear detection, touch gestures, voice prompts, power saving, wireless mode switching and recovery, and firmware updates |

## Firmware Update Targets

- **USB Auto** checks both firmware images before writing, then updates the earbuds followed by the USB dongle. The charging case has its own update.
- **Bluetooth Auto** updates the earbuds only.
- **Charging case** requires explicit selection and confirmation. The driver checks the case report descriptor before writing.

Firmware versions use three components (`major.minor.patch`).

## CLI Usage

```bash
# Run DriverRpc v1 over stdio with real Linux transports (default)
open-audioctl-driver-razer

# Run live mode with an explicit proxy override for cloud firmware requests
open-audioctl-driver-razer --proxy socks5h://127.0.0.1:1080

# Run offline DriverRpc v1 over stdio using deterministic fixture state (no BlueZ/USB/network)
open-audioctl-driver-razer --fixture-dir /path/to/fixtures

# Print supported models offline
open-audioctl-driver-razer models --json

# Print CLI usage
open-audioctl-driver-razer --help
```

## Proxy Configuration

Configure the proxy for firmware downloads and checks in the Plasma widget. For direct runs, `--proxy URL` overrides `OPEN_AUDIOCTL_PROXY` and the standard `HTTPS_PROXY`, `https_proxy`, `ALL_PROXY`, and `all_proxy` variables. HTTP, HTTPS, SOCKS5, and SOCKS5h are supported.

## Local Verification Commands

```bash
cargo fmt --all -- --check
cargo test --locked --workspace --all-features
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo tree -p open-audioctl-razer -e normal
bash -n packaging/PKGBUILD
makepkg --printsrcinfo -p packaging/PKGBUILD
```

## Optional Local Artwork

Save a PNG up to 2 MiB at `~/.local/share/open-audioctl/assets/razer/hammerhead-v3-hyperspeed.png`. If you set `XDG_DATA_HOME`, use that directory in place of `~/.local/share`. The widget uses the standard headphones icon by default.

## License

This project is licensed under MITNC-1.1 (`LicenseRef-MITNC-1.1`). See [LICENSE](LICENSE).
