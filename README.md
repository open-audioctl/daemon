<p align="center">
  <img src="docs/assets/logo.svg" alt="open-audioctl/daemon" width="640">
</p>

[![CI](https://github.com/open-audioctl/daemon/actions/workflows/ci.yml/badge.svg)](https://github.com/open-audioctl/daemon/actions/workflows/ci.yml)
[![License: MITNC-1.1](https://img.shields.io/badge/License-MITNC--1.1-blue.svg)](LICENSE)
[![Contract](https://img.shields.io/badge/Contract-v1.0-0ea5e9.svg)](https://github.com/open-audioctl/contract)
[![MSRV](https://img.shields.io/badge/MSRV-1.100.1-orange.svg)](rust-toolchain.toml)

`open-audioctld` discovers audio devices on Linux and brings system audio and vendor controls together for the Plasma widget and the `open-audioctl` CLI.

## Quick Start

### Arch Linux (AUR)

```bash
yay -S open-audioctl
open-audioctl suggest
# Example for a supported Sony headset
yay -S --needed -- open-audioctl-driver-sony
open-audioctl list --json
open-audioctl show DEVICE_ID --json
```

### Ubuntu / Debian (`.deb`)

Download the amd64 base package for Debian 13, Ubuntu 24.04 or Ubuntu 26.04 from [GitHub Releases](https://github.com/open-audioctl/daemon/releases/latest).

```bash
curl -fLO https://github.com/open-audioctl/daemon/releases/download/v1.2.1/open-audioctl_1.2.1-1_amd64.deb
sudo apt install ./open-audioctl_1.2.1-1_amd64.deb
open-audioctl suggest --json
```

The [Plasma widget](https://github.com/open-audioctl/ui-plasma) and [Omarchy plugin](https://github.com/open-audioctl/ui-omarchy) offer specific drivers when you open the mixer. The CLI reports the same discovery state. `open-audioctl models` lists models from installed drivers. The daemon never installs packages.

## Architecture

The daemon discovers Bluetooth and USB devices, starts each matching driver in its own process, and combines driver controls with PipeWire audio state. The CLI and Plasma widget communicate with it over session D-Bus. The CLI can also run `models` and `mode-dry-run` through installed drivers while the daemon is offline.

## Documentation

- [CLI & Daemon Reference](docs/cli.md) — `open-audioctld` flags, proxy precedence, `open-audioctl` subcommands, and `bt-headsetctl-rs` migration table.
- [Local Development Install](docs/development.md) — transactional user-local installation (`stage`, `switch`, `accept`, `rollback`).

## License

Licensed under [MITNC-1.1](LICENSE) (`LicenseRef-MITNC-1.1`).
