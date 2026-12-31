#!/usr/bin/env python3
"""Verify live D-Bus introspection XML matches the contract XML specification."""

import json
import pathlib
import subprocess
import sys
import xml.etree.ElementTree as ET


def extract_members(iface_el: ET.Element):
    methods = {}
    for m in iface_el.findall("method"):
        args = [
            (a.attrib.get("direction", "in"), a.attrib["type"])
            for a in m.findall("arg")
        ]
        methods[m.attrib["name"]] = args
    props = {}
    for p in iface_el.findall("property"):
        props[p.attrib["name"]] = (p.attrib["type"], p.attrib["access"])
    signals = {}
    for s in iface_el.findall("signal"):
        args = [a.attrib["type"] for a in s.findall("arg")]
        signals[s.attrib["name"]] = args
    return methods, props, signals


def main() -> int:
    if len(sys.argv) < 3 or len(sys.argv) > 4:
        raise SystemExit("Usage: introspection.py <obj_path> <spec_xml> [require_obj_mgr=0|1]")

    obj_path = sys.argv[1]
    spec_path = pathlib.Path(sys.argv[2])
    require_obj_mgr = len(sys.argv) == 4 and sys.argv[3] == "1"

    raw = subprocess.check_output(
        [
            "busctl",
            "--user",
            "call",
            "io.github.open_audioctl.Daemon",
            obj_path,
            "org.freedesktop.DBus.Introspectable",
            "Introspect",
            "--json=short",
        ],
        text=True,
    )
    live_xml = json.loads(raw)["data"][0]
    live_root = ET.fromstring(live_xml)
    spec_root = ET.fromstring(spec_path.read_text(encoding="utf-8"))

    live_ifaces = {el.attrib["name"]: el for el in live_root.findall("interface")}
    if require_obj_mgr and "org.freedesktop.DBus.ObjectManager" not in live_ifaces:
        raise AssertionError(
            f"missing org.freedesktop.DBus.ObjectManager on {obj_path}: {sorted(live_ifaces)}"
        )

    for spec_iface in spec_root.findall("interface"):
        name = spec_iface.attrib["name"]
        if name not in live_ifaces:
            raise AssertionError(f"missing interface {name} on {obj_path}")
        spec_m, spec_p, spec_s = extract_members(spec_iface)
        live_m, live_p, live_s = extract_members(live_ifaces[name])
        if live_m != spec_m:
            raise AssertionError(f"{name} methods mismatch:\n  live={live_m}\n  spec={spec_m}")
        if live_p != spec_p:
            raise AssertionError(f"{name} properties mismatch:\n  live={live_p}\n  spec={spec_p}")
        if live_s != spec_s:
            raise AssertionError(f"{name} signals mismatch:\n  live={live_s}\n  spec={spec_s}")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
