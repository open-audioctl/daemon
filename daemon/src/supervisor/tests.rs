//! Unit tests for [`Supervisor`] lifecycle, reconciliation, TWS cache merging, and job deferral.

mod fixtures;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use std::time::Duration;

use open_audioctl_contract::{
    ActionInput, Confirmation, ContractErrorCode, ControlValue, MetricState, RPC_VERSION_V1,
    RpcEvent,
};

use super::process::ProcessNotification;
use super::{Supervisor, SupervisorDelta};
use crate::recommendations::Reason;
use fixtures::{setup_razer_fixture, setup_razer_fixture_with_second};

#[tokio::test]
async fn recommendations_track_replaced_binaries_without_device_path_changes() {
    let (root, config, _) = setup_razer_fixture("support-errors");
    let executable = root.join("lib/open-audioctl/drivers/open-audioctl-driver-razer");
    let (sup, _proc_rx, mut delta_rx) = Supervisor::new(config);
    assert!(!sup.recommendations().await.ready);
    fs::remove_file(&executable).expect("remove executable");
    sup.refresh_all().await;
    let first = sup.recommendations().await;
    assert_eq!(first.recommendations[0].reason, Reason::BinaryUnavailable);
    assert_eq!(first.recommendations[0].device_key, Some(0));
    let system_id = sup.list_devices().await[0].descriptor.id.clone();
    while delta_rx.try_recv().is_ok() {}

    fs::write(&executable, "#!/bin/sh\nexit 1\n").expect("broken startup");
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).expect("chmod");
    sup.refresh_all().await;
    sup.refresh_all().await;
    let failed = sup.recommendations().await;
    assert_eq!(failed.recommendations[0].reason, Reason::LaunchFailed);
    assert_eq!(failed.revision, first.revision + 1);
    assert_eq!(sup.list_devices().await[0].descriptor.id, system_id);
    let mut changes = 0;
    while let Ok(delta) = delta_rx.try_recv() {
        if matches!(delta, SupervisorDelta::RecommendationsChanged) {
            changes += 1;
        }
    }
    assert_eq!(changes, 1);
    sup.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn deduplicates_composite_usb_device_and_merges_vendor_tws_cache() {
    let (root, config, _close_marker) = setup_razer_fixture("c4-h2");
    let (sup, _proc_rx, _delta_rx) = Supervisor::new(config);
    sup.refresh_all().await;

    // C4: Only ONE device must exist (razer), NO duplicate `system:usb_control:...`.
    let devices = sup.list_devices().await;
    assert_eq!(
        devices.len(),
        1,
        "expected 1 deduplicated device, got {devices:?}"
    );
    let dev_id = &devices[0].descriptor.id;
    assert_eq!(devices[0].descriptor.driver_id, "razer");

    // Vendor device still receives outputNames, inputNames, and system.audio.
    let ov = sup
        .get_overview(dev_id, "en", Some(":1.1"))
        .await
        .expect("get_overview");
    assert_eq!(
        ov.output_names.as_deref(),
        Some(&["alsa_output.usb-Razer_Hammerhead-00.analog-stereo".to_owned()][..])
    );
    assert_eq!(
        ov.input_names.as_deref(),
        Some(&["alsa_input.usb-Razer_Hammerhead-00.mono-fallback".to_owned()][..])
    );
    assert!(ov.sections.iter().any(|s| s.id == "system.audio"));

    // H2: Unavailable right/case cells filled from tws-battery.json as MetricState::Cached,
    // while live battery_left=97% stays Normal!
    let left = ov
        .metrics
        .iter()
        .find(|m| m.id == "battery_left")
        .expect("left");
    let right = ov
        .metrics
        .iter()
        .find(|m| m.id == "battery_right")
        .expect("right");
    let case = ov
        .metrics
        .iter()
        .find(|m| m.id == "battery_case")
        .expect("case");
    assert_eq!(left.percent, Some(97));
    assert_eq!(left.state, MetricState::Normal);
    assert_eq!(right.percent, Some(84));
    assert_eq!(right.state, MetricState::Cached);
    assert_eq!(case.percent, Some(62));
    assert_eq!(case.state, MetricState::Cached);
    assert_eq!(case.charging, Some(true));

    // Same merged metrics via read_metrics!
    let metrics = sup
        .read_metrics(dev_id, "ru_RU.UTF-8", Some(":1.1"))
        .await
        .expect("read_metrics");
    let right_ru = metrics
        .iter()
        .find(|m| m.id == "battery_right")
        .expect("right ru");
    assert_eq!(right_ru.percent, Some(84));
    assert_eq!(right_ru.state, MetricState::Cached);
    assert!(right_ru.tooltip.contains("последнее известное"));

    sup.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn validates_identity_defers_close_after_job_and_surfaces_degraded_overview() {
    let (root, config, close_marker) = setup_razer_fixture("m4-l6");
    let (sup, mut proc_rx, _delta_rx) = Supervisor::new(config);
    sup.refresh_all().await;
    let dev_id = sup.list_devices().await[0].descriptor.id.clone();

    // Snapshot identity validation rejects mismatched deviceId.
    let bad = sup
        .read_section(&dev_id, "bad_identity", "en", Some(":1.1"))
        .await
        .expect_err("mismatched section deviceId must fail");
    assert_eq!(bad.code, ContractErrorCode::ProtocolError);

    // Start a firmware job -> close_session while running is deferred until job finishes!
    let _ = sup
        .invoke_action(
            &dev_id,
            "start_job",
            ActionInput::default(),
            Confirmation::Confirmed,
            "en",
            Some(":1.1"),
        )
        .await
        .expect("start job");
    sup.close_session(&dev_id, Some(":1.1")).await;
    assert!(
        !close_marker.exists(),
        "close_session must defer while active_jobs contains device"
    );

    let _ = sup
        .invoke_action(
            &dev_id,
            "finish_job",
            ActionInput::default(),
            Confirmation::Confirmed,
            "en",
            None,
        )
        .await
        .expect("finish job");
    assert!(
        close_marker.exists(),
        "deferred CloseSession must fire once active_jobs clears"
    );

    // Kill driver process and feed Exited notification -> degraded fallback overview + PreconditionFailed on write.
    let proc = {
        let st = sup.state.read().await;
        Arc::clone(&st.running_drivers["razer"].process)
    };
    proc.kill_now().await;
    let note = tokio::time::timeout(Duration::from_secs(2), proc_rx.recv())
        .await
        .expect("exited timeout")
        .expect("exited notification");
    sup.handle_process_notification(note).await;
    assert_eq!(
        sup.recommendations().await.recommendations[0].reason,
        Reason::DriverCrashed
    );

    let degraded_ov = sup
        .get_overview(&dev_id, "en", Some(":1.2"))
        .await
        .expect("degraded overview fallback");
    assert!(!degraded_ov.connected);
    assert!(!degraded_ov.writable);
    assert!(
        degraded_ov
            .notices
            .iter()
            .any(|n| n.id == "system.driver_degraded")
    );

    let write_err = sup
        .set_control(
            &dev_id,
            "anc",
            ControlValue::Bool(true),
            Confirmation::Confirmed,
            "en",
            Some(":1.2"),
        )
        .await
        .expect_err("write on degraded device must fail");
    assert_eq!(write_err.code, ContractErrorCode::PreconditionFailed);

    sup.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn coalesces_rapid_driver_events_and_diffs_audio_refresh() {
    let (root, config, _close_marker) = setup_razer_fixture("m5");
    let (sup, _proc_rx, mut delta_rx) = Supervisor::new(config);
    sup.refresh_all().await;
    while delta_rx.try_recv().is_ok() {}

    let dev_id = sup.list_devices().await[0].descriptor.id.clone();

    // Diff-only notify_audio_refreshed: unchanged pw-dump emits ZERO deltas.
    sup.notify_audio_refreshed().await;
    assert!(
        delta_rx.try_recv().is_err(),
        "unchanged AudioState must not emit D-Bus deltas"
    );

    // Coalesce 20 rapid SectionChanged events into <= 2 emissions (leading + trailing).
    let generation = {
        sup.state.read().await.running_drivers["razer"]
            .process
            .generation()
    };
    for _ in 0..20 {
        sup.handle_process_notification(ProcessNotification::Event {
            driver_id: "razer".to_owned(),
            generation,
            event: RpcEvent::SectionChanged {
                rpc_version: RPC_VERSION_V1.to_owned(),
                device_id: dev_id.clone(),
                section_id: "firmware".to_owned(),
            },
        })
        .await;
    }
    tokio::time::sleep(Duration::from_millis(220)).await;
    let mut sec_count = 0_usize;
    while let Ok(delta) = delta_rx.try_recv() {
        if matches!(delta, SupervisorDelta::SectionChanged { .. }) {
            sec_count += 1;
        }
    }
    assert!(
        (1..=2).contains(&sec_count),
        "expected 1..=2 coalesced SectionChanged deltas, got {sec_count}"
    );

    sup.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn paired_bluetooth_device_does_not_restart_driver_until_reconnected() {
    let (root, config, _) = setup_razer_fixture("paired-offline");
    let manifest = root.join("share/open-audioctl/drivers/razer.toml");
    let mut rules = fs::read_to_string(&manifest).expect("read manifest");
    rules.push_str("[[match]]\ntransport = \"bluetooth\"\nname_prefixes = [\"Razer\"]\n");
    fs::write(manifest, rules).expect("add Bluetooth match rule");
    let (sup, _proc_rx, _delta_rx) = Supervisor::new(config);
    sup.refresh_all().await;
    assert_eq!(sup.list_devices().await[0].descriptor.driver_id, "razer");

    let set_connected = |connected: bool| {
        let devices = serde_json::json!([{
            "endpointId": "bt:AA:BB:CC:DD:EE:FF",
            "transport": {
                "kind": "bluetooth", "address": "AA:BB:CC:DD:EE:FF",
                "name": "Razer Hammerhead V3 HyperSpeed",
                "connected": connected, "paired": true, "blocked": false
            }
        }]);
        fs::write(root.join("fixtures/candidates.json"), devices.to_string()).expect("discovery");
    };
    set_connected(false);
    sup.refresh_all().await;
    assert_eq!(sup.list_devices().await, []);
    let marker = root.join("shutdown.txt");
    fs::remove_file(&marker).expect("idle driver shut down");
    sup.refresh_all().await;
    assert!(!marker.exists(), "offline pairing restarted the driver");

    // The USB-only fixture driver should probe the reconnected endpoint and decline it.
    set_connected(true);
    sup.refresh_all().await;
    assert!(
        marker.exists(),
        "reconnected endpoint did not trigger probe"
    );
    sup.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn shuts_down_driver_when_probe_returns_empty_bindings() {
    let (root, config, _close_marker) = setup_razer_fixture("h1-empty-probe");
    let wrapper = root.join("lib/open-audioctl/drivers/open-audioctl-driver-razer");
    let shutdown_marker = root.join("shutdown.txt");
    let script = root.join("driver.py");
    let body = format!(
        "#!/bin/sh\nexport TEST_EMPTY_PROBE=1\nexport TEST_SHUTDOWN_MARKER=\"{}\"\nexec python3 \"{}\" \"$@\"\n",
        shutdown_marker.display(),
        script.display()
    );
    fs::write(&wrapper, body).expect("rewrite wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).expect("chmod wrapper");

    let (sup, _proc_rx, _delta_rx) = Supervisor::new(config);
    sup.refresh_all().await;

    assert_eq!(
        sup.recommendations().await.recommendations[0].reason,
        Reason::ProbeRejected
    );
    assert!(
        sup.state.read().await.running_drivers.is_empty(),
        "driver returning 0 bindings from probe must not stay alive in running_drivers"
    );
    assert!(
        shutdown_marker.exists(),
        "driver returning 0 bindings from probe must receive shutdown"
    );
    assert!(
        !sup.list_devices()
            .await
            .iter()
            .any(|d| d.descriptor.driver_id == "razer"),
        "no razer device should be registered on empty probe"
    );

    sup.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn reconciles_headless_active_job_on_section_changed_and_applies_pending_upgrade() {
    let (root, config, close_marker) = setup_razer_fixture("m1-headless-job");
    let complete_flag = root.join("complete.flag");
    let mf_path = root.join("share/open-audioctl/drivers/razer.toml");
    let (sup, _proc_rx, mut delta_rx) = Supervisor::new(config);
    sup.refresh_all().await;
    while delta_rx.try_recv().is_ok() {}

    let dev_id = sup.list_devices().await[0].descriptor.id.clone();
    let initial_gen = {
        sup.state.read().await.running_drivers["razer"]
            .process
            .generation()
    };

    // Start firmware job while client ":1.1" is open.
    let _ = sup
        .invoke_action(
            &dev_id,
            "start_job",
            ActionInput::default(),
            Confirmation::Confirmed,
            "en",
            Some(":1.1"),
        )
        .await
        .expect("start job");

    // Trigger a manifest update while the job is active -> upgrade must be deferred,
    // NOT interrupting the running driver process.
    let mut mf_text = fs::read_to_string(&mf_path).expect("read manifest");
    mf_text.push_str("\n# upgraded revision\n");
    fs::write(&mf_path, mf_text).expect("update manifest");
    sup.refresh_all().await;
    {
        let st = sup.state.read().await;
        assert!(
            st.pending_upgrades.contains_key("razer"),
            "manifest upgrade during active job must be held in pending_upgrades"
        );
        assert_eq!(
            st.running_drivers["razer"].process.generation(),
            initial_gen
        );
    }
    while delta_rx.try_recv().is_ok() {}

    // Last client closes session while job is running -> deferred in close_after_job.
    sup.close_session(&dev_id, Some(":1.1")).await;
    assert!(
        !close_marker.exists(),
        "close_session must remain deferred while job is active"
    );

    // Driver completes in background and emits SectionChanged while zero clients are open.
    fs::write(&complete_flag, "done\n").expect("write complete flag");
    sup.handle_process_notification(ProcessNotification::Event {
        driver_id: "razer".to_owned(),
        generation: initial_gen,
        event: RpcEvent::SectionChanged {
            rpc_version: RPC_VERSION_V1.to_owned(),
            device_id: dev_id.clone(),
            section_id: "firmware".to_owned(),
        },
    })
    .await;

    // Wait for background headless reconcile to observe terminal state and emit RefreshRequested.
    let mut saw_refresh = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(delta)) =
            tokio::time::timeout(Duration::from_millis(200), delta_rx.recv()).await
            && matches!(delta, SupervisorDelta::RefreshRequested)
        {
            saw_refresh = true;
            break;
        }
    }
    assert!(
        saw_refresh,
        "headless SectionChanged reconciliation must emit RefreshRequested for pending upgrade"
    );
    assert!(
        sup.state.read().await.active_jobs.is_empty(),
        "active_jobs must clear after headless reconciliation"
    );
    assert!(
        close_marker.exists(),
        "deferred CloseSession must fire automatically once headless job finishes"
    );

    // Refresh triggered by RefreshRequested applies the pending upgrade (new process generation).
    sup.refresh_all().await;
    let upgraded_gen = {
        sup.state.read().await.running_drivers["razer"]
            .process
            .generation()
    };
    assert!(
        upgraded_gen > initial_gen,
        "pending upgrade must launch a new driver generation after job completes"
    );

    sup.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn degraded_read_metrics_returns_cached_tws_battery() {
    let (root, config, _close_marker) = setup_razer_fixture("l4-degraded-metrics");
    let (sup, mut proc_rx, _delta_rx) = Supervisor::new(config);
    sup.refresh_all().await;
    let dev_id = sup.list_devices().await[0].descriptor.id.clone();

    // Populate live left=97% into cache alongside pre-seeded right=84%, case=62%.
    let _ = sup
        .get_overview(&dev_id, "en", Some(":1.1"))
        .await
        .expect("initial overview");

    // Kill driver process and feed Exited notification so device becomes degraded.
    let proc = {
        let st = sup.state.read().await;
        Arc::clone(&st.running_drivers["razer"].process)
    };
    proc.kill_now().await;
    let note = tokio::time::timeout(Duration::from_secs(2), proc_rx.recv())
        .await
        .expect("exited timeout")
        .expect("exited notification");
    sup.handle_process_notification(note).await;

    let metrics = sup
        .read_metrics(&dev_id, "en", Some(":1.2"))
        .await
        .expect("degraded read_metrics must return cached metrics instead of TransportError");
    let left = metrics
        .iter()
        .find(|m| m.id == "battery_left")
        .expect("cached left");
    let right = metrics
        .iter()
        .find(|m| m.id == "battery_right")
        .expect("cached right");
    let case = metrics
        .iter()
        .find(|m| m.id == "battery_case")
        .expect("cached case");
    assert_eq!(left.percent, Some(97));
    assert_eq!(left.state, MetricState::Cached);
    assert_eq!(right.percent, Some(84));
    assert_eq!(right.state, MetricState::Cached);
    assert_eq!(case.percent, Some(62));
    assert_eq!(case.state, MetricState::Cached);

    let metrics_ru = sup
        .read_metrics(&dev_id, "ru_RU.UTF-8", Some(":1.2"))
        .await
        .expect("degraded read_metrics ru");
    let left_ru = metrics_ru
        .iter()
        .find(|m| m.id == "battery_left")
        .expect("cached left ru");
    assert!(left_ru.tooltip.contains("последнее известное"));

    sup.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn set_proxy_persists_restarts_idle_driver_and_clears_env() {
    let (root, config, _close_marker) = setup_razer_fixture("proxy-idle");
    let proxy_marker = root.join("proxy_env.txt");
    let daemon_toml = root.join("config/daemon.toml");
    let (sup, _proc_rx, _delta_rx) = Supervisor::new(config);
    sup.refresh_all().await;

    let gen0 = sup.state.read().await.running_drivers["razer"]
        .process
        .generation();
    assert_eq!(
        fs::read_to_string(&proxy_marker)
            .expect("read initial proxy marker")
            .trim(),
        "<unset>"
    );

    let bad = sup
        .set_proxy("ftp://alice:s3cr3t@127.0.0.1:21")
        .await
        .expect_err("invalid scheme must fail");
    assert_eq!(bad.code, ContractErrorCode::InvalidArgs);
    assert_eq!(sup.redacted_proxy().await, "");
    assert!(!daemon_toml.exists());

    let redacted = sup
        .set_proxy("socks5h://alice:s3cr3t@127.0.0.1:1080")
        .await
        .expect("set valid proxy");
    assert_eq!(redacted, "socks5h://[redacted]@127.0.0.1:1080");
    assert_eq!(
        sup.redacted_proxy().await,
        "socks5h://[redacted]@127.0.0.1:1080"
    );
    let file_mode = fs::metadata(&daemon_toml)
        .expect("stat daemon.toml")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(file_mode, 0o600);
    let gen1 = sup.state.read().await.running_drivers["razer"]
        .process
        .generation();
    assert!(gen1 > gen0, "idle driver must restart on SetProxy");
    assert_eq!(
        fs::read_to_string(&proxy_marker)
            .expect("read updated proxy marker")
            .trim(),
        "socks5h://alice:s3cr3t@127.0.0.1:1080"
    );

    assert_eq!(sup.set_proxy("").await.expect("clear proxy"), "");
    assert_eq!(sup.redacted_proxy().await, "");
    assert!(!daemon_toml.exists());
    assert_eq!(
        fs::read_to_string(&proxy_marker)
            .expect("read cleared proxy marker")
            .trim(),
        "<unset>"
    );

    sup.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn set_proxy_defers_driver_restart_during_active_firmware_job() {
    let (root, config, _close_marker) = setup_razer_fixture("proxy-active-job");
    let proxy_marker = root.join("proxy_env.txt");
    let (sup, _proc_rx, mut delta_rx) = Supervisor::new(config);
    sup.refresh_all().await;

    let dev_id = sup.list_devices().await[0].descriptor.id.clone();
    let gen0 = sup.state.read().await.running_drivers["razer"]
        .process
        .generation();

    let _ = sup
        .invoke_action(
            &dev_id,
            "start_job",
            ActionInput::default(),
            Confirmation::Confirmed,
            "en",
            Some(":1.1"),
        )
        .await
        .expect("start job");
    while delta_rx.try_recv().is_ok() {}

    let next_redacted = sup
        .set_proxy("http://127.0.0.1:8118")
        .await
        .expect("set proxy during active job");
    assert_eq!(next_redacted, "http://127.0.0.1:8118");
    assert_eq!(sup.redacted_proxy().await, "http://127.0.0.1:8118");
    {
        let st = sup.state.read().await;
        assert_eq!(
            st.running_drivers["razer"].process.generation(),
            gen0,
            "driver with active job must not be interrupted by SetProxy"
        );
        assert!(
            st.pending_proxy_restarts.contains("razer"),
            "deferred proxy restart must be recorded"
        );
    }

    let _ = sup
        .invoke_action(
            &dev_id,
            "finish_job",
            ActionInput::default(),
            Confirmation::Confirmed,
            "en",
            Some(":1.1"),
        )
        .await
        .expect("finish job");
    let mut saw_refresh = false;
    while let Ok(delta) = delta_rx.try_recv() {
        if matches!(delta, SupervisorDelta::RefreshRequested) {
            saw_refresh = true;
        }
    }
    assert!(
        saw_refresh,
        "finishing active job with pending proxy restart must request refresh"
    );

    sup.refresh_all().await;
    let gen1 = sup.state.read().await.running_drivers["razer"]
        .process
        .generation();
    assert!(gen1 > gen0, "driver must restart after active job finishes");
    assert_eq!(
        fs::read_to_string(&proxy_marker)
            .expect("read deferred proxy marker")
            .trim(),
        "http://127.0.0.1:8118"
    );

    sup.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

fn drain_refresh_requests(delta_rx: &mut tokio::sync::mpsc::Receiver<SupervisorDelta>) -> usize {
    let mut count = 0_usize;
    while let Ok(delta) = delta_rx.try_recv() {
        if matches!(delta, SupervisorDelta::RefreshRequested) {
            count += 1;
        }
    }
    count
}

async fn invoke_job_action(sup: &Supervisor, dev_id: &str, action: &str) {
    let _ = sup
        .invoke_action(
            dev_id,
            action,
            ActionInput::default(),
            Confirmation::Confirmed,
            "en",
            Some(":1.1"),
        )
        .await
        .expect(action);
}

async fn ordered_pair(sup: &Supervisor, tag: &str, reverse: bool) -> (String, String) {
    let devices = sup.list_devices().await;
    assert_eq!(devices.len(), 2, "{tag}: expected 2 razer devices");
    if reverse {
        (
            devices[1].descriptor.id.clone(),
            devices[0].descriptor.id.clone(),
        )
    } else {
        (
            devices[0].descriptor.id.clone(),
            devices[1].descriptor.id.clone(),
        )
    }
}

async fn complete_headless_device(
    sup: &Arc<Supervisor>,
    complete_flag: &std::path::Path,
    gen0: u64,
    dev_id: &str,
) {
    let serial = dev_id.rsplit(':').next().expect("device serial");
    fs::write(format!("{}.{serial}", complete_flag.display()), "done\n")
        .expect("write per-device complete flag");
    sup.handle_process_notification(ProcessNotification::Event {
        driver_id: "razer".to_owned(),
        generation: gen0,
        event: RpcEvent::SectionChanged {
            rpc_version: RPC_VERSION_V1.to_owned(),
            device_id: dev_id.to_owned(),
            section_id: "firmware".to_owned(),
        },
    })
    .await;
}

async fn wait_until_job_cleared(sup: &Supervisor, dev_id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if !sup.state.read().await.active_jobs.contains(dev_id) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for active_jobs to clear {dev_id}");
}

#[tokio::test]
async fn two_device_proxy_restart_waits_for_last_job_in_both_orders() {
    for (tag, reverse) in [("two-dev-proxy-fwd", false), ("two-dev-proxy-rev", true)] {
        let (root, config, _close_marker) = setup_razer_fixture_with_second(tag, true);
        let proxy_marker = root.join("proxy_env.txt");
        let (sup, _proc_rx, mut delta_rx) = Supervisor::new(config);
        sup.refresh_all().await;

        let (first, second) = ordered_pair(&sup, tag, reverse).await;
        let gen0 = sup.state.read().await.running_drivers["razer"]
            .process
            .generation();
        invoke_job_action(&sup, &first, "start_job").await;
        invoke_job_action(&sup, &second, "start_job").await;
        let _ = drain_refresh_requests(&mut delta_rx);

        let redacted = sup
            .set_proxy("http://127.0.0.1:8118")
            .await
            .expect("set proxy during two active jobs");
        assert_eq!(redacted, "http://127.0.0.1:8118");
        assert_eq!(
            sup.state.read().await.running_drivers["razer"]
                .process
                .generation(),
            gen0
        );
        let _ = drain_refresh_requests(&mut delta_rx);

        invoke_job_action(&sup, &first, "finish_job").await;
        assert_eq!(
            drain_refresh_requests(&mut delta_rx),
            0,
            "{tag}: finishing first of two jobs must not request refresh"
        );
        {
            let st = sup.state.read().await;
            assert_eq!(st.running_drivers["razer"].process.generation(), gen0);
            assert!(
                st.pending_proxy_restarts.contains("razer"),
                "{tag}: pending proxy restart must be preserved while second job is active"
            );
        }

        invoke_job_action(&sup, &second, "finish_job").await;
        assert_eq!(
            drain_refresh_requests(&mut delta_rx),
            1,
            "{tag}: finishing last job must emit exactly one RefreshRequested"
        );

        sup.refresh_all().await;
        assert!(
            sup.state.read().await.running_drivers["razer"]
                .process
                .generation()
                > gen0,
            "{tag}: refresh_all after last job must restart driver"
        );
        assert_eq!(
            fs::read_to_string(&proxy_marker)
                .expect("read proxy marker")
                .trim(),
            "http://127.0.0.1:8118"
        );

        sup.shutdown_all().await;
        let _ = fs::remove_dir_all(&root);
    }
}

async fn run_two_device_headless_case(tag: &str, remove_manifest: bool, reverse: bool) {
    let (root, config, close_marker) = setup_razer_fixture_with_second(tag, true);
    let complete_flag = root.join("complete.flag");
    let shutdown_marker = root.join("shutdown.txt");
    let mf_path = root.join("share/open-audioctl/drivers/razer.toml");
    let (sup, _proc_rx, mut delta_rx) = Supervisor::new(config);
    sup.refresh_all().await;
    let _ = drain_refresh_requests(&mut delta_rx);

    let (first, second) = ordered_pair(&sup, tag, reverse).await;
    let gen0 = sup.state.read().await.running_drivers["razer"]
        .process
        .generation();
    invoke_job_action(&sup, &first, "start_job").await;
    invoke_job_action(&sup, &second, "start_job").await;
    assert_eq!(
        sup.recommendations().await.recommendations[0].reason,
        Reason::ActiveJob
    );

    if remove_manifest {
        fs::remove_file(&mf_path).expect("remove manifest");
    } else {
        let mut mf_text = fs::read_to_string(&mf_path).expect("read manifest");
        mf_text.push_str("\n# upgraded revision\n");
        fs::write(&mf_path, mf_text).expect("update manifest");
    }
    sup.refresh_all().await;
    let _ = drain_refresh_requests(&mut delta_rx);
    assert_eq!(
        sup.recommendations().await.recommendations[0].reason,
        Reason::ActiveJob
    );

    sup.close_session(&first, Some(":1.1")).await;
    sup.close_session(&second, Some(":1.1")).await;
    assert!(!close_marker.exists());

    complete_headless_device(&sup, &complete_flag, gen0, &first).await;
    wait_until_job_cleared(&sup, &first).await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        drain_refresh_requests(&mut delta_rx),
        0,
        "{tag}: first headless completion must not emit RefreshRequested"
    );
    {
        let st = sup.state.read().await;
        if remove_manifest {
            assert!(st.pending_uninstalls.contains("razer"));
        } else {
            assert!(st.pending_upgrades.contains_key("razer"));
        }
    }
    let closed_after_first = fs::read_to_string(&close_marker).unwrap_or_default();
    assert!(closed_after_first.lines().any(|l| l == first));
    assert!(!closed_after_first.lines().any(|l| l == second));

    complete_headless_device(&sup, &complete_flag, gen0, &second).await;
    let mut refresh_count = 0_usize;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(delta)) =
            tokio::time::timeout(Duration::from_millis(150), delta_rx.recv()).await
        {
            if matches!(delta, SupervisorDelta::RefreshRequested) {
                refresh_count += 1;
            }
        } else if refresh_count > 0 {
            break;
        }
    }
    assert_eq!(
        refresh_count, 1,
        "{tag}: last headless completion must emit strictly one RefreshRequested"
    );

    sup.refresh_all().await;
    assert_eq!(
        sup.recommendations().await.recommendations[0].reason,
        if remove_manifest {
            Reason::DriverMissing
        } else {
            Reason::Ready
        }
    );
    if remove_manifest {
        assert!(sup.state.read().await.running_drivers.is_empty());
        assert!(shutdown_marker.exists());
    } else {
        assert!(
            sup.state.read().await.running_drivers["razer"]
                .process
                .generation()
                > gen0
        );
    }

    sup.shutdown_all().await;
    let _ = fs::remove_dir_all(&root);
}

#[tokio::test]
async fn two_device_headless_upgrade_and_uninstall_wait_for_last_job() {
    run_two_device_headless_case("two-dev-upgrade-fwd", false, false).await;
    run_two_device_headless_case("two-dev-upgrade-rev", false, true).await;
    run_two_device_headless_case("two-dev-uninstall", true, false).await;
}

#[tokio::test]
async fn restoring_original_manifest_drops_stale_pending_upgrade_regardless_of_proxy() {
    for (tag, with_proxy) in [
        ("revert-mf-no-proxy", false),
        ("revert-mf-with-proxy", true),
    ] {
        let (root, config, _close_marker) = setup_razer_fixture(tag);
        let mf_path = root.join("share/open-audioctl/drivers/razer.toml");
        let saved_mf = root.join("razer.toml.orig");
        let orig_mf = fs::read_to_string(&mf_path).expect("read original manifest");
        let (sup, _proc_rx, mut delta_rx) = Supervisor::new(config);
        sup.refresh_all().await;
        let dev_id = sup.list_devices().await[0].descriptor.id.clone();

        invoke_job_action(&sup, &dev_id, "start_job").await;

        // Replace manifest while job is active -> recorded in pending_upgrades.
        fs::rename(&mf_path, &saved_mf).expect("stash original manifest");
        fs::write(&mf_path, format!("{orig_mf}\n# temporary change\n")).expect("write modified");
        fs::set_permissions(&mf_path, fs::Permissions::from_mode(0o644)).expect("chmod modified");
        sup.refresh_all().await;
        assert!(
            sup.state
                .read()
                .await
                .pending_upgrades
                .contains_key("razer")
        );

        if with_proxy {
            let _ = sup
                .set_proxy("http://127.0.0.1:8119")
                .await
                .expect("set proxy");
            assert!(
                sup.state
                    .read()
                    .await
                    .pending_proxy_restarts
                    .contains("razer")
            );
        }

        // Restore exact original manifest file (same inode/mtime/content fingerprint) before job finishes.
        fs::rename(&saved_mf, &mf_path).expect("restore original manifest");
        sup.refresh_all().await;
        {
            let st = sup.state.read().await;
            assert!(
                !st.pending_upgrades.contains_key("razer"),
                "{tag}: restoring original manifest must clear stale pending_upgrades"
            );
            assert_eq!(
                st.pending_proxy_restarts.contains("razer"),
                with_proxy,
                "{tag}: pending_proxy_restarts must reflect proxy state independently"
            );
        }
        while delta_rx.try_recv().is_ok() {}

        let _ = sup
            .invoke_action(
                &dev_id,
                "finish_job",
                ActionInput::default(),
                Confirmation::Confirmed,
                "en",
                Some(":1.1"),
            )
            .await
            .expect("finish job");
        let mut refresh_count = 0_usize;
        while let Ok(delta) = delta_rx.try_recv() {
            if matches!(delta, SupervisorDelta::RefreshRequested) {
                refresh_count += 1;
            }
        }
        assert_eq!(
            refresh_count,
            usize::from(with_proxy),
            "{tag}: RefreshRequested count mismatch after manifest revert"
        );

        sup.shutdown_all().await;
        let _ = fs::remove_dir_all(&root);
    }
}
