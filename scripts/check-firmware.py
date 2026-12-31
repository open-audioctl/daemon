#!/usr/bin/env python3
"""Check whether open-audioctld currently has an active firmware update job on session D-Bus."""

import json
import subprocess
import sys

BUS = "io.github.open_audioctl.Daemon"
ROOT = "/io/github/open_audioctl"
MGR = "io.github.open_audioctl.Manager1"
DEV = "io.github.open_audioctl.Device1"


def busctl_json(*args: str):
    proc = subprocess.run(
        ["busctl", "--user", *args, "--json=short"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0 or not proc.stdout.strip():
        return None
    try:
        return json.loads(proc.stdout)
    except json.JSONDecodeError:
        return None


def main() -> int:
    paths_resp = busctl_json("get-property", BUS, ROOT, MGR, "DevicePaths")
    if not isinstance(paths_resp, dict):
        return 0

    for dev_path in paths_resp.get("data") or []:
        ov_resp = busctl_json("call", BUS, dev_path, DEV, "GetOverview", "s", "en")
        if not isinstance(ov_resp, dict) or not ov_resp.get("data"):
            continue
        try:
            ov = json.loads(ov_resp["data"][0])
        except (TypeError, json.JSONDecodeError):
            continue

        dev_id = ov.get("deviceId") or dev_path
        for ctrl in ov.get("quickControls") or []:
            if ctrl.get("kind") == "progress" and ctrl.get("state") == "running":
                print(
                    f"error: active firmware update in progress on open-audioctld "
                    f"(device={dev_id}, control={ctrl.get('id', '?')}); "
                    f"deferring switch until terminal state",
                    file=sys.stderr,
                )
                return 1

        candidate_sections: list[str] = []
        seen: set[str] = set()

        def add_section(sec_id: object) -> None:
            if isinstance(sec_id, str) and sec_id and sec_id not in seen:
                seen.add(sec_id)
                candidate_sections.append(sec_id)

        for notice in ov.get("notices") or []:
            if notice.get("category") == "operation":
                for act in notice.get("actions") or []:
                    add_section(act.get("sectionId"))

        for sec in ov.get("sections") or []:
            sec_id = sec.get("id")
            if not isinstance(sec_id, str):
                continue
            low = sec_id.lower()
            if (
                low == "firmware"
                or "firmware" in low
                or "update" in low
                or sec.get("refreshActionId")
                or sec.get("badge")
            ):
                add_section(sec_id)

        for sec_id in candidate_sections:
            sec_resp = busctl_json("call", BUS, dev_path, DEV, "ReadSection", "ss", sec_id, "en")
            if not isinstance(sec_resp, dict) or not sec_resp.get("data"):
                continue
            try:
                sec_snap = json.loads(sec_resp["data"][0])
            except (TypeError, json.JSONDecodeError):
                continue
            for group in sec_snap.get("groups") or []:
                for ctrl in group.get("controls") or []:
                    if ctrl.get("kind") == "progress" and ctrl.get("state") == "running":
                        print(
                            f"error: active firmware update in progress on open-audioctld "
                            f"(device={dev_id}, section={sec_id}, control={ctrl.get('id', '?')}); "
                            f"deferring switch until terminal state",
                            file=sys.stderr,
                        )
                        return 1

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
