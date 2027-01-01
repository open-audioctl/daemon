//! End-to-end D-Bus `v1` integration test for `open-audioctld` inside an isolated `dbus-run-session`.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use futures_util::StreamExt;
use open_audioctl_conformance::{validate_device_snapshot_json, validate_section_snapshot_json};
use open_audioctl_contract::{
    DBUS_DEVICE_INTERFACE_V1, DBUS_MANAGER_INTERFACE_V1, DBUS_ROOT_PATH, DBUS_SERVICE_NAME,
};
use open_audioctl_daemon::audio::AudioCommandRunner;
use open_audioctl_daemon::discovery::DiscoveryMode;
use open_audioctl_daemon::registry::{ManifestRegistry, SearchDir};
use open_audioctl_daemon::run_daemon;
use open_audioctl_daemon::supervisor::SupervisorConfig;
use serde_json::{Value, json};
use tokio::sync::watch;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{Connection, Proxy};

const INNER_MARKER: &str = "OPEN_AUDIOCTL_DBUS_CONTRACT_INNER";

const MOCK_DRIVER_PY: &str = r#"#!/usr/bin/env python3
import base64
import json
import os
import sys

DRIVER_ID = os.environ.get("MOCK_DRIVER_ID", "mockdrv")
CLOSE_MARKER = os.environ.get("MOCK_CLOSE_MARKER", "")
SPAWN_MARKER = os.environ.get("MOCK_SPAWN_MARKER", "")

if SPAWN_MARKER:
    with open(SPAWN_MARKER, "w", encoding="utf-8") as fh:
        fh.write("spawned\n")

# Minimal valid 1x1 PNG
PNG_B64 = base64.b64encode(
    b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01"
    b"\x08\x06\x00\x00\x00\x1f\x15\xc4\x89\x00\x00\x00\nIDATx\x9cc`\x00\x00"
    b"\x00\x02\x00\x01\xe2!\xbc3\x00\x00\x00\x00IEND\xaeB`\x82"
).decode("ascii")

mode = "anc"
ambient_level = 15
last_checked = False


def reply(req_id, result=None, error=None):
    msg = {"rpcVersion": "1.0", "id": req_id}
    if error is not None:
        msg["error"] = error
    else:
        msg["result"] = result
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()


def is_ru(locale):
    return str(locale).lower().startswith("ru")


def make_descriptor(dev_id, addr):
    return {
        "id": dev_id,
        "driverId": DRIVER_ID,
        "kind": "headphones",
        "vendor": DRIVER_ID,
        "model": "test-xm",
        "displayName": "Mock Headset XM",
        "address": addr,
        "visual": {
            "themeIcon": "audio-headphones",
            "assetId": f"{DRIVER_ID}:hero",
        },
    }


def make_overview(dev_id, addr, locale):
    ru = is_ru(locale)
    return {
        "schemaVersion": "1.0",
        "locale": "ru" if ru else "en",
        "device": make_descriptor(dev_id, addr),
        "connected": True,
        "writable": True,
        "primaryChoiceId": "mode",
        "metrics": make_metrics(locale),
        "quickControls": [
            {
                "id": "mode",
                "kind": "choice",
                "label": "Шумоподавление" if ru else "Noise control",
                "writable": True,
                "confirm": {
                    "severity": "warning",
                    "text": "Подтвердите смену режима" if ru else "Confirm mode change",
                    "confirmLabel": "Применить" if ru else "Apply",
                    "cancelLabel": "Отмена" if ru else "Cancel",
                },
                "value": mode,
                "presentation": "segmented",
                "options": [
                    {"value": "anc", "label": "Шумодав" if ru else "ANC"},
                    {"value": "ambient", "label": "Прозрачность" if ru else "Ambient"},
                    {"value": "off", "label": "Выкл" if ru else "Off"},
                ],
            }
        ],
        "notices": [
            {
                "id": "update_notice",
                "severity": "info",
                "category": "update_available",
                "text": "Доступна проверка ПО" if ru else "Firmware check available",
                "actions": [
                    {
                        "actionId": "check_update",
                        "label": "Проверить" if ru else "Check now",
                    }
                ],
            }
        ],
        "sections": [
            {
                "id": "noise",
                "title": "Шумоподавление" if ru else "Noise Control",
                "subtitle": "Режим и прозрачность" if ru else "Mode and ambient level",
                "icon": "audio-headphones",
                "badge": False,
            }
        ],
    }


def make_metrics(locale):
    ru = is_ru(locale)
    return [
        {
            "id": "battery",
            "kind": "battery",
            "shortLabel": "Заряд" if ru else "Bat",
            "label": "Батарея" if ru else "Battery",
            "valueText": "75%",
            "percent": 75,
            "state": "normal",
            "charging": False,
            "tooltip": "Батарея: 75%" if ru else "Battery: 75%",
        }
    ]


def make_noise_section(dev_id, locale):
    ru = is_ru(locale)
    return {
        "schemaVersion": "1.0",
        "locale": "ru" if ru else "en",
        "deviceId": dev_id,
        "sectionId": "noise",
        "notices": [],
        "groups": [
            {
                "id": "noise_main",
                "title": "Режим" if ru else "Mode",
                "controls": [
                    {
                        "id": "mode",
                        "kind": "choice",
                        "label": "Шумоподавление" if ru else "Noise control",
                        "writable": True,
                        "confirm": {
                            "severity": "warning",
                            "text": "Подтвердите смену режима" if ru else "Confirm mode change",
                            "confirmLabel": "Применить" if ru else "Apply",
                            "cancelLabel": "Отмена" if ru else "Cancel",
                        },
                        "value": mode,
                        "presentation": "segmented",
                        "options": [
                            {"value": "anc", "label": "Шумодав" if ru else "ANC"},
                            {"value": "ambient", "label": "Прозрачность" if ru else "Ambient"},
                            {"value": "off", "label": "Выкл" if ru else "Off"},
                        ],
                    },
                    {
                        "id": "ambient_level",
                        "kind": "range",
                        "label": "Уровень прозрачности" if ru else "Ambient level",
                        "writable": True,
                        "value": ambient_level,
                        "min": 1,
                        "max": 20,
                        "step": 1,
                    },
                    {
                        "id": "check_update",
                        "kind": "action",
                        "label": "Проверка ПО" if ru else "Firmware check",
                        "writable": True,
                        "buttonLabel": "Проверить" if ru else "Check",
                        "emphasis": "normal",
                    },
                    {
                        "id": "checked_flag",
                        "kind": "text",
                        "label": "Статус проверки" if ru else "Check status",
                        "writable": False,
                        "value": "checked" if last_checked else "idle",
                    },
                ],
            }
        ],
    }


dev_id_map = {}

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    req_id = req["id"]
    method = req["method"]
    params = req["params"]

    if method == "hello":
        reply(req_id, {"driverId": DRIVER_ID, "contractVersion": "1.0", "rpcVersion": "1.0"})
    elif method == "probe":
        devices = []
        for c in params.get("candidates", []):
            tr = c.get("transport", {})
            if tr.get("kind") == "bluetooth":
                addr = tr["address"]
                did = f"{DRIVER_ID}:{addr}"
                dev_id_map[did] = addr
                devices.append({
                    "descriptor": make_descriptor(did, addr),
                    "endpointIds": [c["endpointId"]],
                })
        reply(req_id, {"devices": devices})
    elif method == "get_overview":
        did = params["deviceId"]
        reply(req_id, make_overview(did, dev_id_map[did], params["locale"]))
    elif method == "read_metrics":
        reply(req_id, {"metrics": make_metrics(params["locale"])})
    elif method == "read_section":
        did = params["deviceId"]
        if params["sectionId"] == "noise":
            reply(req_id, make_noise_section(did, params["locale"]))
        else:
            reply(req_id, error={"code": "UNKNOWN_SECTION", "message": "unknown section"})
    elif method == "set_control":
        did = params["deviceId"]
        cid = params["controlId"]
        val = params["value"]
        confirmed = params["confirmed"]
        if cid == "mode":
            if not confirmed:
                reply(req_id, error={"code": "CONFIRMATION_REQUIRED", "message": "confirmation required"})
            elif val in ("anc", "ambient", "off"):
                mode = val
                reply(req_id, make_noise_section(did, params["locale"]))
            else:
                reply(req_id, error={"code": "INVALID_ARGS", "message": "bad mode"})
        elif cid == "ambient_level":
            if isinstance(val, int) and 1 <= val <= 20:
                ambient_level = val
                reply(req_id, make_noise_section(did, params["locale"]))
            else:
                reply(req_id, error={"code": "INVALID_ARGS", "message": "bad level"})
        else:
            reply(req_id, error={"code": "UNKNOWN_CONTROL", "message": "unknown control"})
    elif method == "invoke_action":
        did = params["deviceId"]
        if params["actionId"] == "check_update":
            last_checked = True
            reply(req_id, make_noise_section(did, params["locale"]))
        else:
            reply(req_id, error={"code": "UNKNOWN_CONTROL", "message": "unknown action"})
    elif method == "get_asset":
        if params["assetId"] == f"{DRIVER_ID}:hero":
            reply(req_id, {"mimeType": "image/png", "data": PNG_B64})
        else:
            reply(req_id, error={"code": "INVALID_ARGS", "message": "unknown asset"})
    elif method == "close_session":
        if CLOSE_MARKER:
            with open(CLOSE_MARKER, "w", encoding="utf-8") as fh:
                fh.write(params["deviceId"] + "\n")
        reply(req_id, {"closed": True})
    elif method == "shutdown":
        reply(req_id, {"bye": True})
        break
    else:
        reply(req_id, error={"code": "INVALID_ARGS", "message": f"unknown method {method}"})
"#;

fn write_executable_wrapper(
    path: &Path,
    driver_id: &str,
    script_path: &Path,
    close_marker: Option<&Path>,
    spawn_marker: Option<&Path>,
) {
    let mut env_lines = format!("export MOCK_DRIVER_ID=\"{driver_id}\"\n");
    if let Some(m) = close_marker {
        let _ = writeln!(env_lines, "export MOCK_CLOSE_MARKER=\"{}\"", m.display());
    }
    if let Some(m) = spawn_marker {
        let _ = writeln!(env_lines, "export MOCK_SPAWN_MARKER=\"{}\"", m.display());
    }
    let body = format!(
        "#!/bin/sh\n{env_lines}exec python3 \"{}\" \"$@\"\n",
        script_path.display()
    );
    fs::write(path, body).expect("write wrapper");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");
}

fn write_bt_manifest(path: &Path, driver_id: &str, exec: &Path, modalias_prefix: &str) {
    let content = format!(
        "schema_version = 1\n\
         driver_id = \"{driver_id}\"\n\
         contract_version = \"1.0\"\n\
         exec = \"{}\"\n\
         [[match]]\n\
         transport = \"bluetooth\"\n\
         modalias_prefixes = [\"{modalias_prefix}\"]\n",
        exec.display()
    );
    fs::write(path, content).expect("write manifest");
    fs::set_permissions(path, fs::Permissions::from_mode(0o644)).expect("chmod manifest");
}

#[expect(
    clippy::too_many_lines,
    reason = "constructs isolated temp manifests, executable mock driver wrappers, candidates.json, and pw-dump.json fixtures"
)]
fn setup_fixture_env() -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("open-audioctl-dbus-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let share_dir = root.join("share/open-audioctl/drivers");
    let lib_dir = root.join("lib/open-audioctl/drivers");
    let fixture_dir = root.join("fixtures");
    fs::create_dir_all(&share_dir).expect("mkdir share");
    fs::create_dir_all(&lib_dir).expect("mkdir lib");
    fs::create_dir_all(&fixture_dir).expect("mkdir fixtures");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).expect("chmod root");
    fs::set_permissions(&lib_dir, fs::Permissions::from_mode(0o755)).expect("chmod lib");

    let script_path = root.join("mock_driver.py");
    fs::write(&script_path, MOCK_DRIVER_PY).expect("write mock driver py");
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).expect("chmod py");

    let close_marker = root.join("closed.txt");
    let idle_spawn_marker = root.join("idle_spawned.txt");

    let mock_bin = lib_dir.join("open-audioctl-driver-mockdrv");
    write_executable_wrapper(
        &mock_bin,
        "mockdrv",
        &script_path,
        Some(&close_marker),
        None,
    );
    write_bt_manifest(
        &share_dir.join("mockdrv.toml"),
        "mockdrv",
        &mock_bin,
        "bluetooth:v054Cp",
    );

    let idle_bin = lib_dir.join("open-audioctl-driver-idledrv");
    write_executable_wrapper(
        &idle_bin,
        "idledrv",
        &script_path,
        None,
        Some(&idle_spawn_marker),
    );
    write_bt_manifest(
        &share_dir.join("idledrv.toml"),
        "idledrv",
        &idle_bin,
        "bluetooth:v9999p",
    );

    // Candidates: one matched by mockdrv, one unclaimed system audio device.
    let candidates = json!([
        {
            "endpointId": "bt:AA:BB:CC:DD:EE:01",
            "transport": {
                "kind": "bluetooth",
                "address": "AA:BB:CC:DD:EE:01",
                "name": "Mock Headset XM",
                "modalias": "bluetooth:v054Cp0E00d0100",
                "connected": true,
                "paired": true,
                "blocked": false,
                "batteryPercent": 75
            }
        },
        {
            "endpointId": "bt:AA:BB:CC:DD:EE:02",
            "transport": {
                "kind": "bluetooth",
                "address": "AA:BB:CC:DD:EE:02",
                "name": "Plain Buds",
                "connected": true,
                "paired": true,
                "blocked": false,
                "batteryPercent": 65
            }
        }
    ]);
    fs::write(
        fixture_dir.join("candidates.json"),
        serde_json::to_string_pretty(&candidates).expect("json"),
    )
    .expect("write candidates");

    let pw_dump = json!([
        {
            "id": 42,
            "type": "PipeWire:Interface:Device",
            "info": {
                "props": {
                    "api.bluez5.address": "AA:BB:CC:DD:EE:01",
                    "device.name": "bluez_card.AA_BB_CC_DD_EE_01"
                },
                "params": {
                    "EnumProfile": [
                        {"name": "a2dp-sink", "description": "High Fidelity Playback (A2DP Sink, codec LDAC)", "classes": [["Audio/Sink", 1]]},
                        {"name": "headset-head-unit", "description": "Handsfree Head Unit (HFP)", "classes": [["Audio/Sink", 1], ["Audio/Source", 1]]}
                    ],
                    "Profile": [{"name": "a2dp-sink", "description": "High Fidelity Playback (A2DP Sink, codec LDAC)"}]
                }
            }
        },
        {
            "id": 43,
            "type": "PipeWire:Interface:Node",
            "info": {
                "state": "running",
                "props": {
                    "api.bluez5.address": "AA:BB:CC:DD:EE:01",
                    "device.id": 42,
                    "media.class": "Audio/Sink",
                    "node.name": "bluez_output.AA_BB_CC_DD_EE_01.1",
                    "api.bluez5.codec": "ldac",
                    "object.serial": 100
                },
                "params": {
                    "Format": [{"rate": 96_000, "format": "S24LE"}],
                    "PropInfo": [{
                        "id": "quality",
                        "description": "LDAC quality",
                        "labels": [0, "auto", 1, "hq", 2, "sq", 3, "mq"]
                    }],
                    "Props": [{"quality": 1}]
                }
            }
        },
        {
            "id": 50,
            "type": "PipeWire:Interface:Device",
            "info": {
                "props": {
                    "api.bluez5.address": "AA:BB:CC:DD:EE:02",
                    "device.name": "bluez_card.AA_BB_CC_DD_EE_02"
                },
                "params": {
                    "EnumProfile": [
                        {"name": "a2dp-sink", "description": "High Fidelity Playback (A2DP Sink, codec AAC)", "classes": [["Audio/Sink", 1]]}
                    ],
                    "Profile": [{"name": "a2dp-sink", "description": "High Fidelity Playback (A2DP Sink, codec AAC)"}]
                }
            }
        },
        {
            "id": 51,
            "type": "PipeWire:Interface:Node",
            "info": {
                "state": "idle",
                "props": {
                    "api.bluez5.address": "AA:BB:CC:DD:EE:02",
                    "device.id": 50,
                    "media.class": "Audio/Sink",
                    "node.name": "bluez_output.AA_BB_CC_DD_EE_02.1",
                    "api.bluez5.codec": "aac",
                    "object.serial": 200
                },
                "params": {
                    "Format": [{"rate": 48_000, "format": "S16LE"}]
                }
            }
        }
    ]);
    fs::write(
        fixture_dir.join("pw-dump.json"),
        serde_json::to_string_pretty(&pw_dump).expect("pw json"),
    )
    .expect("write pw-dump");

    (
        root,
        share_dir,
        lib_dir,
        fixture_dir,
        close_marker,
        idle_spawn_marker,
    )
}

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end D-Bus v1 scenario exercising ObjectManager, Manager1, Device1, locale isolation, schema conformance, CloseSession, and hot-install conflicts"
)]
#[test]
fn dbus_v1_full_lifecycle_schema_locales_confirm_and_conflicts() {
    if std::env::var_os(INNER_MARKER).is_none() {
        let iso =
            std::env::temp_dir().join(format!("open-audioctl-dbus-xdg-{}", std::process::id()));
        let data_dir = iso.join("data");
        let state_dir = iso.join("state");
        let config_dir = iso.join("config");
        fs::create_dir_all(&data_dir).expect("mkdir data");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        fs::create_dir_all(&config_dir).expect("mkdir config");
        let bus_conf = iso.join("session.conf");
        fs::write(
            &bus_conf,
            "<!DOCTYPE busconfig PUBLIC \"-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN\"\n \
             \"http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd\">\n\
             <busconfig>\n\
               <type>session</type>\n\
               <listen>unix:tmpdir=/tmp</listen>\n\
               <auth>EXTERNAL</auth>\n\
               <policy context=\"default\">\n\
                 <allow send_destination=\"*\" eavesdrop=\"true\"/>\n\
                 <allow eavesdrop=\"true\"/>\n\
                 <allow own=\"*\"/>\n\
               </policy>\n\
             </busconfig>\n",
        )
        .expect("write dbus session.conf");
        let exe = std::env::current_exe().expect("current exe");
        let status = Command::new("dbus-run-session")
            .arg("--config-file")
            .arg(&bus_conf)
            .arg("--")
            .args([
                exe.to_str().expect("utf8 path"),
                "--exact",
                "dbus_v1_full_lifecycle_schema_locales_confirm_and_conflicts",
                "--nocapture",
            ])
            .env(INNER_MARKER, "1")
            .env("HOME", &iso)
            .env("XDG_DATA_HOME", &data_dir)
            .env("XDG_DATA_DIRS", &data_dir)
            .env("XDG_STATE_HOME", &state_dir)
            .env("XDG_CONFIG_HOME", &config_dir)
            .status()
            .expect("run dbus-run-session");
        let _ = fs::remove_dir_all(&iso);
        assert!(status.success(), "isolated dbus contract test failed");
        return;
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async {
        let (root, share_dir, lib_dir, fixture_dir, close_marker, idle_spawn_marker) =
            setup_fixture_env();

        let daemon_toml = root.join("config/daemon.toml");
        let config = SupervisorConfig {
            discovery_mode: DiscoveryMode::FixtureDir(fixture_dir.clone()),
            registry: ManifestRegistry::with_dirs(vec![SearchDir {
                manifest_dir: share_dir.clone(),
                allowed_exec_dir: lib_dir.clone(),
            }]),
            audio_runner: AudioCommandRunner::FixtureDir(fixture_dir),
            tws_cache_path: Some(root.join("tws-battery.json")),
            proxy_config_path: Some(daemon_toml.clone()),
            initial_proxy: None,
        };

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let daemon_task = tokio::spawn(async move {
            run_daemon(config, shutdown_rx).await.expect("run_daemon");
        });

        // Wait briefly for D-Bus service name acquisition and initial probe.
        let conn_a = Connection::session().await.expect("client A session");
        let conn_b = Connection::session().await.expect("client B session");
        let mut ready = false;
        for _ in 0..40 {
            let mgr = Proxy::new(
                &conn_a,
                DBUS_SERVICE_NAME,
                DBUS_ROOT_PATH,
                DBUS_MANAGER_INTERFACE_V1,
            )
            .await
            .expect("mgr proxy");
            if let Ok(paths) = mgr
                .get_property::<Vec<OwnedObjectPath>>("DevicePaths")
                .await
                && paths.len() == 2
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(ready, "daemon did not publish 2 devices in time");

        // Unmatched driver MUST NOT have spawned any child process.
        assert!(
            !idle_spawn_marker.exists(),
            "unmatched driver should not be spawned"
        );

        let mgr = zbus::proxy::Builder::<Proxy<'_>>::new(&conn_a)
            .destination(DBUS_SERVICE_NAME)
            .expect("dest")
            .path(DBUS_ROOT_PATH)
            .expect("path")
            .interface(DBUS_MANAGER_INTERFACE_V1)
            .expect("iface")
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .expect("mgr proxy");

        assert_eq!(
            mgr.get_property::<String>("ApiVersion")
                .await
                .expect("ApiVersion"),
            "1.0"
        );
        let installed: Vec<String> = mgr
            .get_property("InstalledDrivers")
            .await
            .expect("InstalledDrivers");
        assert_eq!(installed, vec!["idledrv", "mockdrv"]);

        // Manager1.Proxy + Manager1.SetProxy contract: rejects invalid scheme, persists 0600,
        // redacts credentials, emits PropertiesChanged, and clears cleanly.
        assert_eq!(
            mgr.get_property::<String>("Proxy")
                .await
                .expect("initial Proxy"),
            ""
        );
        let bad_proxy = mgr
            .call::<_, _, ()>("SetProxy", &("ftp://alice:SuperSecret@127.0.0.1:21",))
            .await
            .expect_err("invalid proxy scheme must fail");
        assert!(
            bad_proxy
                .to_string()
                .contains("io.github.open_audioctl.Error.INVALID_ARGS"),
            "unexpected error: {bad_proxy}"
        );
        assert!(
            !bad_proxy.to_string().contains("SuperSecret"),
            "SetProxy error must never leak credentials: {bad_proxy}"
        );
        assert_eq!(
            mgr.get_property::<String>("Proxy")
                .await
                .expect("Proxy after invalid"),
            ""
        );

        let mgr_b = Proxy::new(
            &conn_b,
            DBUS_SERVICE_NAME,
            DBUS_ROOT_PATH,
            DBUS_MANAGER_INTERFACE_V1,
        )
        .await
        .expect("mgr_b proxy");
        let mut proxy_changes = mgr_b.receive_property_changed::<String>("Proxy").await;

        let () = mgr
            .call("SetProxy", &("socks5h://alice:SuperSecret@127.0.0.1:1080",))
            .await
            .expect("SetProxy valid");
        let changed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let item = proxy_changes.next().await.expect("Proxy changed stream");
                let val = item.get().await.expect("Proxy changed value");
                if val == "socks5h://[redacted]@127.0.0.1:1080" {
                    break val;
                }
            }
        })
        .await
        .expect("Manager1.Proxy PropertiesChanged must fire on SetProxy");
        assert_eq!(changed, "socks5h://[redacted]@127.0.0.1:1080");
        let redacted_proxy: String = mgr.get_property("Proxy").await.expect("redacted Proxy");
        assert_eq!(redacted_proxy, "socks5h://[redacted]@127.0.0.1:1080");
        assert!(!redacted_proxy.contains("SuperSecret"));
        let toml_mode = fs::metadata(&daemon_toml)
            .expect("stat daemon.toml")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(toml_mode, 0o600);

        let () = mgr.call("SetProxy", &("",)).await.expect("clear SetProxy");
        assert_eq!(
            mgr.get_property::<String>("Proxy")
                .await
                .expect("cleared Proxy"),
            ""
        );
        assert!(!daemon_toml.exists());

        // ObjectManager.GetManagedObjects must expose both Device1 objects.
        let obj_mgr = Proxy::new(
            &conn_a,
            DBUS_SERVICE_NAME,
            DBUS_ROOT_PATH,
            "org.freedesktop.DBus.ObjectManager",
        )
        .await
        .expect("obj mgr");
        let managed: HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>> =
            obj_mgr
                .call("GetManagedObjects", &())
                .await
                .expect("GetManagedObjects");
        assert!(managed.len() >= 2);

        let paths: Vec<OwnedObjectPath> =
            mgr.get_property("DevicePaths").await.expect("DevicePaths");
        assert_eq!(paths.len(), 2);

        let mut mock_path = None;
        let mut sys_path = None;
        for p in &paths {
            let dev = Proxy::new(
                &conn_a,
                DBUS_SERVICE_NAME,
                p.as_str(),
                DBUS_DEVICE_INTERFACE_V1,
            )
            .await
            .expect("dev proxy");
            let drv: String = dev.get_property("DriverId").await.expect("DriverId");
            if drv == "mockdrv" {
                mock_path = Some(p.clone());
            } else if drv == "system" {
                sys_path = Some(p.clone());
            }
        }
        let mock_path = mock_path.expect("mockdrv device path");
        let sys_path = sys_path.expect("system device path");

        // GetAsset returns valid PNG bytes; missing asset returns Error.INVALID_ARGS.
        let (mime, bytes): (String, Vec<u8>) = mgr
            .call("GetAsset", &("mockdrv:hero",))
            .await
            .expect("GetAsset");
        assert_eq!(mime, "image/png");
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let missing_asset = mgr
            .call::<_, _, (String, Vec<u8>)>("GetAsset", &("mockdrv:missing",))
            .await
            .expect_err("missing asset must fail");
        assert!(
            missing_asset
                .to_string()
                .contains("io.github.open_audioctl.Error.INVALID_ARGS"),
            "unexpected error: {missing_asset}"
        );

        let dev_a = zbus::proxy::Builder::<Proxy<'_>>::new(&conn_a)
            .destination(DBUS_SERVICE_NAME)
            .expect("dest")
            .path(mock_path.as_str())
            .expect("path")
            .interface(DBUS_DEVICE_INTERFACE_V1)
            .expect("iface")
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .expect("dev_a");
        let dev_b = Proxy::new(
            &conn_b,
            DBUS_SERVICE_NAME,
            mock_path.as_str(),
            DBUS_DEVICE_INTERFACE_V1,
        )
        .await
        .expect("dev_b");

        // Two clients request different locales -> strict locale isolation + full JSON Schema validation!
        let ov_en_raw: String = dev_a
            .call("GetOverview", &("en",))
            .await
            .expect("GetOverview en");
        let ov_ru_raw: String = dev_b
            .call("GetOverview", &("ru_RU.UTF-8",))
            .await
            .expect("GetOverview ru");
        let ov_en: Value = serde_json::from_str(&ov_en_raw).expect("parse en");
        let ov_ru: Value = serde_json::from_str(&ov_ru_raw).expect("parse ru");
        validate_device_snapshot_json(&ov_en).expect("en snapshot conforms to Draft 2020-12");
        validate_device_snapshot_json(&ov_ru).expect("ru snapshot conforms to Draft 2020-12");
        assert_eq!(ov_en["locale"], "en");
        assert_eq!(ov_ru["locale"], "ru");
        assert_eq!(ov_en["quickControls"][0]["label"], "Noise control");
        assert_eq!(ov_ru["quickControls"][0]["label"], "Шумоподавление");
        assert_eq!(
            ov_en["outputNames"],
            json!(["bluez_output.AA_BB_CC_DD_EE_01.1"])
        );
        assert_eq!(ov_en["subtitleSectionId"], "system.audio");

        // ReadMetrics returns battery 75%.
        let metrics_raw: String = dev_a
            .call("ReadMetrics", &("en",))
            .await
            .expect("ReadMetrics");
        let metrics_val: Value = serde_json::from_str(&metrics_raw).expect("metrics json");
        assert_eq!(metrics_val["metrics"][0]["percent"], 75);

        // ReadSection("system.audio", "ru_RU.UTF-8") serves built-in PipeWire section and validates.
        let audio_sec_raw: String = dev_b
            .call("ReadSection", &("system.audio", "ru_RU.UTF-8"))
            .await
            .expect("ReadSection system.audio");
        let audio_sec: Value = serde_json::from_str(&audio_sec_raw).expect("parse audio sec");
        validate_section_snapshot_json(&audio_sec).expect("system.audio conforms to schema");
        assert_eq!(audio_sec["locale"], "ru");

        // Unconfirmed write to confirm-gated control MUST fail with Error.CONFIRMATION_REQUIRED.
        let denied = dev_a
            .call::<_, _, String>("SetControl", &("mode", "\"ambient\"", false, "en"))
            .await
            .expect_err("unconfirmed write must fail");
        assert!(
            denied
                .to_string()
                .contains("io.github.open_audioctl.Error.CONFIRMATION_REQUIRED"),
            "unexpected error: {denied}"
        );

        // Unconfirmed HFP switch on system.profile MUST also fail with CONFIRMATION_REQUIRED.
        let hfp_denied = dev_a
            .call::<_, _, String>(
                "SetControl",
                &("system.profile", "\"headset-head-unit\"", false, "en"),
            )
            .await
            .expect_err("unconfirmed HFP must fail");
        assert!(
            hfp_denied
                .to_string()
                .contains("io.github.open_audioctl.Error.CONFIRMATION_REQUIRED"),
            "unexpected error: {hfp_denied}"
        );

        // Confirmed write succeeds, bumps Revision, and returns validated SectionSnapshot.
        let rev_before: u64 = dev_a.get_property("Revision").await.expect("rev before");
        let updated_raw: String = dev_a
            .call("SetControl", &("mode", "\"ambient\"", true, "en"))
            .await
            .expect("SetControl confirmed");
        let updated: Value = serde_json::from_str(&updated_raw).expect("parse updated");
        validate_section_snapshot_json(&updated).expect("updated section valid");
        assert_eq!(updated["groups"][0]["controls"][0]["value"], "ambient");
        assert_eq!(updated["groups"][0]["controls"][1]["value"], 15);
        let rev_after: u64 = dev_a.get_property("Revision").await.expect("rev after");
        assert!(rev_after > rev_before);

        // InvokeAction succeeds and updates driver state.
        let invoked_raw: String = dev_a
            .call("InvokeAction", &("check_update", "{}", true, "en"))
            .await
            .expect("InvokeAction");
        let invoked: Value = serde_json::from_str(&invoked_raw).expect("parse invoked");
        validate_section_snapshot_json(&invoked).expect("invoked section valid");
        assert_eq!(invoked["groups"][0]["controls"][3]["value"], "checked");

        // Standalone system.audio device validates against schema and exposes battery + audio section.
        let sys_dev = Proxy::new(
            &conn_a,
            DBUS_SERVICE_NAME,
            sys_path.as_str(),
            DBUS_DEVICE_INTERFACE_V1,
        )
        .await
        .expect("sys_dev");
        let sys_ov_raw: String = sys_dev
            .call("GetOverview", &("en",))
            .await
            .expect("sys GetOverview");
        let sys_ov: Value = serde_json::from_str(&sys_ov_raw).expect("sys ov json");
        validate_device_snapshot_json(&sys_ov).expect("system device overview valid");
        assert_eq!(sys_ov["device"]["driverId"], "system");
        assert_eq!(sys_ov["metrics"][0]["percent"], 65);
        let system_notice = sys_ov["notices"]
            .as_array()
            .expect("system device notices")
            .iter()
            .find(|notice| notice["id"] == "system.no_driver")
            .expect("system audio controls notice");
        assert_eq!(system_notice["severity"], "info");

        // Multi-client CloseSession: first client closing MUST NOT close hardware session yet.
        let () = dev_a.call("CloseSession", &()).await.expect("close A");
        assert!(
            !close_marker.exists(),
            "session closed prematurely while client B still active"
        );
        let () = dev_b.call("CloseSession", &()).await.expect("close B");
        assert!(
            close_marker.exists(),
            "session should close after last client leaves"
        );

        // Hot-install a competing driver claiming the SAME endpoint -> cross-driver conflict!
        let script_path = root.join("mock_driver.py");
        let rival_bin = lib_dir.join("open-audioctl-driver-rivaldrv");
        write_executable_wrapper(&rival_bin, "rivaldrv", &script_path, None, None);
        let rival_manifest = share_dir.join("rivaldrv.toml");
        write_bt_manifest(&rival_manifest, "rivaldrv", &rival_bin, "bluetooth:v054Cp");

        let () = mgr
            .call("Refresh", &())
            .await
            .expect("Refresh with conflict");
        let conflicted_writable: bool = dev_a.get_property("Writable").await.expect("Writable");
        assert!(
            !conflicted_writable,
            "disputed endpoint must not be writable"
        );
        let blocked = dev_a
            .call::<_, _, String>("SetControl", &("mode", "\"anc\"", true, "en"))
            .await
            .expect_err("disputed write must fail");
        assert!(
            blocked
                .to_string()
                .contains("io.github.open_audioctl.Error.PRECONDITION_FAILED"),
            "expected PRECONDITION_FAILED, got {blocked}"
        );

        // Uninstall competing manifest -> conflict clears and device becomes writable again.
        fs::remove_file(&rival_manifest).expect("remove rival manifest");
        let () = mgr
            .call("Refresh", &())
            .await
            .expect("Refresh after uninstall");
        let restored_writable: bool = dev_a.get_property("Writable").await.expect("Writable");
        assert!(restored_writable, "writable should restore after uninstall");

        let _ = shutdown_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), daemon_task).await;
        let _ = fs::remove_dir_all(&root);
    });
}
