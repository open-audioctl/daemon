#!/usr/bin/env python3
"""Verify two concurrent long-lived D-Bus clients maintain locale isolation and session lifecycle."""

import json
import os
import subprocess
import sys
import time

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib


def main() -> int:
    if len(sys.argv) != 3:
        raise SystemExit("Usage: clients.py <device_path> <daemon_pid>")

    path, daemon_pid = sys.argv[1], sys.argv[2]
    bus_addr = os.environ["DBUS_SESSION_BUS_ADDRESS"]
    flags = (
        Gio.DBusConnectionFlags.AUTHENTICATION_CLIENT
        | Gio.DBusConnectionFlags.MESSAGE_BUS_CONNECTION
    )

    def open_conn():
        return Gio.DBusConnection.new_for_address_sync(bus_addr, flags, None, None)

    def call_dev(conn, method, params=None):
        res = conn.call_sync(
            "io.github.open_audioctl.Daemon",
            path,
            "io.github.open_audioctl.Device1",
            method,
            params,
            None,
            Gio.DBusCallFlags.NONE,
            10_000,
            None,
        )
        return res.unpack() if res is not None else ()

    conn_en = open_conn()
    conn_ru = open_conn()
    assert conn_en.get_unique_name() != conn_ru.get_unique_name()

    # Interleaved calls on two concurrent long-lived clients must keep locales strictly isolated.
    ov_en1 = json.loads(call_dev(conn_en, "GetOverview", GLib.Variant("(s)", ("en",)))[0])
    ov_ru1 = json.loads(call_dev(conn_ru, "GetOverview", GLib.Variant("(s)", ("ru_RU.UTF-8",)))[0])
    ov_en2 = json.loads(call_dev(conn_en, "GetOverview", GLib.Variant("(s)", ("en",)))[0])
    assert ov_en1["locale"] == "en", ov_en1["locale"]
    assert ov_ru1["locale"] == "ru", ov_ru1["locale"]
    assert ov_en2["locale"] == "en", ov_en2["locale"]

    # First client closes its session and disconnects; second client must keep working uninterrupted.
    call_dev(conn_en, "CloseSession")
    conn_en.close_sync(None)
    time.sleep(0.15)

    ov_ru2 = json.loads(call_dev(conn_ru, "GetOverview", GLib.Variant("(s)", ("ru_RU.UTF-8",)))[0])
    sec_ru = json.loads(call_dev(conn_ru, "ReadSection", GLib.Variant("(ss)", ("noise", "ru")))[0])
    assert ov_ru2["locale"] == "ru", ov_ru2["locale"]
    assert sec_ru["locale"] == "ru" and sec_ru["sectionId"] == "noise", sec_ru

    # Last client leaves; session closes cleanly and daemon stays ready for subsequent clients.
    call_dev(conn_ru, "CloseSession")
    conn_ru.close_sync(None)
    time.sleep(0.25)

    conn_reopen = open_conn()
    ov_reopen = json.loads(call_dev(conn_reopen, "GetOverview", GLib.Variant("(s)", ("en",)))[0])
    assert ov_reopen["locale"] == "en", ov_reopen["locale"]
    call_dev(conn_reopen, "CloseSession")
    conn_reopen.close_sync(None)

    children = (
        subprocess.check_output(
            ["pgrep", "-P", daemon_pid, "-f", "open-audioctl-driver-sony"],
            text=True,
        )
        .strip()
        .splitlines()
    )
    assert len(children) == 1, f"expected 1 sony driver process, got {children}"
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
