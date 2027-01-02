#!/usr/bin/env bash
# Shared sandbox bootstrap for isolated integration and GUI checks.
# Caller must set SCRIPT_DIR, PKG_OUT, FIXTURE_SRC, ORG_ROOT before calling prepare_sandbox.

SANDBOX=""
DAEMON_PID=""
OBJMGR_PID=""
UNPACK=""
DRV_BIN_DIR=""
DRV_MANIFEST_DIR=""
DAEMON_BIN=""
CLI_BIN=""
SANDBOX_FIXTURES=""

cleanup() {
  if [[ -n "$OBJMGR_PID" ]] && kill -0 "$OBJMGR_PID" 2>/dev/null; then
    kill "$OBJMGR_PID" 2>/dev/null || true
    wait "$OBJMGR_PID" 2>/dev/null || true
  fi
  if [[ -n "$DAEMON_PID" ]] && kill -0 "$DAEMON_PID" 2>/dev/null; then
    kill "$DAEMON_PID" 2>/dev/null || true
    wait "$DAEMON_PID" 2>/dev/null || true
  fi
  if [[ -n "$SANDBOX" ]]; then
    rm -rf "$SANDBOX"
  fi
}

install_driver_into_sandbox() {
  local pkg="$1"
  local vendor="$2"
  local src_bin="$UNPACK/$pkg/usr/lib/open-audioctl/drivers/open-audioctl-driver-$vendor"
  local src_mf="${3:-$UNPACK/$pkg/usr/share/open-audioctl/drivers/$vendor.toml}"
  install -Dm755 "$src_bin" "$DRV_BIN_DIR/open-audioctl-driver-$vendor"
  python3 "$SCRIPT_DIR/rewrite-manifest.py" "$src_mf" "$DRV_MANIFEST_DIR/$vendor.toml" "$DRV_BIN_DIR"
  chmod 0644 "$DRV_MANIFEST_DIR/$vendor.toml"
}

remove_driver_from_sandbox() {
  local vendor="$1"
  rm -f "$DRV_MANIFEST_DIR/$vendor.toml" "$DRV_BIN_DIR/open-audioctl-driver-$vendor"
}

prepare_sandbox() {
  : "${SCRIPT_DIR:?SCRIPT_DIR must be set before calling prepare_sandbox}"
  : "${PKG_OUT:?PKG_OUT must be set before calling prepare_sandbox}"
  : "${FIXTURE_SRC:?FIXTURE_SRC must be set before calling prepare_sandbox}"
  : "${ORG_ROOT:?ORG_ROOT must be set before calling prepare_sandbox}"

  SANDBOX=$(mktemp -d)
  trap cleanup EXIT

  export HOME="$SANDBOX/home"
  export XDG_DATA_HOME="$SANDBOX/xdg-data"
  export XDG_STATE_HOME="$SANDBOX/xdg-state"
  export XDG_CONFIG_HOME="$SANDBOX/xdg-config"
  export XDG_CACHE_HOME="$SANDBOX/xdg-cache"
  export XDG_RUNTIME_DIR="$SANDBOX/xdg-runtime"
  mkdir -p "$HOME" "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR"
  chmod 0700 "$XDG_DATA_HOME" "$XDG_STATE_HOME" "$XDG_CONFIG_HOME" "$XDG_CACHE_HOME" "$XDG_RUNTIME_DIR"

  # Unpack built packages into isolated staging roots.
  UNPACK="$SANDBOX/unpacked"
  mkdir -p "$UNPACK"
  local pkg archive
  for pkg in \
    open-audioctl \
    open-audioctl-driver-sony \
    open-audioctl-driver-technics \
    open-audioctl-driver-razer \
    open-audioctl-driver-soundcore \
    open-audioctl-driver-fifine \
    open-audioctl-driver-example; do
    archive=$(find "$PKG_OUT/$pkg" -maxdepth 1 -type f -name "${pkg}-*.pkg.tar.*" ! -name '*.sig' | sort | tail -n 1)
    if [[ -z "$archive" ]]; then
      echo "error: missing built package $pkg in $PKG_OUT/$pkg" >&2
      exit 1
    fi
    mkdir -p "$UNPACK/$pkg"
    bsdtar -xf "$archive" -C "$UNPACK/$pkg"
  done

  # Align user driver binary dir with ManifestRegistry::system_default() ($HOME/.local/lib/open-audioctl/drivers)
  # so both `open-audioctld --fixture-dir` and `open-audioctl models` / `mode-dry-run` resolve cleanly.
  DRV_BIN_DIR="$HOME/.local/lib/open-audioctl/drivers"
  DRV_MANIFEST_DIR="$XDG_DATA_HOME/open-audioctl/drivers"
  mkdir -p "$DRV_BIN_DIR" "$DRV_MANIFEST_DIR"
  chmod 0755 "$HOME/.local" "$HOME/.local/lib" "$HOME/.local/lib/open-audioctl" "$DRV_BIN_DIR" "$DRV_MANIFEST_DIR"

  # Strictly isolate fixture daemon from host /usr/share and /usr/local/share manifest directories.
  # A second, lower-priority directory represents packaged drivers shadowed by user manifests.
  mkdir -p "$SANDBOX/vendor-manifests"
  export OPEN_AUDIOCTL_MANIFEST_DIRS="$DRV_MANIFEST_DIR:$SANDBOX/vendor-manifests"
  export OPEN_AUDIOCTL_PREFIX_MAP="$DRV_MANIFEST_DIR=$DRV_BIN_DIR;$SANDBOX/vendor-manifests=$DRV_BIN_DIR"

  DAEMON_BIN="$UNPACK/open-audioctl/usr/bin/open-audioctld"
  CLI_BIN="$UNPACK/open-audioctl/usr/bin/open-audioctl"
  [[ -x "$DAEMON_BIN" && -x "$CLI_BIN" ]]

  # Copy fixtures, merge extra-candidates.json, and validate unique endpointId and PipeWire IDs.
  SANDBOX_FIXTURES="$SANDBOX/fixtures"
  cp -a "$FIXTURE_SRC" "$SANDBOX_FIXTURES"
  python3 - \
    "$SANDBOX_FIXTURES/candidates.json" \
    "$SCRIPT_DIR/integration/extra-candidates.json" \
    "$SANDBOX_FIXTURES/pw-dump.json" <<'PY'
import json
import pathlib
import sys

cand_path = pathlib.Path(sys.argv[1])
extra_path = pathlib.Path(sys.argv[2])
pw_path = pathlib.Path(sys.argv[3])

candidates = json.loads(cand_path.read_text(encoding="utf-8"))
extra = json.loads(extra_path.read_text(encoding="utf-8"))
merged = [*candidates, *extra]

seen_endpoints: set[str] = set()
for item in merged:
    ep = item.get("endpointId")
    if not isinstance(ep, str) or not ep:
        raise SystemExit(f"error: candidate missing valid endpointId: {item}")
    if ep in seen_endpoints:
        raise SystemExit(f"error: duplicate fixture endpointId: {ep}")
    seen_endpoints.add(ep)

cand_path.write_text(json.dumps(merged, indent=2) + "\n", encoding="utf-8")

pw_items = json.loads(pw_path.read_text(encoding="utf-8"))
seen_pw_ids: set[int] = set()
for item in pw_items:
    obj_id = item.get("id")
    if not isinstance(obj_id, int):
        raise SystemExit(f"error: PipeWire fixture entry missing integer id: {item}")
    if obj_id in seen_pw_ids:
        raise SystemExit(f"error: duplicate PipeWire fixture id: {obj_id}")
    seen_pw_ids.add(obj_id)
PY

  # Start daemon with zero drivers installed.
  "$DAEMON_BIN" --fixture-dir "$SANDBOX_FIXTURES" >"$SANDBOX/daemon.stdout" 2>"$SANDBOX/daemon.stderr" &
  DAEMON_PID=$!

  local _
  for _ in $(seq 1 50); do
    if busctl --user status io.github.open_audioctl.Daemon >/dev/null 2>&1; then
      break
    fi
    sleep 0.1
  done
  # Only the daemon started above may receive fixture actions, including firmware calls.
  local owner
  owner=$(busctl --user call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus \
    GetConnectionUnixProcessID s io.github.open_audioctl.Daemon)
  if [[ "$owner" != "u $DAEMON_PID" ]]; then
    echo "error: fixture daemon does not own the service on this bus" >&2
    exit 1
  fi
}
