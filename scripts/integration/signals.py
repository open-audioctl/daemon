#!/usr/bin/env python3
"""Watch and assert D-Bus ObjectManager InterfacesAdded/InterfacesRemoved signals."""

import json
import pathlib
import signal
import sys
import time


def cmd_listen(log_path: pathlib.Path, ready_path: pathlib.Path) -> int:
    import gi

    gi.require_version("Gio", "2.0")
    from gi.repository import Gio, GLib

    conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    loop = GLib.MainLoop()

    def on_signal(_conn, _sender, _obj_path, _iface, sig_name, params):
        unpacked = params.unpack()
        obj = unpacked[0]
        if sig_name == "InterfacesAdded":
            ifaces = sorted(unpacked[1].keys())
        else:
            ifaces = sorted(unpacked[1])
        with log_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps({"signal": sig_name, "path": obj, "interfaces": ifaces}) + "\n")
            fh.flush()

    for sig in ("InterfacesAdded", "InterfacesRemoved"):
        conn.signal_subscribe(
            "io.github.open_audioctl.Daemon",
            "org.freedesktop.DBus.ObjectManager",
            sig,
            "/io/github/open_audioctl",
            None,
            Gio.DBusSignalFlags.NONE,
            on_signal,
        )

    def on_term(_signum, _frame):
        GLib.idle_add(loop.quit)

    signal.signal(signal.SIGTERM, on_term)
    signal.signal(signal.SIGINT, on_term)
    ready_path.write_text("ready\n", encoding="utf-8")
    loop.run()
    return 0


def cmd_assert(log_path: pathlib.Path, sig_name: str, target_path: str) -> int:
    deadline = time.monotonic() + 3.0
    while time.monotonic() < deadline:
        if log_path.exists():
            for line in log_path.read_text(encoding="utf-8").splitlines():
                if not line.strip():
                    continue
                ev = json.loads(line)
                if (
                    ev.get("signal") == sig_name
                    and ev.get("path") == target_path
                    and "io.github.open_audioctl.Device1" in (ev.get("interfaces") or [])
                ):
                    return 0
        time.sleep(0.05)

    content = log_path.read_text(encoding="utf-8") if log_path.exists() else "<empty>"
    raise SystemExit(
        f"error: expected ObjectManager {sig_name} for {target_path} with Device1, got:\n{content}"
    )


def main() -> int:
    if len(sys.argv) == 4 and sys.argv[1] == "listen":
        return cmd_listen(pathlib.Path(sys.argv[2]), pathlib.Path(sys.argv[3]))
    if len(sys.argv) == 5 and sys.argv[1] == "assert":
        return cmd_assert(pathlib.Path(sys.argv[2]), sys.argv[3], sys.argv[4])
    raise SystemExit(
        "Usage:\n"
        "  signals.py listen <log_path> <ready_path>\n"
        "  signals.py assert <log_path> <signal_name> <target_path>"
    )


if __name__ == "__main__":
    raise SystemExit(main())
