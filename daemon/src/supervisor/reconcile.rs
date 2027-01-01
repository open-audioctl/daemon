//! Device roster reconciliation, endpoint conflict detection, and physical device deduplication.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use open_audioctl_contract::{
    ContractErrorCode, DeviceBinding, DiscoveredDevice, DiscoveredTransport,
};

use crate::audio;
use crate::discovery::DiscoverySnapshot;
use crate::recommendations::{Reason, catalog};
use crate::registry::RegistrySnapshot;

use super::process::DriverProcess;
use super::support::Decision;
use super::{ManagedDeviceInfo, ManagedDeviceState, Supervisor};

#[derive(Default)]
pub(super) struct ProbeResults {
    pub bindings: Vec<(String, Vec<DeviceBinding>, Vec<DiscoveredDevice>)>,
    failures: HashMap<String, Reason>,
}

impl ProbeResults {
    pub(super) fn startup_failed(&mut self, id: &str, code: ContractErrorCode) {
        let reason = match code {
            ContractErrorCode::ProtocolError => Reason::Incompatible,
            ContractErrorCode::ReadOnly => Reason::AccessDenied,
            _ => Reason::LaunchFailed,
        };
        self.failures.insert(id.to_owned(), reason);
    }

    pub(super) fn probe_failed(&mut self, process: &DriverProcess, code: ContractErrorCode) {
        let reason = match code {
            _ if !process.is_alive() => Reason::DriverCrashed,
            ContractErrorCode::ReadOnly => Reason::AccessDenied,
            ContractErrorCode::ProtocolError => Reason::Incompatible,
            _ => Reason::ProbeRejected,
        };
        self.failures.insert(process.driver_id().to_owned(), reason);
    }
}

impl Supervisor {
    #[expect(
        clippy::too_many_lines,
        reason = "computes cross-driver endpoint conflicts, preserves active firmware jobs, and merges unclaimed system.audio devices"
    )]
    pub(super) async fn rebuild_devices(
        &self,
        mut probes: ProbeResults,
        discovery: DiscoverySnapshot,
        registry: RegistrySnapshot,
    ) -> bool {
        let pw_index = self.audio_cache.snapshot().await;
        let matches = catalog::recommend(&discovery.candidates);
        for (candidate, matched) in &matches {
            if let Some(installed) = registry.drivers.get(matched.driver_id)
                && !probes.failures.contains_key(matched.driver_id)
                && installed.manifest.requires_udev == Some(true)
                && installed.manifest.matches(candidate)
                && super::support::hid_access_denied(candidate, &self.config.discovery_mode)
            {
                probes
                    .failures
                    .insert(matched.driver_id.to_owned(), Reason::AccessDenied);
            }
        }
        let mut st = self.state.write().await;
        // A driver can exit while the remaining drivers are still being probed.
        probes.bindings.retain(|(driver_id, _, _)| {
            let alive = st
                .running_drivers
                .get(driver_id)
                .is_some_and(|driver| driver.process.is_alive());
            if !alive {
                probes
                    .failures
                    .insert(driver_id.clone(), Reason::DriverCrashed);
            }
            alive
        });

        let mut endpoint_owners: HashMap<String, BTreeSet<String>> = HashMap::new();
        for (driver_id, bindings, _) in &probes.bindings {
            for binding in bindings {
                for ep in &binding.endpoint_ids {
                    endpoint_owners
                        .entry(ep.clone())
                        .or_default()
                        .insert(driver_id.clone());
                }
            }
        }

        let mut next_devices: BTreeMap<String, ManagedDeviceState> = BTreeMap::new();
        let mut claimed_endpoints: HashSet<String> = HashSet::new();

        for (_driver_id, bindings, matched_candidates) in probes.bindings {
            for binding in bindings {
                let mut conflicts: BTreeSet<String> = BTreeSet::new();
                for ep in &binding.endpoint_ids {
                    claimed_endpoints.insert(ep.clone());
                    if let Some(owners) = endpoint_owners.get(ep)
                        && owners.len() > 1
                    {
                        for owner in owners {
                            conflicts.insert(owner.clone());
                        }
                    }
                }
                let dev_candidates: Vec<DiscoveredDevice> = matched_candidates
                    .iter()
                    .filter(|c| binding.endpoint_ids.contains(&c.endpoint_id))
                    .cloned()
                    .collect();
                let conflicting_drivers: Vec<String> = conflicts.into_iter().collect();
                let disputed = !conflicting_drivers.is_empty();
                let dev_id = binding.descriptor.id.clone();
                let revision = *st.revisions.entry(dev_id.clone()).or_insert(1);
                let connected = dev_candidates.iter().any(candidate_is_connected);
                let last_audio_state = pw_index
                    .merged_state_for_candidates(&binding.descriptor.address, &dev_candidates);

                next_devices.insert(
                    dev_id,
                    ManagedDeviceState {
                        info: ManagedDeviceInfo {
                            descriptor: binding.descriptor,
                            endpoint_ids: binding.endpoint_ids,
                            connected,
                            writable: connected && !disputed,
                            background: binding.background,
                            revision,
                            conflicting_drivers,
                            degraded: false,
                        },
                        candidates: dev_candidates,
                        last_audio_state,
                    },
                );
            }
        }

        for job_dev_id in &st.active_jobs {
            if !next_devices.contains_key(job_dev_id)
                && let Some(prev) = st.devices.get(job_dev_id)
            {
                next_devices.insert(
                    job_dev_id.clone(),
                    ManagedDeviceState {
                        info: prev.info.clone(),
                        candidates: prev.candidates.clone(),
                        last_audio_state: prev.last_audio_state.clone(),
                    },
                );
            }
        }

        // Seed claimed PipeWire cards and physical USB/BT device identities from all vendor
        // devices (including active-job preserved devices) so composite USB devices (e.g. HID
        // interface if3 + audio control interface if0) NEVER produce a duplicate `system` device.
        let mut seen_system_cards: HashSet<String> = HashSet::new();
        let mut claimed_physical_keys: HashSet<PhysicalDeviceKey> = HashSet::new();
        for dev in next_devices.values() {
            for candidate in &dev.candidates {
                claimed_endpoints.insert(candidate.endpoint_id.clone());
                if let Some(pw_dev) = pw_index.find_for_candidate(candidate)
                    && let Some(card) = &pw_dev.state.card_name
                {
                    seen_system_cards.insert(card.clone());
                }
                for key in physical_device_keys(candidate) {
                    claimed_physical_keys.insert(key);
                }
            }
        }

        for candidate in &discovery.candidates {
            if claimed_endpoints.contains(&candidate.endpoint_id) {
                continue;
            }
            if physical_device_keys(candidate)
                .iter()
                .any(|k| claimed_physical_keys.contains(k))
            {
                continue;
            }
            let Some(pw_dev) = pw_index.find_for_candidate(candidate) else {
                continue;
            };
            if let Some(card) = &pw_dev.state.card_name
                && !seen_system_cards.insert(card.clone())
            {
                continue;
            }
            let Some(descriptor) = audio::build_system_device_descriptor(candidate, &pw_dev.state)
            else {
                continue;
            };
            let dev_id = descriptor.id.clone();
            let revision = *st.revisions.entry(dev_id.clone()).or_insert(1);
            next_devices.insert(
                dev_id,
                ManagedDeviceState {
                    info: ManagedDeviceInfo {
                        descriptor,
                        endpoint_ids: vec![candidate.endpoint_id.clone()],
                        connected: true,
                        writable: pw_dev.state.card_name.is_some(),
                        background: false,
                        revision,
                        conflicting_drivers: Vec::new(),
                        degraded: false,
                    },
                    candidates: vec![candidate.clone()],
                    last_audio_state: pw_dev.state.clone(),
                },
            );
        }

        let live_ids: HashSet<String> = next_devices.keys().cloned().collect();
        st.support = matches
            .into_iter()
            .map(|(candidate, matched)| {
                Decision::resolve(
                    candidate,
                    matched,
                    &registry,
                    probes.failures.get(matched.driver_id).copied(),
                    &next_devices,
                )
            })
            .collect();
        for driver in st.running_drivers.values_mut() {
            driver.published = true;
        }
        st.devices = next_devices;
        st.registry_snap = registry;
        st.discovery = discovery;
        let changed = st.update_recommendations();
        drop(st);
        self.event_coalescer.lock().await.retain_devices(&live_ids);
        changed
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum PhysicalDeviceKey {
    Bluetooth(String),
    UsbPort(u16, u16, String),
    UsbSerial(u16, u16, String),
    UsbVidPid(u16, u16),
}

pub(super) fn physical_device_keys(candidate: &DiscoveredDevice) -> Vec<PhysicalDeviceKey> {
    match &candidate.transport {
        DiscoveredTransport::Bluetooth { address, .. } => {
            vec![PhysicalDeviceKey::Bluetooth(address.to_ascii_uppercase())]
        }
        DiscoveredTransport::UsbHid {
            vid,
            pid,
            serial,
            sysfs_port,
            ..
        }
        | DiscoveredTransport::UsbControl {
            vid,
            pid,
            serial,
            sysfs_port,
            ..
        } => {
            let mut keys = Vec::with_capacity(2);
            if let Some(port) = sysfs_port
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                keys.push(PhysicalDeviceKey::UsbPort(*vid, *pid, port.to_owned()));
            }
            if let Some(ser) = serial
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.chars().all(|c| c == '0' || c == 'f' || c == 'F'))
            {
                keys.push(PhysicalDeviceKey::UsbSerial(*vid, *pid, ser.to_owned()));
            }
            if keys.is_empty() {
                keys.push(PhysicalDeviceKey::UsbVidPid(*vid, *pid));
            }
            keys
        }
        _ => Vec::new(),
    }
}

pub(super) fn candidate_is_connected(candidate: &DiscoveredDevice) -> bool {
    match &candidate.transport {
        DiscoveredTransport::Bluetooth { connected, .. } => *connected,
        _ => true,
    }
}
