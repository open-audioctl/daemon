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
# Optional: KDE Plasma 6 tray widget + drivers for your hardware
yay -S open-audioctl-plasma open-audioctl-driver-sony open-audioctl-driver-technics open-audioctl-driver-razer open-audioctl-driver-soundcore

systemctl --user enable --now open-audioctld.service
open-audioctl list --json
open-audioctl show DEVICE_ID --json
```

The package installs `open-audioctld`, the `open-audioctl` CLI, the systemd user unit, and the session D-Bus activation file. Drivers are hot-discovered from `/usr/share/open-audioctl/drivers/*.toml` without restarting the daemon.

### Ubuntu / Debian (`.deb`)

Download the `.deb` package for Ubuntu 24.04+ (and derivatives / Debian 13+) from [GitHub Releases](https://github.com/open-audioctl/daemon/releases/latest):

```bash
curl -fLO https://github.com/open-audioctl/daemon/releases/download/v1.1.2/open-audioctl_1.1.2-1_amd64.deb
sudo apt install ./open-audioctl_1.1.2-1_amd64.deb
systemctl --user enable --now open-audioctld.service
```

### Local development install

For a transactional user-local installation from locally built packages, run these commands from the repository root. Set `PACKAGE_OUTPUT_DIR` to the directory containing the built packages.

```sh
./scripts/install-local.sh stage "$PACKAGE_OUTPUT_DIR"
./scripts/install-local.sh switch
open-audioctl list --json
```

After verifying the daemon and Plasma widget, run `./scripts/install-local.sh accept`. To restore the previous installation, run `./scripts/install-local.sh rollback`. The switch also schedules an automatic rollback after ten minutes.

## Architecture

The daemon discovers Bluetooth and USB devices, starts each matching driver in its own process, and combines driver controls with PipeWire audio state. The CLI and Plasma widget communicate with it over session D-Bus. The CLI can also run `models` and `mode-dry-run` through installed drivers while the daemon is offline.

## Daemon Options

```bash
open-audioctld [--once] [--fixture-dir <DIR>] [--proxy <URL>]
```

- `--once`: runs one discovery/probe pass, prints JSON to stdout, shuts down any spawned drivers, and exits.
- `--fixture-dir <DIR>`: runs in isolated fixture mode reading `DIR/candidates.json` (and optional `DIR/pw-dump.json`, `DIR/sinks.txt`, `DIR/tws-batteries.json`) without touching host BlueZ, sysfs, PipeWire, or network.
- `--proxy <URL>`: overrides the outbound HTTP/HTTPS/SOCKS5/SOCKS5H proxy URL forwarded to child drivers via `OPEN_AUDIOCTL_PROXY` (pass `""` to disable).

Startup proxy precedence: `--proxy <URL>` > `OPEN_AUDIOCTL_PROXY` environment variable > `$XDG_CONFIG_HOME/open-audioctl/daemon.toml` (falling back to `~/.config/open-audioctl/daemon.toml`, `[network] proxy = "..."` or top-level `proxy = "..."`, persisted with `0600` permissions). Credentials are redacted in the D-Bus proxy property, CLI output, and logs.

## CLI Usage

```bash
open-audioctl list [--json]
open-audioctl show <ID> [--json]
open-audioctl section <ID> <SECTION> [--json]
open-audioctl set <ID> <CONTROL> <VALUE_JSON> [--confirm] [--json]
open-audioctl invoke <ID> <ACTION> [--option <VALUE>] [--file <PATH>] [--confirm] [--json]
open-audioctl refresh [--json]
open-audioctl proxy [<URL> | --clear] [--json]
open-audioctl models [--json]
open-audioctl mode-dry-run <DRIVER> [MODEL] <MODE> [LEVEL] [--json]
```

Exit codes: `0` success, `1` operational/D-Bus/RPC/ambiguity refusal, `2` CLI syntax/argument error.

<details>
<summary>Migration from bt-headsetctl-rs</summary>

Use `show` and `section` to discover the IDs and options advertised for the device. In the table, `<action_id>` is the action ID from that snapshot. For cancellation, use the progress control's `cancelActionId` when present. Pass `--option force` or `--file` only when the driver advertises that argument.

| Legacy `bt-headsetctl-rs` command | New `open-audioctl` command |
|---|---|
| `bt-headsetctl-rs list --json` | `open-audioctl list --json` |
| `bt-headsetctl-rs show <query> --json` | `open-audioctl show <ID> --json` |
| `bt-headsetctl-rs dongles --json` | `open-audioctl list --json` |
| `bt-headsetctl-rs dongle-probe <vendor> --json` | `open-audioctl section <ID> diagnostics --json` |
| `bt-headsetctl-rs soundcore-att-probe [--enable-notify] [--listen-ms <ms>] --json` | `open-audioctl invoke <ID> att_probe [--option notify] --confirm --json` (or `open-audioctl section <ID> diagnostics --json`) |
| `bt-headsetctl-rs daemon-list --json` | `open-audioctl list --json` |
| `bt-headsetctl-rs razer-status --json` | `open-audioctl show <ID> --json` |
| `bt-headsetctl-rs razer-recover --json` | `open-audioctl invoke <ID> <action_id> --confirm --json` (e.g. `recover_24g`) |
| `bt-headsetctl-rs fw-check <query> --json` | `open-audioctl invoke <ID> <action_id> --confirm --json` (e.g. `fw_check` or `check_firmware`) |
| `bt-headsetctl-rs fw-check <query> --force --json` | `open-audioctl invoke <ID> <action_id> --option force --confirm --json` (e.g. `fw_check` or `check_firmware`) |
| `bt-headsetctl-rs fw-status <query> --json` | `open-audioctl section <ID> firmware --json` |
| `bt-headsetctl-rs fw-cancel <query> --json` | `open-audioctl invoke <ID> <action_id> --confirm --json` (e.g. `fw_cancel` or `cancel_firmware`) |
| `bt-headsetctl-rs fw-update <query> [--target <t>] [--file <path>] --confirm-live-write <TOKEN> --json` | `open-audioctl invoke <ID> <action_id> [--option <target>] [--file <path>] --confirm --json` (e.g. `fw_install` or `install_firmware`) |
| `bt-headsetctl-rs models --json` | `open-audioctl models --json` |
| `bt-headsetctl-rs mode-status --json` / `sony-live-status --json` | `open-audioctl show <ID> --json` |
| `bt-headsetctl-rs mode-set <vendor> <model> <mode> --confirm-live-write <TOKEN> --json` | `open-audioctl set <ID> noise.mode '"<mode>"' --confirm --json` |
| `bt-headsetctl-rs mode-set sony wh-1000xm6 ambient <level> --confirm-live-write <TOKEN> --json` | `open-audioctl set <ID> noise.mode '"ambient"' --confirm --json` and `open-audioctl set <ID> noise.ambient_level <level> --confirm --json` |
| `bt-headsetctl-rs sony-live-set <mode> [level] --confirm-live-write <TOKEN> --json` | `open-audioctl set <ID> noise.mode '"<mode>"' --confirm --json` |
| `bt-headsetctl-rs sony-full-status --json` | `open-audioctl show <ID> --json` and `open-audioctl section <ID> <section> --json` |
| `bt-headsetctl-rs sony-config-set voice <on\|off> --confirm-live-write <TOKEN> --json` | `open-audioctl set <ID> noise.focus_on_voice <true\|false> --confirm --json` |
| `bt-headsetctl-rs sony-config-set sensitivity mode <val> --confirm-live-write <TOKEN> --json` | `open-audioctl set <ID> noise.sensitivity '"<val>"' --confirm --json` |
| `bt-headsetctl-rs sony-config-set mode mode <mode> [level] --confirm-live-write <TOKEN> --json` | `open-audioctl set <ID> noise.mode '"<mode>"' --confirm --json` |
| `bt-headsetctl-rs mode-dry-run <vendor> [model] <mode> [level] --json` | `open-audioctl mode-dry-run <vendor> [model] <mode> [level] --json` |
| `bt-headsetctl-rs sony-ncasm <mode> [level] --json` | `open-audioctl mode-dry-run sony <mode> [level] --json` |
| `bt-headsetd --fake --once` | `open-audioctld --fixture-dir <DIR> --once` |

</details>

## License

Licensed under [MITNC-1.1](LICENSE) (`LicenseRef-MITNC-1.1`).
