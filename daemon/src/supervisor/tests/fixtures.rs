//! Fixture helpers and mock Python composite TWS driver for supervisor unit tests.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use serde_json::json;

use crate::audio::AudioCommandRunner;
use crate::discovery::DiscoveryMode;
use crate::registry::{ManifestRegistry, SearchDir};

use super::super::SupervisorConfig;

pub(super) const COMPOSITE_TWS_DRIVER_PY: &str = r#"#!/usr/bin/env python3
import json, os, sys

CLOSE_MARKER = os.environ.get("TEST_CLOSE_MARKER", "")
SHUTDOWN_MARKER = os.environ.get("TEST_SHUTDOWN_MARKER", "")
PROXY_MARKER = os.environ.get("TEST_PROXY_MARKER", "")
COMPLETE_FLAG = os.environ.get("TEST_COMPLETE_FLAG", "")
EMPTY_PROBE = os.environ.get("TEST_EMPTY_PROBE", "") == "1"
job_states = {}

if PROXY_MARKER:
    with open(PROXY_MARKER, "w", encoding="utf-8") as fh:
        fh.write(os.environ.get("OPEN_AUDIOCTL_PROXY", "<unset>") + "\n")

def send(req_id, result=None, error=None):
    msg = {"rpcVersion": "1.0", "id": req_id}
    if error is not None:
        msg["error"] = error
    else:
        msg["result"] = result
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()

def make_metrics():
    return [
        {
            "id": "battery_left",
            "kind": "battery",
            "shortLabel": "L",
            "label": "Left earbud",
            "valueText": "97%",
            "percent": 97,
            "state": "normal",
            "charging": False,
            "tooltip": "Left earbud: 97%",
        },
        {
            "id": "battery_right",
            "kind": "battery",
            "shortLabel": "R",
            "label": "Right earbud",
            "valueText": "—",
            "state": "unavailable",
            "tooltip": "Right earbud: unavailable",
        },
        {
            "id": "battery_case",
            "kind": "battery",
            "shortLabel": "Case",
            "label": "Charging case",
            "valueText": "—",
            "state": "unavailable",
            "tooltip": "Charging case: unavailable",
        },
    ]

def make_descriptor(did):
    return {
        "id": did,
        "driverId": "razer",
        "kind": "earbuds",
        "vendor": "razer",
        "model": "hammerhead-v3-hyperspeed",
        "displayName": "Razer Hammerhead V3 HyperSpeed",
        "address": "usb:1532:0a61",
        "visual": {"themeIcon": "audio-headphones"},
    }

def make_fw_section(did, locale):
    state = job_states.get(did, "idle")
    return {
        "schemaVersion": "1.0",
        "locale": locale,
        "deviceId": did,
        "sectionId": "firmware",
        "notices": [],
        "groups": [
            {
                "id": "fw_status",
                "title": "Firmware",
                "controls": [
                    {
                        "id": "fw_progress",
                        "kind": "progress",
                        "label": "Update",
                        "writable": False,
                        "state": state,
                        "stageTitle": "Flash",
                        "stepText": state,
                        "percent": 50 if state == "running" else 100,
                        "cancellable": False,
                    }
                ],
            }
        ],
    }

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    req_id = req["id"]
    method = req["method"]
    params = req["params"]

    if method == "hello":
        send(req_id, {"driverId": "razer", "contractVersion": "1.0", "rpcVersion": "1.0"})
    elif method == "probe":
        devs = []
        if not EMPTY_PROBE:
            for c in params.get("candidates", []):
                tr = c.get("transport", {})
                if tr.get("kind") == "usb_hid" and tr.get("vid") == 0x1532 and tr.get("pid") == 0x0a61:
                    serial = tr.get("serial") or "fixture01"
                    devs.append({
                        "descriptor": make_descriptor(f"razer:usb:1532:0a61:{serial}"),
                        "endpointIds": [c["endpointId"]],
                    })
        send(req_id, {"devices": devs})
    elif method == "get_overview":
        did = params["deviceId"]
        send(req_id, {
            "schemaVersion": "1.0",
            "locale": "en",
            "device": make_descriptor(did),
            "connected": True,
            "writable": True,
            "metrics": make_metrics(),
            "quickControls": [],
            "notices": [],
            "sections": [
                {
                    "id": "firmware",
                    "title": "Firmware",
                    "subtitle": "Updates",
                    "icon": "system-software-update",
                    "badge": False,
                }
            ],
        })
    elif method == "read_metrics":
        send(req_id, {"metrics": make_metrics()})
    elif method == "read_section":
        did = params["deviceId"]
        sec_id = params["sectionId"]
        serial = did.rsplit(":", 1)[-1]
        per_dev_flag = f"{COMPLETE_FLAG}.{serial}" if COMPLETE_FLAG else ""
        if COMPLETE_FLAG and (os.path.exists(COMPLETE_FLAG) or (per_dev_flag and os.path.exists(per_dev_flag))):
            job_states[did] = "completed"
        if sec_id == "bad_identity":
            bad = make_fw_section("razer:wrong-id", "en")
            send(req_id, bad)
        elif sec_id == "firmware":
            send(req_id, make_fw_section(did, "en"))
        else:
            send(req_id, error={"code": "UNKNOWN_SECTION", "message": "unknown"})
    elif method == "invoke_action":
        did = params["deviceId"]
        act = params["actionId"]
        if act == "start_job":
            job_states[did] = "running"
            send(req_id, make_fw_section(did, "en"))
        elif act == "finish_job":
            job_states[did] = "completed"
            send(req_id, make_fw_section(did, "en"))
        else:
            send(req_id, error={"code": "UNKNOWN_CONTROL", "message": "unknown action"})
    elif method == "close_session":
        if CLOSE_MARKER:
            with open(CLOSE_MARKER, "a", encoding="utf-8") as fh:
                fh.write(params["deviceId"] + "\n")
        send(req_id, {"closed": True})
    elif method == "shutdown":
        if SHUTDOWN_MARKER:
            with open(SHUTDOWN_MARKER, "w", encoding="utf-8") as fh:
                fh.write("shutdown\n")
        send(req_id, {"bye": True})
        break
    else:
        send(req_id, error={"code": "INVALID_ARGS", "message": "unsupported"})
"#;

fn make_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "open-audioctl-sup-test-{tag}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("chmod");
    dir
}

pub(super) fn setup_razer_fixture(tag: &str) -> (PathBuf, SupervisorConfig, PathBuf) {
    setup_razer_fixture_with_second(tag, false)
}

pub(super) fn setup_razer_fixture_with_second(
    tag: &str,
    include_second: bool,
) -> (PathBuf, SupervisorConfig, PathBuf) {
    let root = make_temp_dir(tag);
    let share_dir = root.join("share/open-audioctl/drivers");
    let lib_dir = root.join("lib/open-audioctl/drivers");
    let fixture_dir = root.join("fixtures");
    fs::create_dir_all(&share_dir).expect("mkdir share");
    fs::create_dir_all(&lib_dir).expect("mkdir lib");
    fs::create_dir_all(&fixture_dir).expect("mkdir fixtures");
    fs::set_permissions(&lib_dir, fs::Permissions::from_mode(0o755)).expect("chmod lib");

    let close_marker = root.join("closed.txt");
    let script = root.join("driver.py");
    fs::write(&script, COMPOSITE_TWS_DRIVER_PY).expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod py");

    let shutdown_marker = root.join("shutdown.txt");
    let proxy_marker = root.join("proxy_env.txt");
    let complete_flag = root.join("complete.flag");
    let wrapper = lib_dir.join("open-audioctl-driver-razer");
    let body = format!(
        "#!/bin/sh\nexport TEST_CLOSE_MARKER=\"{}\"\nexport TEST_SHUTDOWN_MARKER=\"{}\"\nexport TEST_PROXY_MARKER=\"{}\"\nexport TEST_COMPLETE_FLAG=\"{}\"\nexec python3 \"{}\" \"$@\"\n",
        close_marker.display(),
        shutdown_marker.display(),
        proxy_marker.display(),
        complete_flag.display(),
        script.display()
    );
    fs::write(&wrapper, body).expect("write wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");

    let manifest = format!(
        "schema_version = 1\n\
         driver_id = \"razer\"\n\
         contract_version = \"1.0\"\n\
         exec = \"{}\"\n\
         [[match]]\n\
         transport = \"usb_hid\"\n\
         vid = \"0x1532\"\n\
         pids = [\"0x0a61\"]\n",
        wrapper.display()
    );
    let mf_path = share_dir.join("razer.toml");
    fs::write(&mf_path, manifest).expect("write manifest");
    fs::set_permissions(&mf_path, fs::Permissions::from_mode(0o644)).expect("chmod manifest");

    write_razer_fixture_files(&fixture_dir, include_second);

    // Pre-seed tws-battery.json under legacy USB address "usb:1532:0a61".
    let tws_cache_path = root.join("state/tws-battery.json");
    fs::create_dir_all(tws_cache_path.parent().expect("parent")).expect("mkdir state");
    fs::write(
        &tws_cache_path,
        serde_json::to_string_pretty(&json!({
            "usb:1532:0a61": {
                "left": 80,
                "right": 84,
                "case": 62,
                "leftCharging": false,
                "rightCharging": false,
                "caseCharging": true
            }
        }))
        .expect("tws json"),
    )
    .expect("write tws cache");

    let config = SupervisorConfig {
        discovery_mode: DiscoveryMode::FixtureDir(fixture_dir.clone()),
        registry: ManifestRegistry::with_dirs(vec![SearchDir {
            manifest_dir: share_dir,
            allowed_exec_dir: lib_dir,
        }]),
        audio_runner: AudioCommandRunner::FixtureDir(fixture_dir),
        tws_cache_path: Some(tws_cache_path),
        proxy_config_path: Some(root.join("config/daemon.toml")),
        initial_proxy: None,
    };
    (root, config, close_marker)
}

fn write_razer_fixture_files(fixture_dir: &Path, include_second: bool) {
    write_candidates_fixture(fixture_dir, include_second);
    write_pw_dump_fixture(fixture_dir);
}

fn write_candidates_fixture(fixture_dir: &Path, include_second: bool) {
    let mut candidates = vec![
        json!({
            "endpointId": "usb_hid:1532:0a61:fixture01:if3",
            "transport": {
                "kind": "usb_hid",
                "address": "usb:1532:0a61",
                "vid": 0x1532,
                "pid": 0x0a61,
                "serial": "fixture01",
                "sysfsPort": "1-2.1",
                "interfaceNumber": 3,
                "usagePages": [0xff00],
                "product": "Razer Hammerhead V3 HyperSpeed",
                "path": "/dev/null"
            }
        }),
        json!({
            "endpointId": "usb_control:1532:0a61:fixture01:if0",
            "transport": {
                "kind": "usb_control",
                "address": "usb:1532:0a61",
                "vid": 0x1532,
                "pid": 0x0a61,
                "serial": "fixture01",
                "sysfsPort": "1-2.1",
                "interfaceNumber": 0,
                "product": "Razer Hammerhead V3 HyperSpeed",
                "path": "/sys/bus/usb/devices/1-2.1:1.0"
            }
        }),
    ];
    if include_second {
        candidates.push(json!({
            "endpointId": "usb_hid:1532:0a61:fixture02:if3",
            "transport": {
                "kind": "usb_hid",
                "address": "usb:1532:0a61",
                "vid": 0x1532,
                "pid": 0x0a61,
                "serial": "fixture02",
                "sysfsPort": "1-2.2",
                "interfaceNumber": 3,
                "usagePages": [0xff00],
                "product": "Razer Hammerhead V3 HyperSpeed",
                "path": "/dev/null"
            }
        }));
    }
    fs::write(
        fixture_dir.join("candidates.json"),
        serde_json::to_string_pretty(&candidates).expect("json"),
    )
    .expect("write candidates");
}

fn write_pw_dump_fixture(fixture_dir: &Path) {
    let pw_dump = json!([
        {
            "id": 200,
            "type": "PipeWire:Interface:Device",
            "info": {
                "props": {
                    "device.vendor.id": "0x1532",
                    "device.product.id": "0x0a61",
                    "device.serial": "fixture01",
                    "device.name": "alsa_card.usb-Razer_Hammerhead-00",
                    "device.description": "Razer Hammerhead V3 HyperSpeed"
                },
                "params": {
                    "Profile": [{"name": "output:analog-stereo+input:mono-fallback", "description": "Analog Stereo + Mic"}],
                    "EnumProfile": [{"name": "output:analog-stereo+input:mono-fallback", "description": "Analog Stereo + Mic", "classes": [["Audio/Sink", 1], ["Audio/Source", 1]]}]
                }
            }
        },
        {
            "id": 201,
            "type": "PipeWire:Interface:Node",
            "info": {
                "state": "idle",
                "props": {
                    "device.id": 200,
                    "media.class": "Audio/Sink",
                    "node.name": "alsa_output.usb-Razer_Hammerhead-00.analog-stereo",
                    "object.serial": 2001
                },
                "params": {"Format": [{"rate": 48_000, "format": "S16LE"}]}
            }
        },
        {
            "id": 202,
            "type": "PipeWire:Interface:Node",
            "info": {
                "state": "idle",
                "props": {
                    "device.id": 200,
                    "media.class": "Audio/Source",
                    "node.name": "alsa_input.usb-Razer_Hammerhead-00.mono-fallback",
                    "object.serial": 2002
                },
                "params": {"Format": [{"rate": 48_000, "format": "S16LE"}]}
            }
        }
    ]);
    fs::write(
        fixture_dir.join("pw-dump.json"),
        serde_json::to_string_pretty(&pw_dump).expect("pw json"),
    )
    .expect("write pw-dump");
}
