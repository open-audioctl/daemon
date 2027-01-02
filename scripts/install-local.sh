#!/usr/bin/env bash
set -euo pipefail

# Transactional user-local installer/switcher for open-audioctl:
#   ./daemon/scripts/install-local.sh stage <PKG_OUT_DIR>
#   ./daemon/scripts/install-local.sh switch
#   ./daemon/scripts/install-local.sh accept
#   ./daemon/scripts/install-local.sh rollback [--from-timer]

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
ORG_ROOT=$(cd -- "$SCRIPT_DIR/../.." && pwd)
MIGRATE_PY="$SCRIPT_DIR/migrate-appletsrc.py"
REWRITE_MANIFEST_PY="$SCRIPT_DIR/rewrite-manifest.py"
CHECK_FIRMWARE_PY="$SCRIPT_DIR/check-firmware.py"

XDG_CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
XDG_DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
XDG_STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}"
XDG_CACHE_HOME="${XDG_CACHE_HOME:-$HOME/.cache}"

RELEASES_DIR="$HOME/.local/lib/open-audioctl/releases"
STATE_DIR="$XDG_STATE_HOME/open-audioctl"
CONFIG_DIR="$XDG_CONFIG_HOME/open-audioctl"
DRIVERS_BIN_DIR="$HOME/.local/lib/open-audioctl/drivers"
DRIVERS_MANIFEST_DIR="$XDG_DATA_HOME/open-audioctl/drivers"
ASSETS_DIR="$XDG_DATA_HOME/open-audioctl/assets"
SYSTEMD_USER_DIR="$XDG_CONFIG_HOME/systemd/user"
DBUS_SERVICES_DIR="$XDG_DATA_HOME/dbus-1/services"
APPLETSRC="$XDG_CONFIG_HOME/plasma-org.kde.plasma.desktop-appletsrc"

OLD_PLASMOID_ID="io.github.bt_headsetd.plasmoid"
NEW_PLASMOID_ID="io.github.open_audioctl.plasma"
OLD_SERVICE="bt-headsetd.service"
NEW_SERVICE="open-audioctld.service"
OLD_DBUS_ACTIVATION="$DBUS_SERVICES_DIR/io.github.bt_headsetd.BtHeadsetd.service"
NEW_DBUS_ACTIVATION="$DBUS_SERVICES_DIR/io.github.open_audioctl.Daemon.service"
ROLLBACK_TIMER="open-audioctl-rollback.timer"
ROLLBACK_SERVICE="open-audioctl-rollback.service"

PROD_PACKAGES=(
  "open-audioctl"
  "open-audioctl-driver-sony"
  "open-audioctl-driver-technics"
  "open-audioctl-driver-razer"
  "open-audioctl-driver-soundcore"
  "open-audioctl-driver-fifine"
  "open-audioctl-plasma"
)

TODAY=$(date +%Y-%m-%d)

ensure_private_dir() {
  mkdir -p "$1"
  chmod 0700 "$1"
}

managed_driver_packages() {
  local pkg
  for pkg in "${PROD_PACKAGES[@]}"; do
    if [[ "$pkg" == open-audioctl-driver-* ]]; then
      printf '%s\n' "$pkg"
    fi
  done
}

cleanup_managed_drivers() {
  local pkg vendor
  while IFS= read -r pkg; do
    vendor="${pkg#open-audioctl-driver-}"
    rm -f \
      "$DRIVERS_BIN_DIR/$pkg" \
      "$DRIVERS_MANIFEST_DIR/${vendor}.toml" \
      "$DRIVERS_MANIFEST_DIR/${pkg}.toml"
  done < <(managed_driver_packages)
}

backup_once_sibling() {
  local target="$1"
  local tx_dir="$2"
  [[ -e "$target" || -L "$target" ]] || return 0
  local sibling="${target}.bak-${TODAY}"
  if [[ ! -e "$sibling" && ! -L "$sibling" ]]; then
    cp -a "$target" "$sibling"
  fi
  local rel_name
  rel_name=$(basename "$target")
  cp -a "$target" "$tx_dir/pre-${rel_name}"
}

rewrite_manifest_exec() {
  local src="$1"
  local dst="$2"
  local bin_dir="$3"
  python3 "$REWRITE_MANIFEST_PY" "$src" "$dst" "$bin_dir"
  chmod 0644 "$dst"
}

is_plasmoid_installed() {
  local id="$1"
  local installed
  installed=$(kpackagetool6 --type Plasma/Applet --list 2>/dev/null || true)
  grep -qx "$id" <<<"$installed"
}

check_no_active_firmware_job() {
  if command -v busctl >/dev/null 2>&1 && systemctl --user is-active --quiet "$OLD_SERVICE"; then
    local status
    status=$(busctl --user get-property io.github.bt_headsetd.BtHeadsetd /io/github/bt_headsetd/Manager io.github.bt_headsetd.Manager1 FirmwareStatusJson 2>/dev/null || true)
    if grep -qE '"state"\s*:\s*"(downloading|verifying|preparing|erasing|transferring|verifyingDevice|roleSwitching|committing|rebooting)"' <<<"$status"; then
      echo "error: active firmware update in progress on legacy bt-headsetd; deferring operation until terminal state" >&2
      return 1
    fi
  fi

  if command -v busctl >/dev/null 2>&1; then
    local acquired_names
    acquired_names=$(busctl --user --no-pager list --acquired 2>/dev/null | awk '{print $1}' || true)
    if systemctl --user is-active --quiet "$NEW_SERVICE" \
      || grep -qx 'io.github.open_audioctl.Daemon' <<<"$acquired_names"; then
      python3 "$CHECK_FIRMWARE_PY" || return 1
    fi
  fi
}

snapshot_prev_open_audioctl() {
  local tx_dir="$1"
  local prev_dir="$tx_dir/prev-open-audioctl"
  mkdir -p \
    "$prev_dir/bin" \
    "$prev_dir/drivers-bin" \
    "$prev_dir/drivers-manifests" \
    "$prev_dir/systemd" \
    "$prev_dir/dbus" \
    "$prev_dir/plasmoid"
  chmod 0700 "$prev_dir"

  if [[ -e "$SYSTEMD_USER_DIR/$NEW_SERVICE" || -L "$SYSTEMD_USER_DIR/$NEW_SERVICE" ]]; then
    cp -a "$SYSTEMD_USER_DIR/$NEW_SERVICE" "$prev_dir/systemd/$NEW_SERVICE"
  fi
  if [[ -e "$NEW_DBUS_ACTIVATION" || -L "$NEW_DBUS_ACTIVATION" ]]; then
    cp -a "$NEW_DBUS_ACTIVATION" "$prev_dir/dbus/$(basename "$NEW_DBUS_ACTIVATION")"
  fi
  local bin
  for bin in open-audioctl open-audioctld; do
    if [[ -e "$HOME/.local/bin/$bin" || -L "$HOME/.local/bin/$bin" ]]; then
      cp -a "$HOME/.local/bin/$bin" "$prev_dir/bin/$bin"
    fi
  done
  local pkg vendor mf
  while IFS= read -r pkg; do
    vendor="${pkg#open-audioctl-driver-}"
    if [[ -e "$DRIVERS_BIN_DIR/$pkg" || -L "$DRIVERS_BIN_DIR/$pkg" ]]; then
      cp -a "$DRIVERS_BIN_DIR/$pkg" "$prev_dir/drivers-bin/$pkg"
    fi
    for mf in "${vendor}.toml" "${pkg}.toml"; do
      if [[ -e "$DRIVERS_MANIFEST_DIR/$mf" || -L "$DRIVERS_MANIFEST_DIR/$mf" ]]; then
        cp -a "$DRIVERS_MANIFEST_DIR/$mf" "$prev_dir/drivers-manifests/$mf"
      fi
    done
  done < <(managed_driver_packages)
  local cur_plasmoid_dir="$XDG_DATA_HOME/plasma/plasmoids/$NEW_PLASMOID_ID"
  if [[ -d "$cur_plasmoid_dir" ]]; then
    cp -a "$cur_plasmoid_dir" "$prev_dir/plasmoid/$NEW_PLASMOID_ID"
  fi
}

cmd_stage() {
  local pkg_out="${1:-}"
  if [[ -z "$pkg_out" || ! -d "$pkg_out" ]]; then
    echo "Usage: $0 stage <PKG_OUT_DIR>" >&2
    exit 2
  fi
  check_no_active_firmware_job || exit 1

  ensure_private_dir "$STATE_DIR"
  mkdir -p "$RELEASES_DIR"
  chmod 0700 "$HOME/.local/lib/open-audioctl" "$RELEASES_DIR"

  local release_id
  release_id="rel-$(date +%Y%m%d-%H%M%S)-$$"
  local rel_dir="$RELEASES_DIR/$release_id"
  mkdir -p "$rel_dir/root"
  chmod 0700 "$rel_dir"

  : > "$rel_dir/checksums.sha256"

  local pkg
  for pkg in "${PROD_PACKAGES[@]}"; do
    local pkg_file
    pkg_file=$(find "$pkg_out/$pkg" -maxdepth 1 -type f -name "${pkg}-*.pkg.tar.*" ! -name '*.sig' | sort | tail -n 1)
    if [[ -z "$pkg_file" ]]; then
      echo "error: missing built package archive for $pkg in $pkg_out/$pkg" >&2
      rm -rf "$rel_dir"
      exit 1
    fi
    sha256sum "$pkg_file" >> "$rel_dir/checksums.sha256"
    bsdtar -xf "$pkg_file" -C "$rel_dir/root"
  done

  # Ensure example package is never staged into production release.
  rm -f "$rel_dir/root/usr/lib/open-audioctl/drivers/open-audioctl-driver-example"
  rm -rf "$rel_dir/root/usr/share/open-audioctl/example"

  # Check USB hidraw ACL access beforehand for connected vendor devices (informational).
  local node
  for node in /dev/hidraw*; do
    [[ -e "$node" ]] || continue
    if [[ -r "$node" && -w "$node" ]]; then
      echo "USB HID accessible without sudo: $node"
    fi
  done

  printf '%s\n' "$release_id" > "$STATE_DIR/staged-release"
  echo "Staged release $release_id at $rel_dir"
}

install_rollback_timer() {
  mkdir -p "$SYSTEMD_USER_DIR"
  cat > "$SYSTEMD_USER_DIR/$ROLLBACK_SERVICE" <<EOF
[Unit]
Description=Automatic open-audioctl rollback safeguard

[Service]
Type=oneshot
ExecStart=$SCRIPT_DIR/install-local.sh rollback --from-timer
EOF
  cat > "$SYSTEMD_USER_DIR/$ROLLBACK_TIMER" <<EOF
[Unit]
Description=Rollback open-audioctl if not accepted within 10 minutes

[Timer]
OnActiveSec=10min
AccuracySec=5s
Unit=$ROLLBACK_SERVICE
EOF
  systemctl --user daemon-reload
  systemctl --user restart "$ROLLBACK_TIMER"
}

cancel_rollback_timer() {
  systemctl --user stop "$ROLLBACK_TIMER" 2>/dev/null || true
  rm -f "$SYSTEMD_USER_DIR/$ROLLBACK_TIMER" "$SYSTEMD_USER_DIR/$ROLLBACK_SERVICE"
  systemctl --user daemon-reload 2>/dev/null || true
}

import_legacy_user_data() {
  local tx_dir="$1"
  mkdir -p "$CONFIG_DIR" "$STATE_DIR" "$ASSETS_DIR"
  chmod 0700 "$CONFIG_DIR" "$STATE_DIR"

  # Import Technics SDM config & pinned CA cert quietly (0600, never print contents, never overwrite differing dest).
  local old_cfg="$XDG_CONFIG_HOME/bt-headsetd"
  local fname
  for fname in technics-sdm.json sdmcacert.pem; do
    local src="$old_cfg/$fname"
    local dst="$CONFIG_DIR/$fname"
    if [[ -f "$src" ]]; then
      if [[ ! -e "$dst" ]]; then
        cp -p "$src" "$dst"
        chmod 0600 "$dst"
      elif ! cmp -s "$src" "$dst"; then
        echo "Preserving existing distinct $dst"
      fi
    fi
  done

  # Migrate tws-battery.json without clobbering existing distinct state.
  local old_tws="$XDG_STATE_HOME/bt-headsetd/tws-battery.json"
  local new_tws="$STATE_DIR/tws-battery.json"
  if [[ -f "$old_tws" && ! -e "$new_tws" ]]; then
    cp -p "$old_tws" "$new_tws"
    chmod 0600 "$new_tws"
  fi

  # Copy local user headset photos from legacy bt-headset-plasma into private local XDG assets directory.
  local legacy_imgs="$ORG_ROOT/../bt-headset-plasma/plasmoid/contents/images"
  if [[ -d "$legacy_imgs" ]]; then
    local pairs=(
      "sony-wh-1000xm6.png:sony/wh-1000xm6.png"
      "technics-eah-az100.png:technics/eah-az100.png"
      "razer-hammerhead-v3.png:razer/hammerhead-v3-hyperspeed.png"
      "soundcore-vr-p10.png:soundcore/vr-p10.png"
      "pixel-buds-pro.png:system/pixel-buds-pro.png"
    )
    local pair
    for pair in "${pairs[@]}"; do
      local src_img="$legacy_imgs/${pair%%:*}"
      local dst_img="$ASSETS_DIR/${pair#*:}"
      if [[ -f "$src_img" && ! -e "$dst_img" ]]; then
        mkdir -p "$(dirname "$dst_img")"
        cp -p "$src_img" "$dst_img"
      fi
    done
  fi
  : "$tx_dir"
}

cmd_switch() {
  check_no_active_firmware_job || exit 1
  if [[ ! -f "$STATE_DIR/staged-release" ]]; then
    echo "error: no staged release found; run '$0 stage <OUT>' first" >&2
    exit 1
  fi
  local release_id
  release_id=$(cat "$STATE_DIR/staged-release")
  local rel_dir="$RELEASES_DIR/$release_id"
  local rel_root="$rel_dir/root"
  if [[ ! -d "$rel_root" ]]; then
    echo "error: staged release directory missing: $rel_root" >&2
    exit 1
  fi

  ensure_private_dir "$STATE_DIR"
  local tx_id
  tx_id="tx-$(date +%Y%m%d-%H%M%S)-$$"
  local tx_dir="$STATE_DIR/$tx_id"
  ensure_private_dir "$tx_dir"

  # Record pre-switch runtime state (distinguishing legacy migration vs v1->v2 upgrade).
  local old_active=0 old_enabled=0 plasma_active=0
  local was_open_audioctl_active=0 was_open_audioctl_enabled=0
  local has_prev_open_audioctl=0 migrated_from_legacy=0
  systemctl --user is-active --quiet "$OLD_SERVICE" && old_active=1 || true
  systemctl --user is-enabled --quiet "$OLD_SERVICE" && old_enabled=1 || true
  systemctl --user is-active --quiet "$NEW_SERVICE" && was_open_audioctl_active=1 || true
  systemctl --user is-enabled --quiet "$NEW_SERVICE" && was_open_audioctl_enabled=1 || true
  systemctl --user is-active --quiet plasma-plasmashell.service && plasma_active=1 || true

  if [[ "$was_open_audioctl_active" -eq 1 || "$was_open_audioctl_enabled" -eq 1 \
    || -e "$SYSTEMD_USER_DIR/$NEW_SERVICE" || -L "$SYSTEMD_USER_DIR/$NEW_SERVICE" \
    || -e "$NEW_DBUS_ACTIVATION" || -L "$NEW_DBUS_ACTIVATION" \
    || -e "$HOME/.local/bin/open-audioctld" || -L "$HOME/.local/bin/open-audioctld" \
    || -d "$XDG_DATA_HOME/plasma/plasmoids/$NEW_PLASMOID_ID" ]]; then
    has_prev_open_audioctl=1
  fi

  if [[ "$old_active" -eq 1 || "$old_enabled" -eq 1 \
    || -e "$SYSTEMD_USER_DIR/$OLD_SERVICE" || -L "$SYSTEMD_USER_DIR/$OLD_SERVICE" \
    || -e "$OLD_DBUS_ACTIVATION" || -L "$OLD_DBUS_ACTIVATION" \
    || -d "$XDG_DATA_HOME/plasma/plasmoids/$OLD_PLASMOID_ID" ]] \
    || { [[ -f "$APPLETSRC" ]] && grep -qx "plugin=$OLD_PLASMOID_ID" "$APPLETSRC"; }; then
    migrated_from_legacy=1
  fi

  cat > "$tx_dir/state.env" <<EOF
RELEASE_ID=$release_id
OLD_ACTIVE=$old_active
OLD_ENABLED=$old_enabled
WAS_OPEN_AUDIOCTL_ACTIVE=$was_open_audioctl_active
WAS_OPEN_AUDIOCTL_ENABLED=$was_open_audioctl_enabled
HAS_PREV_OPEN_AUDIOCTL=$has_prev_open_audioctl
MIGRATED_FROM_LEGACY=$migrated_from_legacy
PLASMA_ACTIVE=$plasma_active
TX_STATUS=switching
EOF
  pactl get-default-sink > "$tx_dir/pre-default-sink" 2>/dev/null || true
  pactl get-default-source > "$tx_dir/pre-default-source" 2>/dev/null || true
  printf '%s\n' "$tx_id" > "$STATE_DIR/active-transaction"

  if [[ "$has_prev_open_audioctl" -eq 1 ]]; then
    snapshot_prev_open_audioctl "$tx_dir"
  fi
  import_legacy_user_data "$tx_dir"

  # Arm automatic rollback trap and 10-minute systemd timer before mutating services/Plasma.
  SWITCH_COMPLETED=0
  on_switch_exit() {
    if [[ "$SWITCH_COMPLETED" -ne 1 ]]; then
      echo "Switch failed; executing automatic rollback..." >&2
      cmd_rollback || true
    fi
  }
  trap on_switch_exit EXIT

  install_rollback_timer

  # 1. Stop plasmashell first and wait until config is flushed.
  if [[ "$plasma_active" -eq 1 ]]; then
    systemctl --user stop plasma-plasmashell.service
    for _ in $(seq 1 40); do
      systemctl --user is-active --quiet plasma-plasmashell.service || break
      sleep 0.25
    done
  fi
  backup_once_sibling "$APPLETSRC" "$tx_dir"

  # 2. Stop & disable legacy bt-headsetd and move its activation/unit to rollback backup.
  systemctl --user stop "$OLD_SERVICE" 2>/dev/null || true
  systemctl --user disable "$OLD_SERVICE" 2>/dev/null || true
  if [[ -e "$SYSTEMD_USER_DIR/$OLD_SERVICE" || -L "$SYSTEMD_USER_DIR/$OLD_SERVICE" ]]; then
    backup_once_sibling "$SYSTEMD_USER_DIR/$OLD_SERVICE" "$tx_dir"
    mv "$SYSTEMD_USER_DIR/$OLD_SERVICE" "$tx_dir/$OLD_SERVICE"
  fi
  if [[ -e "$OLD_DBUS_ACTIVATION" || -L "$OLD_DBUS_ACTIVATION" ]]; then
    backup_once_sibling "$OLD_DBUS_ACTIVATION" "$tx_dir"
    mv "$OLD_DBUS_ACTIVATION" "$tx_dir/$(basename "$OLD_DBUS_ACTIVATION")"
  fi

  # 3. Install symlinks inside user prefix for open-audioctl binaries and managed drivers.
  mkdir -p "$HOME/.local/bin" "$DRIVERS_BIN_DIR" "$DRIVERS_MANIFEST_DIR" "$SYSTEMD_USER_DIR" "$DBUS_SERVICES_DIR"
  chmod 0755 "$DRIVERS_BIN_DIR" "$DRIVERS_MANIFEST_DIR"

  local bin
  for bin in open-audioctl open-audioctld; do
    local target="$rel_root/usr/bin/$bin"
    [[ -x "$target" ]] || { echo "missing binary $target" >&2; exit 1; }
    ln -sfn "$target" "$HOME/.local/bin/$bin"
  done

  cleanup_managed_drivers
  local drv
  for drv in "$rel_root"/usr/lib/open-audioctl/drivers/open-audioctl-driver-*; do
    [[ -x "$drv" ]] || continue
    local bname
    bname=$(basename "$drv")
    ln -sfn "$drv" "$DRIVERS_BIN_DIR/$bname"
  done

  local mf
  for mf in "$rel_root"/usr/share/open-audioctl/drivers/*.toml; do
    [[ -f "$mf" ]] || continue
    local mname
    mname=$(basename "$mf")
    rewrite_manifest_exec "$mf" "$DRIVERS_MANIFEST_DIR/$mname" "$DRIVERS_BIN_DIR"
  done

  # 4. Install user systemd unit and D-Bus activation file pointing to ~/.local/bin/open-audioctld.
  backup_once_sibling "$SYSTEMD_USER_DIR/$NEW_SERVICE" "$tx_dir"
  cat > "$SYSTEMD_USER_DIR/$NEW_SERVICE" <<EOF
[Unit]
Description=open-audioctl user audio device daemon
After=dbus.socket pipewire.service

[Service]
Type=dbus
BusName=io.github.open_audioctl.Daemon
ExecStart=$HOME/.local/bin/open-audioctld
Restart=on-failure
RestartSec=2

[Install]
WantedBy=default.target
EOF
  chmod 0644 "$SYSTEMD_USER_DIR/$NEW_SERVICE"

  backup_once_sibling "$NEW_DBUS_ACTIVATION" "$tx_dir"
  cat > "$NEW_DBUS_ACTIVATION" <<EOF
[D-BUS Service]
Name=io.github.open_audioctl.Daemon
Exec=$HOME/.local/bin/open-audioctld
SystemdService=$NEW_SERVICE
EOF
  chmod 0644 "$NEW_DBUS_ACTIVATION"

  systemctl --user daemon-reload
  if [[ "$old_enabled" -eq 1 || "$was_open_audioctl_enabled" -eq 1 ]]; then
    systemctl --user enable "$NEW_SERVICE"
  fi
  if [[ "$was_open_audioctl_active" -eq 1 ]]; then
    systemctl --user restart "$NEW_SERVICE"
  else
    systemctl --user start "$NEW_SERVICE"
  fi

  # 5. Verify D-Bus service & CLI list BEFORE starting Plasma.
  for _ in $(seq 1 30); do
    if busctl --user status io.github.open_audioctl.Daemon >/dev/null 2>&1; then
      break
    fi
    sleep 0.2
  done
  busctl --user introspect io.github.open_audioctl.Daemon /io/github/open_audioctl >/dev/null
  "$HOME/.local/bin/open-audioctl" list --json >/dev/null

  # 6. Install new KPackage and archive old user plasmoid directory.
  local old_plasmoid_dir="$XDG_DATA_HOME/plasma/plasmoids/$OLD_PLASMOID_ID"
  if [[ -d "$old_plasmoid_dir" ]]; then
    mv "$old_plasmoid_dir" "$tx_dir/$OLD_PLASMOID_ID"
  fi

  local new_plasmoid_src="$rel_root/usr/share/plasma/plasmoids/$NEW_PLASMOID_ID"
  if is_plasmoid_installed "$NEW_PLASMOID_ID"; then
    kpackagetool6 --type Plasma/Applet --upgrade "$new_plasmoid_src"
  else
    kpackagetool6 --type Plasma/Applet --install "$new_plasmoid_src"
  fi

  # 7. Atomically migrate appletsrc ID in place when transitioning from legacy plasmoid.
  if [[ "$migrated_from_legacy" -eq 1 && -f "$APPLETSRC" ]]; then
    python3 "$MIGRATE_PY" "$APPLETSRC" --old-id "$OLD_PLASMOID_ID" --new-id "$NEW_PLASMOID_ID"
  fi

  # 8. Restart plasmashell and verify active.
  if [[ "$plasma_active" -eq 1 ]]; then
    systemctl --user start plasma-plasmashell.service
    for _ in $(seq 1 40); do
      systemctl --user is-active --quiet plasma-plasmashell.service && break
      sleep 0.25
    done
    systemctl --user is-active --quiet plasma-plasmashell.service
  fi

  sed -i 's/^TX_STATUS=.*/TX_STATUS=switched/' "$tx_dir/state.env"
  SWITCH_COMPLETED=1
  trap - EXIT
  echo "Switched to open-audioctl release $release_id (rollback timer armed for 10m; run '$0 accept' after verification)"
}

cmd_accept() {
  cancel_rollback_timer
  if [[ -f "$STATE_DIR/active-transaction" ]]; then
    local tx_id
    tx_id=$(cat "$STATE_DIR/active-transaction")
    local tx_dir="$STATE_DIR/$tx_id"
    if [[ -d "$tx_dir" ]]; then
      local old_bin
      for old_bin in bt-headsetd bt-headsetctl-rs; do
        if [[ -e "$HOME/.local/bin/$old_bin" || -L "$HOME/.local/bin/$old_bin" ]]; then
          mv "$HOME/.local/bin/$old_bin" "$tx_dir/$old_bin"
        fi
      done
      sed -i 's/^TX_STATUS=.*/TX_STATUS=accepted/' "$tx_dir/state.env" 2>/dev/null || true
    fi
  fi
  echo "Accepted open-audioctl switch; rollback timer cancelled and legacy user binaries archived."
}

cmd_rollback() {
  local from_timer=0
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --from-timer)
        from_timer=1
        shift
        ;;
      *)
        echo "Usage: $0 rollback [--from-timer]" >&2
        exit 2
        ;;
    esac
  done

  if [[ ! -f "$STATE_DIR/active-transaction" ]]; then
    echo "error: no active open-audioctl transaction found" >&2
    return 1
  fi
  local tx_id
  tx_id=$(cat "$STATE_DIR/active-transaction")
  local tx_dir="$STATE_DIR/$tx_id"
  if [[ -z "$tx_id" || ! -f "$tx_dir/state.env" ]]; then
    echo "error: active transaction state missing: $tx_dir/state.env" >&2
    return 1
  fi

  local plasma_active=0 old_active=1 old_enabled=1
  local migrated_from_legacy=1 was_open_audioctl_active=0 was_open_audioctl_enabled=0
  local has_prev_open_audioctl=0 tx_status=""
  # shellcheck disable=SC1090,SC1091
  source "$tx_dir/state.env"
  plasma_active="${PLASMA_ACTIVE:-0}"
  old_active="${OLD_ACTIVE:-1}"
  old_enabled="${OLD_ENABLED:-1}"
  migrated_from_legacy="${MIGRATED_FROM_LEGACY:-1}"
  was_open_audioctl_active="${WAS_OPEN_AUDIOCTL_ACTIVE:-0}"
  was_open_audioctl_enabled="${WAS_OPEN_AUDIOCTL_ENABLED:-0}"
  has_prev_open_audioctl="${HAS_PREV_OPEN_AUDIOCTL:-0}"
  tx_status="${TX_STATUS:-}"

  if [[ "$tx_status" == "rolled_back" ]]; then
    echo "Transaction $tx_id already rolled back; nothing to do."
    return 0
  fi

  if [[ "$tx_status" == "accepted" && "$from_timer" -eq 1 ]]; then
    echo "Transaction $tx_id already accepted; ignoring deferred rollback timer."
    return 0
  fi

  if ! check_no_active_firmware_job; then
    if [[ "$from_timer" -eq 1 ]]; then
      echo "Automatic rollback deferred: active firmware update in progress; re-arming 10-minute rollback timer without stopping open-audioctld." >&2
      install_rollback_timer
      return 0
    fi
    return 1
  fi

  cancel_rollback_timer

  if systemctl --user is-active --quiet plasma-plasmashell.service; then
    systemctl --user stop plasma-plasmashell.service || true
    for _ in $(seq 1 40); do
      systemctl --user is-active --quiet plasma-plasmashell.service || break
      sleep 0.25
    done
  fi

  # Stop new daemon & clear only managed activation/links/manifests.
  systemctl --user stop "$NEW_SERVICE" 2>/dev/null || true
  rm -f "$SYSTEMD_USER_DIR/$NEW_SERVICE" "$NEW_DBUS_ACTIVATION"
  rm -f "$HOME/.local/bin/open-audioctl" "$HOME/.local/bin/open-audioctld"
  cleanup_managed_drivers

  if [[ "$migrated_from_legacy" -eq 1 ]]; then
    systemctl --user disable "$NEW_SERVICE" 2>/dev/null || true

    # Restore archived legacy binaries, unit, D-Bus activation, and plasmoid dir.
    local old_bin
    for old_bin in bt-headsetd bt-headsetctl-rs; do
      if [[ -e "$tx_dir/$old_bin" || -L "$tx_dir/$old_bin" ]] && [[ ! -e "$HOME/.local/bin/$old_bin" && ! -L "$HOME/.local/bin/$old_bin" ]]; then
        cp -a "$tx_dir/$old_bin" "$HOME/.local/bin/$old_bin"
      fi
    done
    if [[ -e "$tx_dir/$OLD_SERVICE" || -L "$tx_dir/$OLD_SERVICE" ]] && [[ ! -e "$SYSTEMD_USER_DIR/$OLD_SERVICE" && ! -L "$SYSTEMD_USER_DIR/$OLD_SERVICE" ]]; then
      cp -a "$tx_dir/$OLD_SERVICE" "$SYSTEMD_USER_DIR/$OLD_SERVICE"
    fi
    local old_dbus_base
    old_dbus_base=$(basename "$OLD_DBUS_ACTIVATION")
    if [[ -e "$tx_dir/$old_dbus_base" || -L "$tx_dir/$old_dbus_base" ]] && [[ ! -e "$OLD_DBUS_ACTIVATION" && ! -L "$OLD_DBUS_ACTIVATION" ]]; then
      cp -a "$tx_dir/$old_dbus_base" "$OLD_DBUS_ACTIVATION"
    fi
    local old_plasmoid_dir="$XDG_DATA_HOME/plasma/plasmoids/$OLD_PLASMOID_ID"
    if [[ -d "$tx_dir/$OLD_PLASMOID_ID" && ! -d "$old_plasmoid_dir" ]]; then
      cp -a "$tx_dir/$OLD_PLASMOID_ID" "$old_plasmoid_dir"
    fi

    # Remove new KPackage if installed.
    if is_plasmoid_installed "$NEW_PLASMOID_ID"; then
      kpackagetool6 --type Plasma/Applet --remove "$NEW_PLASMOID_ID" || true
    fi

    # Surgically swap appletsrc ID back without overwriting unrelated later Plasma edits.
    if [[ -f "$APPLETSRC" ]]; then
      python3 "$MIGRATE_PY" "$APPLETSRC" --old-id "$NEW_PLASMOID_ID" --new-id "$OLD_PLASMOID_ID" || true
    fi

    systemctl --user daemon-reload
    if [[ "$old_enabled" -eq 1 && -f "$SYSTEMD_USER_DIR/$OLD_SERVICE" ]]; then
      systemctl --user enable "$OLD_SERVICE" || true
    fi
    if [[ "$old_active" -eq 1 && -f "$SYSTEMD_USER_DIR/$OLD_SERVICE" ]]; then
      systemctl --user start "$OLD_SERVICE" || true
    fi
  elif [[ "$has_prev_open_audioctl" -eq 1 && -d "$tx_dir/prev-open-audioctl" ]]; then
    # v1 -> v2 upgrade rollback: restore only managed previous open-audioctl artifacts and preserve appletsrc.
    local prev_dir="$tx_dir/prev-open-audioctl"
    mkdir -p "$HOME/.local/bin" "$DRIVERS_BIN_DIR" "$DRIVERS_MANIFEST_DIR" "$SYSTEMD_USER_DIR" "$DBUS_SERVICES_DIR"

    if [[ -e "$prev_dir/systemd/$NEW_SERVICE" || -L "$prev_dir/systemd/$NEW_SERVICE" ]]; then
      cp -a "$prev_dir/systemd/$NEW_SERVICE" "$SYSTEMD_USER_DIR/$NEW_SERVICE"
    fi
    local new_dbus_base
    new_dbus_base=$(basename "$NEW_DBUS_ACTIVATION")
    if [[ -e "$prev_dir/dbus/$new_dbus_base" || -L "$prev_dir/dbus/$new_dbus_base" ]]; then
      cp -a "$prev_dir/dbus/$new_dbus_base" "$NEW_DBUS_ACTIVATION"
    fi
    local bin
    for bin in open-audioctl open-audioctld; do
      if [[ -e "$prev_dir/bin/$bin" || -L "$prev_dir/bin/$bin" ]]; then
        cp -a "$prev_dir/bin/$bin" "$HOME/.local/bin/$bin"
      fi
    done
    local pkg vendor mf
    while IFS= read -r pkg; do
      vendor="${pkg#open-audioctl-driver-}"
      if [[ -e "$prev_dir/drivers-bin/$pkg" || -L "$prev_dir/drivers-bin/$pkg" ]]; then
        cp -a "$prev_dir/drivers-bin/$pkg" "$DRIVERS_BIN_DIR/$pkg"
      fi
      for mf in "${vendor}.toml" "${pkg}.toml"; do
        if [[ -e "$prev_dir/drivers-manifests/$mf" || -L "$prev_dir/drivers-manifests/$mf" ]]; then
          cp -a "$prev_dir/drivers-manifests/$mf" "$DRIVERS_MANIFEST_DIR/$mf"
        fi
      done
    done < <(managed_driver_packages)

    local prev_plasmoid_src="$prev_dir/plasmoid/$NEW_PLASMOID_ID"
    local cur_plasmoid_dir="$XDG_DATA_HOME/plasma/plasmoids/$NEW_PLASMOID_ID"
    if [[ -d "$prev_plasmoid_src" ]]; then
      if is_plasmoid_installed "$NEW_PLASMOID_ID"; then
        kpackagetool6 --type Plasma/Applet --remove "$NEW_PLASMOID_ID" 2>/dev/null || rm -rf "$cur_plasmoid_dir"
      fi
      kpackagetool6 --type Plasma/Applet --install "$prev_plasmoid_src" || {
        mkdir -p "$(dirname "$cur_plasmoid_dir")"
        rm -rf "$cur_plasmoid_dir"
        cp -a "$prev_plasmoid_src" "$cur_plasmoid_dir"
      }
    fi

    systemctl --user daemon-reload
    if [[ "$was_open_audioctl_enabled" -eq 1 && -f "$SYSTEMD_USER_DIR/$NEW_SERVICE" ]]; then
      systemctl --user enable "$NEW_SERVICE" || true
    else
      systemctl --user disable "$NEW_SERVICE" 2>/dev/null || true
    fi
    if [[ "$was_open_audioctl_active" -eq 1 && -f "$SYSTEMD_USER_DIR/$NEW_SERVICE" ]]; then
      systemctl --user restart "$NEW_SERVICE" || true
    fi
  else
    # Clean rollback of a fresh install (no legacy bt-headsetd and no previous open-audioctl).
    systemctl --user disable "$NEW_SERVICE" 2>/dev/null || true
    if is_plasmoid_installed "$NEW_PLASMOID_ID"; then
      kpackagetool6 --type Plasma/Applet --remove "$NEW_PLASMOID_ID" || true
    fi
    systemctl --user daemon-reload
  fi

  if [[ "$plasma_active" -eq 1 ]]; then
    systemctl --user start plasma-plasmashell.service || true
    for _ in $(seq 1 40); do
      systemctl --user is-active --quiet plasma-plasmashell.service && break
      sleep 0.25
    done
  fi

  sed -i 's/^TX_STATUS=.*/TX_STATUS=rolled_back/' "$tx_dir/state.env" || true
  echo "Rollback completed."
}

case "${1:-}" in
  stage)
    shift
    cmd_stage "$@"
    ;;
  switch)
    cmd_switch
    ;;
  accept)
    cmd_accept
    ;;
  rollback)
    shift
    cmd_rollback "$@"
    ;;
  *)
    echo "Usage: $0 {stage <OUT>|switch|accept|rollback [--from-timer]}" >&2
    exit 2
    ;;
esac
