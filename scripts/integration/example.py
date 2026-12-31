#!/usr/bin/env python3
"""Verify packaged open-audioctl-driver-example D-Bus flows and Manager1.GetAsset."""

import json
import subprocess
import sys

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

BUS = "io.github.open_audioctl.Daemon"
ROOT = "/io/github/open_audioctl"
MGR = "io.github.open_audioctl.Manager1"
DEV = "io.github.open_audioctl.Device1"


def main() -> int:
    if len(sys.argv) != 2:
        raise SystemExit("Usage: example.py <example_device_path>")

    path = sys.argv[1]
    conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)

    def call_dev(method, params):
        res = conn.call_sync(
            BUS, path, DEV, method, params, None, Gio.DBusCallFlags.NONE, 5000, None
        )
        return json.loads(res.unpack()[0])

    def call_fail(obj_path, iface, method, params):
        try:
            conn.call_sync(
                BUS, obj_path, iface, method, params, None, Gio.DBusCallFlags.NONE, 5000, None
            )
            raise AssertionError(f"expected failure for {iface}.{method}")
        except GLib.Error as err:
            return Gio.DBusError.get_remote_error(err), err.message

    def gain_of(snap):
        ctrls = snap.get("quickControls") or [
            c for g in snap.get("groups", []) for c in g.get("controls", [])
        ]
        vals = [c["value"] for c in ctrls if c["id"] == "gain"]
        return vals[0] if vals else None

    # Locale resolution check
    ov_ru = call_dev("GetOverview", GLib.Variant("(s)", ("ru_RU.UTF-8",)))
    ov_zz = call_dev("GetOverview", GLib.Variant("(s)", ("zz_ZZ",)))
    assert ov_ru["locale"] == "ru", ov_ru["locale"]
    assert ov_zz["locale"] == "en", ov_zz["locale"]

    # Set gain=24
    after_24 = call_dev("SetControl", GLib.Variant("(ssbs)", ("gain", "24", False, "en")))
    assert gain_of(after_24) == 24, after_24

    # Out-of-range gain=99 rejected with INVALID_ARGS and gain stays 24
    err_name_99, err_msg_99 = call_fail(
        path, DEV, "SetControl", GLib.Variant("(ssbs)", ("gain", "99", False, "en"))
    )
    assert err_name_99 == "io.github.open_audioctl.Error.INVALID_ARGS", (err_name_99, err_msg_99)
    assert gain_of(call_dev("ReadSection", GLib.Variant("(ss)", ("mic", "en")))) == 24

    # Unconfirmed factory_reset rejected with CONFIRMATION_REQUIRED and gain stays 24
    err_name_rst, err_msg_rst = call_fail(
        path, DEV, "InvokeAction", GLib.Variant("(ssbs)", ("factory_reset", "{}", False, "en"))
    )
    assert err_name_rst == "io.github.open_audioctl.Error.CONFIRMATION_REQUIRED", (
        err_name_rst,
        err_msg_rst,
    )
    assert gain_of(call_dev("ReadSection", GLib.Variant("(ss)", ("mic", "en")))) == 24

    # Confirmed factory_reset restores gain=18
    after_rst = call_dev(
        "InvokeAction", GLib.Variant("(ssbs)", ("factory_reset", "{}", True, "en"))
    )
    assert gain_of(after_rst) == 18 or gain_of(
        call_dev("ReadSection", GLib.Variant("(ss)", ("mic", "en")))
    ) == 18
    conn.call_sync(BUS, path, DEV, "CloseSession", None, None, Gio.DBusCallFlags.NONE, 5000, None)

    # Manager1.GetAsset valid PNG and missing asset rejection
    asset_raw = subprocess.check_output(
        ["busctl", "--user", "call", BUS, ROOT, MGR, "GetAsset", "s", "example/studio-usb-mic", "--json=short"],
        text=True,
    )
    asset_data = json.loads(asset_raw)["data"]
    assert asset_data[0] == "image/png", asset_data[0]
    png_bytes = bytes(asset_data[1])
    assert png_bytes[:8] == b"\x89PNG\r\n\x1a\n", f"invalid PNG header: {png_bytes[:8]!r}"

    err_name_miss, err_msg_miss = call_fail(
        ROOT, MGR, "GetAsset", GLib.Variant("(s)", ("example/does-not-exist",))
    )
    assert err_name_miss == "io.github.open_audioctl.Error.INVALID_ARGS", (
        err_name_miss,
        err_msg_miss,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
