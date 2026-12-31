#!/usr/bin/env bash
set -euo pipefail

# Build self-contained offline source archives and makepkg build directories for all
# open-audioctl packages in OUT/<pkgname>/.
#
# Usage:
#   ./daemon/scripts/build-packages.sh [--allow-worktree] OUT_DIR

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
DAEMON_ROOT=$(cd -- "$SCRIPT_DIR/.." && pwd)
ORG_ROOT=$(cd -- "$DAEMON_ROOT/.." && pwd)
CONTRACT_ROOT="$ORG_ROOT/contract"
EXPORT_SDK="$CONTRACT_ROOT/scripts/export-sdk.sh"

ALLOW_WORKTREE=0
OUT_DIR=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --allow-worktree)
      ALLOW_WORKTREE=1
      shift
      ;;
    -h|--help)
      sed -n '3,8p' "$0"
      exit 0
      ;;
    -*)
      echo "unknown option: $1" >&2
      exit 2
      ;;
    *)
      if [[ -n "$OUT_DIR" ]]; then
        echo "unexpected extra argument: $1" >&2
        exit 2
      fi
      OUT_DIR="$1"
      shift
      ;;
  esac
done

if [[ -z "$OUT_DIR" ]]; then
  echo "missing OUT_DIR argument" >&2
  exit 2
fi

mkdir -p "$OUT_DIR"
OUT_DIR=$(cd -- "$OUT_DIR" && pwd)

STAGE_ROOT=$(mktemp -d)
trap 'rm -rf "$STAGE_ROOT"' EXIT

SDK_FLAGS=()
if [[ "$ALLOW_WORKTREE" -eq 1 ]]; then
  SDK_FLAGS+=(--allow-worktree)
fi

build_rust_package() {
  local repo_name="$1"
  local pkgname="$2"
  local pkgver="$3"
  local need_driver_common="$4"
  local repo_dir="$ORG_ROOT/$repo_name"
  local pkg_out="$OUT_DIR/$pkgname"
  local src_stage="$STAGE_ROOT/$pkgname/$pkgname-$pkgver"

  echo "==> Preparing $pkgname ($repo_name) v$pkgver"
  rm -rf "$pkg_out" "${STAGE_ROOT:?}/$pkgname"
  mkdir -p "$pkg_out" "$src_stage"

  if [[ "$ALLOW_WORKTREE" -eq 0 ]]; then
    if ! git -C "$repo_dir" rev-parse --verify HEAD >/dev/null 2>&1; then
      echo "error: $repo_name has no commits; commit first or pass --allow-worktree" >&2
      exit 1
    fi
    if [[ -n "$(git -C "$repo_dir" status --porcelain)" ]]; then
      echo "error: $repo_name has uncommitted changes; commit first or pass --allow-worktree" >&2
      exit 1
    fi
    git -C "$repo_dir" archive --format=tar HEAD | tar -xf - -C "$src_stage"
  else
    tar -C "$repo_dir" \
      --exclude='.git' \
      --exclude='target' \
      --exclude='vendor' \
      --exclude='.cargo/config.toml' \
      --exclude='.cargo/config.toml.bak-*' \
      --exclude='./.cargo/config.toml.bak-*' \
      -cf - . | tar -xf - -C "$src_stage"
  fi

  local sdk_args=("${SDK_FLAGS[@]}")
  if [[ "$need_driver_common" -eq 0 ]]; then
    sdk_args+=(--contract-only)
  fi
  "$EXPORT_SDK" "${sdk_args[@]}" "$src_stage"

  if [[ ! -f "$src_stage/Cargo.lock" ]]; then
    echo "error: missing Cargo.lock in $repo_name; commit a locked Cargo.lock first" >&2
    exit 1
  fi

  # Validate workspace version against PKGVER and ensure nested vendor/ workspaces
  # are excluded from the outer workspace.
  python3 - "$src_stage/Cargo.toml" "$pkgver" "$repo_name" <<'PY'
import re, sys, tomllib

path, expected_ver, repo_name = sys.argv[1:4]
text = open(path, encoding="utf-8").read()
doc = tomllib.loads(text)

ws_pkg = doc.get("workspace", {}).get("package", {})
pkg = doc.get("package", {})
actual_ver = ws_pkg.get("version") or pkg.get("version")
if actual_ver != expected_ver:
    raise SystemExit(
        f"error: {repo_name}/Cargo.toml version ({actual_ver!r}) != PKGVER ({expected_ver!r})"
    )

if "patch" in doc and "crates-io" in doc["patch"]:
    raise SystemExit(f"error: {repo_name}/Cargo.toml unexpectedly contains [patch.crates-io]")

ws = doc.get("workspace", {})
excludes = ws.get("exclude", [])
if "vendor" not in excludes:
    if re.search(r"(?m)^exclude\s*=\s*\[", text):
        text = re.sub(
            r"(?m)^(exclude\s*=\s*\[)",
            r'\1"vendor", ',
            text,
            count=1,
        )
    else:
        text = re.sub(
            r"(?m)^(\[workspace\]\s*\n)",
            r'\1exclude = ["vendor"]\n',
            text,
            count=1,
        )
    open(path, "w", encoding="utf-8").write(text)
PY

  # Validate exact SDK pins and compute the minimal archive-local [patch.crates-io] block.
  local patch_args=(archive "$src_stage")
  if [[ "$need_driver_common" -eq 0 ]]; then
    patch_args+=(--contract-only)
  fi
  local patch_block
  patch_block=$(python3 "$src_stage/vendor/open-audioctl/contract/scripts/sdk-patches.py" "${patch_args[@]}")
  printf '\n%s\n' "$patch_block" >> "$src_stage/Cargo.toml"

  # Remove any stale staging Cargo config before vendoring strictly from Cargo.lock.
  rm -f "$src_stage/.cargo/config.toml" "$src_stage/.cargo/config"
  mkdir -p "$src_stage/.cargo"
  (
    cd "$src_stage"
    cargo vendor --locked vendor/crates > "$src_stage/.cargo/config.toml"
  )

  # Validate generated .cargo/config.toml and verify offline --frozen lockfile resolution
  # using an empty CARGO_HOME so makepkg offline builds are guaranteed reproducible.
  python3 - "$src_stage/.cargo/config.toml" <<'PY'
import sys, tomllib
cfg = tomllib.loads(open(sys.argv[1], encoding="utf-8").read())
sources = cfg.get("source", {})
if "vendored-sources" not in sources:
    raise SystemExit(f"error: vendored-sources missing from generated {sys.argv[1]}")
PY
  local verify_cargo_home="$STAGE_ROOT/$pkgname/.cargo-home-check"
  mkdir -p "$verify_cargo_home"
  (
    cd "$src_stage"
    CARGO_HOME="$verify_cargo_home" CARGO_NET_OFFLINE=true \
      cargo metadata --frozen --format-version 1 >/dev/null
  )

  # Ensure no recursive archive files exist inside staging.
  find "$src_stage" -maxdepth 2 -name '*.tar.gz' -delete

  local tarball="$pkg_out/$pkgname-$pkgver.tar.gz"
  tar -C "$STAGE_ROOT/$pkgname" -czf "$tarball" "$pkgname-$pkgver"

  local sha
  sha=$(sha256sum "$tarball" | awk '{print $1}')

  local src_pkgbuild="$repo_dir/packaging/PKGBUILD"
  if [[ ! -f "$src_pkgbuild" ]]; then
    echo "error: missing $src_pkgbuild" >&2
    exit 1
  fi
  python3 - "$src_pkgbuild" "$pkg_out/PKGBUILD" "$sha" "$pkgver" <<'PY'
import re, sys
src, dst, sha, pkgver = sys.argv[1:5]
text = open(src, encoding="utf-8").read()
text = re.sub(r"(?m)^pkgver=.*$", f"pkgver={pkgver}", text)
text = re.sub(r'(?m)^source=\(.*?\)$', 'source=("$pkgname-$pkgver.tar.gz")', text)
text = re.sub(r"(?m)^sha256sums=\(.*?\)$", f"sha256sums=('{sha}')", text)
open(dst, "w", encoding="utf-8").write(text)
PY

  (cd "$pkg_out" && makepkg --printsrcinfo > .SRCINFO)
}

build_plasma_package() {
  local pkgname="open-audioctl-plasma"
  local pkgver="$1"
  local repo_dir="$ORG_ROOT/ui-plasma"
  local pkg_out="$OUT_DIR/$pkgname"
  local src_stage="$STAGE_ROOT/$pkgname/$pkgname-$pkgver"

  echo "==> Preparing $pkgname (ui-plasma) v$pkgver"
  rm -rf "$pkg_out" "${STAGE_ROOT:?}/$pkgname"
  mkdir -p "$pkg_out" "$src_stage"

  if [[ "$ALLOW_WORKTREE" -eq 0 ]]; then
    if ! git -C "$repo_dir" rev-parse --verify HEAD >/dev/null 2>&1; then
      echo "error: ui-plasma has no commits; commit first or pass --allow-worktree" >&2
      exit 1
    fi
    if [[ -n "$(git -C "$repo_dir" status --porcelain)" ]]; then
      echo "error: ui-plasma has uncommitted changes; commit first or pass --allow-worktree" >&2
      exit 1
    fi
    git -C "$repo_dir" archive --format=tar HEAD | tar -xf - -C "$src_stage"
  else
    tar -C "$repo_dir" --exclude='.git' -cf - . | tar -xf - -C "$src_stage"
  fi

  python3 - "$src_stage/plasmoid/metadata.json" "$pkgver" <<'PY'
import json, sys
meta = json.loads(open(sys.argv[1], encoding="utf-8").read())
ver = meta.get("KPlugin", {}).get("Version")
if ver != sys.argv[2]:
    raise SystemExit(
        f"error: ui-plasma/plasmoid/metadata.json KPlugin.Version ({ver!r}) != PKGVER ({sys.argv[2]!r})"
    )
PY

  local tarball="$pkg_out/$pkgname-$pkgver.tar.gz"
  tar -C "$STAGE_ROOT/$pkgname" -czf "$tarball" "$pkgname-$pkgver"
  local sha
  sha=$(sha256sum "$tarball" | awk '{print $1}')

  python3 - "$repo_dir/packaging/PKGBUILD" "$pkg_out/PKGBUILD" "$sha" "$pkgver" <<'PY'
import re, sys
src, dst, sha, pkgver = sys.argv[1:5]
text = open(src, encoding="utf-8").read()
text = re.sub(r"(?m)^pkgver=.*$", f"pkgver={pkgver}", text)
text = re.sub(r'(?m)^source=\(.*?\)$', 'source=("$pkgname-$pkgver.tar.gz")', text)
text = re.sub(r"(?m)^sha256sums=\(.*?\)$", f"sha256sums=('{sha}')", text)
open(dst, "w", encoding="utf-8").write(text)
PY

  (cd "$pkg_out" && makepkg --printsrcinfo > .SRCINFO)
}

SDK_VER=$(python3 - "$CONTRACT_ROOT/Cargo.toml" "$ORG_ROOT/driver-common/Cargo.toml" <<'PY'
import sys, tomllib

contract_doc = tomllib.loads(open(sys.argv[1], encoding="utf-8").read())
ver = contract_doc.get("workspace", {}).get("package", {}).get("version")
if not isinstance(ver, str) or not ver.strip():
    raise SystemExit(f"error: missing [workspace.package].version in {sys.argv[1]}")

dc_doc = tomllib.loads(open(sys.argv[2], encoding="utf-8").read())
dc_ver = dc_doc.get("workspace", {}).get("package", {}).get("version")
if dc_ver != ver:
    raise SystemExit(
        f"error: driver-common/Cargo.toml version ({dc_ver!r}) != contract version ({ver!r})"
    )

print(ver)
PY
)
echo "==> Verified SDK_VER=$SDK_VER (contract + driver-common)"

read_rust_pkgver() {
  local repo_name="$1"
  python3 - "$ORG_ROOT/$repo_name/Cargo.toml" "$ORG_ROOT/$repo_name/packaging/PKGBUILD" "$repo_name" <<'PY'
import re, sys, tomllib

cargo_path, pkgbuild_path, repo_name = sys.argv[1:4]
doc = tomllib.loads(open(cargo_path, encoding="utf-8").read())
ver = doc.get("workspace", {}).get("package", {}).get("version") or doc.get("package", {}).get("version")
if not isinstance(ver, str) or not ver.strip():
    raise SystemExit(f"error: missing package version in {cargo_path}")
m = re.search(r"(?m)^pkgver=(\S+)$", open(pkgbuild_path, encoding="utf-8").read())
if not m or m.group(1) != ver:
    raise SystemExit(
        f"error: {repo_name}/packaging/PKGBUILD pkgver ({m.group(1) if m else None!r}) != Cargo.toml ({ver!r})"
    )
print(ver)
PY
}

read_plasma_pkgver() {
  python3 - "$ORG_ROOT/ui-plasma/plasmoid/metadata.json" "$ORG_ROOT/ui-plasma/packaging/PKGBUILD" <<'PY'
import json, re, sys

meta_path, pkgbuild_path = sys.argv[1:3]
ver = json.loads(open(meta_path, encoding="utf-8").read()).get("KPlugin", {}).get("Version")
if not isinstance(ver, str) or not ver.strip():
    raise SystemExit(f"error: missing KPlugin.Version in {meta_path}")
m = re.search(r"(?m)^pkgver=(\S+)$", open(pkgbuild_path, encoding="utf-8").read())
if not m or m.group(1) != ver:
    raise SystemExit(
        f"error: ui-plasma/packaging/PKGBUILD pkgver ({m.group(1) if m else None!r}) != metadata.json ({ver!r})"
    )
print(ver)
PY
}

build_rust_package "daemon" "open-audioctl" "$(read_rust_pkgver daemon)" 0
build_rust_package "driver-sony" "open-audioctl-driver-sony" "$(read_rust_pkgver driver-sony)" 1
build_rust_package "driver-technics" "open-audioctl-driver-technics" "$(read_rust_pkgver driver-technics)" 1
build_rust_package "driver-razer" "open-audioctl-driver-razer" "$(read_rust_pkgver driver-razer)" 1
build_rust_package "driver-soundcore" "open-audioctl-driver-soundcore" "$(read_rust_pkgver driver-soundcore)" 1
build_rust_package "driver-template" "open-audioctl-driver-example" "$(read_rust_pkgver driver-template)" 1
build_plasma_package "$(read_plasma_pkgver)"

echo "==> All 7 package directories prepared in $OUT_DIR"
ls -1 "$OUT_DIR"
