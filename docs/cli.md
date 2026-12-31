# CLI & Daemon Reference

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

## Migration from `bt-headsetctl-rs`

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
