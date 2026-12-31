#!/usr/bin/env python3
"""Atomic KConfig applet ID migrator for plasma-org.kde.plasma.desktop-appletsrc.

Replaces ONLY exact plugin= values and exact comma-separated list entries in
extraItems, knownItems, shownItems, hiddenItems, and itemOrder while preserving
list ordering, all sibling applets, and all child KConfig groups/keys.
"""

from __future__ import annotations

import argparse
import os
import sys
import tempfile
from pathlib import Path

LIST_KEYS = frozenset(
    {"extraItems", "knownItems", "shownItems", "hiddenItems", "itemOrder"}
)


def parse_sections(lines: list[str]) -> list[tuple[str | None, list[str]]]:
    sections: list[tuple[str | None, list[str]]] = []
    current_header: str | None = None
    current_body: list[str] = []
    for line in lines:
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            sections.append((current_header, current_body))
            current_header = stripped
            current_body = []
        else:
            current_body.append(line)
    sections.append((current_header, current_body))
    return sections


def find_applet_groups(
    sections: list[tuple[str | None, list[str]]], plugin_id: str
) -> list[str]:
    found: list[str] = []
    for header, body in sections:
        if header is None:
            continue
        for line in body:
            if line.strip() == f"plugin={plugin_id}":
                found.append(header)
                break
    return found


def migrate_list_value(raw: str, old_id: str, new_id: str) -> tuple[str, bool]:
    if not raw.strip():
        return raw, False
    items = [part for part in raw.split(",") if part != ""]
    if old_id not in items:
        return raw, False
    out: list[str] = []
    seen_new = False
    for item in items:
        mapped = new_id if item == old_id else item
        if mapped == new_id:
            if seen_new:
                continue
            seen_new = True
        out.append(mapped)
    new_raw = ",".join(out)
    return new_raw, (new_raw != raw)


def migrate_content(content: str, old_id: str, new_id: str) -> tuple[str, dict[str, int]]:
    lines = content.splitlines(keepends=True)
    sections = parse_sections(lines)

    old_groups = find_applet_groups(sections, old_id)
    new_groups = find_applet_groups(sections, new_id)

    if old_groups and new_groups:
        raise ValueError(
            f"conflicting applet instances found: both {old_id} ({old_groups}) "
            f"and {new_id} ({new_groups}) exist"
        )
    if len(old_groups) > 1:
        raise ValueError(
            f"multiple conflicting {old_id} instances found: {old_groups}"
        )

    plugin_rewrites = 0
    list_rewrites = 0
    out_lines: list[str] = []

    for line in lines:
        nl = "\n" if line.endswith("\n") else ""
        stripped = line[:-1] if nl else line
        if stripped == f"plugin={old_id}":
            out_lines.append(f"plugin={new_id}{nl}")
            plugin_rewrites += 1
            continue
        if "=" in stripped:
            key, val = stripped.split("=", 1)
            if key in LIST_KEYS:
                updated, changed = migrate_list_value(val, old_id, new_id)
                if changed:
                    out_lines.append(f"{key}={updated}{nl}")
                    list_rewrites += 1
                    continue
        out_lines.append(line)

    return "".join(out_lines), {
        "plugin_rewrites": plugin_rewrites,
        "list_rewrites": list_rewrites,
        "already_migrated": 1 if (not old_groups and bool(new_groups)) else 0,
    }


def atomic_write(path: Path, data: str) -> None:
    mode = path.stat().st_mode & 0o777 if path.exists() else 0o600
    fd, tmp_name = tempfile.mkstemp(dir=str(path.parent), prefix=f".{path.name}.tmp.")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(tmp_name, mode)
        os.replace(tmp_name, path)
    except BaseException:
        try:
            os.unlink(tmp_name)
        except OSError:
            pass
        raise


def main() -> int:
    parser = argparse.ArgumentParser(description="Migrate Plasma applet ID atomically")
    parser.add_argument("appletsrc", type=Path)
    parser.add_argument("--old-id", default="io.github.bt_headsetd.plasmoid")
    parser.add_argument("--new-id", default="io.github.open_audioctl.plasma")
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args()

    if not args.appletsrc.exists():
        print(f"error: {args.appletsrc} does not exist", file=sys.stderr)
        return 1

    original = args.appletsrc.read_text(encoding="utf-8")
    try:
        updated, stats = migrate_content(original, args.old_id, args.new_id)
    except ValueError as err:
        print(f"error: {err}", file=sys.stderr)
        return 2

    if not args.dry_run and updated != original:
        atomic_write(args.appletsrc, updated)

    print(
        f"plugin_rewrites={stats['plugin_rewrites']} "
        f"list_rewrites={stats['list_rewrites']} "
        f"already_migrated={stats['already_migrated']}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
