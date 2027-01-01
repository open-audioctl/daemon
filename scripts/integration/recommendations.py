#!/usr/bin/env python3
"""Check Recommendations1 and both suggest views against isolated packaged drivers."""

import fcntl
import json
import signal
import subprocess
import sys
import time
from pathlib import Path

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib

BUS = "io.github.open_audioctl.Daemon"
ROOT = "/io/github/open_audioctl"
MANAGER = "io.github.open_audioctl.Manager1"
DEVICE = "io.github.open_audioctl.Device1"
RECOMMENDATIONS = "io.github.open_audioctl.Recommendations1"

# Independent expectations for candidates.json plus extra-candidates.json. Technics and
# Soundcore have no PipeWire card. Only one Razer entry can come from the composite USB device.
MODELS = (
    ("razer/hammerhead-v3-hyperspeed", "usb_hid", "dongle"),
    ("sony/wh-1000xm6", "bluetooth", "headset"),
    ("soundcore/vr-p10", "usb_hid", "dongle"),
    ("technics/eah-az100", "bluetooth", "headset"),
)
MISSING = ("missing", "driver_missing")
BOUND = ("bound", "ready")
BUSY = ("busy", "active_job")
FAILED = ("error", "launch_failed")
SCENARIOS = {
    "missing": {"default": MISSING},
    "sony": {"default": MISSING, "sony": BOUND},
    "all": {},
    "removed": {"sony": MISSING},
    "conflict": {"sony": ("conflict", "other_owner")},
    "crashed": {"technics": ("error", "driver_crashed")},
}


class Client:
    """Use one real bus sender across subscription, firmware actions and refreshes."""

    def __init__(self, cli: str, fixtures: Path) -> None:
        self.conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.cli = cli
        candidates = json.loads((fixtures / "candidates.json").read_text(encoding="utf-8"))
        self.private = {str(fixtures.parent), "/sys/", "/dev/", ROOT}
        for candidate in candidates:
            self.private.add(candidate["endpointId"])
            transport = candidate["transport"]
            for key in ("address", "serial", "sysfsPort", "path"):
                if transport.get(key):
                    self.private.add(transport[key])

    def call(
        self, interface: str, method: str, args: GLib.Variant | None = None, path: str = ROOT
    ) -> tuple:
        """Call the fixture owner without activating an absent service."""
        return self.conn.call_sync(
            BUS, path, interface, method, args, None, Gio.DBusCallFlags.NO_AUTO_START, 10000, None
        ).unpack()

    def properties(self, interface: str = MANAGER, path: str = ROOT) -> dict:
        """Get a current view of the existing manager or device interface."""
        return self.call(
            "org.freedesktop.DBus.Properties", "GetAll", GLib.Variant("(s)", (interface,)), path
        )[0]

    def snapshot(self) -> dict:
        """Read the public snapshot and reject extra fields carrying private data."""
        (raw,) = self.call(RECOMMENDATIONS, "GetRecommendations")
        data = json.loads(raw)
        assert data.keys() == {"schemaVersion", "ready", "revision", "recommendations"}
        assert type(data["schemaVersion"]) is int and data["schemaVersion"] == 1
        assert type(data["revision"]) is int and 0 <= data["revision"] < 2**64
        assert type(data["ready"]) is bool
        if not data["ready"]:
            assert data["revision"] == 0 and data["recommendations"] == []
        return data

    def check(self, default: tuple[str, str] = BOUND, **overrides: tuple[str, str]) -> int:
        """Require exact catalog entries, CLI parity and safe local device hints."""
        data = self.snapshot()
        assert data["ready"] and data["revision"] >= 1, "discovery did not complete"
        manager = self.properties()
        assert manager["ApiVersion"] == "1.0"
        paths = manager["DevicePaths"]
        raw = subprocess.check_output([self.cli, "suggest", "--json"], text=True, timeout=10)
        human = subprocess.check_output([self.cli, "suggest"], text=True, timeout=10)
        assert not any(token in human or token in raw for token in self.private), "private suggestion data"
        assert json.loads(raw) == data, "suggest --json differs from GetRecommendations"
        for entry, (model, transport, role), line in zip(
            data["recommendations"], MODELS, human.splitlines(), strict=True
        ):
            driver = model.split("/")[0]
            state, reason = overrides.get(driver, default)
            expected: dict[str, str | int] = {
                "modelId": model,
                "driverId": driver,
                "transport": transport,
                "role": role,
                "state": state,
                "reason": reason,
            }
            if "deviceKey" in entry:
                index = entry["deviceKey"]
                assert type(index) is int and 0 <= index < len(paths), f"invalid hint for {model}"
                if state in ("bound", "busy"):
                    assert self.properties(DEVICE, paths[index])["DriverId"] == driver
                expected["deviceKey"] = index
            assert entry == expected, f"expected {model} {state}/{reason}, got {entry.get('reason')}"
            assert all(value in line for value in (model, transport, role, state, reason)), (
                f"suggest missing details for {model}"
            )
        return data["revision"]

    def wait_for_sony(self, reason: str) -> None:
        """Observe asynchronous job completion or a watcher update without forcing a refresh."""
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            entries = self.snapshot()["recommendations"]
            if any(e["driverId"] == "sony" and e["reason"] == reason for e in entries):
                return
            time.sleep(0.05)
        raise AssertionError(f"Sony never reached {reason}")


def replace_manifest(path: Path, text: str) -> None:
    """Publish one coherent replacement to the running manifest watcher."""
    staged = path.with_suffix(".tmp")
    staged.write_text(text, encoding="utf-8")
    staged.chmod(0o644)
    staged.replace(path)


def check_transitions(client: Client, sony: str, binaries: Path, manifests: Path, vendor: Path) -> None:
    """Exercise deferred upgrades, startup errors and diff-only signal delivery."""
    manifest = manifests / "sony.toml"
    original = manifest.read_text(encoding="utf-8")
    broken = binaries / "broken-sony"
    broken.write_text("#!/bin/sh\nexit 42\n", encoding="utf-8")
    broken.chmod(0o755)

    def replacement(executable: Path) -> str:
        return f'''schema_version = 1
contract_version = "1.0"
driver_id = "sony"
exec = {json.dumps(str(executable))}
[[match]]
transport = "bluetooth"
name_prefixes = ["WH-1000XM6"]
'''

    signals: list[tuple] = []

    def on_signal(
        _conn: Gio.DBusConnection, _sender: str, _path: str, _iface: str,
        _name: str, params: GLib.Variant,
    ) -> None:
        signals.append(params.unpack())

    def expect_signals(count: int) -> None:
        # Refresh replies follow the daemon's sync acknowledgement. Drain queued callbacks
        # on this same connection, including any extra signals from unchanged rescans.
        context = GLib.MainContext.default()
        while context.iteration(False):
            pass
        assert len(signals) == count and all(args == () for args in signals), (
            f"expected {count} empty change signals, got {len(signals)}"
        )
        signals.clear()

    client.conn.signal_subscribe(
        BUS, RECOMMENDATIONS, "RecommendationsChanged", ROOT, None,
        Gio.DBusSignalFlags.NONE, on_signal,
    )
    client.call(MANAGER, "Refresh")
    before = client.properties()
    initial = client.check()
    expect_signals(0)

    # The offline download fails immediately. Hold a Linux write lease on a regular
    # local file so the real fixture driver's background open waits until we close it.
    # Its invalid bytes cannot pass image verification. Closing the fd also releases
    # the lease on assertion failure, without relying on process timing or a sleep.
    image = binaries / "invalid-image.bin"
    signal.signal(signal.SIGIO, signal.SIG_IGN)
    with image.open("xb") as stream:
        stream.write(b"invalid")
        stream.flush()
        fcntl.fcntl(stream, fcntl.F_SETLEASE, fcntl.F_WRLCK)
        args = ("install_firmware", json.dumps({"localFile": str(image)}), True, "en")
        client.call(DEVICE, "InvokeAction", GLib.Variant("(ssbs)", args), sony)
        busy = client.check(sony=BUSY)
        assert busy > initial
        replace_manifest(manifest, replacement(broken))
        client.call(MANAGER, "Refresh")
        assert client.check(sony=BUSY) == busy
        assert client.properties() == before
        expect_signals(1)
        client.call(DEVICE, "CloseSession", None, sony)

    client.wait_for_sony("launch_failed")
    client.call(MANAGER, "Refresh")
    failed = client.check(sony=FAILED)
    assert failed > busy
    fallback = client.properties()
    assert fallback["InstalledDrivers"] == before["InstalledDrivers"]
    assert sony not in fallback["DevicePaths"]
    expect_signals(failed - busy)

    # A different real driver's hello is incompatible. Only the diagnostic changes,
    # with identical InstalledDrivers and DevicePaths. The watcher must deliver it.
    replace_manifest(manifest, replacement(binaries / "open-audioctl-driver-technics"))
    client.wait_for_sony("incompatible")
    incompatible = client.check(sony=("error", "incompatible"))
    assert incompatible > failed and client.properties() == fallback
    client.call(MANAGER, "Refresh")
    assert client.check(sony=("error", "incompatible")) == incompatible
    expect_signals(1)
    client.call(MANAGER, "Refresh")
    assert client.snapshot()["revision"] == incompatible
    expect_signals(0)

    # The lower-priority working package cannot win over a valid user override.
    packaged = vendor / manifest.name
    replace_manifest(packaged, original)
    client.call(MANAGER, "Refresh")
    client.check(sony=("conflict", "user_override"))
    assert client.properties() == fallback
    expect_signals(1)
    packaged.unlink()
    replace_manifest(manifest, replacement(binaries / "absent-sony"))
    client.call(MANAGER, "Refresh")
    client.check(sony=("error", "binary_unavailable"))
    replace_manifest(manifest, 'driver_id = "sony"\n')
    client.call(MANAGER, "Refresh")
    client.check(sony=("error", "invalid_manifest"))
    replace_manifest(manifest, original)
    client.wait_for_sony("ready")
    client.call(MANAGER, "Refresh")
    client.check()
    assert client.properties() == before


def main() -> None:
    """Run one verification stage inside verify-integration.sh's private session."""
    cli, fixtures, stage, *args = sys.argv[1:]
    client = Client(cli, Path(fixtures))
    if stage == "transitions":
        check_transitions(client, args[0], Path(args[1]), Path(args[2]), Path(args[3]))
        return
    if stage == "missing":
        client.wait_for_sony("driver_missing")
    if stage in ("sony", "all"):
        expected = ["sony"] if stage == "sony" else ["razer", "sony", "soundcore", "technics"]
        assert sorted(client.properties()["InstalledDrivers"]) == expected
    client.check(**SCENARIOS[stage])
    if stage in ("missing", "removed"):
        devices = json.loads(subprocess.check_output([cli, "list", "--json"], timeout=10))
        owners = [d["driverId"] for d in devices if d["address"] == "10:20:30:40:50:60"]
        assert owners == ["system"], "expected exactly one system fallback for Sony"


if __name__ == "__main__":
    main()
