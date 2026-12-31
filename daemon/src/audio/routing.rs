//! Vendor-agnostic audio route tracking and fallback sink management.

use std::collections::HashMap;

use open_audioctl_contract::DiscoveredDevice;

use crate::audio::AudioCommandRunner;
use crate::audio::pw_dump::PwDumpIndex;

/// Tracks non-device fallback output sinks and per-device route priority for `RpcEvent::RouteChanged`.
#[derive(Debug, Default)]
pub struct AudioRouteTracker {
    recent_fallback_sinks: Vec<String>,
    device_had_priority: HashMap<String, bool>,
    last_known_sinks: HashMap<String, Vec<String>>,
}

impl AudioRouteTracker {
    /// Record `sink` as a recent user fallback sink if it does not belong to `exclude_sinks`.
    pub fn record_fallback_sink(&mut self, sink: &str, exclude_sinks: &[String]) {
        if exclude_sinks.iter().any(|s| s == sink) {
            return;
        }
        self.recent_fallback_sinks.retain(|s| s != sink);
        self.recent_fallback_sinks.insert(0, sink.to_owned());
        self.recent_fallback_sinks.truncate(8);
    }

    /// Return the MRU list of fallback sinks.
    #[must_use]
    pub fn recent_fallback_sinks(&self) -> &[String] {
        &self.recent_fallback_sinks
    }

    /// Observe the current `PipeWire` sinks and default sink for `device_id` so priority and
    /// known sink names remain accurate even if a sink disappears before `RouteChanged(None)`.
    pub fn observe_device_state(
        &mut self,
        device_id: &str,
        pw_index: &PwDumpIndex,
        confirmed_endpoints: &[DiscoveredDevice],
        current_default: Option<&str>,
    ) {
        let (live_sinks, known_sinks, any_vanished) =
            self.sync_known_sinks(device_id, pw_index, confirmed_endpoints);
        let Some(current) = current_default else {
            return;
        };
        if live_sinks.iter().any(|s| s == current) {
            self.device_had_priority.insert(device_id.to_owned(), true);
        } else {
            self.record_fallback_sink(current, &known_sinks);
            // Clear priority only when all known sinks of this device are still present and the
            // user explicitly selected a different output.
            if !live_sinks.is_empty() && !any_vanished {
                self.device_had_priority.insert(device_id.to_owned(), false);
            }
        }
    }

    /// Handle an unsolicited `RpcEvent::RouteChanged { device_id, endpoint_id }` event.
    ///
    /// - When `endpoint_id` is `Some(ep)`, switches the default sink to `ep`'s `PipeWire` sink
    ///   ONLY if `ep` belongs to `confirmed_endpoints` AND either the current default sink is
    ///   already one of this device's sinks or this device previously held priority before a link
    ///   loss. Unrelated user-selected speakers/monitors are NEVER hijacked.
    /// - When `endpoint_id` is `None` (link lost), if the current default sink belongs to this
    ///   device, switches to the highest-priority available fallback sink and remembers priority.
    ///   If `PipeWire` already removed the device's sink before this event arrived, previously
    ///   recorded priority is preserved rather than cleared.
    pub async fn handle_route_changed(
        &mut self,
        runner: &AudioCommandRunner,
        pw_index: &PwDumpIndex,
        device_id: &str,
        confirmed_endpoints: &[DiscoveredDevice],
        target_endpoint_id: Option<&str>,
    ) -> Option<String> {
        let (live_sinks, known_sinks, any_vanished) =
            self.sync_known_sinks(device_id, pw_index, confirmed_endpoints);
        let current_default = default_sink_name_with(runner).await;

        if let Some(current) = current_default.as_deref() {
            self.record_fallback_sink(current, &known_sinks);
        }

        let current_on_device = current_default
            .as_deref()
            .is_some_and(|cur| known_sinks.iter().any(|s| s == cur));

        if let Some(target_ep) = target_endpoint_id {
            let target_candidate = confirmed_endpoints
                .iter()
                .find(|c| c.endpoint_id == target_ep)?;
            let target_sink = pw_index
                .find_for_candidate(target_candidate)
                .and_then(|dev| dev.state.output_names.first().cloned())?;

            let had_priority = self
                .device_had_priority
                .get(device_id)
                .copied()
                .unwrap_or(false);
            if !current_on_device && !had_priority {
                return None;
            }
            if current_default.as_deref() == Some(target_sink.as_str()) {
                self.device_had_priority.insert(device_id.to_owned(), true);
                return None;
            }
            if set_default_sink_with(runner, &target_sink).await {
                self.device_had_priority.insert(device_id.to_owned(), true);
                Some(target_sink)
            } else {
                None
            }
        } else {
            if !current_on_device {
                // Only clear priority when the device's sinks are still present in PipeWire and
                // the user explicitly chose another sink; never wipe priority after PipeWire has
                // already torn down a disconnected device sink.
                if !live_sinks.is_empty() && !any_vanished {
                    self.device_had_priority.insert(device_id.to_owned(), false);
                }
                return None;
            }
            self.device_had_priority.insert(device_id.to_owned(), true);
            switch_to_fallback_sink_with(runner, &self.recent_fallback_sinks, &known_sinks).await
        }
    }

    fn sync_known_sinks(
        &mut self,
        device_id: &str,
        pw_index: &PwDumpIndex,
        confirmed_endpoints: &[DiscoveredDevice],
    ) -> (Vec<String>, Vec<String>, bool) {
        let live_sinks = collect_device_sinks(pw_index, confirmed_endpoints);
        let any_vanished = self
            .last_known_sinks
            .get(device_id)
            .is_some_and(|prev| prev.iter().any(|s| !live_sinks.contains(s)));

        let entry = self
            .last_known_sinks
            .entry(device_id.to_owned())
            .or_default();
        for sink in &live_sinks {
            if !entry.contains(sink) {
                entry.push(sink.clone());
            }
        }
        if entry.len() > 8 {
            let excess = entry.len() - 8;
            entry.drain(..excess);
        }

        let known_sinks = entry.clone();
        (live_sinks, known_sinks, any_vanished)
    }
}

fn collect_device_sinks(
    pw_index: &PwDumpIndex,
    confirmed_endpoints: &[DiscoveredDevice],
) -> Vec<String> {
    let mut sinks = Vec::new();
    for candidate in confirmed_endpoints {
        if let Some(dev) = pw_index.find_for_candidate(candidate) {
            for name in &dev.state.output_names {
                if !sinks.contains(name) {
                    sinks.push(name.clone());
                }
            }
        }
    }
    sinks
}

async fn list_short_sinks(runner: &AudioCommandRunner) -> Option<String> {
    runner
        .run(
            "pactl",
            &["list".to_owned(), "short".to_owned(), "sinks".to_owned()],
        )
        .await
        .ok()
}

/// Return the current default `PipeWire`/`PulseAudio` sink name, if available.
pub async fn default_sink_name_with(runner: &AudioCommandRunner) -> Option<String> {
    let out = runner
        .run("pactl", &["get-default-sink".to_owned()])
        .await
        .ok()?;
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Switch the default `PipeWire`/`PulseAudio` sink to `sink_name`.
pub async fn set_default_sink_with(runner: &AudioCommandRunner, sink_name: &str) -> bool {
    runner
        .run(
            "pactl",
            &["set-default-sink".to_owned(), sink_name.to_owned()],
        )
        .await
        .is_ok()
}

/// Switch the default sink away from `excluded_sinks` to the highest-priority available fallback:
/// first `preferred_sinks` (MRU order), then any other `bluez_output.*`, then any remaining sink.
pub async fn switch_to_fallback_sink_with(
    runner: &AudioCommandRunner,
    preferred_sinks: &[String],
    excluded_sinks: &[String],
) -> Option<String> {
    let sinks_out = list_short_sinks(runner).await?;
    let available: Vec<&str> = sinks_out
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter(|name| !excluded_sinks.iter().any(|ex| ex == name))
        .collect();
    if available.is_empty() {
        return None;
    }

    let target = preferred_sinks
        .iter()
        .find_map(|pref| {
            available
                .iter()
                .find(|&&a| a == pref.as_str())
                .map(|&a| a.to_owned())
        })
        .or_else(|| {
            available
                .iter()
                .find(|&&a| a.starts_with("bluez_output."))
                .map(|&a| a.to_owned())
        })
        .or_else(|| available.first().map(|&a| a.to_owned()))?;

    set_default_sink_with(runner, &target)
        .await
        .then_some(target)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use open_audioctl_contract::DiscoveredTransport;
    use serde_json::json;

    use super::*;
    use crate::audio::AudioError;

    fn sample_pw_index() -> PwDumpIndex {
        let raw = json!([
            {
                "id": 10,
                "type": "PipeWire:Interface:Device",
                "info": {
                    "props": {
                        "device.vendor.id": "0x1532",
                        "device.product.id": "0x0a61",
                        "device.name": "alsa_card.usb-headset"
                    }
                }
            },
            {
                "id": 11,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "idle",
                    "props": {
                        "device.id": 10,
                        "media.class": "Audio/Sink",
                        "node.name": "alsa_output.usb-headset.analog-stereo"
                    }
                }
            },
            {
                "id": 20,
                "type": "PipeWire:Interface:Device",
                "info": {
                    "props": {
                        "api.bluez5.address": "AA:BB:CC:DD:EE:FF",
                        "device.name": "bluez_card.AA_BB_CC_DD_EE_FF"
                    }
                }
            },
            {
                "id": 21,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "running",
                    "props": {
                        "device.id": 20,
                        "media.class": "Audio/Sink",
                        "api.bluez5.address": "AA:BB:CC:DD:EE:FF",
                        "node.name": "bluez_output.AA_BB_CC_DD_EE_FF.1"
                    }
                }
            }
        ])
        .to_string();
        PwDumpIndex::parse(&raw).expect("parse")
    }

    fn confirmed_endpoints() -> Vec<DiscoveredDevice> {
        vec![
            DiscoveredDevice {
                endpoint_id: "usb_hid:1532:0a61:1-2:if3".to_owned(),
                transport: DiscoveredTransport::UsbHid {
                    address: "usb:1532:0a61".to_owned(),
                    vid: 0x1532,
                    pid: 0x0a61,
                    serial: None,
                    sysfs_port: Some("1-2".to_owned()),
                    interface_number: Some(3),
                    usage_pages: vec![0xff00],
                    product: None,
                    path: None,
                },
            },
            DiscoveredDevice {
                endpoint_id: "bt:AA:BB:CC:DD:EE:FF".to_owned(),
                transport: DiscoveredTransport::Bluetooth {
                    address: "AA:BB:CC:DD:EE:FF".to_owned(),
                    name: "Headset".to_owned(),
                    alias: None,
                    modalias: None,
                    uuids: Vec::new(),
                    company_ids: Vec::new(),
                    connected: true,
                    paired: true,
                    blocked: false,
                    battery_percent: None,
                },
            },
        ]
    }

    #[tokio::test]
    async fn route_changed_switches_only_confirmed_endpoints_and_never_hijacks_unrelated_speakers()
    {
        let default_sink = Arc::new(Mutex::new(
            "alsa_output.usb-headset.analog-stereo".to_owned(),
        ));
        let default_c = Arc::clone(&default_sink);
        let runner = AudioCommandRunner::Mock(Arc::new(move |_prog, args| {
            if args == ["get-default-sink"] {
                return Ok(format!("{}\n", default_c.lock().expect("lock")));
            }
            if args == ["list", "short", "sinks"] {
                return Ok(
                    "1\talsa_output.usb-headset.analog-stereo\tPipeWire\tSUSPENDED\n\
                     2\tbluez_output.AA_BB_CC_DD_EE_FF.1\tPipeWire\tRUNNING\n\
                     3\talsa_output.pci-0000_79_00.1.hdmi-stereo\tPipeWire\tIDLE\n"
                        .to_owned(),
                );
            }
            if args.first().map(String::as_str) == Some("set-default-sink") {
                *default_c.lock().expect("lock") = args[1].clone();
                return Ok(String::new());
            }
            Err(AudioError::CommandFailed("unexpected".into()))
        }));

        let pw_index = sample_pw_index();
        let endpoints = confirmed_endpoints();
        let mut tracker = AudioRouteTracker::default();

        // 1. USB -> BT switches when default was the device's USB sink.
        let switched = tracker
            .handle_route_changed(
                &runner,
                &pw_index,
                "dev-1",
                &endpoints,
                Some("bt:AA:BB:CC:DD:EE:FF"),
            )
            .await;
        assert_eq!(
            switched.as_deref(),
            Some("bluez_output.AA_BB_CC_DD_EE_FF.1")
        );

        // 2. Link loss switches to fallback HDMI sink and remembers priority.
        let fallback = tracker
            .handle_route_changed(&runner, &pw_index, "dev-1", &endpoints, None)
            .await;
        assert_eq!(
            fallback.as_deref(),
            Some("alsa_output.pci-0000_79_00.1.hdmi-stereo")
        );

        // 3. Reconnect restores device sink because device held priority.
        let restored = tracker
            .handle_route_changed(
                &runner,
                &pw_index,
                "dev-1",
                &endpoints,
                Some("usb_hid:1532:0a61:1-2:if3"),
            )
            .await;
        assert_eq!(
            restored.as_deref(),
            Some("alsa_output.usb-headset.analog-stereo")
        );

        // 4. Unconfirmed endpoint ID is rejected.
        let unknown = tracker
            .handle_route_changed(
                &runner,
                &pw_index,
                "dev-1",
                &endpoints,
                Some("bt:11:22:33:44:55:66"),
            )
            .await;
        assert_eq!(unknown, None);

        // 5. Fresh tracker with user on unrelated HDMI speakers NEVER hijacks output.
        let mut fresh = AudioRouteTracker::default();
        *default_sink.lock().expect("lock") = "alsa_output.pci-0000_79_00.1.hdmi-stereo".to_owned();
        let blocked = fresh
            .handle_route_changed(
                &runner,
                &pw_index,
                "dev-1",
                &endpoints,
                Some("bt:AA:BB:CC:DD:EE:FF"),
            )
            .await;
        assert_eq!(blocked, None);
        assert_eq!(
            *default_sink.lock().expect("lock"),
            "alsa_output.pci-0000_79_00.1.hdmi-stereo"
        );
    }

    #[tokio::test]
    async fn preserves_had_priority_when_pipewire_removes_sink_before_route_lost_event() {
        let default_sink = Arc::new(Mutex::new("bluez_output.AA_BB_CC_DD_EE_FF.1".to_owned()));
        let default_c = Arc::clone(&default_sink);
        let runner = AudioCommandRunner::Mock(Arc::new(move |_prog, args| {
            if args == ["get-default-sink"] {
                return Ok(format!("{}\n", default_c.lock().expect("lock")));
            }
            if args == ["list", "short", "sinks"] {
                return Ok("2\tbluez_output.AA_BB_CC_DD_EE_FF.1\tPipeWire\tRUNNING\n\
                     3\talsa_output.pci-0000_79_00.1.hdmi-stereo\tPipeWire\tIDLE\n"
                    .to_owned());
            }
            if args.first().map(String::as_str) == Some("set-default-sink") {
                *default_c.lock().expect("lock") = args[1].clone();
                return Ok(String::new());
            }
            Err(AudioError::CommandFailed("unexpected".into()))
        }));

        let full_pw = sample_pw_index();
        let gone_pw = PwDumpIndex::parse("[]").expect("empty pw-dump");
        let endpoints = confirmed_endpoints();
        let mut tracker = AudioRouteTracker::default();

        // 1. User is actively listening on the device sink.
        tracker.observe_device_state(
            "dev-1",
            &full_pw,
            &endpoints,
            Some("bluez_output.AA_BB_CC_DD_EE_FF.1"),
        );

        // 2. Link drops: PipeWire removes the sink AND auto-switches default to HDMI BEFORE
        //    RouteChanged { endpoint_id: None } arrives.
        *default_sink.lock().expect("lock") = "alsa_output.pci-0000_79_00.1.hdmi-stereo".to_owned();
        let on_loss = tracker
            .handle_route_changed(&runner, &gone_pw, "dev-1", &endpoints, None)
            .await;
        assert_eq!(on_loss, None);

        // 3. Device reconnects and PipeWire restores the sink -> route MUST restore!
        let restored = tracker
            .handle_route_changed(
                &runner,
                &full_pw,
                "dev-1",
                &endpoints,
                Some("bt:AA:BB:CC:DD:EE:FF"),
            )
            .await;
        assert_eq!(
            restored.as_deref(),
            Some("bluez_output.AA_BB_CC_DD_EE_FF.1")
        );
        assert_eq!(
            *default_sink.lock().expect("lock"),
            "bluez_output.AA_BB_CC_DD_EE_FF.1"
        );

        // 4. Contrast: while device sinks ARE present, user explicitly switches to HDMI ->
        //    priority is cleared and subsequent reconnect does not hijack HDMI.
        *default_sink.lock().expect("lock") = "alsa_output.pci-0000_79_00.1.hdmi-stereo".to_owned();
        let _ = tracker
            .handle_route_changed(&runner, &full_pw, "dev-1", &endpoints, None)
            .await;
        let hijacked = tracker
            .handle_route_changed(
                &runner,
                &full_pw,
                "dev-1",
                &endpoints,
                Some("bt:AA:BB:CC:DD:EE:FF"),
            )
            .await;
        assert_eq!(hijacked, None);
        assert_eq!(
            *default_sink.lock().expect("lock"),
            "alsa_output.pci-0000_79_00.1.hdmi-stereo"
        );
    }
}
