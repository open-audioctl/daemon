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
open-audioctl session
open-audioctl show <ID> [--json]
open-audioctl section <ID> <SECTION> [--json]
open-audioctl set <ID> <CONTROL> <VALUE_JSON> [--confirm] [--json]
open-audioctl invoke <ID> <ACTION> [--option <VALUE>] [--file <PATH>] [--confirm] [--json]
open-audioctl refresh [--json]
open-audioctl proxy [<URL> | --clear] [--json]
open-audioctl models [--json]
open-audioctl suggest [--json]
open-audioctl mode-dry-run <DRIVER> [MODEL] <MODE> [LEVEL] [--json]
```

Exit codes: `0` success, `1` operational/D-Bus/RPC/ambiguity refusal, `2` CLI syntax/argument error.

## Persistent panel sessions

Start `open-audioctl session` once when a panel opens. Send one UTF-8 JSON object per line on stdin, up to 4 MiB per request. Keep reading stdout while the panel is open. Each line contains a reply or an unsolicited event. Requests run in order on one session-bus connection.

Use a positive integer `id` for each request. Replies contain the same `id` and either `result` or an `error` string. Errors with no usable request ID use `id: 0`. A failed request leaves the session available for the next line. A broken transport can end the process. Diagnostic output goes to stderr.

Every request has `id` and `method`. The optional `locale` string overrides the CLI locale for that request. Use the exact `id` from a `list` entry as `deviceId`. Display names, addresses and object paths are not selectors in this mode.

| Method | Additional fields | Result |
|---|---|---|
| `list` | None | Same array as `list --json` |
| `overview` | `deviceId` | `DeviceSnapshot` |
| `section` | `deviceId`, `sectionId` | `SectionSnapshot` |
| `set` | `deviceId`, `controlId`, `value`, `confirmed: true` | `DeviceSnapshot` |
| `invoke` | `deviceId`, `actionId`, `confirmed: true`, optional `args` object | `DeviceSnapshot` |
| `asset` | `assetId` | Object with `mimeType` and base64 `data` |
| `refresh` | None | `true` after discovery and D-Bus synchronization |
| `close` | `deviceId` | `true` after releasing this client's interest in the device |

Send `value` as a JSON boolean, integer, option string or complete revision-checked curve edit. `args` accepts the advertised `option` and `localFile` fields. Confirm each write or action explicitly. When a write returns a section, the CLI reads the overview on the same connection. Read the affected section again on invalidation. If the connection fails during a write, check the device state before deciding whether to repeat it.

```jsonl
{"id":1,"method":"list"}
{"id":2,"method":"overview","deviceId":"system:bt:10:20:30:40:50:60","locale":"en"}
{"id":3,"method":"section","deviceId":"system:bt:10:20:30:40:50:60","sectionId":"system.audio"}
{"id":4,"method":"close","deviceId":"system:bt:10:20:30:40:50:60"}
```

Events have no request ID and can arrive before a reply. Coalesce repeated invalidations and reload the visible data.

| Event | Client action |
|---|---|
| `{"event":"owner"}` | Discard previous daemon state and request `list` again. The daemon may be absent until the next owner change. |
| `{"event":"devices"}` | Read the current device list. |
| `{"event":"overview","deviceId":"…"}` | Refresh that device's overview. |
| `{"event":"section","deviceId":"…","sectionId":"…"}` | Reload the section if visible. |

`close` leaves the process running. Close stdin when dismissing the panel and drain stdout until EOF. The CLI releases remaining device sessions. The daemon also handles an abrupt client disconnect. Active firmware jobs continue under daemon supervision until completion or an explicit cancellation action.

## Driver Recommendations

`open-audioctl suggest` reports driver support for connected devices recognized by the daemon. It explains missing drivers, active operations, conflicts, and driver errors. `open-audioctl models` lists models advertised by installed drivers.

`suggest --json` prints the daemon's `Recommendations1.GetRecommendations` snapshot, including `schemaVersion`, `revision`, `ready`, and `recommendations`. A successful call can return `ready: false` while discovery is still in progress. Try again shortly. A ready snapshot with an empty list means no recommendations were found for the current devices.

The query uses normal session D-Bus activation if the service is registered. An unavailable daemon or a daemon without the recommendations interface produces a diagnostic on stderr and exit code `1`. Driver installation is a separate action.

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
