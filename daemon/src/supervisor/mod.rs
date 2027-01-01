//! Core session daemon supervisor coordinating discovery, manifests, child driver processes,
//! per-device sequential request queues, conflict detection, and built-in `system.audio`.

mod events;
mod lifecycle;
pub mod process;
mod reconcile;
mod rpc;
mod sessions;
mod support;
#[cfg(test)]
mod tests;
mod tws_merge;
mod validation;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use open_audioctl_contract::{
    ContractError, ContractErrorCode, DeviceDescriptor, DiscoveredDevice,
};
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};

use crate::audio::{AudioCommandRunner, AudioRouteTracker, AudioState, CoalescedAudioCache};
use crate::discovery::{DiscoveryMode, DiscoverySnapshot};
use crate::proxy::redact_proxy_url;
use crate::recommendations::Snapshot;
use crate::registry::{InstalledDriver, ManifestRegistry, RegistrySnapshot};
use crate::tws_cache::TwsBatteryCache;
use events::EventCoalescer;
use process::{DriverProcess, ProcessNotification};

const MAX_DEVICE_QUEUE_DEPTH: usize = 16;
const SYSTEM_PREFIX: &str = "system.";

/// Notification emitted by [`Supervisor`] whenever D-Bus objects or signals must update.
#[derive(Debug)]
pub enum SupervisorDelta {
    /// Installed driver list changed.
    DriversReloaded(Vec<String>),
    /// A completed recommendation snapshot has a new revision.
    RecommendationsChanged,
    /// Active device roster changed (added, removed, or descriptor/state updated).
    DevicesChanged(Option<oneshot::Sender<()>>),
    /// Overview invalidated for `device_id` with new `revision`.
    OverviewChanged {
        /// Target device ID.
        device_id: String,
        /// New monotonic device revision.
        revision: u64,
    },
    /// Section invalidated for `device_id` with new `revision`.
    SectionChanged {
        /// Target device ID.
        device_id: String,
        /// Target section ID.
        section_id: String,
        /// New monotonic device revision.
        revision: u64,
    },
    /// Deferred full refresh requested (e.g. after a held upgrade/uninstall finishes an active job).
    RefreshRequested,
}

/// Public snapshot of a managed device's metadata exposed via D-Bus properties and `--once`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "D-Bus Device1 properties expose connected, writable, background, and degraded flags directly"
)]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedDeviceInfo {
    /// Canonical device descriptor.
    pub descriptor: DeviceDescriptor,
    /// Confirmed endpoint IDs owned by this device.
    pub endpoint_ids: Vec<String>,
    /// Whether the device is currently reachable.
    pub connected: bool,
    /// Whether live writes are permitted.
    pub writable: bool,
    /// Whether this device requires keeping a background session alive without open clients.
    pub background: bool,
    /// Monotonic revision counter exposed on `Device1.Revision`.
    pub revision: u64,
    /// Conflicting driver IDs if any endpoint is disputed across distinct drivers.
    pub conflicting_drivers: Vec<String>,
    /// Whether the owning driver process crashed/degraded and awaits recovery.
    pub degraded: bool,
}

pub(super) struct RunningDriver {
    // A replacement cannot invalidate the previous generation's published devices.
    pub(super) published: bool,
    pub(super) installed: InstalledDriver,
    pub(super) proxy: Option<String>,
    pub(super) process: Arc<DriverProcess>,
}

pub(super) struct DeviceQueue {
    queued: AtomicUsize,
    gate: Mutex<()>,
}

impl DeviceQueue {
    fn new() -> Self {
        Self {
            queued: AtomicUsize::new(0),
            gate: Mutex::new(()),
        }
    }

    pub(super) async fn acquire(self: &Arc<Self>) -> Result<DeviceQueueGuard<'_>, ContractError> {
        let prev = self.queued.fetch_add(1, Ordering::AcqRel);
        if prev >= MAX_DEVICE_QUEUE_DEPTH {
            self.queued.fetch_sub(1, Ordering::AcqRel);
            return Err(ContractError::new(
                ContractErrorCode::Busy,
                "device request queue is full",
            ));
        }
        let guard = self.gate.lock().await;
        Ok(DeviceQueueGuard {
            queue: self,
            _guard: guard,
        })
    }
}

pub(super) struct DeviceQueueGuard<'a> {
    queue: &'a DeviceQueue,
    _guard: tokio::sync::MutexGuard<'a, ()>,
}

impl Drop for DeviceQueueGuard<'_> {
    fn drop(&mut self) {
        self.queue.queued.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(super) struct ManagedDeviceState {
    pub(super) info: ManagedDeviceInfo,
    pub(super) candidates: Vec<DiscoveredDevice>,
    pub(super) last_audio_state: AudioState,
}

pub(super) struct InnerState {
    pub(super) registry_snap: RegistrySnapshot,
    recommendations: Snapshot,
    support: Vec<support::Decision>,
    pub(super) discovery: DiscoverySnapshot,
    pub(super) running_drivers: BTreeMap<String, RunningDriver>,
    pub(super) devices: BTreeMap<String, ManagedDeviceState>,
    pub(super) open_clients: HashMap<String, HashSet<String>>,
    pub(super) active_jobs: HashSet<String>,
    pub(super) active_job_sections: HashMap<String, String>,
    pub(super) close_after_job: HashSet<String>,
    pub(super) pending_upgrades: HashMap<String, InstalledDriver>,
    pub(super) pending_uninstalls: HashSet<String>,
    pub(super) pending_proxy_restarts: HashSet<String>,
    pub(super) effective_proxy: Option<String>,
    pub(super) expects_reconnect_controls: HashMap<(String, String), bool>,
    pub(super) revisions: HashMap<String, u64>,
    pub(super) tws_cache: TwsBatteryCache,
}

impl InnerState {
    pub(super) fn has_active_job(&self, driver_id: &str) -> bool {
        self.active_jobs.iter().any(|dev_id| {
            self.devices
                .get(dev_id)
                .is_some_and(|d| d.info.descriptor.driver_id == driver_id)
        })
    }

    pub(super) fn take_idle_driver(&mut self, driver_id: &str) -> Option<Arc<DriverProcess>> {
        if self.has_active_job(driver_id) {
            return None;
        }
        self.running_drivers.remove(driver_id).map(|r| r.process)
    }
}

/// Configuration for [`Supervisor`].
#[derive(Clone)]
pub struct SupervisorConfig {
    /// Discovery mode (live Linux or isolated `--fixture-dir`).
    pub discovery_mode: DiscoveryMode,
    /// Manifest registry search paths.
    pub registry: ManifestRegistry,
    /// PipeWire/pactl command runner.
    pub audio_runner: AudioCommandRunner,
    /// Optional explicit TWS battery cache path (defaults to XDG state dir).
    pub tws_cache_path: Option<PathBuf>,
    /// Optional explicit `daemon.toml` path (defaults to XDG config dir).
    pub proxy_config_path: Option<PathBuf>,
    /// Validated effective outbound proxy resolved at startup (if any).
    pub initial_proxy: Option<String>,
}

/// Thread-safe daemon supervisor shared across D-Bus interfaces and background watchers.
pub struct Supervisor {
    config: SupervisorConfig,
    audio_cache: CoalescedAudioCache,
    route_tracker: Mutex<AudioRouteTracker>,
    refresh_lock: Mutex<()>,
    state: Arc<RwLock<InnerState>>,
    event_coalescer: Arc<Mutex<EventCoalescer>>,
    device_queues: Mutex<HashMap<String, Arc<DeviceQueue>>>,
    next_generation: AtomicU64,
    proc_notify_tx: mpsc::Sender<ProcessNotification>,
    delta_tx: mpsc::Sender<SupervisorDelta>,
}

impl Supervisor {
    /// Create a new [`Supervisor`] and return its process-notification and delta receivers.
    #[must_use]
    pub fn new(
        config: SupervisorConfig,
    ) -> (
        Arc<Self>,
        mpsc::Receiver<ProcessNotification>,
        mpsc::Receiver<SupervisorDelta>,
    ) {
        let (proc_notify_tx, proc_notify_rx) = mpsc::channel(256);
        let (delta_tx, delta_rx) = mpsc::channel(256);
        let tws_cache = match &config.tws_cache_path {
            Some(path) => TwsBatteryCache::load_from(path),
            None => TwsBatteryCache::load_default(),
        };
        let initial_proxy = config.initial_proxy.clone();
        let audio_cache = CoalescedAudioCache::new(config.audio_runner.clone());
        let sup = Arc::new(Self {
            config,
            audio_cache,
            route_tracker: Mutex::new(AudioRouteTracker::default()),
            refresh_lock: Mutex::new(()),
            state: Arc::new(RwLock::new(InnerState {
                registry_snap: RegistrySnapshot::default(),
                recommendations: Snapshot::default(),
                support: Vec::new(),
                discovery: DiscoverySnapshot::default(),
                running_drivers: BTreeMap::new(),
                devices: BTreeMap::new(),
                open_clients: HashMap::new(),
                active_jobs: HashSet::new(),
                active_job_sections: HashMap::new(),
                close_after_job: HashSet::new(),
                pending_upgrades: HashMap::new(),
                pending_uninstalls: HashSet::new(),
                pending_proxy_restarts: HashSet::new(),
                effective_proxy: initial_proxy,
                expects_reconnect_controls: HashMap::new(),
                revisions: HashMap::new(),
                tws_cache,
            })),
            event_coalescer: Arc::new(Mutex::new(EventCoalescer::default())),
            device_queues: Mutex::new(HashMap::new()),
            next_generation: AtomicU64::new(1),
            proc_notify_tx,
            delta_tx,
        });
        (sup, proc_notify_rx, delta_rx)
    }

    /// Access the coalesced `PipeWire` audio cache.
    #[must_use]
    pub fn audio_cache(&self) -> &CoalescedAudioCache {
        &self.audio_cache
    }

    /// Access the manifest registry.
    #[must_use]
    pub fn registry(&self) -> &ManifestRegistry {
        &self.config.registry
    }

    /// Return currently valid installed driver IDs (sorted).
    pub async fn installed_driver_ids(&self) -> Vec<String> {
        self.state
            .read()
            .await
            .registry_snap
            .drivers
            .keys()
            .cloned()
            .collect()
    }

    /// Return the last completed reconciliation, including job and process transitions.
    pub(crate) async fn recommendations(&self) -> Snapshot {
        self.state.read().await.recommendations.clone()
    }

    /// Return all active managed devices (sorted by device ID).
    pub async fn list_devices(&self) -> Vec<ManagedDeviceInfo> {
        self.state
            .read()
            .await
            .devices
            .values()
            .map(|d| d.info.clone())
            .collect()
    }

    /// Return metadata for a single managed device.
    pub async fn device_info(&self, device_id: &str) -> Option<ManagedDeviceInfo> {
        self.state
            .read()
            .await
            .devices
            .get(device_id)
            .map(|d| d.info.clone())
    }

    /// Return the redacted effective outbound proxy URL (or `""` when no proxy is configured).
    pub async fn redacted_proxy(&self) -> String {
        self.state
            .read()
            .await
            .effective_proxy
            .as_deref()
            .map_or_else(String::new, redact_proxy_url)
    }

    pub(super) async fn emit_delta(&self, delta: SupervisorDelta) {
        if self.delta_tx.send(delta).await.is_err() {
            // Delta listener is optional (e.g. in --once mode or unit tests).
        }
    }

    pub(super) async fn bump_revision(&self, device_id: &str) -> u64 {
        let mut st = self.state.write().await;
        let rev = st
            .revisions
            .entry(device_id.to_owned())
            .and_modify(|r| *r = r.saturating_add(1))
            .or_insert(2);
        let next = *rev;
        if let Some(dev) = st.devices.get_mut(device_id) {
            dev.info.revision = next;
        }
        next
    }

    pub(super) async fn queue_for(&self, device_id: &str) -> Arc<DeviceQueue> {
        let mut guard = self.device_queues.lock().await;
        Arc::clone(
            guard
                .entry(device_id.to_owned())
                .or_insert_with(|| Arc::new(DeviceQueue::new())),
        )
    }

    pub(super) async fn lookup_device(
        &self,
        device_id: &str,
    ) -> Result<
        (
            ManagedDeviceInfo,
            Vec<DiscoveredDevice>,
            Option<Arc<DriverProcess>>,
        ),
        ContractError,
    > {
        let st = self.state.read().await;
        let dev = st.devices.get(device_id).ok_or_else(|| {
            ContractError::new(
                ContractErrorCode::UnknownDevice,
                format!("unknown device {device_id:?}"),
            )
        })?;
        let proc = st
            .running_drivers
            .get(&dev.info.descriptor.driver_id)
            .map(|r| Arc::clone(&r.process));
        Ok((dev.info.clone(), dev.candidates.clone(), proc))
    }
}
