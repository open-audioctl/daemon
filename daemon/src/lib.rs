//! Vendor-agnostic `open-audioctl` session daemon library and built-in `system.audio` provider.

pub mod audio;
pub mod dbus;
pub mod device;
pub mod discovery;
pub mod proxy;
mod recommendations;
pub mod registry;
pub mod supervisor;
pub mod tws_cache;

use std::sync::Arc;
use std::time::Duration;

use open_audioctl_contract::DBUS_SERVICE_NAME;
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::interval;

use crate::audio::{AudioCommandRunner, spawn_audio_coalescer, spawn_pactl_watcher};
use crate::dbus::{DbusSynchronizer, register_root_interfaces, spawn_client_disconnect_watcher};
use crate::discovery::{
    DiscoveryEvent, DiscoveryMode, spawn_system_bus_watcher, spawn_udev_watcher,
};
use crate::supervisor::{ManagedDeviceInfo, Supervisor, SupervisorConfig, SupervisorDelta};

/// Select the session locale from `LC_ALL`, `LANGUAGE`, `LC_MESSAGES`, and `LANG`.
#[must_use]
pub fn session_locale() -> String {
    session_locale_from(|name| std::env::var(name).ok())
}

fn session_locale_from(read_var: impl Fn(&str) -> Option<String>) -> String {
    let non_empty = |name| read_var(name).filter(|value| !value.trim().is_empty());
    if let Some(locale) = non_empty("LC_ALL") {
        return locale;
    }

    let message_locale = non_empty("LC_MESSAGES").or_else(|| non_empty("LANG"));
    if !matches!(
        message_locale.as_deref().map(str::trim),
        Some("C" | "POSIX")
    ) && let Some(languages) = non_empty("LANGUAGE")
        && let Some(first) = languages
            .split(':')
            .map(str::trim)
            .find(|tag| !tag.is_empty())
    {
        return first.to_owned();
    }

    message_locale.unwrap_or_else(|| "en".to_owned())
}

/// Run one discovery + manifest + probe cycle, return discovered devices, and cleanly shut down
/// any spawned drivers (used by `open-audioctld --once`).
pub async fn run_once(config: SupervisorConfig) -> Vec<ManagedDeviceInfo> {
    let (sup, _proc_rx, _delta_rx) = Supervisor::new(config);
    sup.refresh_all().await;
    let devices = sup.list_devices().await;
    sup.shutdown_all().await;
    devices
}

/// Start the D-Bus session daemon and serve until `shutdown_rx` receives `true`.
///
/// # Errors
///
/// Returns [`zbus::Error`] if connecting to the session bus or claiming the service name fails.
pub async fn run_daemon(
    config: SupervisorConfig,
    mut shutdown_rx: watch::Receiver<bool>,
) -> zbus::Result<()> {
    let is_live = matches!(config.discovery_mode, DiscoveryMode::Live);
    let (sup, mut proc_rx, mut delta_rx) = Supervisor::new(config);

    let conn = zbus::Connection::session().await?;
    register_root_interfaces(&conn, Arc::clone(&sup)).await?;
    conn.request_name(DBUS_SERVICE_NAME).await?;

    let mut syncer = DbusSynchronizer::new(conn.clone(), Arc::clone(&sup));
    sup.refresh_all().await;
    syncer.sync_devices().await;

    let (vanished_tx, mut vanished_rx) = mpsc::channel::<String>(64);
    let client_watch_handle = spawn_client_disconnect_watcher(conn.clone(), vanished_tx);

    let (hw_tx, mut hw_rx) = mpsc::channel::<DiscoveryEvent>(32);
    let (audio_raw_tx, audio_raw_rx) = mpsc::channel::<()>(64);
    let (audio_done_tx, mut audio_done_rx) = mpsc::channel::<()>(16);

    let coalescer_handle = spawn_audio_coalescer(
        sup.audio_cache().clone(),
        audio_raw_rx,
        Duration::from_millis(200),
        audio_done_tx,
    );

    let mut live_handles = Vec::new();
    if is_live {
        live_handles.push(spawn_system_bus_watcher(hw_tx.clone()));
        live_handles.push(spawn_udev_watcher(hw_tx));
        live_handles.push(spawn_pactl_watcher(audio_raw_tx.clone()));
    }

    let (refresh_notify, refresh_worker) = spawn_refresh_worker(Arc::clone(&sup));

    let mut last_manifest_fp = sup.registry().watch_fingerprint();
    let mut manifest_tick = interval(Duration::from_millis(350));
    manifest_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut active_job_tick = interval(Duration::from_secs(5));
    active_job_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            maybe_note = proc_rx.recv() => {
                if let Some(note) = maybe_note {
                    sup.handle_process_notification(note).await;
                }
            }
            maybe_delta = delta_rx.recv() => {
                if let Some(delta) = maybe_delta {
                    if matches!(delta, SupervisorDelta::RefreshRequested) {
                        refresh_notify.notify_one();
                    } else {
                        syncer.apply_delta(delta).await;
                    }
                }
            }
            maybe_vanished = vanished_rx.recv() => {
                if let Some(client) = maybe_vanished {
                    sup.client_vanished(&client).await;
                }
            }
            maybe_hw = hw_rx.recv() => {
                if let Some(ev) = maybe_hw {
                    match ev {
                        DiscoveryEvent::HardwareChanged | DiscoveryEvent::SystemResumed => {
                            refresh_notify.notify_one();
                        }
                    }
                }
            }
            maybe_audio = audio_done_rx.recv() => {
                if maybe_audio.is_some() {
                    sup.notify_audio_refreshed().await;
                }
            }
            _ = manifest_tick.tick() => {
                let fp = sup.registry().watch_fingerprint();
                if fp != last_manifest_fp {
                    last_manifest_fp = fp;
                    refresh_notify.notify_one();
                }
            }
            _ = active_job_tick.tick() => {
                sup.reconcile_headless_active_jobs().await;
            }
        }
    }

    for h in live_handles {
        h.abort();
    }
    refresh_worker.abort();
    coalescer_handle.abort();
    client_watch_handle.abort();
    sup.shutdown_all().await;
    Ok(())
}

/// Coalesce bursty refresh triggers (`HardwareChanged`, `SystemResumed`, manifest edits,
/// `RefreshRequested`) onto a single background worker so the main event loop never blocks
/// while a driver is starting or probing and unbounded refresh tasks cannot pile up.
fn spawn_refresh_worker(sup: Arc<Supervisor>) -> (Arc<Notify>, tokio::task::JoinHandle<()>) {
    let notify = Arc::new(Notify::new());
    let notify_c = Arc::clone(&notify);
    let handle = tokio::spawn(async move {
        loop {
            notify_c.notified().await;
            sup.refresh_all().await;
        }
    });
    (notify, handle)
}

/// Build default [`SupervisorConfig`] from optional fixture directory override.
#[must_use]
pub fn default_config(fixture_dir: Option<std::path::PathBuf>) -> SupervisorConfig {
    default_config_with_proxy(fixture_dir, &proxy::ProxyOverride::Unset)
}

/// Build [`SupervisorConfig`] from optional fixture directory and CLI `--proxy` override.
#[must_use]
pub fn default_config_with_proxy(
    fixture_dir: Option<std::path::PathBuf>,
    cli_proxy: &proxy::ProxyOverride,
) -> SupervisorConfig {
    let proxy_config_path = proxy::default_daemon_config_path();
    let initial_proxy = proxy::resolve_startup_proxy(cli_proxy, proxy_config_path.as_deref());
    match fixture_dir {
        Some(dir) => SupervisorConfig {
            discovery_mode: DiscoveryMode::FixtureDir(dir.clone()),
            registry: crate::registry::ManifestRegistry::for_fixture_mode(),
            audio_runner: AudioCommandRunner::FixtureDir(dir),
            tws_cache_path: None,
            proxy_config_path,
            initial_proxy,
        },
        None => SupervisorConfig {
            discovery_mode: DiscoveryMode::Live,
            registry: crate::registry::ManifestRegistry::system_default(),
            audio_runner: AudioCommandRunner::System,
            tws_cache_path: None,
            proxy_config_path,
            initial_proxy,
        },
    }
}

#[cfg(test)]
mod session_locale_tests {
    use super::session_locale_from;

    #[test]
    fn language_prefers_first_nonempty_entry_when_lc_all_is_unset() {
        let locale = session_locale_from(|name| match name {
            "LANGUAGE" => Some(": : zh_CN :en".to_owned()),
            "LC_MESSAGES" => Some("fr_FR.UTF-8".to_owned()),
            "LANG" => Some("en_US.UTF-8".to_owned()),
            _ => None,
        });
        assert_eq!(locale, "zh_CN");
    }

    #[test]
    fn language_respects_lc_all_and_posix_message_locales() {
        for (lc_all, messages, expected) in [
            ("de_DE.UTF-8", "fr_FR.UTF-8", "de_DE.UTF-8"),
            ("C", "fr_FR.UTF-8", "C"),
            ("POSIX", "fr_FR.UTF-8", "POSIX"),
            ("", "C", "C"),
            ("", "POSIX", "POSIX"),
            ("", "fr_FR.UTF-8", "zh_TW"),
        ] {
            let locale = session_locale_from(|name| match name {
                "LC_ALL" => Some(lc_all.to_owned()),
                "LC_MESSAGES" => Some(messages.to_owned()),
                "LANGUAGE" => Some("zh_TW:en".to_owned()),
                _ => None,
            });
            assert_eq!(locale, expected, "LC_ALL={lc_all}, LC_MESSAGES={messages}");
        }
    }
}
