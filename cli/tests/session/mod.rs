//! Exercise the public stdin/stdout protocol against the real fixture supervisor and D-Bus service.

use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use open_audioctl_contract::{DBUS_DEVICE_INTERFACE_V1, DBUS_SERVICE_NAME};
use open_audioctl_daemon::dbus::{DbusSynchronizer, register_root_interfaces};
use open_audioctl_daemon::default_config;
use open_audioctl_daemon::supervisor::Supervisor;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::timeout;
use zbus::{Connection, MatchRule, MessageStream, message::Type};

struct Bridge {
    child: Child,
    lines: Lines<BufReader<ChildStdout>>,
    events: Vec<Value>,
}

impl Bridge {
    fn start() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_open-audioctl"))
            .arg("session")
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        Self {
            child,
            lines,
            events: vec![],
        }
    }

    async fn next(&mut self) -> Value {
        let line = self
            .lines
            .next_line()
            .await
            .unwrap()
            .expect("bridge closed stdout");
        serde_json::from_str(&line).expect("NDJSON line")
    }

    async fn expect_event(&mut self, expected: Value) {
        loop {
            if let Some(index) = self.events.iter().position(|event| *event == expected) {
                self.events.swap_remove(index);
                return;
            }
            let event = self.next().await;
            assert!(event["event"].is_string(), "unexpected response: {event}");
            self.events.push(event);
        }
    }

    async fn request(&mut self, request: Value) -> Value {
        let input = self.child.stdin.as_mut().unwrap();
        input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        loop {
            let response = self.next().await;
            if response.get("event").is_none() {
                assert_eq!(response["id"], request["id"]);
                return response;
            }
            self.events.push(response);
        }
    }
}

async fn fixture_service() -> Connection {
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures");
    let fixtures = PathBuf::from(std::env::var_os("HOME").unwrap()).join("fixtures");
    fs::create_dir_all(&fixtures).unwrap();
    for name in ["candidates.json", "pw-dump.json"] {
        fs::copy(source.join(name), fixtures.join(name)).unwrap();
    }
    let (sup, _proc_rx, mut deltas) = Supervisor::new(default_config(Some(fixtures)));
    let conn = Connection::session().await.unwrap();
    register_root_interfaces(&conn, Arc::clone(&sup))
        .await
        .unwrap();
    let mut syncer = DbusSynchronizer::new(conn.clone(), Arc::clone(&sup));
    sup.refresh_all().await;
    syncer.sync_devices().await;
    tokio::spawn(async move {
        while let Some(delta) = deltas.recv().await {
            syncer.apply_delta(delta).await;
        }
    });
    conn.request_name(DBUS_SERVICE_NAME).await.unwrap();
    conn
}

#[tokio::test]
async fn sessions_keep_one_sender_and_close_on_eof() {
    if !super::on_private_bus("session::sessions_keep_one_sender_and_close_on_eof") {
        return;
    }
    timeout(Duration::from_secs(5), async {
        let service = fixture_service().await;
        let rule = MatchRule::builder().msg_type(Type::MethodCall)
            .interface(DBUS_DEVICE_INTERFACE_V1).unwrap().build();
        let mut calls = MessageStream::for_match_rule(rule, &service, None).await.unwrap();
        let mut bridge = Bridge::start();
        let listed = bridge.request(json!({"id":1,"method":"list"})).await;
        let entry = listed["result"].as_array().unwrap().iter()
            .find(|dev| dev["address"] == "10:20:30:40:50:60").unwrap();
        let id = &entry["id"];
        let overview = bridge.request(json!({"id":2,"method":"overview","deviceId":id,"locale":"ru_RU.UTF-8"})).await;
        assert_eq!(overview["result"]["metrics"][0]["percent"], 75);
        assert_eq!(overview["result"]["locale"], "ru");
        let section = bridge.request(json!({"id":3,"method":"section","deviceId":id,"sectionId":"system.audio","locale":"en"})).await;
        assert_eq!(section["result"]["sectionId"], "system.audio");
        assert_eq!(section["result"]["locale"], "en");
        for seq in [4, 5] {
            let closed = bridge.request(json!({"id":seq,"method":"close","deviceId":id})).await;
            assert_eq!(closed["result"], true);
        }
        let reopened = bridge.request(json!({"id":6,"method":"overview","deviceId":id})).await;
        assert_eq!(&reopened["result"]["device"]["id"], id);
        drop(bridge.child.stdin.take());
        assert!(bridge.child.wait().await.unwrap().success());
        let mut sender = None;
        for expected in ["GetOverview", "ReadSection", "CloseSession", "GetOverview", "CloseSession"] {
            let msg = calls.next().await.unwrap().unwrap();
            let hdr = msg.header();
            assert_eq!(hdr.member().unwrap().as_str(), expected);
            let name = hdr.sender().unwrap().as_str();
            assert_eq!(sender.get_or_insert_with(|| name.to_owned()), name);
        }
    }).await.expect("session timed out");
}

#[tokio::test]
async fn writes_and_owner_replacement_invalidate_snapshots() {
    if !super::on_private_bus("session::writes_and_owner_replacement_invalidate_snapshots") {
        return;
    }
    timeout(Duration::from_secs(5), async {
        let service = fixture_service().await;
        let mut bridge = Bridge::start();
        let id = "system:bt:10:20:30:40:50:60";
        let change = json!({"id":1,"method":"set","deviceId":id,"controlId":"system.profile","value":"a2dp-sink-ldac","confirmed":true});
        let updated = bridge.request(change).await;
        assert_eq!(updated["result"]["device"]["id"], id, "{updated}");
        bridge.expect_event(json!({"event":"section","deviceId":id,"sectionId":"system.audio"})).await;
        bridge.expect_event(json!({"event":"overview","deviceId":id})).await;
        let closed = bridge.request(json!({"id":2,"method":"close","deviceId":id})).await;
        assert_eq!(closed["result"], true);
        assert!(service.release_name(DBUS_SERVICE_NAME).await.unwrap());
        bridge.expect_event(json!({"event":"owner"})).await;
        let absent = bridge.request(json!({"id":3,"method":"list"})).await;
        assert!(absent["error"].is_string());
        let _replacement = fixture_service().await;
        bridge.expect_event(json!({"event":"owner"})).await;
        let refreshed = bridge.request(json!({"id":4,"method":"refresh"})).await;
        assert_eq!(refreshed["result"], true);
        let overview = bridge.request(json!({"id":5,"method":"overview","deviceId":id})).await;
        assert_eq!(overview["result"]["device"]["id"], id);
        assert!(bridge.child.wait().await.unwrap().success());
    }).await.expect("signal timeout");
}

#[tokio::test]
async fn rejects_ambiguous_frames_before_dispatch() {
    if !super::on_private_bus("session::rejects_ambiguous_frames_before_dispatch") {
        return;
    }
    timeout(Duration::from_secs(5), async {
        let service = fixture_service().await;
        let rule = MatchRule::builder().msg_type(Type::MethodCall).interface(DBUS_DEVICE_INTERFACE_V1).unwrap().build();
        let mut calls = MessageStream::for_match_rule(rule, &service, None).await.unwrap();
        let mut bridge = Bridge::start();
        let id = "system:bt:10:20:30:40:50:60";
        for invalid in [
            json!({"id":0,"method":"list"}),
            json!({"id":1,"method":"SetProxy"}),
            json!({"id":2,"method":"list","path":"/"}),
            json!({"id":3,"method":"overview","deviceId":""}),
            json!({"id":4,"method":"section","deviceId":id,"sectionId":"a\u{0}b"}),
            json!({"id":5,"method":"set","deviceId":id,"controlId":"system.profile","value":"a2dp-sink-ldac"}),
            json!({"id":6,"method":"invoke","deviceId":id,"actionId":"reset","confirmed":false}),
            json!({"id":7,"method":"set","deviceId":id,"controlId":"noise","value":null,"confirmed":true}),
            json!({"id":8,"method":"invoke","deviceId":id,"actionId":"reset","confirmed":true,"args":[]}),
            json!({"id":9,"method":"invoke","deviceId":id,"actionId":"reset","confirmed":true,"args":{"cmd":"id"}}),
            json!({"id":11,"method":"overview","deviceId":"/io/github/open_audioctl"}),
            json!({"id":12,"method":"set","deviceId":id,"controlId":"mode","value":"anc","confirmed":1}),
            json!({"id":13,"method":"set","deviceId":id,"controlId":"eq","value":["rev",[]],"confirmed":true}),
            json!({"id":14,"method":"set","deviceId":id,"controlId":"eq","value":{"revision":"rev","bands":[["bass",1]]},"confirmed":true}),
        ] {
            let reply = bridge.request(invalid).await;
            assert!(reply["error"].is_string(), "{reply}");
        }
        let overview = bridge.request(json!({"id":10,"method":"overview","deviceId":id})).await;
        assert_eq!(overview["result"]["device"]["id"], id);
        let first = calls.next().await.unwrap().unwrap();
        assert_eq!(first.header().member().unwrap().as_str(), "GetOverview");
        assert!(bridge.child.wait().await.unwrap().success());
    }).await.expect("validation timeout");
}

#[tokio::test]
async fn receives_hotplug_after_missing_daemon_and_reads_binary_artwork() {
    if !super::on_private_bus(
        "session::receives_hotplug_after_missing_daemon_and_reads_binary_artwork",
    ) {
        return;
    }
    timeout(Duration::from_secs(5), async {
        let mut bridge = Bridge::start();
        let missing = bridge.request(json!({"id":1,"method":"list"})).await;
        assert!(missing["error"].is_string());
        let _service = fixture_service().await;
        bridge.expect_event(json!({"event":"owner"})).await;
        let listed = bridge.request(json!({"id":2,"method":"list"})).await;
        assert!(listed["result"].as_array().unwrap().iter().any(|d| d["id"] == "system:bt:10:20:30:40:50:60"));

        let assets = PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap()).join("open-audioctl/assets/system");
        fs::create_dir_all(&assets).unwrap();
        let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
        fs::write(assets.join("pixel.png"), base64::engine::general_purpose::STANDARD.decode(png).unwrap()).unwrap();
        let asset = bridge.request(json!({"id":3,"method":"asset","assetId":"system:pixel"})).await;
        assert_eq!(asset["result"], json!({"mimeType":"image/png","data":png}));

        bridge.events.clear();
        let fixtures = PathBuf::from(std::env::var_os("HOME").unwrap()).join("fixtures");
        fs::write(fixtures.join("candidates.json"), "[]").unwrap();
        fs::write(fixtures.join("pw-dump.json"), "[]").unwrap();
        let updated = bridge.request(json!({"id":4,"method":"refresh"})).await;
        assert_eq!(updated["result"], true);
        bridge.expect_event(json!({"event":"devices"})).await;
        let removed = bridge.request(json!({"id":5,"method":"list"})).await;
        assert_eq!(removed["result"], json!([]));
        assert!(bridge.child.wait().await.unwrap().success());
    }).await.expect("topology timeout");
}

#[tokio::test]
async fn recovers_after_malformed_and_oversized_lines() {
    if !super::on_private_bus("session::recovers_after_malformed_and_oversized_lines") {
        return;
    }
    timeout(Duration::from_secs(5), async {
        let _service = fixture_service().await;
        let mut bridge = Bridge::start();
        let input = bridge.child.stdin.as_mut().unwrap();
        input
            .write_all(b"{bad json\n{\"id\":-1,\"method\":\"list\"}\n")
            .await
            .unwrap();
        input
            .write_all(&vec![b' '; 4 * 1024 * 1024 + 1])
            .await
            .unwrap();
        input
            .write_all(b"{\"id\":1,\"method\":\"list\"}\n")
            .await
            .unwrap();
        for _ in 0..3 {
            let error = bridge.next().await;
            assert_eq!(error["id"], 0);
            assert!(error["error"].is_string());
        }
        let list = bridge.request(json!({"id":2,"method":"list"})).await;
        assert!(list["result"].is_array());
        assert!(bridge.child.wait().await.unwrap().success());
    })
    .await
    .expect("frame timeout");
}
