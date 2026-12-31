#!/usr/bin/env python3
"""Rewrite top-level `exec` in an open-audioctl driver manifest to point at BIN_DIR."""

import json
import os
import pathlib
import re
import sys
import tempfile
import tomllib

SYS_PREFIX = "/usr/lib/open-audioctl/drivers/"
EXEC_LINE_RE = re.compile(
    r'^([ \t]*exec[ \t]*=[ \t]*)(?:"(?:[^"\\]|\\.)*"|\'[^\']*\')([ \t]*(?:#.*)?)$'
)


def main() -> int:
    if len(sys.argv) != 4:
        raise SystemExit("Usage: rewrite-manifest.py SRC DST BIN_DIR")

    src = pathlib.Path(sys.argv[1])
    dst = pathlib.Path(sys.argv[2])
    bin_dir = sys.argv[3].rstrip("/")

    text = src.read_text(encoding="utf-8")
    try:
        parsed = tomllib.loads(text)
    except tomllib.TOMLDecodeError as err:
        raise SystemExit(f"error: invalid TOML in {src}: {err}") from err

    orig_exec = parsed.get("exec")
    if not isinstance(orig_exec, str) or not orig_exec:
        raise SystemExit(f"error: manifest {src} missing valid string exec")

    if orig_exec.startswith(SYS_PREFIX):
        new_exec = f"{bin_dir}/{orig_exec[len(SYS_PREFIX):]}"
    else:
        new_exec = orig_exec

    lines = text.splitlines(keepends=True)
    replaced = False
    in_root = True
    out_lines: list[str] = []

    for line in lines:
        stripped = line.lstrip()
        if stripped.startswith("["):
            in_root = False
        if in_root and not replaced:
            nl = "\n" if line.endswith("\n") else ""
            body = line[:-1] if nl else line
            match = EXEC_LINE_RE.match(body)
            if match:
                encoded = json.dumps(new_exec, ensure_ascii=False)
                out_lines.append(f"{match.group(1)}{encoded}{match.group(2)}{nl}")
                replaced = True
                continue
        out_lines.append(line)

    if not replaced:
        raise SystemExit(f"error: failed to locate top-level exec assignment in {src}")

    updated = "".join(out_lines)
    try:
        re_parsed = tomllib.loads(updated)
    except tomllib.TOMLDecodeError as err:
        raise SystemExit(f"error: rewritten manifest is invalid TOML for {dst}: {err}") from err

    if re_parsed.get("exec") != new_exec:
        raise SystemExit(f"error: rewritten exec mismatch in {dst}")

    dst.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=".manifest-", suffix=".tmp", dir=str(dst.parent))
    tmp_path = pathlib.Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(updated)
        os.chmod(tmp_path, 0o644)
        os.replace(tmp_path, dst)
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
