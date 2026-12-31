//! MPRIS playback capture and post-reconnect / post-profile-switch auto-resume.

use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::time::Duration;

use serde_json::Value;
use tokio::time::{Instant, sleep_until, timeout, timeout_at};
use zbus::names::BusName;
use zbus::zvariant::{OwnedValue, Value as ZValue};

const MPRIS_PREFIX: &str = "org.mpris.MediaPlayer2.";
const MPRIS_OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";
const MPRIS_PLAYER_IFACE: &str = "org.mpris.MediaPlayer2.Player";
const DBUS_PROPS_IFACE: &str = "org.freedesktop.DBus.Properties";
const PBI_BUS: &str = "org.mpris.MediaPlayer2.plasma-browser-integration";
const PLAYERCTLD_BUS: &str = "org.mpris.MediaPlayer2.playerctld";
const MAX_ANCESTRY_DEPTH: usize = 8;
const MPRIS_CALL_TIMEOUT: Duration = Duration::from_millis(400);
const CAPTURE_TOTAL_TIMEOUT: Duration = Duration::from_secs(1);
const RESUME_WAIT_TIMEOUT: Duration = Duration::from_millis(1500);
const RESUME_POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlaybackStatus {
    Playing,
    Paused,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TrackKey(u64);

impl TrackKey {
    #[must_use]
    pub(super) fn from_parts(
        track_id: Option<&str>,
        url: Option<&str>,
        title: Option<&str>,
        artists: &[&str],
        album: Option<&str>,
    ) -> Option<Self> {
        let (id, url, title, album) = (
            track_id.filter(|s| !s.is_empty()),
            url.filter(|s| !s.is_empty()),
            title.filter(|s| !s.is_empty()),
            album.filter(|s| !s.is_empty()),
        );
        if id.is_none()
            && url.is_none()
            && title.is_none()
            && album.is_none()
            && !artists.iter().any(|s| !s.is_empty())
        {
            return None;
        }
        let mut hasher = DefaultHasher::new();
        (id, url, title, album).hash(&mut hasher);
        for artist in artists.iter().copied().filter(|s| !s.is_empty()) {
            artist.hash(&mut hasher);
        }
        Some(Self(hasher.finish()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ProcessInfo {
    pub(super) ppid: u32,
    pub(super) start_time: Option<u64>,
    pub(super) comm: Option<String>,
    pub(super) exe: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MprisPlayer {
    pub(super) bus_name: String,
    pub(super) unique_owner: String,
    pub(super) owner_pid: u32,
    pub(super) status: PlaybackStatus,
    pub(super) can_play: Option<bool>,
    pub(super) can_control: Option<bool>,
    pub(super) track_key: Option<TrackKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CapturedPlayer {
    pub(super) bus_name: String,
    pub(super) unique_owner: String,
    pub(super) owner_pid: u32,
    pub(super) owner_start_time: Option<u64>,
    pub(super) track_key: Option<TrackKey>,
}

pub(super) struct CapturedPlayback {
    players: Vec<CapturedPlayer>,
    conn: Option<zbus::Connection>,
}

impl CapturedPlayback {
    #[must_use]
    pub(super) fn empty() -> Self {
        Self {
            players: Vec::new(),
            conn: None,
        }
    }

    #[must_use]
    pub(super) fn is_empty(&self) -> bool {
        self.players.is_empty()
    }
}

enum Backend {
    System,
    Noop,
    #[cfg(test)]
    Test(std::sync::Arc<tests::TestEnv>),
}

pub(super) struct PlaybackResumer {
    backend: Backend,
    wait_timeout: Duration,
    poll_interval: Duration,
}

impl PlaybackResumer {
    #[must_use]
    pub(super) fn system() -> Self {
        Self {
            backend: Backend::System,
            wait_timeout: RESUME_WAIT_TIMEOUT,
            poll_interval: RESUME_POLL_INTERVAL,
        }
    }

    #[must_use]
    pub(super) fn noop() -> Self {
        Self {
            backend: Backend::Noop,
            wait_timeout: Duration::ZERO,
            poll_interval: Duration::ZERO,
        }
    }

    fn proc_info(&self, pid: u32) -> Option<ProcessInfo> {
        match &self.backend {
            Backend::System | Backend::Noop => read_procfs_process_info(pid),
            #[cfg(test)]
            Backend::Test(env) => env.proc_info(pid),
        }
    }

    pub(super) async fn capture_for_sink(
        &self,
        pw_items: &[Value],
        target_sink_node_id: u64,
    ) -> CapturedPlayback {
        let active_pids = extract_active_stream_pids(pw_items, target_sink_node_id);
        if active_pids.is_empty() {
            return CapturedPlayback::empty();
        }
        let (conn, players) = match &self.backend {
            Backend::Noop => return CapturedPlayback::empty(),
            Backend::System => {
                let Ok(Ok(conn)) = timeout(MPRIS_CALL_TIMEOUT, zbus::Connection::session()).await
                else {
                    return CapturedPlayback::empty();
                };
                let list =
                    list_mpris_players_zbus(&conn, Instant::now() + CAPTURE_TOTAL_TIMEOUT).await;
                (Some(conn), list)
            }
            #[cfg(test)]
            Backend::Test(env) => match env.list_players() {
                Ok(list) => (None, list),
                Err(()) => return CapturedPlayback::empty(),
            },
        };
        let players = select_targets(&active_pids, players, |pid| self.proc_info(pid));
        CapturedPlayback { players, conn }
    }

    pub(super) async fn resume_after_switch(&self, captured: CapturedPlayback) {
        if captured.players.is_empty() {
            return;
        }
        let conn = match (&self.backend, captured.conn) {
            (Backend::System, Some(c)) => Some(c),
            (Backend::System, None) => timeout(MPRIS_CALL_TIMEOUT, zbus::Connection::session())
                .await
                .ok()
                .and_then(Result::ok),
            (Backend::Noop, _) => return,
            #[cfg(test)]
            (Backend::Test(_), _) => None,
        };
        let dbus = match conn.as_ref() {
            Some(c) => timeout(MPRIS_CALL_TIMEOUT, zbus::fdo::DBusProxy::new(c))
                .await
                .ok()
                .and_then(Result::ok),
            None => None,
        };
        if matches!(self.backend, Backend::System) && dbus.is_none() {
            return;
        }

        let deadline = Instant::now() + self.wait_timeout;
        let mut pending = captured.players;
        loop {
            let mut still_waiting = Vec::new();
            for candidate in pending {
                if let Some(expected_start) = candidate.owner_start_time
                    && self
                        .proc_info(candidate.owner_pid)
                        .and_then(|i| i.start_time)
                        != Some(expected_start)
                {
                    continue;
                }
                let Some(state) = self
                    .inspect_player(conn.as_ref(), dbus.as_ref(), &candidate.bus_name, deadline)
                    .await
                else {
                    continue;
                };
                if state.unique_owner != candidate.unique_owner
                    || state.owner_pid != candidate.owner_pid
                    || state.track_key != candidate.track_key
                {
                    continue;
                }
                match state.status {
                    PlaybackStatus::Paused => {
                        if state.can_control != Some(false) && state.can_play != Some(false) {
                            self.send_play(conn.as_ref(), &candidate, deadline).await;
                        }
                    }
                    PlaybackStatus::Playing => still_waiting.push(candidate),
                    PlaybackStatus::Stopped | PlaybackStatus::Unknown => {}
                }
            }
            pending = still_waiting;
            if pending.is_empty() || Instant::now() >= deadline {
                break;
            }
            sleep_until((Instant::now() + self.poll_interval).min(deadline)).await;
        }
    }

    async fn inspect_player(
        &self,
        conn: Option<&zbus::Connection>,
        dbus: Option<&zbus::fdo::DBusProxy<'_>>,
        bus_name: &str,
        deadline: Instant,
    ) -> Option<MprisPlayer> {
        match &self.backend {
            Backend::System => {
                let call_deadline = (Instant::now() + MPRIS_CALL_TIMEOUT).min(deadline);
                timeout_at(
                    call_deadline,
                    inspect_mpris_with_dbus(conn?, dbus?, bus_name),
                )
                .await
                .ok()
                .flatten()
            }
            Backend::Noop => None,
            #[cfg(test)]
            Backend::Test(env) => env.inspect_player(bus_name),
        }
    }

    async fn send_play(
        &self,
        conn: Option<&zbus::Connection>,
        candidate: &CapturedPlayer,
        deadline: Instant,
    ) {
        match &self.backend {
            Backend::System => {
                if let Some(conn) = conn {
                    let call_deadline = (Instant::now() + MPRIS_CALL_TIMEOUT).min(deadline);
                    if let Ok(Err(err)) = timeout_at(
                        call_deadline,
                        conn.call_method(
                            Some(candidate.unique_owner.as_str()),
                            MPRIS_OBJECT_PATH,
                            Some(MPRIS_PLAYER_IFACE),
                            "Play",
                            &(),
                        ),
                    )
                    .await
                    {
                        eprintln!(
                            "open-audioctld: MPRIS Play resume failed for {}: {err}",
                            candidate.bus_name
                        );
                    }
                }
            }
            Backend::Noop => {}
            #[cfg(test)]
            Backend::Test(env) => env.play(&candidate.bus_name, &candidate.unique_owner),
        }
    }
}

pub(super) fn extract_active_stream_pids(pw_items: &[Value], target_sink_node_id: u64) -> Vec<u32> {
    let (mut nodes, mut clients) = (HashMap::new(), HashMap::new());
    let mut inbound_links: HashMap<u64, Vec<u64>> = HashMap::new();

    for item in pw_items {
        match item.get("type").and_then(Value::as_str).unwrap_or_default() {
            "PipeWire:Interface:Node" => {
                if let Some(id) = json_u64(item.get("id")) {
                    nodes.insert(id, item);
                }
            }
            "PipeWire:Interface:Client" => {
                if let Some(id) = json_u64(item.get("id")) {
                    clients.insert(id, item);
                }
            }
            "PipeWire:Interface:Link" => {
                let Some(info) = item.get("info") else {
                    continue;
                };
                if info.get("state").and_then(Value::as_str) != Some("active") {
                    continue;
                }
                let inp = json_u64(info.get("input-node-id"))
                    .or_else(|| json_u64(info.pointer("/props/link.input.node")));
                let out = json_u64(info.get("output-node-id"))
                    .or_else(|| json_u64(info.pointer("/props/link.output.node")));
                if let (Some(inp), Some(out)) = (inp, out) {
                    inbound_links.entry(inp).or_default().push(out);
                }
            }
            _ => {}
        }
    }

    let mut visited = HashSet::from([target_sink_node_id]);
    let mut queue = VecDeque::from([target_sink_node_id]);
    let mut pids = BTreeSet::new();
    while let Some(current_id) = queue.pop_front() {
        let Some(upstream_ids) = inbound_links.get(&current_id) else {
            continue;
        };
        for &upstream_id in upstream_ids {
            if !visited.insert(upstream_id) {
                continue;
            }
            let Some(node) = nodes.get(&upstream_id) else {
                continue;
            };
            let media_class = node
                .pointer("/info/props/media.class")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if media_class.contains("Stream/Output/Audio") {
                if node.pointer("/info/state").and_then(Value::as_str) == Some("running")
                    && let Some(pid) = stream_node_pid(node, &clients)
                {
                    pids.insert(pid);
                }
            } else if !media_class.contains("Audio/Sink") && !media_class.contains("Audio/Source") {
                queue.push_back(upstream_id);
            }
        }
    }
    pids.into_iter().collect()
}

fn stream_node_pid(node: &Value, clients: &HashMap<u64, &Value>) -> Option<u32> {
    let as_pid = |v: Option<&Value>| {
        json_u64(v)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&p| p > 0)
    };
    as_pid(node.pointer("/info/props/application.process.id")).or_else(|| {
        let client = clients.get(&json_u64(node.pointer("/info/props/client.id"))?)?;
        as_pid(client.pointer("/info/props/application.process.id"))
            .or_else(|| as_pid(client.pointer("/info/props/pipewire.sec.pid")))
    })
}

fn json_u64(val: Option<&Value>) -> Option<u64> {
    val?.as_u64()
        .or_else(|| val?.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
}

#[derive(Debug, Clone, Copy)]
struct PidMatch {
    group_root: u32,
    mpris_depth: usize,
    stream_depth: usize,
}

fn select_targets<F: FnMut(u32) -> Option<ProcessInfo>>(
    active_stream_pids: &[u32],
    mpris_players: Vec<MprisPlayer>,
    mut lookup_proc: F,
) -> Vec<CapturedPlayer> {
    let mut cache: HashMap<u32, Option<ProcessInfo>> = HashMap::new();
    let stream_chains: Vec<(u32, Vec<u32>)> = active_stream_pids
        .iter()
        .copied()
        .map(|pid| (pid, pid_ancestry(&mut lookup_proc, &mut cache, pid)))
        .filter(|(_, chain)| !chain.is_empty())
        .collect();
    if stream_chains.is_empty() {
        return Vec::new();
    }

    let mut matched = Vec::new();
    for player in mpris_players {
        if player.status != PlaybackStatus::Playing
            || player.can_control == Some(false)
            || player.owner_pid == 0
            || player.unique_owner.is_empty()
        {
            continue;
        }
        let m_chain = pid_ancestry(&mut lookup_proc, &mut cache, player.owner_pid);
        let best = stream_chains
            .iter()
            .filter_map(|(spid, s_chain)| {
                match_player_stream(
                    &mut lookup_proc,
                    &mut cache,
                    &player.bus_name,
                    &m_chain,
                    *spid,
                    s_chain,
                )
            })
            .min_by_key(|m| (m.mpris_depth, m.stream_depth));
        if let Some(pid_match) = best {
            let start_time = cache
                .entry(player.owner_pid)
                .or_insert_with(|| lookup_proc(player.owner_pid))
                .as_ref()
                .and_then(|i| i.start_time);
            matched.push((player, pid_match, start_time));
        }
    }

    matched.sort_by(|a, b| {
        let proxy =
            |n: &str| is_bus_or_instance(n, PBI_BUS) || is_bus_or_instance(n, PLAYERCTLD_BUS);
        (
            proxy(&a.0.bus_name),
            a.1.mpris_depth,
            a.1.stream_depth,
            a.0.bus_name.as_str(),
        )
            .cmp(&(
                proxy(&b.0.bus_name),
                b.1.mpris_depth,
                b.1.stream_depth,
                b.0.bus_name.as_str(),
            ))
    });

    let mut selected: Vec<(MprisPlayer, PidMatch, Option<u64>, Vec<u32>)> = Vec::new();
    for (player, pid_match, start_time) in matched {
        let root_chain = pid_ancestry(&mut lookup_proc, &mut cache, pid_match.group_root);
        let duplicate = selected.iter().any(|(kept, kept_m, _, kept_chain)| {
            kept.unique_owner == player.unique_owner
                || kept_m.group_root == pid_match.group_root
                || kept_chain.contains(&pid_match.group_root)
                || root_chain.contains(&kept_m.group_root)
        });
        if !duplicate {
            selected.push((player, pid_match, start_time, root_chain));
        }
    }

    selected
        .into_iter()
        .map(|(p, _, start_time, _)| CapturedPlayer {
            bus_name: p.bus_name,
            unique_owner: p.unique_owner,
            owner_pid: p.owner_pid,
            owner_start_time: start_time,
            track_key: p.track_key,
        })
        .collect()
}

fn pid_ancestry<F: FnMut(u32) -> Option<ProcessInfo>>(
    lookup: &mut F,
    cache: &mut HashMap<u32, Option<ProcessInfo>>,
    start_pid: u32,
) -> Vec<u32> {
    if start_pid <= 1 {
        return Vec::new();
    }
    let mut chain = Vec::with_capacity(4);
    let mut cur = start_pid;
    for depth in 0..MAX_ANCESTRY_DEPTH {
        if chain.contains(&cur) {
            break;
        }
        let info = cache.entry(cur).or_insert_with(|| lookup(cur)).clone();
        if depth > 0
            && (cur <= 1
                || matches!(
                    info.as_ref().and_then(|i| i.comm.as_deref()),
                    Some("systemd" | "init")
                ))
        {
            break;
        }
        chain.push(cur);
        let Some(parent_pid) = info.map(|i| i.ppid).filter(|&p| p > 1) else {
            break;
        };
        cur = parent_pid;
    }
    chain
}

fn match_player_stream<F: FnMut(u32) -> Option<ProcessInfo>>(
    lookup: &mut F,
    cache: &mut HashMap<u32, Option<ProcessInfo>>,
    bus_name: &str,
    m_chain: &[u32],
    stream_pid: u32,
    s_chain: &[u32],
) -> Option<PidMatch> {
    let mpris_pid = *m_chain.first()?;
    if let Some(s_depth) = s_chain.iter().position(|&p| p == mpris_pid) {
        return Some(PidMatch {
            group_root: mpris_pid,
            mpris_depth: 0,
            stream_depth: s_depth,
        });
    }
    if let Some(m_depth) = m_chain.iter().position(|&p| p == stream_pid) {
        return Some(PidMatch {
            group_root: stream_pid,
            mpris_depth: m_depth,
            stream_depth: 0,
        });
    }
    if is_bus_or_instance(bus_name, PBI_BUS)
        && let Some(&parent_pid) = m_chain.get(1)
        && let Some(s_depth) = s_chain.iter().position(|&p| p == parent_pid)
        && same_program(lookup, cache, stream_pid, parent_pid)
    {
        return Some(PidMatch {
            group_root: parent_pid,
            mpris_depth: 1,
            stream_depth: s_depth,
        });
    }
    None
}

fn same_program<F: FnMut(u32) -> Option<ProcessInfo>>(
    lookup: &mut F,
    cache: &mut HashMap<u32, Option<ProcessInfo>>,
    pid_a: u32,
    pid_b: u32,
) -> bool {
    let a = cache.entry(pid_a).or_insert_with(|| lookup(pid_a)).clone();
    let b = cache.entry(pid_b).or_insert_with(|| lookup(pid_b)).clone();
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    if let (Some(ea), Some(eb)) = (a.exe.as_deref(), b.exe.as_deref()) {
        return ea.strip_suffix(" (deleted)").unwrap_or(ea)
            == eb.strip_suffix(" (deleted)").unwrap_or(eb);
    }
    matches!((a.comm.as_deref(), b.comm.as_deref()), (Some(ca), Some(cb)) if !ca.is_empty() && ca == cb)
}

fn is_bus_or_instance(bus_name: &str, base: &str) -> bool {
    bus_name == base
        || bus_name
            .strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('.'))
}

fn read_procfs_process_info(pid: u32) -> Option<ProcessInfo> {
    // ohmyrust:allow BLOCKING_IN_ASYNC_FILE reason="Linux procfs reads are in-memory kernel metadata, never disk I/O"
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (comm, parent_pid, start_time) = parse_proc_stat(&stat)?;
    // ohmyrust:allow BLOCKING_IN_ASYNC_FILE reason="Linux procfs symlink reads are in-memory kernel metadata"
    let exe = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    Some(ProcessInfo {
        ppid: parent_pid,
        start_time,
        comm: Some(comm),
        exe,
    })
}

fn parse_proc_stat(stat: &str) -> Option<(String, u32, Option<u64>)> {
    let (open, close) = (stat.find('(')?, stat.rfind(')')?);
    if close <= open {
        return None;
    }
    let comm = stat[open + 1..close].to_owned();
    let mut fields = stat.get(close + 1..)?.trim_start().split_ascii_whitespace();
    let _state = fields.next()?;
    let parent_pid = fields.next()?.parse::<u32>().ok()?;
    let start_time = fields.nth(17).and_then(|s| s.parse::<u64>().ok());
    Some((comm, parent_pid, start_time))
}

async fn list_mpris_players_zbus(conn: &zbus::Connection, deadline: Instant) -> Vec<MprisPlayer> {
    let Ok(Ok(dbus)) = timeout_at(deadline, zbus::fdo::DBusProxy::new(conn)).await else {
        return Vec::new();
    };
    let Ok(Ok(names)) = timeout_at(deadline, dbus.list_names()).await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for name in names {
        let bus_name = name.as_str();
        if !bus_name.starts_with(MPRIS_PREFIX) {
            continue;
        }
        if Instant::now() >= deadline {
            break;
        }
        let call_deadline = (Instant::now() + MPRIS_CALL_TIMEOUT).min(deadline);
        if let Ok(Some(state)) = timeout_at(
            call_deadline,
            inspect_mpris_with_dbus(conn, &dbus, bus_name),
        )
        .await
        {
            out.push(state);
        }
    }
    out
}

async fn inspect_mpris_with_dbus(
    conn: &zbus::Connection,
    dbus: &zbus::fdo::DBusProxy<'_>,
    bus_name: &str,
) -> Option<MprisPlayer> {
    let owner = dbus
        .get_name_owner(BusName::try_from(bus_name).ok()?)
        .await
        .ok()?;
    let owner_str = owner.as_str().to_owned();
    let owner_pid = dbus
        .get_connection_unix_process_id(BusName::try_from(owner_str.as_str()).ok()?)
        .await
        .ok()?;
    let reply = conn
        .call_method(
            Some(owner_str.as_str()),
            MPRIS_OBJECT_PATH,
            Some(DBUS_PROPS_IFACE),
            "GetAll",
            &(MPRIS_PLAYER_IFACE,),
        )
        .await
        .ok()?;
    let all: HashMap<String, OwnedValue> = reply.body().deserialize().ok()?;
    let status = match all.get("PlaybackStatus").map(|v| unwrap_zvalue(v)) {
        Some(ZValue::Str(s)) => match s.as_str() {
            "Playing" => PlaybackStatus::Playing,
            "Paused" => PlaybackStatus::Paused,
            "Stopped" => PlaybackStatus::Stopped,
            _ => PlaybackStatus::Unknown,
        },
        _ => PlaybackStatus::Unknown,
    };
    let as_bool = |k: &str| match all.get(k).map(|v| unwrap_zvalue(v)) {
        Some(ZValue::Bool(b)) => Some(*b),
        _ => None,
    };
    Some(MprisPlayer {
        bus_name: bus_name.to_owned(),
        unique_owner: owner_str,
        owner_pid,
        status,
        can_play: as_bool("CanPlay"),
        can_control: as_bool("CanControl"),
        track_key: all.get("Metadata").and_then(track_key_from_metadata),
    })
}

fn unwrap_zvalue<'a>(mut value: &'a ZValue<'a>) -> &'a ZValue<'a> {
    while let ZValue::Value(inner) = value {
        value = inner;
    }
    value
}

fn track_key_from_metadata(value: &OwnedValue) -> Option<TrackKey> {
    let ZValue::Dict(dict) = unwrap_zvalue(value) else {
        return None;
    };
    let (mut track_id, mut url, mut title, mut album) = (None, None, None, None);
    let mut artists = Vec::new();
    for (key, val) in dict.iter() {
        let ZValue::Str(k) = unwrap_zvalue(key) else {
            continue;
        };
        match (k.as_str(), unwrap_zvalue(val)) {
            ("mpris:trackid", ZValue::ObjectPath(p)) => track_id = Some(p.as_str()),
            ("mpris:trackid", ZValue::Str(s)) => track_id = Some(s.as_str()),
            ("xesam:url", ZValue::Str(s)) => url = Some(s.as_str()),
            ("xesam:title", ZValue::Str(s)) => title = Some(s.as_str()),
            ("xesam:album", ZValue::Str(s)) => album = Some(s.as_str()),
            ("xesam:artist", ZValue::Str(s)) => artists.push(s.as_str()),
            ("xesam:artist", ZValue::Array(arr)) => {
                for elem in arr.iter() {
                    if let ZValue::Str(s) = unwrap_zvalue(elem) {
                        artists.push(s.as_str());
                    }
                }
            }
            _ => {}
        }
    }
    TrackKey::from_parts(track_id, url, title, &artists, album)
}

#[cfg(test)]
#[path = "resume_tests.rs"]
mod tests;
