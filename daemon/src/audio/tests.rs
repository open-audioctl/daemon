use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use open_audioctl_contract::{ControlPayload, Locale, validate};
use serde_json::json;
use tokio::sync::mpsc;

use super::{
    AudioCommandRunner, AudioError, CoalescedAudioCache, SYSTEM_LDAC_QUALITY_CONTROL_ID,
    SYSTEM_PROFILE_CONTROL_ID, build_system_audio_section, parse_pw_dump, read_audio_with,
    set_audio_with, spawn_audio_coalescer,
};

type CallLog = Arc<Mutex<Vec<(String, Vec<String>)>>>;

#[derive(Clone, Copy)]
enum LdacProps {
    Absent,
    Present,
}

fn sample_dump(active: &str, codec: &str, ldac_props: LdacProps, serial: u64) -> String {
    let (prop_info, props) = match ldac_props {
        LdacProps::Present => (
            json!([{
                "id": "quality",
                "description": "LDAC quality",
                "labels": [0, "auto", 1, "hq", 2, "sq", 3, "mq"]
            }]),
            json!([{ "quality": 0 }]),
        ),
        LdacProps::Absent => (json!([]), json!([])),
    };
    json!([
        {
            "id": 99,
            "type": "PipeWire:Interface:Device",
            "info": {
                "props": {
                    "api.bluez5.address": "11:22:33:44:55:66",
                    "device.name": "bluez_card.other"
                },
                "params": {
                    "EnumProfile": [{"name": "a2dp-sink", "description": "LDAC", "classes": [["Audio/Sink", 1]]}],
                    "Profile": [{"name": "a2dp-sink", "description": "LDAC"}]
                }
            }
        },
        {
            "id": 42,
            "type": "PipeWire:Interface:Device",
            "info": {
                "props": {
                    "api.bluez5.address": "AA:BB:CC:DD:EE:FF",
                    "device.name": "bluez_card.xm6"
                },
                "params": {
                    "EnumProfile": [
                        {"name": "off", "description": "Off"},
                        {"name": "a2dp-sink-sbc_xq", "description": "High Fidelity Playback (A2DP Sink, codec SBC-XQ)", "classes": [["Audio/Sink", 1]]},
                        {"name": "a2dp-sink", "description": "High Fidelity Playback (A2DP Sink, codec LDAC)", "classes": [["Audio/Sink", 1]]},
                        {"name": "headset-head-unit", "description": "Handsfree Head Unit (HFP)", "classes": [["Audio/Sink", 1], ["Audio/Source", 1]]}
                    ],
                    "Profile": [{"name": active, "description": active}]
                }
            }
        },
        {
            "id": 77,
            "type": "PipeWire:Interface:Node",
            "info": {
                "state": "running",
                "props": {
                    "api.bluez5.address": "AA:BB:CC:DD:EE:FF",
                    "device.id": 42,
                    "media.class": "Audio/Sink",
                    "node.name": "bluez_output.AA_BB_CC_DD_EE_FF.1",
                    "api.bluez5.codec": codec,
                    "object.serial": serial
                },
                "params": {
                    "Format": [{"rate": 48_000, "format": "S16LE"}],
                    "PropInfo": prop_info,
                    "Props": props
                }
            }
        }
    ])
    .to_string()
}

#[tokio::test]
async fn selects_sbc_xq_over_second_card_and_never_changes_profile_on_read() {
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let calls_c = Arc::clone(&calls);
    let dump = sample_dump("a2dp-sink-sbc_xq", "sbc_xq", LdacProps::Absent, 100);
    let runner = AudioCommandRunner::Mock(Arc::new(move |prog, args| {
        calls_c
            .lock()
            .expect("lock")
            .push((prog.to_owned(), args.to_vec()));
        Ok(dump.clone())
    }));

    let state = read_audio_with(&runner, "AA:BB:CC:DD:EE:FF")
        .await
        .expect("read audio");
    assert_eq!(state.card_name.as_deref(), Some("bluez_card.xm6"));
    assert_eq!(state.active_profile.as_deref(), Some("a2dp-sink-sbc_xq"));
    assert_eq!(state.codec.as_deref(), Some("sbc_xq"));
    assert_eq!(state.sample_rate, Some(48_000));
    assert_eq!(state.ldac_quality_options, []);
    assert_eq!(calls.lock().expect("lock").len(), 1);
    assert_eq!(calls.lock().expect("lock")[0].0, "pw-dump");
}

#[tokio::test]
async fn explicit_profile_switch_targets_only_matching_card() {
    let calls: CallLog = Arc::new(Mutex::new(Vec::new()));
    let calls_c = Arc::clone(&calls);
    let switched = Arc::new(Mutex::new(false));
    let switched_c = Arc::clone(&switched);
    let runner = AudioCommandRunner::Mock(Arc::new(move |prog, args| {
        calls_c
            .lock()
            .expect("lock")
            .push((prog.to_owned(), args.to_vec()));
        if prog == "pactl" {
            *switched_c.lock().expect("lock") = true;
            return Ok(String::new());
        }
        if *switched_c.lock().expect("lock") {
            Ok(sample_dump("a2dp-sink", "ldac", LdacProps::Present, 200))
        } else {
            Ok(sample_dump(
                "a2dp-sink-sbc_xq",
                "sbc_xq",
                LdacProps::Absent,
                100,
            ))
        }
    }));

    let after = set_audio_with(
        &runner,
        "AA:BB:CC:DD:EE:FF",
        SYSTEM_PROFILE_CONTROL_ID,
        "a2dp-sink",
    )
    .await
    .expect("switch profile");
    assert_eq!(after.active_profile.as_deref(), Some("a2dp-sink"));
    assert_eq!(after.codec.as_deref(), Some("ldac"));
    assert_eq!(after.ldac_quality, Some(0));
    assert_eq!(after.ldac_quality_options.len(), 4);

    let recorded = calls.lock().expect("lock");
    let pactl_call = recorded
        .iter()
        .find(|(p, _)| p == "pactl")
        .expect("pactl call");
    assert_eq!(
        pactl_call.1,
        vec!["set-card-profile", "bluez_card.xm6", "a2dp-sink"]
    );
}

#[tokio::test]
async fn ldac_quality_rejects_serial_change_and_absent_propinfo() {
    let dump_no_q = sample_dump("a2dp-sink", "ldac", LdacProps::Absent, 100);
    let runner_no_q = AudioCommandRunner::Mock(Arc::new(move |_, _| Ok(dump_no_q.clone())));
    assert!(
        set_audio_with(
            &runner_no_q,
            "AA:BB:CC:DD:EE:FF",
            SYSTEM_LDAC_QUALITY_CONTROL_ID,
            "1"
        )
        .await
        .is_err()
    );

    let count = Arc::new(Mutex::new(0_usize));
    let count_c = Arc::clone(&count);
    let runner_changed = AudioCommandRunner::Mock(Arc::new(move |prog, _| {
        assert_ne!(prog, "pw-cli", "must not call pw-cli when serial changed");
        let mut n = count_c.lock().expect("lock");
        *n += 1;
        let serial = if *n == 1 { 100 } else { 101 };
        Ok(sample_dump("a2dp-sink", "ldac", LdacProps::Present, serial))
    }));
    assert!(
        set_audio_with(
            &runner_changed,
            "AA:BB:CC:DD:EE:FF",
            SYSTEM_LDAC_QUALITY_CONTROL_ID,
            "1"
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn handles_missing_device_and_command_failure() {
    let runner_empty = AudioCommandRunner::Mock(Arc::new(|_, _| Ok("[]".to_owned())));
    let st = read_audio_with(&runner_empty, "AA:BB:CC:DD:EE:FF")
        .await
        .expect("empty ok");
    assert!(st.card_name.is_none());
    assert_eq!(st.profiles, []);
    assert!(
        set_audio_with(
            &runner_empty,
            "AA:BB:CC:DD:EE:FF",
            SYSTEM_PROFILE_CONTROL_ID,
            "a2dp-sink"
        )
        .await
        .is_err()
    );

    let runner_fail = AudioCommandRunner::Mock(Arc::new(|_, _| {
        Err(AudioError::CommandFailed("pw-dump failed".into()))
    }));
    assert!(
        read_audio_with(&runner_fail, "AA:BB:CC:DD:EE:FF")
            .await
            .is_err()
    );
}

#[tokio::test]
async fn twenty_notifications_in_100ms_coalesce_to_single_pw_dump() {
    tokio::time::pause();
    let pw_dump_calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&pw_dump_calls);
    let runner = AudioCommandRunner::Mock(Arc::new(move |prog, _| {
        if prog == "pw-dump" {
            calls_c.fetch_add(1, Ordering::SeqCst);
        }
        Ok(sample_dump("a2dp-sink", "ldac", LdacProps::Present, 100))
    }));

    let cache = CoalescedAudioCache::new(runner);
    let (in_tx, in_rx) = mpsc::channel(64);
    let (out_tx, mut out_rx) = mpsc::channel(16);
    let handle = spawn_audio_coalescer(cache, in_rx, Duration::from_millis(200), out_tx);

    for _ in 0..20 {
        in_tx.send(()).await.expect("send notification");
        tokio::time::advance(Duration::from_millis(5)).await;
    }
    tokio::time::advance(Duration::from_millis(250)).await;
    out_rx.recv().await.expect("received coalesced refresh");

    assert_eq!(pw_dump_calls.load(Ordering::SeqCst), 1);
    drop(in_tx);
    handle.abort();
}

#[test]
fn system_audio_section_and_hfp_confirm_validate_against_contract() {
    let dump = sample_dump("a2dp-sink", "ldac", LdacProps::Present, 100);
    let state = parse_pw_dump(&dump, "AA:BB:CC:DD:EE:FF").expect("parse");

    for tag in ["en", "ru_RU.UTF-8"] {
        let locale = Locale::parse(tag);
        let sec = build_system_audio_section("dev-1", &state, &locale);
        validate::validate_section_snapshot(&sec).expect("section valid");

        let profile = sec.groups[0]
            .controls
            .iter()
            .find(|c| c.id == SYSTEM_PROFILE_CONTROL_ID)
            .expect("profile control");
        if let ControlPayload::Choice { options, .. } = &profile.payload {
            let hfp = options
                .iter()
                .find(|o| o.value == "headset-head-unit")
                .expect("hfp option");
            assert!(hfp.confirm.is_some());
        } else {
            panic!("expected Choice payload");
        }
    }
}
