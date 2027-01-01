#!/usr/bin/env bash
set -euo pipefail

# Isolated end-to-end integration test for open-audioctl packaged artifacts.
# Must be invoked under a private session bus:
#   dbus-run-session -- ./daemon/scripts/verify-integration.sh "$PKG_OUT_DIR"

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
DAEMON_ROOT=$(cd -- "$SCRIPT_DIR/.." && pwd)
ORG_ROOT=$(cd -- "$DAEMON_ROOT/.." && pwd)
CONTRACT_DBUS_DIR="$ORG_ROOT/contract/spec/dbus/v1"
FIXTURE_SRC="$DAEMON_ROOT/tests/fixtures"
MIGRATE_PY="$SCRIPT_DIR/migrate-appletsrc.py"
INTEGRATION_DIR="$SCRIPT_DIR/integration"

PKG_OUT="${1:-}"
if [[ -z "$PKG_OUT" || ! -d "$PKG_OUT" ]]; then
  echo "Usage: dbus-run-session -- $0 <PKG_OUT_DIR>" >&2
  exit 2
fi
PKG_OUT=$(cd -- "$PKG_OUT" && pwd)

# shellcheck source-path=SCRIPTDIR
# shellcheck source=integration/sandbox.sh
source "$INTEGRATION_DIR/sandbox.sh"

verify_dbus_xml_interface() {
  python3 "$INTEGRATION_DIR/introspection.py" "$1" "$2" "${3:-0}"
}

assert_objmgr_signal() {
  python3 "$INTEGRATION_DIR/signals.py" assert "$OBJMGR_LOG" "$1" "$2"
}

check_recommendations() {
  python3 "$INTEGRATION_DIR/recommendations.py" "$CLI_BIN" "$SANDBOX_FIXTURES" "$@"
}

prepare_sandbox

echo "==> [1/11] Introspecting Manager1 + Recommendations1 + ObjectManager XML with zero drivers installed"
verify_dbus_xml_interface "/io/github/open_audioctl" "$CONTRACT_DBUS_DIR/io.github.open_audioctl.Manager1.xml" 1
verify_dbus_xml_interface "/io/github/open_audioctl" "$CONTRACT_DBUS_DIR/io.github.open_audioctl.Recommendations1.xml"
check_recommendations missing

# Verify host /usr/share and /usr/local/share manifests were NOT scanned.
INSTALLED_ZERO=$(busctl --user get-property io.github.open_audioctl.Daemon /io/github/open_audioctl io.github.open_audioctl.Manager1 InstalledDrivers --json=short)
python3 - "$INSTALLED_ZERO" <<'PY'
import json, sys
drivers = json.loads(sys.argv[1])["data"]
assert drivers == [], f"expected zero drivers in isolated sandbox, got {drivers}"
PY

# Confirm zero vendor driver child processes exist.
CHILD_COUNT=$(pgrep -P "$DAEMON_PID" -f 'open-audioctl-driver-' | wc -l || true)
[[ "$CHILD_COUNT" -eq 0 ]]

# Verify Manager1.Proxy + SetProxy round-trip (reject invalid, persist 0600, redact credentials, clear).
PROXY_INIT=$("$CLI_BIN" proxy --json)
python3 - "$PROXY_INIT" <<'PY'
import json, sys
assert json.loads(sys.argv[1]) == {"proxy": ""}, sys.argv[1]
PY

if busctl --user call io.github.open_audioctl.Daemon /io/github/open_audioctl io.github.open_audioctl.Manager1 SetProxy s "ftp://alice:SuperSecret@127.0.0.1:21" >/dev/null 2>"$SANDBOX/bad-proxy.err"; then
  echo "error: expected invalid proxy scheme to be rejected" >&2
  exit 1
fi
if grep -q 'SuperSecret' "$SANDBOX/bad-proxy.err"; then
  echo "error: SetProxy error leaked raw proxy credentials" >&2
  exit 1
fi

PROXY_SET=$("$CLI_BIN" proxy "socks5h://alice:SuperSecret@127.0.0.1:1080" --json)
PROXY_PROP=$(busctl --user get-property io.github.open_audioctl.Daemon /io/github/open_audioctl io.github.open_audioctl.Manager1 Proxy --json=short)
python3 - "$PROXY_SET" "$PROXY_PROP" "$XDG_CONFIG_HOME/open-audioctl/daemon.toml" <<'PY'
import json, os, stat, sys
cli_out = json.loads(sys.argv[1])
prop_out = json.loads(sys.argv[2])["data"]
toml_path = sys.argv[3]
expected = "socks5h://[redacted]@127.0.0.1:1080"
assert cli_out == {"proxy": expected}, cli_out
assert prop_out == expected, prop_out
assert "SuperSecret" not in sys.argv[1] and "SuperSecret" not in sys.argv[2]
mode = stat.S_IMODE(os.stat(toml_path).st_mode)
assert mode == 0o600, f"expected daemon.toml mode 0600, got {oct(mode)}"
PY

PROXY_CLEARED=$("$CLI_BIN" proxy --clear --json)
python3 - "$PROXY_CLEARED" <<'PY'
import json, sys
assert json.loads(sys.argv[1]) == {"proxy": ""}, sys.argv[1]
PY

# Start background ObjectManager signal listener (InterfacesAdded / InterfacesRemoved).
OBJMGR_LOG="$SANDBOX/objmgr-events.jsonl"
OBJMGR_READY="$SANDBOX/objmgr-ready"
python3 "$INTEGRATION_DIR/signals.py" listen "$OBJMGR_LOG" "$OBJMGR_READY" &
OBJMGR_PID=$!
for _ in $(seq 1 50); do
  [[ -f "$OBJMGR_READY" ]] && break
  sleep 0.05
done
[[ -f "$OBJMGR_READY" ]]

echo "==> [2/11] Hot-installing Sony driver, verifying ObjectManager InterfacesAdded + Device1 XML + sony_dbus + firmware check/cancel"
install_driver_into_sandbox "open-audioctl-driver-sony" "sony"
"$CLI_BIN" refresh --json >/dev/null

# Verify daemon PID unchanged.
kill -0 "$DAEMON_PID"

LIST_JSON=$("$CLI_BIN" list --json)
SONY_ID=$(python3 - "$LIST_JSON" <<'PY'
import json, sys
devs = json.loads(sys.argv[1])
sony = [d for d in devs if d.get("driverId") == "sony"]
assert len(sony) == 1, f"expected 1 sony device, got {devs}"
print(sony[0]["id"])
PY
)
echo "    Sony device id: $SONY_ID"

DEV_PATHS=$(busctl --user get-property io.github.open_audioctl.Daemon /io/github/open_audioctl io.github.open_audioctl.Manager1 DevicePaths --json=short)
SONY_PATH=$(python3 - "$SONY_ID" "$DEV_PATHS" <<'PY'
import json, sys
dev_id = sys.argv[1]
paths = json.loads(sys.argv[2])["data"]
expected = "/io/github/open_audioctl/devices/d" + dev_id.encode("utf-8").hex()
assert expected in paths, f"{expected} not found in {paths}"
print(expected)
PY
)
assert_objmgr_signal "InterfacesAdded" "$SONY_PATH"
verify_dbus_xml_interface "$SONY_PATH" "$CONTRACT_DBUS_DIR/io.github.open_audioctl.Device1.xml" 0
check_recommendations sony

# Verify SetProxy restarts running Sony driver with OPEN_AUDIOCTL_PROXY in environ (never argv),
# and --clear restarts it with OPEN_AUDIOCTL_PROXY removed.
SONY_PID_BEFORE=$(pgrep -P "$DAEMON_PID" -f 'open-audioctl-driver-sony' | head -n 1)
[[ -n "$SONY_PID_BEFORE" ]]
"$CLI_BIN" proxy "socks5h://alice:SuperSecret@127.0.0.1:1080" --json >/dev/null
SONY_PID_PROXY=$(pgrep -P "$DAEMON_PID" -f 'open-audioctl-driver-sony' | head -n 1)
[[ -n "$SONY_PID_PROXY" && "$SONY_PID_PROXY" != "$SONY_PID_BEFORE" ]]
python3 - "$SONY_PID_PROXY" <<'PY'
import pathlib, sys
pid = sys.argv[1]
cmdline = pathlib.Path(f"/proc/{pid}/cmdline").read_bytes()
assert b"SuperSecret" not in cmdline and b"1080" not in cmdline, f"proxy leaked into argv: {cmdline!r}"
environ = pathlib.Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
assert b"OPEN_AUDIOCTL_PROXY=socks5h://alice:SuperSecret@127.0.0.1:1080" in environ, environ
PY
"$CLI_BIN" proxy --clear --json >/dev/null
SONY_PID_CLEARED=$(pgrep -P "$DAEMON_PID" -f 'open-audioctl-driver-sony' | head -n 1)
[[ -n "$SONY_PID_CLEARED" && "$SONY_PID_CLEARED" != "$SONY_PID_PROXY" ]]
python3 - "$SONY_PID_CLEARED" <<'PY'
import pathlib, sys
pid = sys.argv[1]
environ = pathlib.Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
assert not any(e.startswith(b"OPEN_AUDIOCTL_PROXY=") for e in environ), environ
PY

# sony_dbus behavioral verification: battery 75, ANC, unconfirmed rejected, confirmed ambient 15, CloseSession.
OV_EN=$(busctl --user call io.github.open_audioctl.Daemon "$SONY_PATH" io.github.open_audioctl.Device1 GetOverview s "en" --json=short)
OV_RU=$(busctl --user call io.github.open_audioctl.Daemon "$SONY_PATH" io.github.open_audioctl.Device1 GetOverview s "ru_RU.UTF-8" --json=short)
python3 - "$OV_EN" "$OV_RU" <<'PY'
import json, sys
en = json.loads(json.loads(sys.argv[1])["data"][0])
ru = json.loads(json.loads(sys.argv[2])["data"][0])
assert en["locale"] == "en", en["locale"]
assert ru["locale"] == "ru", ru["locale"]
bat = [m for m in en["metrics"] if m["kind"] == "battery"]
assert bat and bat[0]["percent"] == 75, bat
mode = [c for c in en["quickControls"] if c["id"] == "mode"]
assert mode and mode[0]["value"] == "anc", mode
PY

# Unconfirmed confirm-gated action must be rejected before I/O.
if busctl --user call io.github.open_audioctl.Daemon "$SONY_PATH" io.github.open_audioctl.Device1 InvokeAction ssbs "install_firmware" "{}" false "en" >/dev/null 2>"$SANDBOX/unconf.err"; then
  echo "error: expected unconfirmed install_firmware to fail with CONFIRMATION_REQUIRED" >&2
  exit 1
fi
grep -qi 'CONFIRMATION_REQUIRED\|confirmation' "$SANDBOX/unconf.err"

# Confirmed mode + ambient level write.
"$CLI_BIN" set "$SONY_ID" mode '"ambient"' --confirm --json >/dev/null
"$CLI_BIN" set "$SONY_ID" ambientLevel 15 --confirm --json >/dev/null
SHOW_AFTER=$("$CLI_BIN" show "$SONY_ID" --json)
python3 - "$SHOW_AFTER" <<'PY'
import json, sys
snap = json.loads(sys.argv[1])
mode = [c for c in snap["quickControls"] if c["id"] == "mode"][0]
assert mode["value"] == "ambient", mode
amb = [c for c in snap["quickControls"] if c["id"] == "ambientLevel"]
if amb:
    assert amb[0]["value"] == 15, amb
PY

# Firmware check + cancel flow in fixture mode (must not hang or break daemon).
FW_CHECK=$(busctl --user call io.github.open_audioctl.Daemon "$SONY_PATH" io.github.open_audioctl.Device1 InvokeAction ssbs "check_firmware" "{}" false "en" --json=short)
python3 - "$FW_CHECK" <<'PY'
import json, sys
sec = json.loads(json.loads(sys.argv[1])["data"][0])
assert sec["sectionId"] == "firmware", sec
text_vals = [
    c.get("value", "")
    for g in sec.get("groups", [])
    for c in g.get("controls", [])
    if c.get("kind") == "text"
]
assert any("2.0.0" in v for v in text_vals), f"expected latest 2.0.0 in firmware section: {text_vals}"
PY

# Cancel while idle must cleanly fail with PRECONDITION_FAILED.
if busctl --user call io.github.open_audioctl.Daemon "$SONY_PATH" io.github.open_audioctl.Device1 InvokeAction ssbs "cancel_firmware" "{}" false "en" >/dev/null 2>"$SANDBOX/cancel-idle.err"; then
  echo "error: expected idle cancel_firmware to fail with PRECONDITION_FAILED" >&2
  exit 1
fi
grep -qi 'PRECONDITION_FAILED\|cannot be cancelled\|no active' "$SANDBOX/cancel-idle.err"

# Launch confirmed install_firmware (non-blocking) and immediately exercise cancel_firmware;
# verify job settles to a terminal non-running state without hanging.
busctl --user call io.github.open_audioctl.Daemon "$SONY_PATH" io.github.open_audioctl.Device1 InvokeAction ssbs "install_firmware" "{}" true "en" >/dev/null
busctl --user call io.github.open_audioctl.Daemon "$SONY_PATH" io.github.open_audioctl.Device1 InvokeAction ssbs "cancel_firmware" "{}" false "en" >/dev/null 2>&1 || true
python3 - "$SONY_PATH" <<'PY'
import json, subprocess, sys, time
path = sys.argv[1]
deadline = time.monotonic() + 5.0
last_state = None
while time.monotonic() < deadline:
    raw = subprocess.check_output(
        ["busctl", "--user", "call", "io.github.open_audioctl.Daemon", path, "io.github.open_audioctl.Device1", "ReadSection", "ss", "firmware", "en", "--json=short"],
        text=True,
    )
    sec = json.loads(json.loads(raw)["data"][0])
    prog = [
        c for g in sec.get("groups", []) for c in g.get("controls", []) if c.get("kind") == "progress"
    ]
    assert prog, f"missing progress control in firmware section: {sec}"
    last_state = prog[0]["state"]
    if last_state != "running":
        break
    time.sleep(0.1)
assert last_state in ("cancelled", "failed", "completed"), f"firmware job did not reach terminal state: {last_state}"
PY
busctl --user call io.github.open_audioctl.Daemon "$SONY_PATH" io.github.open_audioctl.Device1 CloseSession

echo "==> [3/11] Testing two simultaneous long-lived D-Bus clients (en & ru locale isolation + session lifecycle)"
python3 "$INTEGRATION_DIR/clients.py" "$SONY_PATH" "$DAEMON_PID"

echo "==> [4/11] Installing Technics, Razer, and Soundcore; verifying Razer single-device dedup + system.audio"
install_driver_into_sandbox "open-audioctl-driver-technics" "technics"
install_driver_into_sandbox "open-audioctl-driver-razer" "razer"
install_driver_into_sandbox "open-audioctl-driver-soundcore" "soundcore"
"$CLI_BIN" refresh --json >/dev/null
check_recommendations all

LIST_ALL=$("$CLI_BIN" list --json)
read -r TECH_ID RAZER_ID <<<"$(python3 - "$LIST_ALL" <<'PY'
import json, sys
devs = json.loads(sys.argv[1])
driver_ids = {d["driverId"] for d in devs}
for expected in ("sony", "technics", "razer", "soundcore"):
    assert expected in driver_ids, f"missing driver {expected} in {devs}"
assert len(devs) == len({d["id"] for d in devs}), f"duplicate device IDs: {devs}"

# Technics bt:11:22:33:44:55:66
tech = [d for d in devs if d["driverId"] == "technics"]
assert len(tech) == 1 and tech[0]["address"].upper() == "11:22:33:44:55:66", tech

# Razer 1532:0a61 must appear as STRICTLY ONE logical device (NO system:usb_control:1532:0a61 duplicate!).
razer_all = [
    d for d in devs
    if d["driverId"] == "razer"
    or "1532:0a61" in d.get("id", "").lower()
    or "1532:0a61" in d.get("address", "").lower()
]
assert len(razer_all) == 1, f"expected strictly 1 logical Razer device (no system:usb_control duplicate), got {razer_all}"
assert razer_all[0]["driverId"] == "razer", razer_all

print(tech[0]["id"], razer_all[0]["id"])
PY
)"
echo "    Technics device id: $TECH_ID"
echo "    Razer device id:    $RAZER_ID"

# Introspect Device1 XML on every exported device object path (all 4 vendors + any system devices).
ALL_DEV_PATHS=$(busctl --user get-property io.github.open_audioctl.Daemon /io/github/open_audioctl io.github.open_audioctl.Manager1 DevicePaths --json=short)
while IFS= read -r dev_obj_path; do
  [[ -n "$dev_obj_path" ]] || continue
  verify_dbus_xml_interface "$dev_obj_path" "$CONTRACT_DBUS_DIR/io.github.open_audioctl.Device1.xml" 0
done < <(python3 - "$ALL_DEV_PATHS" <<'PY'
import json, sys
paths = json.loads(sys.argv[1])["data"]
assert len(paths) >= 4, f"expected >= 4 exported device paths, got {paths}"
for p in paths:
    print(p)
PY
)

# Exercise Technics overview + section read.
TECH_SHOW=$("$CLI_BIN" show "$TECH_ID" --json)
TECH_NOISE=$("$CLI_BIN" section "$TECH_ID" noise --json)
python3 - "$TECH_SHOW" "$TECH_NOISE" <<'PY'
import json, sys
ov = json.loads(sys.argv[1])
sec = json.loads(sys.argv[2])
assert ov["device"]["id"], ov
assert any(s["id"] == "noise" for s in ov["sections"]), ov["sections"]
assert sec["sectionId"] == "noise" and sec["groups"], sec
PY

# Exercise Razer overview + verify system.audio section and PipeWire node names attached.
RAZER_SHOW=$("$CLI_BIN" show "$RAZER_ID" --json)
RAZER_AUDIO=$("$CLI_BIN" section "$RAZER_ID" system.audio --json)
RAZER_NOISE=$("$CLI_BIN" section "$RAZER_ID" noise --json)
python3 - "$RAZER_SHOW" "$RAZER_AUDIO" "$RAZER_NOISE" <<'PY'
import json, sys
ov = json.loads(sys.argv[1])
audio = json.loads(sys.argv[2])
noise = json.loads(sys.argv[3])
assert any(s["id"] == "system.audio" for s in ov["sections"]), f"Razer missing system.audio section: {ov['sections']}"
assert "alsa_output.usb-Razer_Hammerhead_V3_HyperSpeed-00.analog-stereo" in (ov.get("outputNames") or []), ov.get("outputNames")
assert "alsa_input.usb-Razer_Hammerhead_V3_HyperSpeed-00.mono-fallback" in (ov.get("inputNames") or []), ov.get("inputNames")
assert audio["sectionId"] == "system.audio" and audio["groups"], audio
assert noise["sectionId"] == "noise" and noise["groups"], noise
PY

# Remove Sony and confirm ObjectManager InterfacesRemoved + Technics, Razer, Soundcore remain unaffected.
remove_driver_from_sandbox "sony"
"$CLI_BIN" refresh --json >/dev/null
assert_objmgr_signal "InterfacesRemoved" "$SONY_PATH"
check_recommendations removed
kill "$OBJMGR_PID" 2>/dev/null || true
wait "$OBJMGR_PID" 2>/dev/null || true
OBJMGR_PID=""
LIST_NO_SONY=$("$CLI_BIN" list --json)
python3 - "$LIST_NO_SONY" <<'PY'
import json, sys
devs = json.loads(sys.argv[1])
ids = {d["driverId"] for d in devs}
assert "sony" not in ids, f"sony should be removed: {devs}"
for keep in ("technics", "razer", "soundcore"):
    assert keep in ids, f"{keep} should remain healthy: {devs}"
PY

echo "==> [5/11] Testing competing drivers claiming same endpoint (writable=false, notice, PRECONDITION_FAILED)"
install_driver_into_sandbox "open-audioctl-driver-sony" "sony"
install -Dm755 "$INTEGRATION_DIR/rival.py" "$DRV_BIN_DIR/open-audioctl-driver-rival"
cat > "$DRV_MANIFEST_DIR/rival.toml" <<EOF
schema_version = 1
driver_id = "rival"
contract_version = "1.0"
exec = "$DRV_BIN_DIR/open-audioctl-driver-rival"

[[match]]
transport = "bluetooth"
name_prefixes = ["WH-1000XM6"]
EOF

"$CLI_BIN" refresh --json >/dev/null
python3 "$INTEGRATION_DIR/conflict.py" "$SONY_PATH"
check_recommendations conflict

rm -f "$DRV_MANIFEST_DIR/rival.toml" "$DRV_BIN_DIR/open-audioctl-driver-rival"
"$CLI_BIN" refresh --json >/dev/null
SONY_WRITABLE_RESTORED=$(busctl --user get-property io.github.open_audioctl.Daemon "$SONY_PATH" io.github.open_audioctl.Device1 Writable --json=short)
python3 - "$SONY_WRITABLE_RESTORED" <<'PY'
import json, sys
assert json.loads(sys.argv[1])["data"] is True
PY

echo "==> [6/11] Testing invalid manifest rejection and broken driver fault isolation"
check_recommendations transitions "$SONY_PATH" "$DRV_BIN_DIR" "$DRV_MANIFEST_DIR" "$SANDBOX/vendor-manifests"
cat > "$DRV_MANIFEST_DIR/bad-system.toml" <<'EOF'
schema_version = 1
driver_id = "system"
contract_version = "1.0"
exec = "/bin/true"

[[match]]
transport = "bluetooth"
name_prefixes = ["Anything"]
EOF
cat > "$DRV_BIN_DIR/open-audioctl-driver-broken" <<'EOF'
#!/usr/bin/env bash
exit 42
EOF
chmod 0755 "$DRV_BIN_DIR/open-audioctl-driver-broken"
cat > "$DRV_MANIFEST_DIR/broken.toml" <<EOF
schema_version = 1
driver_id = "broken"
contract_version = "1.0"
exec = "$DRV_BIN_DIR/open-audioctl-driver-broken"

[[match]]
transport = "bluetooth"
name_prefixes = ["WH-1000XM6"]
EOF

"$CLI_BIN" refresh --json >/dev/null
kill -0 "$DAEMON_PID"
LIST4=$("$CLI_BIN" list --json)
python3 - "$LIST4" <<'PY'
import json, sys
devs = json.loads(sys.argv[1])
assert any(d["driverId"] == "soundcore" for d in devs), devs
assert any(d["driverId"] == "technics" for d in devs), devs
assert not any(d["driverId"] == "broken" for d in devs), devs
PY
rm -f "$DRV_MANIFEST_DIR/bad-system.toml" "$DRV_MANIFEST_DIR/broken.toml" "$DRV_BIN_DIR/open-audioctl-driver-broken"
# Let the 350ms manifest watcher observe the cleanup before testing SIGKILL degradation.
sleep 0.45
"$CLI_BIN" refresh --json >/dev/null

# Live child crash isolation & recovery: SIGKILL Technics child, confirm degraded fallback
# (overview + cached ReadMetrics + PRECONDITION_FAILED on write) without affecting Sony, then
# recover cleanly via Manager1.Refresh.
TECH_PATH=$(python3 - "$TECH_ID" <<'PY'
import sys
print("/io/github/open_audioctl/devices/d" + sys.argv[1].encode("utf-8").hex())
PY
)
TECH_CHILD_PID=$(pgrep -P "$DAEMON_PID" -f 'open-audioctl-driver-technics' | head -n 1)
[[ -n "$TECH_CHILD_PID" ]]
kill -9 "$TECH_CHILD_PID"

python3 "$INTEGRATION_DIR/crash.py" "$TECH_PATH" "$SONY_PATH"
check_recommendations crashed

"$CLI_BIN" refresh --json >/dev/null
kill -0 "$DAEMON_PID"
check_recommendations all
TECH_RECOVERED=$("$CLI_BIN" show "$TECH_ID" --json)
python3 - "$TECH_RECOVERED" <<'PY'
import json, sys
ov = json.loads(sys.argv[1])
assert ov["connected"] is True and ov["writable"] is True, ov
assert not any(n.get("id") == "system.driver_degraded" for n in ov.get("notices", [])), ov
PY

echo "==> [7/11] Activating packaged open-audioctl-driver-example with example.toml (step-1 flows + conformance + GetAsset)"
install_driver_into_sandbox \
  "open-audioctl-driver-example" \
  "example" \
  "$UNPACK/open-audioctl-driver-example/usr/share/open-audioctl/example/example.toml"
"$CLI_BIN" refresh --json >/dev/null

LIST_EX=$("$CLI_BIN" list --json)
EX_ID=$(python3 - "$LIST_EX" <<'PY'
import json, sys
devs = json.loads(sys.argv[1])
ex = [d for d in devs if d.get("driverId") == "example"]
# Only interface 3 candidate must match; interface 2 candidate must produce zero matches.
assert len(ex) == 1, f"expected strictly 1 example mic (if3 only, not if2), got {ex}"
print(ex[0]["id"])
PY
)
EX_PATH=$(python3 - "$EX_ID" <<'PY'
import sys
print("/io/github/open_audioctl/devices/d" + sys.argv[1].encode("utf-8").hex())
PY
)

python3 "$INTEGRATION_DIR/example.py" "$EX_PATH"
verify_dbus_xml_interface "$EX_PATH" "$CONTRACT_DBUS_DIR/io.github.open_audioctl.Device1.xml" 0
busctl --user call io.github.open_audioctl.Daemon "$EX_PATH" io.github.open_audioctl.Device1 CloseSession

# Verify packaged open-audioctl-driver-example directly via open-audioctl-conformance stdio runner.
CONFORMANCE_BIN=""
for cand in \
  "$ORG_ROOT/contract/target/release/open-audioctl-conformance" \
  "$ORG_ROOT/contract/target/debug/open-audioctl-conformance"; do
  if [[ -x "$cand" ]]; then
    CONFORMANCE_BIN="$cand"
    break
  fi
done
if [[ -z "$CONFORMANCE_BIN" ]] && command -v open-audioctl-conformance >/dev/null 2>&1; then
  CONFORMANCE_BIN=$(command -v open-audioctl-conformance)
fi
if [[ -z "$CONFORMANCE_BIN" && -f "$ORG_ROOT/contract/Cargo.toml" ]] && command -v cargo >/dev/null 2>&1; then
  cargo build --locked --manifest-path "$ORG_ROOT/contract/Cargo.toml" --bin open-audioctl-conformance >/dev/null
  CONFORMANCE_BIN="$ORG_ROOT/contract/target/debug/open-audioctl-conformance"
fi
if [[ -z "$CONFORMANCE_BIN" || ! -x "$CONFORMANCE_BIN" ]]; then
  echo "error: open-audioctl-conformance binary not found" >&2
  exit 1
fi
"$CONFORMANCE_BIN" \
  --manifest "$DRV_MANIFEST_DIR/example.toml" \
  --candidates "$SANDBOX_FIXTURES/candidates.json"

remove_driver_from_sandbox "example"
"$CLI_BIN" refresh --json >/dev/null

echo "==> [8/11] Testing parallel reads, idle polling, and 100-read p50/p95 latency"
python3 "$INTEGRATION_DIR/latency.py" "$SONY_PATH" "$DAEMON_PID"

echo "==> [9/11] Verifying offline models (all 4 vendors) and Sony mode-dry-run through CLI"
"$CLI_BIN" models --json | python3 -c '
import json, sys
data = json.load(sys.stdin)
required = {"driverId", "vendor", "slug", "displayName", "kind", "transports", "supportsModeDryRun"}
for m in data:
    assert required.issubset(m.keys()), f"non-canonical DriverModelSummary: {m}"
by_driver = {(m["driverId"], m["slug"]) for m in data}
for expected in (
    ("sony", "wh-1000xm6"),
    ("technics", "eah-az100"),
    ("razer", "hammerhead-v3-hyperspeed"),
    ("soundcore", "vr-p10"),
):
    assert expected in by_driver, f"missing {expected} in {sorted(by_driver)}"
'
for spec in \
  "anc|68 17 01 01 00 00 00" \
  "ambient 20|68 17 01 01 01 00 14" \
  "off|68 17 01 00 00 00 00" \
  "wh-1000xm6 ambient 20|68 17 01 01 01 00 14"; do
  args="${spec%%|*}"
  expected="${spec#*|}"
  # shellcheck disable=SC2086
  out=$("$CLI_BIN" mode-dry-run sony $args --json)
  python3 - "$out" "$expected" <<'PY'
import json, sys
d = json.loads(sys.argv[1])
assert d["payload_hex"] == sys.argv[2], d
assert d["safe_to_write"] is False, d
PY
done

echo "==> [10/11] Testing atomic Plasma appletsrc migration, idempotency, conflict refusal, and rollback"
MOCK_RC="$SANDBOX/plasma-appletsrc"
cat > "$MOCK_RC" <<'EOF'
[Containments][269][Applets][274][Applets][275]
immutability=1
plugin=io.github.bt_headsetd.plasmoid

[Containments][269][Applets][274][Applets][275][Configuration][General]
autoSwitchToActiveOutput=true
batteryPollIntervalSec=12
checkFirmwareOnConnect=true
confirmDisruptiveChanges=true
middleClickAction=1
popupWidth=392
showFirmwareBanner=true
showHeadsetArtwork=true
showHeadsetInTooltip=true
showInlineNoiseSettings=true
showMicrophone=true
showOutputDevices=true
volumeFeedback=true
wheelChangesMicWithShift=true

[Containments][269][Applets][274][Configuration][General]
extraItems=org.kde.plasma.vault,org.kde.plasma.battery,io.github.bt_headsetd.plasmoid,org.kde.plasma.printmanager
knownItems=org.kde.plasma.vault,org.kde.plasma.volume,io.github.bt_headsetd.plasmoid
EOF
cp "$MOCK_RC" "$SANDBOX/plasma-appletsrc.orig"

# Migrate forward
python3 "$MIGRATE_PY" "$MOCK_RC" >/dev/null
grep -q '^plugin=io.github.open_audioctl.plasma$' "$MOCK_RC"
grep -q 'extraItems=org.kde.plasma.vault,org.kde.plasma.battery,io.github.open_audioctl.plasma,org.kde.plasma.printmanager' "$MOCK_RC"
# Idempotent second run produces zero duplicates
python3 "$MIGRATE_PY" "$MOCK_RC" >/dev/null
test "$(grep -c 'io.github.open_audioctl.plasma' "$MOCK_RC")" -eq 3
# Simulate unrelated edit by user after migration, then rollback surgically
printf '\n[Containments][999]\nplugin=org.kde.plasma.notes\n' >> "$MOCK_RC"
python3 "$MIGRATE_PY" "$MOCK_RC" --old-id io.github.open_audioctl.plasma --new-id io.github.bt_headsetd.plasmoid >/dev/null
grep -q '^plugin=io.github.bt_headsetd.plasmoid$' "$MOCK_RC"
grep -q '^plugin=org.kde.plasma.notes$' "$MOCK_RC"
grep -q '^popupWidth=392$' "$MOCK_RC"

# Conflict test: two distinct instances must fail with exit 2 without corrupting file
printf '\n[Containments][269][Applets][274][Applets][276]\nplugin=io.github.open_audioctl.plasma\n' >> "$MOCK_RC"
if python3 "$MIGRATE_PY" "$MOCK_RC" >/dev/null 2>&1; then
  echo "error: expected conflict refusal when both old and new instances exist" >&2
  exit 1
fi

echo "==> [11/11] Integration verification PASSED"
