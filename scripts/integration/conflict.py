#!/usr/bin/env python3
"""Verify disputed endpoint blocks writes with PRECONDITION_FAILED and emits conflict notice."""

import json
import subprocess
import sys

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib


def main() -> int:
    if len(sys.argv) != 2:
        raise SystemExit("Usage: conflict.py <device_path>")

    path = sys.argv[1]

    w_prop = json.loads(
        subprocess.check_output(
            [
                "busctl",
                "--user",
                "get-property",
                "io.github.open_audioctl.Daemon",
                path,
                "io.github.open_audioctl.Device1",
                "Writable",
                "--json=short",
            ],
            text=True,
        )
    )
    assert w_prop["data"] is False, f"expected Writable=false under conflict, got {w_prop}"

    ov_raw = subprocess.check_output(
        [
            "busctl",
            "--user",
            "call",
            "io.github.open_audioctl.Daemon",
            path,
            "io.github.open_audioctl.Device1",
            "GetOverview",
            "s",
            "en",
            "--json=short",
        ],
        text=True,
    )
    ov = json.loads(json.loads(ov_raw)["data"][0])
    notices = [n for n in ov.get("notices", []) if n.get("id") == "system.endpoint_conflict"]
    assert notices, f"expected system.endpoint_conflict notice in overview: {ov.get('notices')}"
    assert "rival" in notices[0]["text"] and "sony" in notices[0]["text"], notices[0]

    conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    try:
        conn.call_sync(
            "io.github.open_audioctl.Daemon",
            path,
            "io.github.open_audioctl.Device1",
            "SetControl",
            GLib.Variant("(ssbs)", ("mode", '"off"', True, "en")),
            None,
            Gio.DBusCallFlags.NONE,
            5000,
            None,
        )
        raise AssertionError("expected SetControl to be rejected under endpoint conflict")
    except GLib.Error as err:
        remote_err = Gio.DBusError.get_remote_error(err)
        assert remote_err == "io.github.open_audioctl.Error.PRECONDITION_FAILED", (
            remote_err,
            err.message,
        )
        assert "disputed" in err.message.lower() or "conflict" in err.message.lower(), err.message

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
