# Development, CLI & Advanced Configuration

## Building from Source

From this repository, with sibling `contract/` and `driver-common/` repositories, configure the local SDK and build on Linux. Install the development packages for D-Bus, libudev, and OpenSSL, plus `pkg-config`.

```bash
../contract/scripts/export-sdk.sh --dev-config .
cargo build --locked --workspace
```

With the driver installed and the device connected, use the session daemon through `open-audioctl`:

```bash
open-audioctl refresh --json
open-audioctl list --json
open-audioctl show DEVICE_ID --json
```

Replace `DEVICE_ID` with the ID from `list`.

## udev Permissions

The package installs a udev rule (`/usr/lib/udev/rules.d/70-open-audioctl-driver-razer.rules`) that grants the active local session access to the matching hidraw nodes via `uaccess`. Reconnect the dongle or case after installation and check the node ACL with `getfacl` if access is denied. Run the daemon and driver as your session user. The driver checks the case report descriptor before writing.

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

## Optional Local Artwork

Save a PNG up to 2 MiB at `~/.local/share/open-audioctl/assets/razer/hammerhead-v3-hyperspeed.png`. If you set `XDG_DATA_HOME`, use that directory in place of `~/.local/share`. The widget uses the standard headphones icon by default.

## Local Verification Commands

```bash
cargo fmt --all -- --check
cargo test --locked --workspace --all-features
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo tree -p open-audioctl-razer -e normal
bash -n packaging/PKGBUILD
makepkg --printsrcinfo -p packaging/PKGBUILD
```
