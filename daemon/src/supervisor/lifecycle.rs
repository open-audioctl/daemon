//! Driver process lifecycle, manifest reload, proxy updates, and full refresh orchestration.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use open_audioctl_contract::{ContractError, DiscoveredDevice};
use tokio::sync::oneshot;

use crate::discovery::{DiscoveryMode, scan_discovery};
use crate::proxy::{self, parse_proxy_setting, redact_proxy_url, save_proxy_to_file};

use super::process::DriverProcess;
use super::reconcile::{ProbeResults, candidate_is_connected};
use super::{RunningDriver, Supervisor, SupervisorDelta};

impl Supervisor {
    /// Validate, persist (`0600`), and apply a new outbound proxy URL for child drivers.
    ///
    /// Running drivers without active firmware jobs restart immediately to pick up the updated
    /// `OPEN_AUDIOCTL_PROXY` environment variable; drivers with active firmware jobs defer their
    /// restart until those jobs complete.
    ///
    /// # Errors
    ///
    /// Returns [`open_audioctl_contract::ContractErrorCode::InvalidArgs`] if `raw_url` is malformed
    /// or uses an unsupported scheme, or [`open_audioctl_contract::ContractErrorCode::InternalError`]
    /// if persisting `daemon.toml` fails.
    pub async fn set_proxy(&self, raw_url: &str) -> Result<String, ContractError> {
        let next_proxy = parse_proxy_setting(raw_url)?;
        let refresh_guard = self.refresh_lock.lock().await;

        if let Some(path) = self
            .config
            .proxy_config_path
            .clone()
            .or_else(proxy::default_daemon_config_path)
        {
            save_proxy_to_file(&path, next_proxy.as_deref())?;
        }

        let should_refresh = {
            let mut st = self.state.write().await;
            let changed = st.effective_proxy != next_proxy;
            st.effective_proxy.clone_from(&next_proxy);
            changed && !st.running_drivers.is_empty()
        };

        if should_refresh {
            self.refresh_all_locked(&refresh_guard).await;
        }

        Ok(next_proxy
            .as_deref()
            .map_or_else(String::new, redact_proxy_url))
    }

    /// Perform a full refresh of manifests, hardware discovery, `pw-dump`, and driver probes.
    pub async fn refresh_all(&self) {
        let refresh_guard = self.refresh_lock.lock().await;
        self.refresh_all_locked(&refresh_guard).await;
    }

    #[expect(
        clippy::too_many_lines,
        reason = "orchestrates atomic manifest reload, active-job hold, lazy driver spawn, probe, and device reconciliation"
    )]
    async fn refresh_all_locked(&self, _refresh_guard: &tokio::sync::MutexGuard<'_, ()>) {
        let _ = self.audio_cache.refresh_or_keep().await;
        let discovery = scan_discovery(&self.config.discovery_mode).await;
        let reg_snap = self.config.registry.scan();

        let changed_driver_ids = self
            .state
            .read()
            .await
            .registry_snap
            .drivers
            .keys()
            .ne(reg_snap.drivers.keys())
            .then(|| reg_snap.drivers.keys().cloned().collect());

        for diag in &reg_snap.diagnostics {
            eprintln!(
                "open-audioctld: rejected manifest {}: {}",
                diag.path.display(),
                diag.reason
            );
        }

        let mut to_shutdown: Vec<Arc<DriverProcess>> = Vec::new();
        {
            let mut st = self.state.write().await;
            let existing_ids: Vec<String> = st.running_drivers.keys().cloned().collect();
            for driver_id in existing_ids {
                match reg_snap.drivers.get(&driver_id) {
                    None => {
                        if st.has_active_job(&driver_id) {
                            st.pending_upgrades.remove(&driver_id);
                            st.pending_proxy_restarts.remove(&driver_id);
                            st.pending_uninstalls.insert(driver_id);
                        } else if let Some(running) = st.running_drivers.remove(&driver_id) {
                            st.pending_upgrades.remove(&driver_id);
                            st.pending_uninstalls.remove(&driver_id);
                            st.pending_proxy_restarts.remove(&driver_id);
                            to_shutdown.push(running.process);
                        }
                    }
                    Some(new_installed) => {
                        let manifest_changed =
                            st.running_drivers.get(&driver_id).is_some_and(|r| {
                                r.installed != *new_installed || !r.process.is_alive()
                            });
                        let proxy_changed = st
                            .running_drivers
                            .get(&driver_id)
                            .is_some_and(|r| r.proxy != st.effective_proxy);
                        if manifest_changed || proxy_changed {
                            if st.has_active_job(&driver_id) {
                                st.pending_uninstalls.remove(&driver_id);
                                if manifest_changed {
                                    st.pending_upgrades
                                        .insert(driver_id.clone(), new_installed.clone());
                                } else {
                                    st.pending_upgrades.remove(&driver_id);
                                }
                                if proxy_changed {
                                    st.pending_proxy_restarts.insert(driver_id);
                                } else {
                                    st.pending_proxy_restarts.remove(&driver_id);
                                }
                            } else if let Some(running) = st.running_drivers.remove(&driver_id) {
                                st.pending_upgrades.remove(&driver_id);
                                st.pending_uninstalls.remove(&driver_id);
                                st.pending_proxy_restarts.remove(&driver_id);
                                to_shutdown.push(running.process);
                            }
                        } else {
                            st.pending_upgrades.remove(&driver_id);
                            st.pending_uninstalls.remove(&driver_id);
                            st.pending_proxy_restarts.remove(&driver_id);
                        }
                    }
                }
            }
        }

        for proc in to_shutdown {
            proc.shutdown().await;
        }

        let mut probes = ProbeResults::default();
        let mut idle_to_shutdown: Vec<Arc<DriverProcess>> = Vec::new();

        for (driver_id, installed) in &reg_snap.drivers {
            let matched: Vec<DiscoveredDevice> = discovery
                .candidates
                .iter()
                .filter(|c| installed.manifest.matches(c))
                .cloned()
                .collect();

            // BlueZ retains paired devices after power-off. Keep them available to mixed
            // endpoint probes, but only run a driver while at least one endpoint is live.
            if !matched.iter().any(candidate_is_connected) {
                if let Some(proc) = self.state.write().await.take_idle_driver(driver_id) {
                    idle_to_shutdown.push(proc);
                }
                continue;
            }

            let proc_opt = {
                let st = self.state.read().await;
                st.running_drivers
                    .get(driver_id)
                    .filter(|r| r.process.is_alive())
                    .map(|r| Arc::clone(&r.process))
            };

            let process = if let Some(p) = proc_opt {
                p
            } else {
                let generation = self.next_generation.fetch_add(1, Ordering::Relaxed);
                let fixture_dir = match &self.config.discovery_mode {
                    DiscoveryMode::FixtureDir(d) => Some(d.as_path()),
                    DiscoveryMode::Live => None,
                };
                let effective_proxy = self.state.read().await.effective_proxy.clone();
                match DriverProcess::spawn_and_hello(
                    driver_id,
                    generation,
                    &installed.canonical_exec,
                    &installed.manifest.args,
                    fixture_dir,
                    effective_proxy.as_deref(),
                    self.proc_notify_tx.clone(),
                )
                .await
                {
                    Ok(p) => {
                        self.state.write().await.running_drivers.insert(
                            driver_id.clone(),
                            RunningDriver {
                                published: false,
                                installed: installed.clone(),
                                proxy: effective_proxy,
                                process: Arc::clone(&p),
                            },
                        );
                        p
                    }
                    Err(err) => {
                        eprintln!("open-audioctld: driver {driver_id} failed startup: {err}");
                        probes.startup_failed(driver_id, err.code);
                        continue;
                    }
                }
            };

            match process.probe(matched.clone()).await {
                Ok(bindings) => {
                    if bindings.is_empty() {
                        if let Some(proc) = self.state.write().await.take_idle_driver(driver_id) {
                            idle_to_shutdown.push(proc);
                        }
                    } else {
                        probes.bindings.push((driver_id.clone(), bindings, matched));
                    }
                }
                Err(err) => {
                    eprintln!("open-audioctld: driver {driver_id} probe failed: {err}");
                    probes.probe_failed(&process, err.code);
                }
            }
        }

        for proc in idle_to_shutdown {
            proc.shutdown().await;
        }

        let recommendations_changed = self.rebuild_devices(probes, discovery, reg_snap).await;

        if let Some(ids) = changed_driver_ids {
            self.emit_delta(SupervisorDelta::DriversReloaded(ids)).await;
        }
        self.emit_delta(SupervisorDelta::DevicesChanged(None)).await;
        if recommendations_changed {
            self.emit_delta(SupervisorDelta::RecommendationsChanged)
                .await;
        }
    }

    /// Perform [`Self::refresh_all`] and wait until the D-Bus synchronizer finishes reconciling
    /// exported `Device1` objects (used by `Manager1.Refresh`).
    pub async fn refresh_and_sync(&self) {
        self.refresh_all().await;
        let (ack_tx, ack_rx) = oneshot::channel();
        if self
            .delta_tx
            .send(SupervisorDelta::DevicesChanged(Some(ack_tx)))
            .await
            .is_ok()
            && ack_rx.await.is_err()
        {
            eprintln!("open-audioctld: D-Bus synchronizer dropped before refresh ack");
        }
    }

    /// Gracefully shut down all child driver processes.
    pub async fn shutdown_all(&self) {
        let procs: Vec<Arc<DriverProcess>> = {
            let mut st = self.state.write().await;
            std::mem::take(&mut st.running_drivers)
                .into_values()
                .map(|r| r.process)
                .collect()
        };
        for proc in procs {
            proc.shutdown().await;
        }
    }
}
