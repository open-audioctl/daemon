#!/usr/bin/env python3
"""Minimal mock rival driver installed ONLY into the integration sandbox to trigger endpoint conflicts."""

import json
import sys


def main() -> int:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        req = json.loads(line)
        req_id = req["id"]
        method = req["method"]
        params = req.get("params") or {}
        if method == "hello":
            res = {"driverId": "rival", "contractVersion": "1.0", "rpcVersion": "1.0"}
        elif method == "probe":
            devices = []
            for cand in params.get("candidates", []):
                if cand.get("endpointId") == "bt:10:20:30:40:50:60":
                    devices.append(
                        {
                            "descriptor": {
                                "id": "rival:wh-1000xm6:10-20-30-40-50-60",
                                "driverId": "rival",
                                "kind": "headphones",
                                "vendor": "rival",
                                "model": "wh-1000xm6",
                                "displayName": "Rival WH-1000XM6",
                                "address": "10:20:30:40:50:60",
                                "visual": {"themeIcon": "audio-headphones"},
                            },
                            "endpointIds": ["bt:10:20:30:40:50:60"],
                            "background": False,
                        }
                    )
            res = {"devices": devices}
        elif method == "shutdown":
            res = {"bye": True}
            print(json.dumps({"rpcVersion": "1.0", "id": req_id, "result": res}), flush=True)
            break
        else:
            print(
                json.dumps(
                    {
                        "rpcVersion": "1.0",
                        "id": req_id,
                        "error": {"code": "UNKNOWN_DEVICE", "message": "rival fixture"},
                    }
                ),
                flush=True,
            )
            continue
        print(json.dumps({"rpcVersion": "1.0", "id": req_id, "result": res}), flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
