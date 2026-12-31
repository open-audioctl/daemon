use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::Instant;
use zbus::zvariant::{ObjectPath, OwnedValue, Value as ZValue};

use super::{
    Backend, MprisPlayer, PBI_BUS, PlaybackResumer, PlaybackStatus, ProcessInfo, TrackKey,
    extract_active_stream_pids, parse_proc_stat, track_key_from_metadata,
};
use crate::audio::{AudioCommandRunner, AudioError, set_audio_with_resumer};

pub(super) struct TestEnv {
    players: Mutex<Vec<MprisPlayer>>,
    procs: Mutex<HashMap<u32, ProcessInfo>>,
    play_calls: Mutex<Vec<(String, String)>>,
    list_calls: Mutex<usize>,
    fail_list: bool,
    pause_after_polls: Mutex<HashMap<String, usize>>,
}

impl TestEnv {
    fn new(players: Vec<MprisPlayer>, procs: Vec<(u32, ProcessInfo)>) -> Arc<Self> {
        Arc::new(Self {
            players: Mutex::new(players),
            procs: Mutex::new(procs.into_iter().collect()),
            play_calls: Mutex::new(Vec::new()),
            list_calls: Mutex::new(0),
            fail_list: false,
            pause_after_polls: Mutex::new(HashMap::new()),
        })
    }
    pub(super) fn proc_info(&self, pid: u32) -> Option<ProcessInfo> {
        self.procs.lock().expect("lock").get(&pid).cloned()
    }
    pub(super) fn list_players(&self) -> Result<Vec<MprisPlayer>, ()> {
        *self.list_calls.lock().expect("lock") += 1;
        if self.fail_list {
            Err(())
        } else {
            Ok(self.players.lock().expect("lock").clone())
        }
    }
    pub(super) fn inspect_player(&self, bus_name: &str) -> Option<MprisPlayer> {
        let mut countdowns = self.pause_after_polls.lock().expect("lock");
        let mut players = self.players.lock().expect("lock");
        let player = players.iter_mut().find(|p| p.bus_name == bus_name)?;
        if let Some(left) = countdowns.get_mut(bus_name) {
            if *left == 0 {
                player.status = PlaybackStatus::Paused;
            } else {
                *left -= 1;
            }
        }
        Some(player.clone())
    }
    pub(super) fn play(&self, bus_name: &str, unique_owner: &str) {
        self.play_calls
            .lock()
            .expect("lock")
            .push((bus_name.to_owned(), unique_owner.to_owned()));
        if let Some(p) = self
            .players
            .lock()
            .expect("lock")
            .iter_mut()
            .find(|p| p.bus_name == bus_name && p.unique_owner == unique_owner)
        {
            p.status = PlaybackStatus::Playing;
        }
    }
    fn calls(&self) -> Vec<(String, String)> {
        self.play_calls.lock().expect("lock").clone()
    }
}

fn resumer_for(env: &Arc<TestEnv>, wait_ms: u64, poll_ms: u64) -> PlaybackResumer {
    PlaybackResumer {
        backend: Backend::Test(Arc::clone(env)),
        wait_timeout: Duration::from_millis(wait_ms),
        poll_interval: Duration::from_millis(poll_ms),
    }
}

fn pinfo(ppid: u32, start_time: u64, comm: &str, exe: &str) -> ProcessInfo {
    ProcessInfo {
        ppid,
        start_time: Some(start_time),
        comm: Some(comm.to_owned()),
        exe: Some(exe.to_owned()),
    }
}

fn player(
    bus: &str,
    owner: &str,
    pid: u32,
    status: PlaybackStatus,
    tk: Option<TrackKey>,
) -> MprisPlayer {
    MprisPlayer {
        bus_name: bus.into(),
        unique_owner: owner.into(),
        owner_pid: pid,
        status,
        can_play: Some(true),
        can_control: Some(true),
        track_key: tk,
    }
}

fn vivaldi_procs() -> Vec<(u32, ProcessInfo)> {
    vec![
        (1243, pinfo(1, 10, "systemd", "/usr/lib/systemd/systemd")),
        (
            3_029_464,
            pinfo(1243, 100, "vivaldi-bin", "/opt/vivaldi/vivaldi-bin"),
        ),
        (
            3_030_548,
            pinfo(3_029_464, 105, "vivaldi-bin", "/opt/vivaldi/vivaldi-bin"),
        ),
        (
            3_029_703,
            pinfo(
                3_029_464,
                102,
                "plasma-browser-",
                "/usr/bin/plasma-browser-integration-host",
            ),
        ),
        (
            1_884_694,
            pinfo(1243, 50, "chrome", "/opt/google/chrome/chrome"),
        ),
        (
            1_884_999,
            pinfo(1_884_694, 55, "chrome", "/opt/google/chrome/chrome"),
        ),
    ]
}

fn dump_with_streams(
    active_profile: &str,
    codec: &str,
    ldac_q: Option<i64>,
    include_node: bool,
) -> String {
    let mut items = vec![
        json!({
            "id": 42, "type": "PipeWire:Interface:Device",
            "info": {
                "props": { "api.bluez5.address": "AA:BB:CC:DD:EE:FF", "device.name": "bluez_card.xm6" },
                "params": {
                    "EnumProfile": [
                        {"name": "a2dp-sink-sbc_xq", "description": "SBC-XQ", "classes": [["Audio/Sink", 1]]},
                        {"name": "a2dp-sink", "description": "LDAC", "classes": [["Audio/Sink", 1]]}
                    ],
                    "Profile": [{"name": active_profile, "description": active_profile}]
                }
            }
        }),
        json!({ "id": 99, "type": "PipeWire:Interface:Node", "info": { "state": "running", "props": { "media.class": "Audio/Sink" } } }),
        json!({ "id": 77, "type": "PipeWire:Interface:Node", "info": { "state": "running", "props": { "media.class": "Stream/Output/Audio", "application.process.id": 3_030_548 } } }),
        json!({ "id": 78, "type": "PipeWire:Interface:Node", "info": { "state": "running", "props": { "media.class": "Stream/Output/Audio", "application.process.id": 1_884_999 } } }),
        json!({ "id": 100, "type": "PipeWire:Interface:Link", "info": { "state": "active", "output-node-id": 77, "input-node-id": 73 } }),
        json!({ "id": 101, "type": "PipeWire:Interface:Link", "info": { "state": "active", "output-node-id": 78, "input-node-id": 99 } }),
    ];
    if include_node {
        let (prop_info, props) = ldac_q.map_or_else(
            || (json!([]), json!([])),
            |q| {
                (
                    json!([{"id": "quality", "description": "LDAC quality", "labels": [0, "auto", 1, "hq", 2, "sq", 3, "mq"]}]),
                    json!([{"quality": q}]),
                )
            },
        );
        items.push(json!({
            "id": 73, "type": "PipeWire:Interface:Node",
            "info": {
                "state": "running",
                "props": { "api.bluez5.address": "AA:BB:CC:DD:EE:FF", "device.id": 42, "media.class": "Audio/Sink", "api.bluez5.codec": codec, "object.serial": 100 },
                "params": { "Format": [{"rate": 48_000, "format": "S16LE"}], "PropInfo": prop_info, "Props": props }
            }
        }));
    }
    serde_json::to_string(&items).expect("serialize")
}

fn switch_runner(
    pause_env: Option<Arc<TestEnv>>,
    include_after_node: bool,
    fail_pactl: bool,
) -> AudioCommandRunner {
    let switched = Arc::new(Mutex::new(false));
    AudioCommandRunner::Mock(Arc::new(move |prog, _| {
        if prog == "pactl" {
            if fail_pactl {
                return Err(AudioError::CommandFailed("pactl failed".into()));
            }
            *switched.lock().expect("lock") = true;
            if let Some(env) = &pause_env {
                for p in env.players.lock().expect("lock").iter_mut() {
                    p.status = PlaybackStatus::Paused;
                }
            }
            return Ok(String::new());
        }
        Ok(if *switched.lock().expect("lock") {
            dump_with_streams(
                "a2dp-sink",
                "ldac",
                include_after_node.then_some(0),
                include_after_node,
            )
        } else {
            dump_with_streams("a2dp-sink-sbc_xq", "sbc_xq", None, true)
        })
    }))
}

#[test]
fn parses_proc_stat_stream_pids_and_zvariant_metadata() {
    let line =
        "4242 (Web Content (1)) S 1234 4242 4242 0 -1 4194304 1 0 0 0 0 0 0 0 20 0 1 0 9876543 0 0";
    assert_eq!(
        parse_proc_stat(line),
        Some(("Web Content (1)".into(), 1234, Some(9_876_543)))
    );
    let items = vec![
        json!({ "id": 95, "type": "PipeWire:Interface:Client", "info": { "props": { "pipewire.sec.pid": "5050" } } }),
        json!({ "id": 10, "type": "PipeWire:Interface:Node", "info": { "state": "running", "props": { "media.class": "Stream/Output/Audio", "client.id": 95 } } }),
        json!({ "id": 11, "type": "PipeWire:Interface:Node", "info": { "state": "idle", "props": { "media.class": "Stream/Output/Audio", "application.process.id": 6060 } } }),
        json!({ "id": 12, "type": "PipeWire:Interface:Node", "info": { "state": "running", "props": { "media.class": "Stream/Output/Audio", "application.process.id": 7070 } } }),
        json!({ "id": 13, "type": "PipeWire:Interface:Node", "info": { "state": "running", "props": { "media.class": "Stream/Output/Audio", "application.process.id": 8080 } } }),
        json!({ "id": 100, "type": "PipeWire:Interface:Link", "info": { "state": "active", "output-node-id": 10, "input-node-id": 73 } }),
        json!({ "id": 101, "type": "PipeWire:Interface:Link", "info": { "state": "active", "output-node-id": 11, "input-node-id": 73 } }),
        json!({ "id": 102, "type": "PipeWire:Interface:Link", "info": { "state": "paused", "output-node-id": 12, "input-node-id": 73 } }),
        json!({ "id": 103, "type": "PipeWire:Interface:Link", "info": { "state": "active", "output-node-id": 13, "input-node-id": 42 } }),
    ];
    assert_eq!(extract_active_stream_pids(&items, 73), vec![5050]);

    let mut meta: HashMap<String, OwnedValue> = HashMap::new();
    meta.insert(
        "mpris:trackid".into(),
        OwnedValue::try_from(ZValue::from(
            ObjectPath::try_from("/org/videolan/vlc/playlist/1").expect("path"),
        ))
        .expect("ov"),
    );
    meta.insert(
        "xesam:url".into(),
        OwnedValue::from(zbus::zvariant::Str::from("file:///tmp/a.ogg")),
    );
    meta.insert(
        "xesam:artist".into(),
        OwnedValue::try_from(ZValue::from(vec!["Artist1"])).expect("arr"),
    );
    let owned = OwnedValue::try_from(ZValue::from(meta)).expect("dict");
    assert_eq!(
        track_key_from_metadata(&owned),
        TrackKey::from_parts(
            Some("/org/videolan/vlc/playlist/1"),
            Some("file:///tmp/a.ogg"),
            None,
            &["Artist1"],
            None
        )
    );
}

#[tokio::test]
async fn profile_switch_resumes_vivaldi_dedupes_pbi_and_ignores_other_output() {
    tokio::time::pause();
    let tk = TrackKey::from_parts(Some("/t/1"), None, Some("s1"), &[], None);
    let env = TestEnv::new(
        vec![
            player(PBI_BUS, ":1.300", 3_029_703, PlaybackStatus::Playing, tk),
            player(
                "org.mpris.MediaPlayer2.vivaldi.instance3029464",
                ":1.200",
                3_029_464,
                PlaybackStatus::Playing,
                tk,
            ),
            player(
                "org.mpris.MediaPlayer2.chromium.instance1884694",
                ":1.100",
                1_884_694,
                PlaybackStatus::Playing,
                tk,
            ),
        ],
        vivaldi_procs(),
    );
    let runner = switch_runner(Some(Arc::clone(&env)), true, false);
    let after = set_audio_with_resumer(
        &runner,
        &resumer_for(&env, 1500, 100),
        "AA:BB:CC:DD:EE:FF",
        "system.profile",
        "a2dp-sink",
    )
    .await
    .expect("switch");
    assert_eq!(after.codec.as_deref(), Some("ldac"));
    assert_eq!(
        env.calls(),
        vec![(
            "org.mpris.MediaPlayer2.vivaldi.instance3029464".into(),
            ":1.200".into()
        )]
    );
}

#[tokio::test]
async fn delayed_async_pause_and_pbi_only_fallback() {
    tokio::time::pause();
    let tk = TrackKey::from_parts(Some("/t/2"), None, None, &[], None);
    let env = TestEnv::new(
        vec![
            player(PBI_BUS, ":1.300", 3_029_703, PlaybackStatus::Playing, tk),
            player(
                "org.mpris.MediaPlayer2.chromium.instance1884694",
                ":1.100",
                1_884_694,
                PlaybackStatus::Playing,
                tk,
            ),
        ],
        vivaldi_procs(),
    );
    env.pause_after_polls
        .lock()
        .expect("lock")
        .insert(PBI_BUS.into(), 3);
    let start = Instant::now();
    set_audio_with_resumer(
        &switch_runner(None, true, false),
        &resumer_for(&env, 1500, 100),
        "AA:BB:CC:DD:EE:FF",
        "system.profile",
        "a2dp-sink",
    )
    .await
    .expect("switch");
    assert_eq!(env.calls(), vec![(PBI_BUS.into(), ":1.300".into())]);
    assert!(
        start.elapsed() >= Duration::from_millis(300) && start.elapsed() < Duration::from_secs(1)
    );
}

#[tokio::test]
async fn skips_paused_stopped_replaced_process_changed_track_and_unrelated_siblings() {
    tokio::time::pause();
    let tk_a = TrackKey::from_parts(Some("/a"), None, Some("A"), &[], None);
    let tk_b = TrackKey::from_parts(Some("/b"), None, Some("B"), &[], None);
    let env = TestEnv::new(
        vec![
            player(
                "org.mpris.MediaPlayer2.was_paused",
                ":1.1",
                5001,
                PlaybackStatus::Paused,
                tk_a,
            ),
            player(
                "org.mpris.MediaPlayer2.was_stopped",
                ":1.2",
                5002,
                PlaybackStatus::Stopped,
                tk_a,
            ),
            player(
                "org.mpris.MediaPlayer2.replaced_owner",
                ":1.3",
                5003,
                PlaybackStatus::Playing,
                tk_a,
            ),
            player(
                "org.mpris.MediaPlayer2.replaced_pid_reuse",
                ":1.4",
                5004,
                PlaybackStatus::Playing,
                tk_a,
            ),
            player(
                "org.mpris.MediaPlayer2.track_changed",
                ":1.5",
                5005,
                PlaybackStatus::Playing,
                tk_a,
            ),
            player(
                "org.mpris.MediaPlayer2.sibling_other_app",
                ":1.6",
                9001,
                PlaybackStatus::Playing,
                tk_a,
            ),
        ],
        vec![
            (1243, pinfo(1, 10, "systemd", "/usr/lib/systemd/systemd")),
            (900, pinfo(1, 11, "custom-wm", "/usr/bin/custom-wm")),
            (5001, pinfo(1243, 100, "mpv", "/usr/bin/mpv")),
            (5002, pinfo(1243, 101, "vlc", "/usr/bin/vlc")),
            (5003, pinfo(1243, 102, "elisa", "/usr/bin/elisa")),
            (5004, pinfo(1243, 103, "rhythmbox", "/usr/bin/rhythmbox")),
            (5005, pinfo(1243, 104, "audacious", "/usr/bin/audacious")),
            (9001, pinfo(900, 105, "mpv", "/usr/bin/mpv")),
            (9002, pinfo(900, 106, "vlc", "/usr/bin/vlc")),
        ],
    );
    let items: Vec<Value> = [5001_u32, 5002, 5003, 5004, 5005, 9002]
        .into_iter()
        .enumerate()
        .flat_map(|(i, pid)| {
            let nid = 10 + i as u64;
            [
                json!({ "id": nid, "type": "PipeWire:Interface:Node", "info": { "state": "running", "props": { "media.class": "Stream/Output/Audio", "application.process.id": pid } } }),
                json!({ "id": 100 + nid, "type": "PipeWire:Interface:Link", "info": { "state": "active", "output-node-id": nid, "input-node-id": 73 } }),
            ]
        })
        .collect();

    let resumer = resumer_for(&env, 300, 50);
    let captured = resumer.capture_for_sink(&items, 73).await;
    assert_eq!(captured.players.len(), 3);
    {
        let mut list = env.players.lock().expect("lock");
        list[2].unique_owner = ":1.999".into();
        list[2].status = PlaybackStatus::Paused;
        list[3].status = PlaybackStatus::Paused;
        list[4].track_key = tk_b;
        list[4].status = PlaybackStatus::Paused;
    }
    env.procs
        .lock()
        .expect("lock")
        .insert(5004, pinfo(1243, 999, "rhythmbox", "/usr/bin/rhythmbox"));
    resumer.resume_after_switch(captured).await;
    assert_eq!(env.calls(), Vec::<(String, String)>::new());
}

#[expect(
    clippy::too_many_lines,
    reason = "exercises LDAC noop, quality switch, MPRIS non-fatal failure, pactl failure, and missing-node cases in sequence"
)]
#[tokio::test]
async fn ldac_quality_and_failure_paths() {
    tokio::time::pause();
    let tk = TrackKey::from_parts(Some("/t/3"), None, None, &[], None);
    let env = TestEnv::new(
        vec![player(
            "org.mpris.MediaPlayer2.vivaldi.instance3029464",
            ":1.200",
            3_029_464,
            PlaybackStatus::Playing,
            tk,
        )],
        vivaldi_procs(),
    );
    let quality = Arc::new(Mutex::new(0_i64));
    let (qc, env_c) = (Arc::clone(&quality), Arc::clone(&env));
    let runner = AudioCommandRunner::Mock(Arc::new(move |prog, _| {
        if prog == "pw-cli" {
            *qc.lock().expect("lock") = 1;
            env_c.players.lock().expect("lock")[0].status = PlaybackStatus::Paused;
            return Ok(String::new());
        }
        Ok(dump_with_streams(
            "a2dp-sink",
            "ldac",
            Some(*qc.lock().expect("lock")),
            true,
        ))
    }));
    let resumer = resumer_for(&env, 400, 50);

    let noop = set_audio_with_resumer(
        &runner,
        &resumer,
        "AA:BB:CC:DD:EE:FF",
        "system.ldac_quality",
        "0",
    )
    .await
    .expect("noop");
    assert_eq!(noop.ldac_quality, Some(0));
    assert_eq!(*env.list_calls.lock().expect("lock"), 0);

    let updated = set_audio_with_resumer(
        &runner,
        &resumer,
        "AA:BB:CC:DD:EE:FF",
        "system.ldac_quality",
        "1",
    )
    .await
    .expect("change quality");
    assert_eq!(updated.ldac_quality, Some(1));
    assert_eq!(env.calls().len(), 1);

    let fail_env = Arc::new(TestEnv {
        players: Mutex::new(Vec::new()),
        procs: Mutex::new(vivaldi_procs().into_iter().collect()),
        play_calls: Mutex::new(Vec::new()),
        list_calls: Mutex::new(0),
        fail_list: true,
        pause_after_polls: Mutex::new(HashMap::new()),
    });
    let ok = set_audio_with_resumer(
        &switch_runner(None, true, false),
        &resumer_for(&fail_env, 200, 50),
        "AA:BB:CC:DD:EE:FF",
        "system.profile",
        "a2dp-sink",
    )
    .await
    .expect("mpris failure nonfatal");
    assert_eq!(ok.active_profile.as_deref(), Some("a2dp-sink"));

    let env2 = TestEnv::new(
        vec![player(
            "org.mpris.MediaPlayer2.vivaldi.instance3029464",
            ":1.200",
            3_029_464,
            PlaybackStatus::Playing,
            tk,
        )],
        vivaldi_procs(),
    );
    let r2 = resumer_for(&env2, 300, 100);
    assert!(
        set_audio_with_resumer(
            &switch_runner(Some(Arc::clone(&env2)), true, true),
            &r2,
            "AA:BB:CC:DD:EE:FF",
            "system.profile",
            "a2dp-sink"
        )
        .await
        .is_err()
    );
    set_audio_with_resumer(
        &switch_runner(None, true, false),
        &r2,
        "AA:BB:CC:DD:EE:FF",
        "system.profile",
        "a2dp-sink",
    )
    .await
    .expect("stays playing");
    let no_node = set_audio_with_resumer(
        &switch_runner(Some(Arc::clone(&env2)), false, false),
        &r2,
        "AA:BB:CC:DD:EE:FF",
        "system.profile",
        "a2dp-sink",
    )
    .await
    .expect("settles without node");
    assert!(no_node.node_id.is_none());
    assert_eq!(env2.calls(), Vec::<(String, String)>::new());
}
