//! Built-in `system.audio` provider (`driver_id = "system"`), coalesced `pw-dump` cache,
//! `PipeWire` profile/LDAC controls, MPRIS playback auto-resume, and generalized route tracking.

pub mod i18n;
pub mod pw_dump;
mod resume;
pub mod routing;
pub mod snapshot;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use open_audioctl_contract::{Confirmation, ContractError, ContractErrorCode, ControlValue};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{RwLock, mpsc};
use tokio::time::{Instant, sleep, sleep_until, timeout_at};

pub use pw_dump::{AudioProfileOption, AudioState, LdacQualityOption, PwDumpIndex, parse_pw_dump};
pub use routing::{
    AudioRouteTracker, default_sink_name_with, set_default_sink_with, switch_to_fallback_sink_with,
};
pub use snapshot::{
    build_audio_subtitle, build_degraded_device_snapshot, build_degraded_notice,
    build_disputed_notice, build_single_battery_metric, build_system_audio_section,
    build_system_audio_section_descriptor, build_system_device_descriptor,
    build_system_device_snapshot, load_local_system_asset,
};

/// Reserved section identifier for the built-in system audio settings section.
pub const SYSTEM_AUDIO_SECTION_ID: &str = "system.audio";

/// Control ID for the `PipeWire` card profile selector.
pub const SYSTEM_PROFILE_CONTROL_ID: &str = "system.profile";

/// Control ID for the `PipeWire` LDAC quality selector.
pub const SYSTEM_LDAC_QUALITY_CONTROL_ID: &str = "system.ldac_quality";

const AUDIO_CMD_TIMEOUT: Duration = Duration::from_secs(3);
const PROFILE_SETTLE_TIMEOUT: Duration = Duration::from_secs(5);

/// Failure returned by `PipeWire` / `pactl` operations.
#[derive(Debug)]
pub enum AudioError {
    /// Subprocess execution failed or exited non-zero.
    CommandFailed(String),
    /// Invalid UTF-8 or JSON output from `pw-dump`.
    InvalidJson(String),
    /// Unsupported control ID or argument value.
    InvalidArgs(String),
    /// Target `PipeWire` card or sink node not found.
    NotFound(String),
    /// Post-write state did not match target or node serial changed.
    Mismatch(String),
    /// Subprocess timed out.
    Timeout(String),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CommandFailed(msg)
            | Self::InvalidJson(msg)
            | Self::InvalidArgs(msg)
            | Self::NotFound(msg)
            | Self::Mismatch(msg)
            | Self::Timeout(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for AudioError {}

impl From<AudioError> for ContractError {
    fn from(err: AudioError) -> Self {
        match err {
            AudioError::InvalidArgs(msg) => Self::invalid_args(msg),
            AudioError::NotFound(msg) => Self::new(ContractErrorCode::UnknownDevice, msg),
            AudioError::Mismatch(msg) => Self::new(ContractErrorCode::PreconditionFailed, msg),
            AudioError::Timeout(msg) => Self::new(ContractErrorCode::Timeout, msg),
            AudioError::CommandFailed(msg) | AudioError::InvalidJson(msg) => {
                Self::new(ContractErrorCode::TransportError, msg)
            }
        }
    }
}

#[cfg(test)]
type MockAudioFn = Arc<dyn Fn(&str, &[String]) -> Result<String, AudioError> + Send + Sync>;

/// Abstraction over `pw-dump`, `pactl`, and `pw-cli` execution (live, fixture dir, or mock).
#[derive(Clone)]
pub enum AudioCommandRunner {
    /// Invoke real host `pw-dump`, `pactl`, and `pw-cli` binaries.
    System,
    /// Read deterministic `pw-dump.json` / `sinks.txt` from an isolated fixture directory.
    FixtureDir(PathBuf),
    /// Deterministic mock runner for unit tests.
    #[cfg(test)]
    Mock(MockAudioFn),
}

impl AudioCommandRunner {
    pub(crate) async fn run(&self, program: &str, args: &[String]) -> Result<String, AudioError> {
        match self {
            Self::System => run_process_with_timeout(program, args).await,
            Self::FixtureDir(dir) => run_fixture_command(dir, program, args).await,
            #[cfg(test)]
            Self::Mock(func) => func(program, args),
        }
    }
}

async fn run_fixture_command(
    dir: &Path,
    program: &str,
    args: &[String],
) -> Result<String, AudioError> {
    match program {
        "pw-dump" => {
            let path = dir.join("pw-dump.json");
            match tokio::fs::read_to_string(&path).await {
                Ok(content) => Ok(content),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok("[]".to_owned()),
                Err(err) => Err(AudioError::CommandFailed(format!(
                    "fixture pw-dump read: {err}"
                ))),
            }
        }
        "pactl" => {
            if args.first().map(String::as_str) == Some("list") {
                Ok(tokio::fs::read_to_string(dir.join("sinks.txt"))
                    .await
                    .unwrap_or_default())
            } else if args.first().map(String::as_str) == Some("get-default-sink") {
                Ok(tokio::fs::read_to_string(dir.join("default-sink.txt"))
                    .await
                    .unwrap_or_default())
            } else {
                Ok(String::new())
            }
        }
        "pw-cli" => Ok(String::new()),
        other => Err(AudioError::CommandFailed(format!(
            "unsupported fixture audio command: {other}"
        ))),
    }
}

async fn run_process_with_timeout(program: &str, args: &[String]) -> Result<String, AudioError> {
    let deadline = Instant::now() + AUDIO_CMD_TIMEOUT;
    let mut cmd = Command::new(program);
    cmd.args(args)
        .env("LC_ALL", "C")
        .kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let output = match timeout_at(deadline, cmd.output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => {
            return Err(AudioError::CommandFailed(format!(
                "{program} execution failed: {error}"
            )));
        }
        Err(_) => {
            return Err(AudioError::Timeout(format!("{program} timed out")));
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(AudioError::CommandFailed(format!(
            "{program} failed: {stderr}"
        )));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| AudioError::InvalidJson(format!("{program} output not utf-8: {error}")))
}

/// Coalesced single-pass `pw-dump` cache so bursts of audio notifications parse `pw-dump` ONCE.
#[derive(Clone)]
pub struct CoalescedAudioCache {
    runner: AudioCommandRunner,
    index: Arc<RwLock<Arc<PwDumpIndex>>>,
    refresh_lock: Arc<tokio::sync::Mutex<()>>,
}

impl CoalescedAudioCache {
    /// Create a new cache backed by `runner`.
    #[must_use]
    pub fn new(runner: AudioCommandRunner) -> Self {
        Self {
            runner,
            index: Arc::new(RwLock::new(Arc::new(PwDumpIndex::default()))),
            refresh_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Return the underlying command runner.
    #[must_use]
    pub fn runner(&self) -> &AudioCommandRunner {
        &self.runner
    }

    /// Return the currently cached [`PwDumpIndex`] without spawning `pw-dump`.
    pub async fn snapshot(&self) -> Arc<PwDumpIndex> {
        Arc::clone(&*self.index.read().await)
    }

    /// Run `pw-dump` once, update the cached [`PwDumpIndex`], and return it.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError`] if `pw-dump` execution or JSON parsing fails.
    pub async fn refresh(&self) -> Result<Arc<PwDumpIndex>, AudioError> {
        let _guard = self.refresh_lock.lock().await;
        let raw = self.runner.run("pw-dump", &[]).await?;
        let parsed = Arc::new(PwDumpIndex::parse(&raw)?);
        *self.index.write().await = Arc::clone(&parsed);
        Ok(parsed)
    }

    /// Refresh best-effort, retaining previous snapshot on failure.
    pub async fn refresh_or_keep(&self) -> Arc<PwDumpIndex> {
        match self.refresh().await {
            Ok(idx) => idx,
            Err(err) => {
                eprintln!("open-audioctld: pw-dump refresh failed: {err}");
                self.snapshot().await
            }
        }
    }
}

/// Spawn a debounced coalescer that collapses rapid notifications (e.g. 20 events in 100 ms)
/// into a single `pw-dump` refresh + downstream notification.
#[must_use]
pub fn spawn_audio_coalescer(
    cache: CoalescedAudioCache,
    mut rx: mpsc::Receiver<()>,
    debounce: Duration,
    on_refreshed: mpsc::Sender<()>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut pending = false;
        loop {
            if pending {
                tokio::select! {
                    () = sleep(debounce) => {
                        pending = false;
                        let _ = cache.refresh_or_keep().await;
                        if on_refreshed.send(()).await.is_err() {
                            break;
                        }
                    }
                    msg = rx.recv() => {
                        if msg.is_none() {
                            break;
                        }
                    }
                }
            } else if rx.recv().await.is_some() {
                pending = true;
            } else {
                break;
            }
        }
    })
}

/// Spawn a live `pactl subscribe` watcher forwarding relevant card/sink/server events
/// into `tx` (which feeds [`spawn_audio_coalescer`] with 200 ms debounce).
#[must_use]
pub fn spawn_pactl_watcher(tx: mpsc::Sender<()>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(mut child) = Command::new("pactl")
            .args(["subscribe"])
            .env("LC_ALL", "C")
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return;
        };
        let Some(stdout) = child.stdout.take() else {
            return;
        };
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if is_relevant_pactl_event(&line) && tx.send(()).await.is_err() {
                break;
            }
        }
    })
}

fn is_relevant_pactl_event(line: &str) -> bool {
    line.contains("on card")
        || line.contains("on sink")
        || line.contains("on source")
        || line.contains("on server")
}

/// Read the `PipeWire` audio profile and codec state for an address.
///
/// # Errors
///
/// Returns [`AudioError`] if `pw-dump` fails or returns invalid JSON.
pub async fn read_audio_with(
    runner: &AudioCommandRunner,
    address: &str,
) -> Result<AudioState, AudioError> {
    let raw = runner.run("pw-dump", &[]).await?;
    parse_pw_dump(&raw, address)
}

/// Captured MPRIS playback state tied to an audio sink before a reconnect-inducing control write.
pub struct CapturedReconnectPlayback {
    captured: resume::CapturedPlayback,
    resumer: resume::PlaybackResumer,
    prev_serial: Option<u64>,
}

/// Capture active MPRIS playback routed to `address` right before a setting with
/// `expectsReconnect = true` (never double-captured by `system.audio` writes).
pub async fn capture_playback_for_reconnect(
    runner: &AudioCommandRunner,
    address: &str,
) -> Option<CapturedReconnectPlayback> {
    let resumer = match runner {
        AudioCommandRunner::System => resume::PlaybackResumer::system(),
        AudioCommandRunner::FixtureDir(_) => resume::PlaybackResumer::noop(),
        #[cfg(test)]
        AudioCommandRunner::Mock(_) => resume::PlaybackResumer::noop(),
    };
    let raw = runner.run("pw-dump", &[]).await.ok()?;
    let index = PwDumpIndex::parse(&raw).ok()?;
    let state = index.find_by_address(address);
    let node_id = state.node_id?;
    let captured = resumer.capture_for_sink(&index.items, node_id).await;
    if captured.is_empty() {
        return None;
    }
    Some(CapturedReconnectPlayback {
        captured,
        resumer,
        prev_serial: state.node_serial,
    })
}

/// Wait for `address`'s `PipeWire` audio sink to reconnect after a transport drop and resume
/// captured playback that was auto-paused during disconnect.
pub async fn resume_playback_after_reconnect(
    runner: AudioCommandRunner,
    address: String,
    state: CapturedReconnectPlayback,
) {
    const RECONNECT_WAIT: Duration = Duration::from_secs(12);
    const NO_DROP_WAIT: Duration = Duration::from_secs(5);
    let deadline = Instant::now() + RECONNECT_WAIT;
    let no_drop_deadline = Instant::now() + NO_DROP_WAIT;
    let mut saw_disconnect = false;

    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        match read_audio_with(&runner, &address).await {
            Ok(obs) if obs.node_id.is_some() => {
                let serial_changed =
                    state.prev_serial.is_some() && obs.node_serial != state.prev_serial;
                if saw_disconnect || serial_changed || Instant::now() >= no_drop_deadline {
                    if saw_disconnect || serial_changed {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                    }
                    state.resumer.resume_after_switch(state.captured).await;
                    return;
                }
            }
            _ => {
                saw_disconnect = true;
            }
        }
        if Instant::now() >= deadline {
            return;
        }
    }
}

/// Apply a `system.audio` control write (`system.profile` or `system.ldac_quality`).
///
/// # Errors
///
/// Returns [`ContractError`] on invalid arguments, missing confirmation for HFP profiles,
/// missing card/node, stale node serial, or command failure.
pub async fn apply_system_audio_control(
    cache: &CoalescedAudioCache,
    address: &str,
    control_id: &str,
    value: &ControlValue,
    confirmation: Confirmation,
) -> Result<AudioState, ContractError> {
    let owned_val;
    let str_val: &str = match (control_id, value) {
        (SYSTEM_PROFILE_CONTROL_ID | SYSTEM_LDAC_QUALITY_CONTROL_ID, ControlValue::String(s)) => {
            s.as_str()
        }
        (SYSTEM_LDAC_QUALITY_CONTROL_ID, ControlValue::Integer(v)) => {
            owned_val = v.to_string();
            owned_val.as_str()
        }
        (SYSTEM_PROFILE_CONTROL_ID | SYSTEM_LDAC_QUALITY_CONTROL_ID, _) => {
            return Err(ContractError::invalid_args(format!(
                "invalid value type for {control_id}"
            )));
        }
        _ => {
            return Err(ContractError::new(
                ContractErrorCode::UnknownControl,
                format!("unknown system.audio control {control_id:?}"),
            ));
        }
    };

    if control_id == SYSTEM_PROFILE_CONTROL_ID {
        let index = cache.snapshot().await;
        let current = index.find_by_address(address);
        let desc = current
            .profiles
            .iter()
            .find(|p| p.name == str_val)
            .map_or("", |p| p.description.as_str());
        let meta = i18n::extract_profile_meta(str_val, desc);
        if meta.is_headset && !confirmation.is_confirmed() {
            return Err(ContractError::confirmation_required(
                SYSTEM_PROFILE_CONTROL_ID,
            ));
        }
    }

    let updated = set_audio_with(cache.runner(), address, control_id, str_val).await?;
    let _ = cache.refresh_or_keep().await;
    Ok(updated)
}

/// Set a manual `PipeWire` audio setting (`system.profile` or `system.ldac_quality`) using `runner`.
///
/// # Errors
///
/// Returns [`AudioError`] on invalid arguments, missing card/node, command failure, or mismatch.
pub async fn set_audio_with(
    runner: &AudioCommandRunner,
    address: &str,
    id: &str,
    value: &str,
) -> Result<AudioState, AudioError> {
    let resumer = match runner {
        AudioCommandRunner::System => resume::PlaybackResumer::system(),
        AudioCommandRunner::FixtureDir(_) => resume::PlaybackResumer::noop(),
        #[cfg(test)]
        AudioCommandRunner::Mock(_) => resume::PlaybackResumer::noop(),
    };
    set_audio_with_resumer(runner, &resumer, address, id, value).await
}

async fn set_audio_with_resumer(
    runner: &AudioCommandRunner,
    resumer: &resume::PlaybackResumer,
    address: &str,
    id: &str,
    value: &str,
) -> Result<AudioState, AudioError> {
    let raw = runner.run("pw-dump", &[]).await?;
    let index = PwDumpIndex::parse(&raw)?;
    let current = index.find_by_address(address);
    match id {
        SYSTEM_PROFILE_CONTROL_ID | "profile" => {
            set_profile_with(runner, resumer, address, &index, &current, value).await
        }
        SYSTEM_LDAC_QUALITY_CONTROL_ID | "ldacQuality" => {
            set_ldac_quality_with(runner, resumer, address, &index, &current, value).await
        }
        _ => Err(AudioError::InvalidArgs(format!(
            "unsupported audio setting: {id}"
        ))),
    }
}

async fn set_profile_with(
    runner: &AudioCommandRunner,
    resumer: &resume::PlaybackResumer,
    address: &str,
    index: &PwDumpIndex,
    current: &AudioState,
    target_profile: &str,
) -> Result<AudioState, AudioError> {
    let card_name = current
        .card_name
        .as_deref()
        .ok_or_else(|| AudioError::NotFound("audio card not found for device".into()))?;
    if !current.profiles.iter().any(|p| p.name == target_profile) {
        return Err(AudioError::InvalidArgs(format!(
            "profile not available for device: {target_profile}"
        )));
    }
    if current.active_profile.as_deref() == Some(target_profile) {
        return Ok(current.clone());
    }

    let captured = match current.node_id {
        Some(node_id) => resumer.capture_for_sink(&index.items, node_id).await,
        None => resume::CapturedPlayback::empty(),
    };

    let args = vec![
        "set-card-profile".to_owned(),
        card_name.to_owned(),
        target_profile.to_owned(),
    ];
    runner.run("pactl", &args).await?;

    let deadline = Instant::now() + PROFILE_SETTLE_TIMEOUT;
    let mut last_state;
    loop {
        let observed = read_audio_with(runner, address).await?;
        if observed.active_profile.as_deref() == Some(target_profile)
            && (observed.node_id.is_some() || Instant::now() >= deadline)
        {
            if observed.node_id.is_some() && !captured.is_empty() {
                resumer.resume_after_switch(captured).await;
            }
            return Ok(observed);
        }
        last_state = Some(observed);
        if Instant::now() >= deadline {
            break;
        }
        sleep_until((Instant::now() + Duration::from_millis(150)).min(deadline)).await;
    }

    let observed_profile = last_state.and_then(|s| s.active_profile);
    Err(AudioError::Mismatch(format!(
        "profile did not settle to {target_profile}; observed={observed_profile:?}"
    )))
}

async fn set_ldac_quality_with(
    runner: &AudioCommandRunner,
    resumer: &resume::PlaybackResumer,
    address: &str,
    index: &PwDumpIndex,
    current: &AudioState,
    value: &str,
) -> Result<AudioState, AudioError> {
    if current.codec.as_deref() != Some("ldac") || current.ldac_quality_options.is_empty() {
        return Err(AudioError::InvalidArgs(
            "LDAC quality control is not available on the active profile".into(),
        ));
    }
    let node_id = current
        .node_id
        .ok_or_else(|| AudioError::NotFound("audio output node not found".into()))?;
    let expected_serial = current
        .node_serial
        .ok_or_else(|| AudioError::NotFound("audio output node serial missing".into()))?;
    let quality_int: i64 = value
        .parse()
        .map_err(|_| AudioError::InvalidArgs("ldacQuality must be an integer".into()))?;
    if !current
        .ldac_quality_options
        .iter()
        .any(|o| o.value == quality_int)
    {
        return Err(AudioError::InvalidArgs(format!(
            "unsupported LDAC quality value: {quality_int}"
        )));
    }

    let captured = if current.ldac_quality == Some(quality_int) {
        resume::CapturedPlayback::empty()
    } else {
        resumer.capture_for_sink(&index.items, node_id).await
    };

    let fresh = read_audio_with(runner, address).await?;
    if fresh.node_id != Some(node_id) || fresh.node_serial != Some(expected_serial) {
        return Err(AudioError::Mismatch(
            "audio output node changed before applying LDAC quality".into(),
        ));
    }
    if fresh.ldac_quality == Some(quality_int) {
        return Ok(fresh);
    }

    let args = vec![
        "set-param".to_owned(),
        node_id.to_string(),
        "Props".to_owned(),
        format!("{{ quality: {quality_int} }}"),
    ];
    runner.run("pw-cli", &args).await?;

    let after = read_audio_with(runner, address).await?;
    if after.ldac_quality == Some(quality_int) {
        if after.node_id.is_some() && !captured.is_empty() {
            resumer.resume_after_switch(captured).await;
        }
        Ok(after)
    } else {
        Err(AudioError::Mismatch(format!(
            "LDAC quality did not update to {quality_int}; observed={:?}",
            after.ldac_quality
        )))
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
