//! Client session tracking, control metadata recording, and active firmware job lifecycle.

use std::collections::HashSet;
use std::sync::Arc;

use open_audioctl_contract::{
    CloseSessionParams, Control, ControlPayload, ProgressState, RpcCall, SYSTEM_DRIVER_ID,
    SectionSnapshot,
};

use super::process::NORMAL_RPC_TIMEOUT;
use super::{Supervisor, SupervisorDelta};

impl Supervisor {
    pub(super) async fn record_client(&self, device_id: &str, client_name: Option<&str>) {
        let Some(name) = client_name else {
            return;
        };
        let mut st = self.state.write().await;
        st.close_after_job.remove(device_id);
        st.open_clients
            .entry(device_id.to_owned())
            .or_default()
            .insert(name.to_owned());
    }

    pub(super) async fn record_controls_metadata(&self, device_id: &str, controls: &[Control]) {
        let mut st = self.state.write().await;
        for c in controls {
            if let Some(flag) = c.expects_reconnect {
                st.expects_reconnect_controls
                    .insert((device_id.to_owned(), c.id.clone()), flag);
            }
        }
    }

    pub(super) async fn record_section_metadata(&self, device_id: &str, sec: &SectionSnapshot) {
        let mut st = self.state.write().await;
        for g in &sec.groups {
            for c in &g.controls {
                if let Some(flag) = c.expects_reconnect {
                    st.expects_reconnect_controls
                        .insert((device_id.to_owned(), c.id.clone()), flag);
                }
            }
        }
    }

    pub(super) async fn update_active_job_from_controls<'a>(
        &self,
        device_id: &str,
        section_id: Option<&str>,
        controls: impl IntoIterator<Item = &'a Control>,
    ) {
        let mut has_running = false;
        let mut has_progress = false;
        for c in controls {
            if let ControlPayload::Progress { state, .. } = c.payload {
                has_progress = true;
                if state == ProgressState::Running {
                    has_running = true;
                }
            }
        }
        if !has_progress {
            return;
        }

        let (deferred_refresh, close_proc, recommendations_changed) = {
            let mut st = self.state.write().await;
            if has_running {
                let started = st.active_jobs.insert(device_id.to_owned());
                if let Some(sec) = section_id {
                    st.active_job_sections
                        .insert(device_id.to_owned(), sec.to_owned());
                }
                (false, None, started && st.update_recommendations())
            } else {
                let finished = st.active_jobs.remove(device_id);
                st.active_job_sections.remove(device_id);
                let proc_to_close = if st.close_after_job.remove(device_id)
                    && st.open_clients.get(device_id).is_none_or(HashSet::is_empty)
                {
                    st.devices
                        .get(device_id)
                        .filter(|d| {
                            !d.info.background && d.info.descriptor.driver_id != SYSTEM_DRIVER_ID
                        })
                        .and_then(|d| st.running_drivers.get(&d.info.descriptor.driver_id))
                        .map(|r| Arc::clone(&r.process))
                } else {
                    None
                };

                let driver_id = st
                    .devices
                    .get(device_id)
                    .map(|d| d.info.descriptor.driver_id.clone());
                let refresh = if let Some(drv) = &driver_id {
                    if st.has_active_job(drv) {
                        false
                    } else {
                        let had_upgrade = st.pending_upgrades.remove(drv).is_some();
                        let had_uninstall = st.pending_uninstalls.remove(drv);
                        let had_proxy_restart = st.pending_proxy_restarts.remove(drv);
                        had_upgrade || had_uninstall || had_proxy_restart
                    }
                } else {
                    false
                };
                // A held change must be reconciled before the old driver can be called ready.
                let changed = finished && !refresh && st.update_recommendations();
                (refresh, proc_to_close, changed)
            }
        };

        if recommendations_changed {
            self.emit_delta(SupervisorDelta::RecommendationsChanged)
                .await;
        }
        if let Some(proc) = close_proc
            && let Err(err) = proc
                .call(
                    &RpcCall::CloseSession(CloseSessionParams {
                        device_id: device_id.to_owned(),
                    }),
                    NORMAL_RPC_TIMEOUT,
                )
                .await
        {
            eprintln!(
                "open-audioctld: deferred close_session for {device_id} after job failed: {err}"
            );
        }

        if deferred_refresh {
            self.emit_delta(SupervisorDelta::RefreshRequested).await;
        }
    }

    /// Release one D-Bus client's interest in `device_id`, closing the driver's hardware session
    /// when the last client leaves (unless `background: true` or an active job is running).
    pub async fn close_session(&self, device_id: &str, client_name: Option<&str>) {
        let should_close = {
            let mut st = self.state.write().await;
            if let Some(clients) = st.open_clients.get_mut(device_id) {
                if let Some(name) = client_name {
                    clients.remove(name);
                } else {
                    clients.clear();
                }
                if !clients.is_empty() {
                    return;
                }
                st.open_clients.remove(device_id);
            }
            if st.active_jobs.contains(device_id) {
                st.close_after_job.insert(device_id.to_owned());
                return;
            }
            st.devices
                .get(device_id)
                .filter(|d| !d.info.background && d.info.descriptor.driver_id != SYSTEM_DRIVER_ID)
                .and_then(|d| st.running_drivers.get(&d.info.descriptor.driver_id))
                .map(|r| Arc::clone(&r.process))
        };

        if let Some(proc) = should_close
            && let Err(err) = proc
                .call(
                    &RpcCall::CloseSession(CloseSessionParams {
                        device_id: device_id.to_owned(),
                    }),
                    NORMAL_RPC_TIMEOUT,
                )
                .await
        {
            eprintln!("open-audioctld: close_session for {device_id} failed: {err}");
        }
    }

    /// Remove a disconnected D-Bus client from all devices, closing any sessions that become idle.
    pub async fn client_vanished(&self, client_name: &str) {
        let affected: Vec<String> = {
            let st = self.state.read().await;
            st.open_clients
                .iter()
                .filter(|(_, clients)| clients.contains(client_name))
                .map(|(dev_id, _)| dev_id.clone())
                .collect()
        };
        for dev_id in affected {
            self.close_session(&dev_id, Some(client_name)).await;
        }
    }
}
