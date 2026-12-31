#!/usr/bin/env python3
"""Verify live child crash degrades only the crashed driver while sibling drivers stay healthy."""

import json
import sys
import time

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

BUS = "io.github.open_audioctl.Daemon"
DEV = "io.github.open_audioctl.Device1"


def main() -> int:
    if len(sys.argv) != 3:
        raise SystemExit("Usage: crash.py <crashed_device_path> <healthy_device_path>")

    tech_path, sony_path = sys.argv[1], sys.argv[2]
    conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)

    deadline = time.monotonic() + 3.0
    degraded_ov = None
    while time.monotonic() < deadline:
        raw = conn.call_sync(
            BUS,
            tech_path,
            DEV,
            "GetOverview",
            GLib.Variant("(s)", ("en",)),
            None,
            Gio.DBusCallFlags.NONE,
            5000,
            None,
        )
        ov = json.loads(raw.unpack()[0])
        if any(n.get("id") == "system.driver_degraded" for n in ov.get("notices", [])):
            degraded_ov = ov
            break
        time.sleep(0.05)

    assert degraded_ov is not None, "Technics did not report degraded overview after child SIGKILL"
    assert degraded_ov["connected"] is False and degraded_ov["writable"] is False, degraded_ov

    metrics_raw = conn.call_sync(
        BUS,
        tech_path,
        DEV,
        "ReadMetrics",
        GLib.Variant("(s)", ("en",)),
        None,
        Gio.DBusCallFlags.NONE,
        5000,
        None,
    )
    metrics_payload = json.loads(metrics_raw.unpack()[0])
    assert isinstance(metrics_payload.get("metrics"), list), metrics_payload

    try:
        conn.call_sync(
            BUS,
            tech_path,
            DEV,
            "SetControl",
            GLib.Variant("(ssbs)", ("mode", '"off"', True, "en")),
            None,
            Gio.DBusCallFlags.NONE,
            5000,
            None,
        )
        raise AssertionError("expected SetControl on degraded device to fail with PRECONDITION_FAILED")
    except GLib.Error as err:
        remote_err = Gio.DBusError.get_remote_error(err)
        assert remote_err == "io.github.open_audioctl.Error.PRECONDITION_FAILED", (
            remote_err,
            err.message,
        )

    sony_raw = conn.call_sync(
        BUS,
        sony_path,
        DEV,
        "GetOverview",
        GLib.Variant("(s)", ("en",)),
        None,
        Gio.DBusCallFlags.NONE,
        5000,
        None,
    )
    sony_ov = json.loads(sony_raw.unpack()[0])
    assert sony_ov["connected"] is True, sony_ov
    assert not any(
        n.get("id") == "system.driver_degraded" for n in sony_ov.get("notices", [])
    ), sony_ov
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
