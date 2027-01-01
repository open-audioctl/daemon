//! Join catalog evidence to the finished roster. Keep only the public match, its roster
//! index and the underlying outcome so job changes need no discovery, I/O or new probe.

use std::collections::BTreeMap;

use open_audioctl_contract::{DiscoveredDevice, DiscoveredTransport, SYSTEM_DRIVER_ID};
use rustix::fs::{Access, access};
use rustix::io::Errno;

use super::reconcile::physical_device_keys;
use super::{InnerState, ManagedDeviceState};
use crate::discovery::DiscoveryMode;
use crate::recommendations::{Entry, Reason, catalog};
use crate::registry::RegistrySnapshot;

pub(super) fn hid_access_denied(candidate: &DiscoveredDevice, mode: &DiscoveryMode) -> bool {
    let DiscoveredTransport::UsbHid {
        path: Some(path), ..
    } = &candidate.transport
    else {
        return false;
    };
    matches!(mode, DiscoveryMode::Live)
        && matches!(
            access(path.as_str(), Access::READ_OK | Access::WRITE_OK),
            Err(Errno::ACCESS | Errno::PERM)
        )
}

pub(super) struct Decision {
    matched: catalog::Match,
    reason: Reason,
    device_key: Option<usize>,
}

impl Decision {
    pub(super) fn resolve(
        candidate: &DiscoveredDevice,
        matched: catalog::Match,
        registry: &RegistrySnapshot,
        failure: Option<Reason>,
        devices: &BTreeMap<String, ManagedDeviceState>,
    ) -> Self {
        let driver = matched.driver_id;
        let physical = physical_device_keys(candidate);
        let mut device_key = None;
        let mut bound = false;
        for (index, device) in devices.values().enumerate() {
            if !device.info.endpoint_ids.contains(&candidate.endpoint_id)
                && !device.candidates.iter().any(|other| {
                    physical_device_keys(other)
                        .iter()
                        .any(|key| physical.contains(key))
                })
            {
                continue;
            }
            let owner = device.info.descriptor.driver_id.as_str();
            if owner == SYSTEM_DRIVER_ID {
                device_key.get_or_insert(index);
            } else if owner != driver || !device.info.conflicting_drivers.is_empty() {
                return Self {
                    matched,
                    reason: Reason::OtherOwner,
                    device_key: Some(index),
                };
            } else {
                device_key = Some(index);
                bound = true;
            }
        }

        let reason = if let Some(installed) = registry.drivers.get(driver) {
            if bound {
                failure.unwrap_or(Reason::Ready)
            } else if registry.overrides.contains(driver) {
                Reason::UserOverride
            } else if !installed.manifest.matches(candidate) {
                Reason::Incompatible
            } else {
                failure.unwrap_or(Reason::ProbeRejected)
            }
        } else {
            registry.rejection(driver).unwrap_or(Reason::DriverMissing)
        };
        Self {
            matched,
            reason,
            device_key,
        }
    }
}

impl InnerState {
    pub(super) fn update_recommendations(&mut self) -> bool {
        let entries = self
            .support
            .iter()
            .map(|decision| {
                let reason = if self.has_active_job(decision.matched.driver_id) {
                    Reason::ActiveJob
                } else {
                    decision.reason
                };
                let mut entry = Entry::new(decision.matched, reason);
                entry.device_key = decision.device_key;
                entry
            })
            .collect();
        self.recommendations.update(entries)
    }

    pub(super) fn driver_crashed(&mut self, driver_id: &str) -> bool {
        let Some(decision) = self.support.iter_mut().find(|decision| {
            decision.matched.driver_id == driver_id && decision.reason != Reason::OtherOwner
        }) else {
            return false;
        };
        decision.reason = Reason::DriverCrashed;
        self.update_recommendations()
    }
}
