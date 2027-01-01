//! CLI integration tests for `open-audioctl` and `open-audioctld --once`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;

use serde_json::{Value, json};

mod session;

const OFFLINE_MOCK_DRIVER: &str = r#"#!/usr/bin/env python3
import json
import sys

args = sys.argv[1:]
if args[:1] == ["models"]:
    print(json.dumps([
        {
            "driverId": "mockcli",
            "vendor": "mockcli",
            "model": "xm-test",
            "displayName": "Mock CLI Headset"
        }
    ]))
    sys.exit(0)
if args[:1] == ["mode-dry-run"]:
    print(json.dumps({
        "vendor": "mockcli",
        "model": "xm-test",
        "mode": args[1] if len(args) > 1 else "anc",
        "payload_hex": "68 17 01 01 00 00 00",
        "safe_to_write": False
    }))
    sys.exit(0)
sys.stderr.write("unsupported args\n")
sys.exit(2)
"#;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "open-audioctl-cli-test-{tag}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).expect("chmod");
    dir
}

#[test]
fn cli_syntax_errors_exit_2_and_unconfirmed_writes_exit_1() {
    let bin = env!("CARGO_BIN_EXE_open-audioctl");

    let bad_cmd = Command::new(bin).arg("no-such-cmd").output().expect("run");
    assert_eq!(bad_cmd.status.code(), Some(2));

    let bad_json = Command::new(bin)
        .args(["set", "dev1", "ctrl", "{not-json", "--confirm"])
        .output()
        .expect("run");
    assert_eq!(bad_json.status.code(), Some(2));

    let bad_proxy_cli = Command::new(bin)
        .args(["proxy", "http://127.0.0.1:8080", "--clear"])
        .output()
        .expect("run");
    assert_eq!(bad_proxy_cli.status.code(), Some(2));

    let daemon_bin = PathBuf::from(bin)
        .parent()
        .expect("bin dir")
        .join("open-audioctld");
    if daemon_bin.exists() {
        let bad_daemon_proxy = Command::new(&daemon_bin)
            .args(["--proxy", "ftp://alice:SuperSecret@127.0.0.1:21"])
            .output()
            .expect("run open-audioctld --proxy invalid");
        assert_eq!(bad_daemon_proxy.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&bad_daemon_proxy.stderr);
        assert!(
            !stderr.contains("SuperSecret"),
            "stderr leaked secret: {stderr}"
        );
    }

    // Write without --confirm is refused before touching D-Bus (exit 1).
    let no_confirm = Command::new(bin)
        .args(["set", "dev1", "ctrl", "true", "--json"])
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .output()
        .expect("run");
    assert_eq!(no_confirm.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&no_confirm.stderr).contains("--confirm"),
        "stderr={}",
        String::from_utf8_lossy(&no_confirm.stderr)
    );

    let invoke_no_confirm = Command::new(bin)
        .args(["invoke", "dev1", "reset", "--json"])
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .output()
        .expect("run");
    assert_eq!(invoke_no_confirm.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&invoke_no_confirm.stderr).contains("--confirm"),
        "stderr={}",
        String::from_utf8_lossy(&invoke_no_confirm.stderr)
    );
}

#[test]
fn suggest_rejects_unexpected_arguments_before_connecting_to_dbus() {
    let out = Command::new(env!("CARGO_BIN_EXE_open-audioctl"))
        .args(["suggest", "--unexpected"])
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .output()
        .expect("run suggest");
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(out.stdout, b"");
    assert!(String::from_utf8_lossy(&out.stderr).contains("unexpected argument: --unexpected"));
}

fn assert_driver_suggestion(cli_bin: &str) {
    let out = Command::new(cli_bin)
        .arg("suggest")
        .output()
        .expect("run suggest");
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8(out.stdout).expect("UTF-8 suggestions");
    assert!(text.contains("razer/hammerhead-v3-hyperspeed"));
    assert!(text.contains("No driver is registered for this model."));

    let out = Command::new(cli_bin)
        .args(["suggest", "--json"])
        .output()
        .expect("run suggest --json");
    assert!(out.status.success(), "{out:?}");
    let snapshot: Value = serde_json::from_slice(&out.stdout).expect("parse suggestions");
    assert_eq!(snapshot["schemaVersion"], 1);
    assert_eq!(snapshot["ready"], true);
    assert_eq!(
        snapshot["recommendations"],
        json!([{
            "driverId": "razer",
            "modelId": "razer/hammerhead-v3-hyperspeed",
            "transport": "usb_hid",
            "role": "dongle",
            "state": "missing",
            "reason": "driver_missing"
        }])
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("fixture01"));
}

#[test]
fn offline_models_and_mode_dry_run_delegate_through_verified_manifests() {
    let bin = env!("CARGO_BIN_EXE_open-audioctl");
    let root = temp_dir("offline");
    let xdg_data = root.join("custom-xdg-data");
    let manifest_dir = xdg_data.join("open-audioctl/drivers");
    let lib_dir = root.join(".local/lib/open-audioctl/drivers");
    fs::create_dir_all(&manifest_dir).expect("mkdir manifest");
    fs::create_dir_all(&lib_dir).expect("mkdir lib");
    fs::set_permissions(&lib_dir, fs::Permissions::from_mode(0o755)).expect("chmod lib");

    let driver_exec = lib_dir.join("open-audioctl-driver-mockcli");
    fs::write(&driver_exec, OFFLINE_MOCK_DRIVER).expect("write driver");
    fs::set_permissions(&driver_exec, fs::Permissions::from_mode(0o755)).expect("chmod driver");

    let manifest = format!(
        "schema_version = 1\n\
         driver_id = \"mockcli\"\n\
         contract_version = \"1.0\"\n\
         exec = \"{}\"\n\
         [[match]]\n\
         transport = \"usb_hid\"\n\
         vid = \"0x1234\"\n\
         pids = [\"0x5678\"]\n",
        driver_exec.display()
    );
    let manifest_path = manifest_dir.join("mockcli.toml");
    fs::write(&manifest_path, manifest).expect("write manifest");
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o644)).expect("chmod manifest");

    let models_out = Command::new(bin)
        .args(["models", "--json"])
        .env("HOME", &root)
        .env("XDG_DATA_HOME", &xdg_data)
        .output()
        .expect("run models");
    assert!(
        models_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&models_out.stderr)
    );
    let models: Value = serde_json::from_slice(&models_out.stdout).expect("parse models json");
    let list = models.as_array().expect("models array");
    assert!(list.iter().any(|m| m["driverId"] == "mockcli"));

    let dry_out = Command::new(bin)
        .args(["mode-dry-run", "mockcli", "anc", "--json"])
        .env("HOME", &root)
        .env("XDG_DATA_HOME", &xdg_data)
        .output()
        .expect("run mode-dry-run");
    assert!(
        dry_out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry: Value = serde_json::from_slice(&dry_out.stdout).expect("parse dry-run json");
    assert_eq!(dry["payload_hex"], "68 17 01 01 00 00 00");
    assert_eq!(dry["safe_to_write"], false);

    let missing_drv = Command::new(bin)
        .args(["mode-dry-run", "nonexistent", "anc", "--json"])
        .env("HOME", &root)
        .env("XDG_DATA_HOME", &xdg_data)
        .output()
        .expect("run missing driver");
    assert_eq!(missing_drv.status.code(), Some(1));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn daemon_once_with_fixture_dir_exposes_system_audio_device_without_host_io() {
    let daemon_bin = PathBuf::from(env!("CARGO_BIN_EXE_open-audioctl"))
        .parent()
        .expect("bin dir")
        .join("open-audioctld");
    if !daemon_bin.exists() {
        // When cli tests are built standalone without building open-audioctld first, skip gracefully.
        return;
    }

    let root = temp_dir("once");
    let fixture_dir = root.join("fixtures");
    fs::create_dir_all(&fixture_dir).expect("mkdir fixtures");

    fs::write(
        fixture_dir.join("candidates.json"),
        serde_json::to_string_pretty(&json!([
            {
                "endpointId": "bt:11:22:33:44:55:66",
                "transport": {
                    "kind": "bluetooth",
                    "address": "11:22:33:44:55:66",
                    "name": "System Audio Headset",
                    "connected": true,
                    "paired": true,
                    "blocked": false,
                    "batteryPercent": 80
                }
            }
        ]))
        .expect("json"),
    )
    .expect("write candidates");

    fs::write(
        fixture_dir.join("pw-dump.json"),
        serde_json::to_string_pretty(&json!([
            {
                "id": 10,
                "type": "PipeWire:Interface:Device",
                "info": {
                    "props": {
                        "api.bluez5.address": "11:22:33:44:55:66",
                        "device.name": "bluez_card.11_22_33_44_55_66"
                    },
                    "params": {
                        "EnumProfile": [
                            {"name": "a2dp-sink", "description": "A2DP (AAC)", "classes": [["Audio/Sink", 1]]}
                        ],
                        "Profile": [{"name": "a2dp-sink", "description": "A2DP (AAC)"}]
                    }
                }
            },
            {
                "id": 11,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "idle",
                    "props": {
                        "api.bluez5.address": "11:22:33:44:55:66",
                        "device.id": 10,
                        "media.class": "Audio/Sink",
                        "node.name": "bluez_output.11_22_33_44_55_66.1",
                        "api.bluez5.codec": "aac"
                    }
                }
            }
        ]))
        .expect("pw json"),
    )
    .expect("write pw-dump");

    let empty_manifests = root.join("empty-manifests");
    fs::create_dir_all(&empty_manifests).expect("mkdir empty manifests");
    let out = Command::new(&daemon_bin)
        .args([
            "--once",
            "--fixture-dir",
            fixture_dir.to_str().expect("utf8"),
        ])
        .env("XDG_DATA_HOME", root.join("empty-share"))
        .env("OPEN_AUDIOCTL_MANIFEST_DIRS", &empty_manifests)
        .output()
        .expect("run open-audioctld --once");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let devices: Value = serde_json::from_slice(&out.stdout).expect("parse --once JSON");
    let arr = devices.as_array().expect("JSON array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["descriptor"]["driverId"], "system");
    assert_eq!(arr[0]["descriptor"]["displayName"], "System Audio Headset");

    let _ = fs::remove_dir_all(&root);
}

fn on_private_bus(test: &str) -> bool {
    const INNER: &str = "OPEN_AUDIOCTL_CLI_DBUS_INNER";
    if std::env::var(INNER).as_deref() != Ok(test) {
        let iso = temp_dir(&test.replace("::", "-"));
        fs::set_permissions(&iso, fs::Permissions::from_mode(0o700)).unwrap();
        let data_dir = iso.join("data");
        let state_dir = iso.join("state");
        let config_dir = iso.join("config");
        fs::create_dir_all(&data_dir).expect("mkdir data");
        fs::create_dir_all(&state_dir).expect("mkdir state");
        fs::create_dir_all(&config_dir).expect("mkdir config");
        // Omit <standard_session_servicedirs/> so a system-installed open-audioctld
        // under /usr/share/dbus-1/services cannot be D-Bus activated instead of the
        // test binary when running tests/makepkg on a machine that already has it installed.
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
                test,
                "--nocapture",
            ])
            .env(INNER, test)
            .env("HOME", &iso)
            .env("XDG_RUNTIME_DIR", &iso)
            .env("XDG_CACHE_HOME", iso.join("cache"))
            .env("DBUS_SYSTEM_BUS_ADDRESS", "unix:path=/nonexistent")
            .env("OPEN_AUDIOCTL_MANIFEST_DIRS", iso.join("empty-manifests"))
            .env_remove("OPEN_AUDIOCTL_PREFIX_MAP")
            .env_remove("OPEN_AUDIOCTL_PROXY")
            .env("XDG_DATA_HOME", &data_dir)
            .env("XDG_DATA_DIRS", &data_dir)
            .env("XDG_STATE_HOME", &state_dir)
            .env("XDG_CONFIG_HOME", &config_dir)
            .status()
            .expect("run dbus-run-session");
        let _ = fs::remove_dir_all(&iso);
        assert!(status.success(), "isolated CLI D-Bus test failed");
        return false;
    }
    true
}

#[expect(
    clippy::too_many_lines,
    reason = "sets up isolated PipeWire/candidate fixtures, launches open-audioctld, and verifies list/show/section/refresh CLI commands"
)]
#[test]
fn cli_talks_to_running_daemon_over_dbus_v1() {
    let cli_bin = env!("CARGO_BIN_EXE_open-audioctl");
    let daemon_bin = PathBuf::from(cli_bin)
        .parent()
        .expect("bin dir")
        .join("open-audioctld");
    if !daemon_bin.exists() || !on_private_bus("cli_talks_to_running_daemon_over_dbus_v1") {
        return;
    }

    let root = temp_dir("cli-dbus");
    let fixture_dir = root.join("fixtures");
    fs::create_dir_all(&fixture_dir).expect("mkdir fixtures");

    fs::write(
        fixture_dir.join("candidates.json"),
        serde_json::to_string_pretty(&json!([
            {
                "endpointId": "bt:22:33:44:55:66:77",
                "transport": {
                    "kind": "bluetooth",
                    "address": "22:33:44:55:66:77",
                    "name": "CLI Test Buds",
                    "connected": true,
                    "paired": true,
                    "blocked": false,
                    "batteryPercent": 90
                }
            },
            {
                "endpointId": "usb_hid:1532:0a61:fixture01:if3",
                "transport": {
                    "kind": "usb_hid",
                    "address": "usb:1532:0a61",
                    "vid": 5426,
                    "pid": 2657,
                    "serial": "fixture01",
                    "sysfsPort": "1-2.1",
                    "interfaceNumber": 3,
                    "usagePages": [65280],
                    "product": "Razer Hammerhead V3 HyperSpeed",
                    "path": "/dev/null"
                }
            }
        ]))
        .expect("json"),
    )
    .expect("write candidates");

    fs::write(
        fixture_dir.join("pw-dump.json"),
        serde_json::to_string_pretty(&json!([
            {
                "id": 10,
                "type": "PipeWire:Interface:Device",
                "info": {
                    "props": {
                        "api.bluez5.address": "22:33:44:55:66:77",
                        "device.name": "bluez_card.22_33_44_55_66_77"
                    },
                    "params": {
                        "EnumProfile": [
                            {"name": "a2dp-sink", "description": "A2DP (AAC)", "classes": [["Audio/Sink", 1]]}
                        ],
                        "Profile": [{"name": "a2dp-sink", "description": "A2DP (AAC)"}]
                    }
                }
            },
            {
                "id": 11,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "idle",
                    "props": {
                        "api.bluez5.address": "22:33:44:55:66:77",
                        "device.id": 10,
                        "media.class": "Audio/Sink",
                        "node.name": "bluez_output.22_33_44_55_66_77.1",
                        "api.bluez5.codec": "aac"
                    },
                    "params": {
                        "Format": [{"rate": 48_000, "format": "S16LE"}]
                    }
                }
            }
        ]))
        .expect("pw json"),
    )
    .expect("write pw-dump");

    let empty_manifests = root.join("empty-manifests");
    fs::create_dir_all(&empty_manifests).expect("mkdir empty manifests");
    let mut daemon = Command::new(&daemon_bin)
        .args(["--fixture-dir", fixture_dir.to_str().expect("utf8")])
        .env("XDG_DATA_HOME", root.join("empty-share"))
        .env("OPEN_AUDIOCTL_MANIFEST_DIRS", &empty_manifests)
        .spawn()
        .expect("spawn open-audioctld");

    let mut listed = None;
    for _ in 0..40 {
        let out = Command::new(cli_bin)
            .args(["list", "--json"])
            .output()
            .expect("run list");
        if out.status.success()
            && let Ok(val) = serde_json::from_slice::<Value>(&out.stdout)
            && val.as_array().is_some_and(|a| !a.is_empty())
        {
            listed = Some(val);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let list_val = listed.expect("open-audioctl list --json succeeded");
    assert_eq!(list_val[0]["displayName"], "CLI Test Buds");

    // Resolve by display name in `show` and by address in `section`.
    let show_out = Command::new(cli_bin)
        .args(["show", "CLI Test Buds", "--json"])
        .output()
        .expect("run show");
    assert!(show_out.status.success());
    let show_val: Value = serde_json::from_slice(&show_out.stdout).expect("parse show json");
    assert_eq!(show_val["device"]["driverId"], "system");
    assert_eq!(show_val["metrics"][0]["percent"], 90);

    let sec_out = Command::new(cli_bin)
        .args(["section", "22:33:44:55:66:77", "system.audio", "--json"])
        .output()
        .expect("run section");
    assert!(sec_out.status.success());
    let sec_val: Value = serde_json::from_slice(&sec_out.stdout).expect("parse section json");
    assert_eq!(sec_val["sectionId"], "system.audio");

    let refresh_out = Command::new(cli_bin)
        .args(["refresh", "--json"])
        .output()
        .expect("run refresh");
    assert!(refresh_out.status.success());
    let refresh_val: Value =
        serde_json::from_slice(&refresh_out.stdout).expect("parse refresh json");
    assert_eq!(refresh_val["refreshed"], true);
    assert_driver_suggestion(cli_bin);

    // Proxy CLI round-trip: read empty, set with credentials (redacted), reject invalid, clear.
    let proxy_empty = Command::new(cli_bin)
        .args(["proxy", "--json"])
        .output()
        .expect("run proxy get");
    assert!(proxy_empty.status.success());
    let proxy_empty_val: Value =
        serde_json::from_slice(&proxy_empty.stdout).expect("parse proxy empty");
    assert_eq!(proxy_empty_val["proxy"], "");

    let proxy_set = Command::new(cli_bin)
        .args([
            "proxy",
            "socks5h://alice:SuperSecret@127.0.0.1:1080",
            "--json",
        ])
        .output()
        .expect("run proxy set");
    assert!(
        proxy_set.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&proxy_set.stderr)
    );
    let proxy_set_stdout = String::from_utf8_lossy(&proxy_set.stdout);
    assert!(!proxy_set_stdout.contains("SuperSecret"));
    let proxy_set_val: Value = serde_json::from_slice(&proxy_set.stdout).expect("parse proxy set");
    assert_eq!(
        proxy_set_val["proxy"],
        "socks5h://[redacted]@127.0.0.1:1080"
    );

    let proxy_bad = Command::new(cli_bin)
        .args(["proxy", "ftp://alice:SuperSecret@127.0.0.1:21", "--json"])
        .output()
        .expect("run proxy bad");
    assert_eq!(proxy_bad.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&proxy_bad.stderr).contains("SuperSecret"));

    let proxy_clear = Command::new(cli_bin)
        .args(["proxy", "--clear", "--json"])
        .output()
        .expect("run proxy clear");
    assert!(proxy_clear.status.success());
    let proxy_clear_val: Value =
        serde_json::from_slice(&proxy_clear.stdout).expect("parse proxy clear");
    assert_eq!(proxy_clear_val["proxy"], "");

    let _ = daemon.kill();
    let _ = daemon.wait();
    let _ = fs::remove_dir_all(&root);
}
