//! Process event & notification handling, event coalescing, and diff-only audio refresh
//! for [`Supervisor`].

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use open_audioctl_contract::RpcEvent;
use tokio::time::{Instant, sleep};

use crate::audio::{SYSTEM_AUDIO_SECTION_ID, default_sink_name_with};

use super::process::ProcessNotification;
use super::{Supervisor, SupervisorDelta};

/// Leading + trailing throttle window for high-frequency driver progress/section events.
const EVENT_COALESCE_WINDOW: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum CoalesceKey {
    Overview(String),
    Section {
        device_id: String,
        section_id: String,
    },
}

impl CoalesceKey {
    fn device_id(&self) -> &str {
        match self {
            Self::Overview(id) | Self::Section { device_id: id, .. } => id,
        }
    }
}

struct CoalesceSlot {
    last_emitted: Instant,
    pending_flush: bool,
}

#[derive(Default)]
pub(super) struct EventCoalescer {
    slots: HashMap<CoalesceKey, CoalesceSlot>,
}

impl EventCoalescer {
    pub(super) fn clear_device(&mut self, device_id: &str) {
        self.slots.retain(|k, _| k.device_id() != device_id);
    }

    pub(super) fn retain_devices(&mut self, live_device_ids: &HashSet<String>) {
        self.slots
            .retain(|k, _| live_device_ids.contains(k.device_id()));
    }
}

async fn emit_coalesced_key(sup: &Arc<Supervisor>, key: CoalesceKey) {
    let rev = sup.bump_revision(key.device_id()).await;
    let delta = match &key {
        CoalesceKey::Overview(device_id) => SupervisorDelta::OverviewChanged {
            device_id: device_id.clone(),
            revision: rev,
        },
        CoalesceKey::Section {
            device_id,
            section_id,
        } => SupervisorDelta::SectionChanged {
            device_id: device_id.clone(),
            section_id: section_id.clone(),
            revision: rev,
        },
    };
    sup.emit_delta(delta).await;
    if let CoalesceKey::Section {
        device_id,
        section_id,
    } = key
    {
        sup.maybe_reconcile_headless_section(&device_id, &section_id)
            .await;
    }
}

impl Supervisor {
    /// Process one [`ProcessNotification`] from a driver child process.
    pub async fn handle_process_notification(self: &Arc<Self>, note: ProcessNotification) {
        match note {
            ProcessNotification::Event {
                driver_id,
                generation,
                event,
            } => {
                let is_current = {
                    let st = self.state.read().await;
                    st.running_drivers
                        .get(&driver_id)
                        .is_some_and(|r| r.published && r.process.generation() == generation)
                };
                if !is_current {
                    return;
                }
                self.handle_rpc_event(event).await;
            }
            ProcessNotification::Exited {
                driver_id,
                generation,
                reason,
            } => {
                let mut affected_devices = Vec::new();
                let mut had_pending_restart = false;
                let mut recommendations_changed = false;
                {
                    let mut st = self.state.write().await;
                    if st
                        .running_drivers
                        .get(&driver_id)
                        .is_some_and(|r| r.published && r.process.generation() == generation)
                    {
                        eprintln!(
                            "open-audioctld: driver {driver_id} exited (gen {generation}): {reason}"
                        );
                        st.running_drivers.remove(&driver_id);
                        let had_upgrade = st.pending_upgrades.remove(&driver_id).is_some();
                        let had_proxy = st.pending_proxy_restarts.remove(&driver_id);
                        let had_uninstall = st.pending_uninstalls.remove(&driver_id);
                        had_pending_restart = had_upgrade || had_proxy || had_uninstall;
                        let inner = &mut *st;
                        for dev in inner.devices.values_mut() {
                            if dev.info.descriptor.driver_id == driver_id {
                                dev.info.connected = false;
                                dev.info.writable = false;
                                dev.info.degraded = true;
                                dev.info.revision = dev.info.revision.saturating_add(1);
                                inner
                                    .revisions
                                    .insert(dev.info.descriptor.id.clone(), dev.info.revision);
                                inner.active_jobs.remove(&dev.info.descriptor.id);
                                inner.active_job_sections.remove(&dev.info.descriptor.id);
                                inner.close_after_job.remove(&dev.info.descriptor.id);
                                affected_devices.push(dev.info.descriptor.id.clone());
                            }
                        }
                        recommendations_changed = st.driver_crashed(&driver_id);
                    }
                }
                if !affected_devices.is_empty() {
                    let mut coalescer = self.event_coalescer.lock().await;
                    for dev_id in &affected_devices {
                        coalescer.clear_device(dev_id);
                    }
                    drop(coalescer);
                    self.emit_delta(SupervisorDelta::DevicesChanged(None)).await;
                }
                if recommendations_changed {
                    self.emit_delta(SupervisorDelta::RecommendationsChanged)
                        .await;
                }
                if had_pending_restart {
                    self.emit_delta(SupervisorDelta::RefreshRequested).await;
                }
            }
        }
    }

    async fn handle_rpc_event(self: &Arc<Self>, event: RpcEvent) {
        match event {
            RpcEvent::OverviewChanged { device_id, .. } => {
                self.schedule_coalesced_event(CoalesceKey::Overview(device_id))
                    .await;
            }
            RpcEvent::SectionChanged {
                device_id,
                section_id,
                ..
            } => {
                self.schedule_coalesced_event(CoalesceKey::Section {
                    device_id,
                    section_id,
                })
                .await;
            }
            RpcEvent::Disconnected { device_id, .. } => {
                self.event_coalescer.lock().await.clear_device(&device_id);
                let mut rev = 0;
                {
                    let mut st = self.state.write().await;
                    if let Some(dev) = st.devices.get_mut(&device_id) {
                        dev.info.connected = false;
                        dev.info.writable = false;
                        dev.info.revision = dev.info.revision.saturating_add(1);
                        rev = dev.info.revision;
                        st.revisions.insert(device_id.clone(), rev);
                    }
                }
                if rev > 0 {
                    self.emit_delta(SupervisorDelta::DevicesChanged(None)).await;
                    self.emit_delta(SupervisorDelta::OverviewChanged {
                        device_id,
                        revision: rev,
                    })
                    .await;
                }
            }
            RpcEvent::RouteChanged {
                device_id,
                endpoint_id,
                ..
            } => {
                let candidates = {
                    let st = self.state.read().await;
                    st.devices
                        .get(&device_id)
                        .map_or_default(|d| d.candidates.clone())
                };
                if candidates.is_empty() {
                    return;
                }
                let pw_index = self.audio_cache.refresh_or_keep().await;
                let mut tracker = self.route_tracker.lock().await;
                let _ = tracker
                    .handle_route_changed(
                        self.audio_cache.runner(),
                        &pw_index,
                        &device_id,
                        &candidates,
                        endpoint_id.as_deref(),
                    )
                    .await;
                drop(tracker);
                let rev = self.bump_revision(&device_id).await;
                self.emit_delta(SupervisorDelta::OverviewChanged {
                    device_id,
                    revision: rev,
                })
                .await;
            }
            _ => {}
        }
    }

    async fn maybe_reconcile_headless_section(self: &Arc<Self>, device_id: &str, section_id: &str) {
        let should_reconcile = {
            let st = self.state.read().await;
            st.active_jobs.contains(device_id)
                && st.open_clients.get(device_id).is_none_or(HashSet::is_empty)
        };
        if !should_reconcile {
            return;
        }
        let sup = Arc::clone(self);
        let dev_id = device_id.to_owned();
        let sec_id = section_id.to_owned();
        tokio::spawn(async move {
            if let Err(err) = sup.read_section(&dev_id, &sec_id, "en", None).await {
                eprintln!(
                    "open-audioctld: headless active-job reconcile for {dev_id}/{sec_id} failed: {err}"
                );
            }
        });
    }

    /// Periodically reconcile any device with an active firmware job and zero open D-Bus clients
    /// as a fallback in case a driver misses a terminal `section_changed` event.
    pub async fn reconcile_headless_active_jobs(self: &Arc<Self>) {
        let targets: Vec<(String, Option<String>)> = {
            let st = self.state.read().await;
            if st.active_jobs.is_empty() {
                return;
            }
            st.active_jobs
                .iter()
                .filter(|dev_id| {
                    st.open_clients
                        .get(dev_id.as_str())
                        .is_none_or(HashSet::is_empty)
                })
                .map(|dev_id| (dev_id.clone(), st.active_job_sections.get(dev_id).cloned()))
                .collect()
        };
        for (dev_id, sec_opt) in targets {
            let sup = Arc::clone(self);
            tokio::spawn(async move {
                let res = match sec_opt {
                    Some(sec_id) => sup
                        .read_section(&dev_id, &sec_id, "en", None)
                        .await
                        .map(|_| ()),
                    None => sup.get_overview(&dev_id, "en", None).await.map(|_| ()),
                };
                if let Err(err) = res {
                    eprintln!(
                        "open-audioctld: fallback headless active-job reconcile for {dev_id} failed: {err}"
                    );
                }
            });
        }
    }

    async fn schedule_coalesced_event(self: &Arc<Self>, key: CoalesceKey) {
        let now = Instant::now();
        let emit_delay = {
            let mut coalescer = self.event_coalescer.lock().await;
            if let Some(slot) = coalescer.slots.get_mut(&key) {
                let elapsed = now.saturating_duration_since(slot.last_emitted);
                if elapsed >= EVENT_COALESCE_WINDOW && !slot.pending_flush {
                    slot.last_emitted = now;
                    None
                } else if slot.pending_flush {
                    // A trailing flush task is already scheduled for this key.
                    return;
                } else {
                    slot.pending_flush = true;
                    Some(EVENT_COALESCE_WINDOW.saturating_sub(elapsed))
                }
            } else {
                coalescer.slots.insert(
                    key.clone(),
                    CoalesceSlot {
                        last_emitted: now,
                        pending_flush: false,
                    },
                );
                None
            }
        };

        let Some(delay) = emit_delay else {
            emit_coalesced_key(self, key).await;
            return;
        };

        let sup = Arc::clone(self);
        tokio::spawn(async move {
            sleep(delay).await;
            let should_emit = {
                let mut guard = sup.event_coalescer.lock().await;
                if let Some(slot) = guard.slots.get_mut(&key)
                    && slot.pending_flush
                {
                    slot.pending_flush = false;
                    slot.last_emitted = Instant::now();
                    true
                } else {
                    false
                }
            };
            if should_emit {
                emit_coalesced_key(&sup, key).await;
            }
        });
    }

    pub(super) async fn clear_coalesced_device_events(&self, device_id: &str) {
        self.event_coalescer.lock().await.clear_device(device_id);
    }

    /// Notify only devices whose `PipeWire` [`AudioState`] actually changed since the last refresh.
    pub async fn notify_audio_refreshed(&self) {
        let pw_index = self.audio_cache.snapshot().await;
        let current_default = default_sink_name_with(self.audio_cache.runner()).await;

        let mut changed: Vec<(String, u64, bool)> = Vec::new();
        {
            let mut st = self.state.write().await;
            let mut tracker = self.route_tracker.lock().await;
            let inner = &mut *st;
            for (device_id, dev) in &mut inner.devices {
                tracker.observe_device_state(
                    device_id,
                    &pw_index,
                    &dev.candidates,
                    current_default.as_deref(),
                );
                let next_audio = pw_index
                    .merged_state_for_candidates(&dev.info.descriptor.address, &dev.candidates);
                if next_audio == dev.last_audio_state {
                    continue;
                }
                let had_or_has_audio = dev.last_audio_state.has_audio() || next_audio.has_audio();
                dev.last_audio_state = next_audio;
                dev.info.revision = dev.info.revision.saturating_add(1);
                inner.revisions.insert(device_id.clone(), dev.info.revision);
                changed.push((device_id.clone(), dev.info.revision, had_or_has_audio));
            }
        }

        for (device_id, rev, had_or_has_audio) in changed {
            if had_or_has_audio {
                self.emit_delta(SupervisorDelta::SectionChanged {
                    device_id: device_id.clone(),
                    section_id: SYSTEM_AUDIO_SECTION_ID.to_owned(),
                    revision: rev,
                })
                .await;
            }
            self.emit_delta(SupervisorDelta::OverviewChanged {
                device_id,
                revision: rev,
            })
            .await;
        }
    }
}
