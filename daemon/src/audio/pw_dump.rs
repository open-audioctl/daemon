//! Single-pass `pw-dump` JSON parser and `PipeWire` audio device index.

use open_audioctl_contract::{DiscoveredDevice, DiscoveredTransport};
use serde_json::Value;

use crate::audio::AudioError;

/// One selectable `PipeWire` card profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioProfileOption {
    /// Wire profile name passed to `pactl set-card-profile`.
    pub name: String,
    /// Human-readable `PipeWire` description.
    pub description: String,
}

/// One selectable `PipeWire` LDAC quality value parsed from `PropInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LdacQualityOption {
    /// Numeric `PipeWire` quality parameter (`0`, `1`, `2`, `3`).
    pub value: i64,
    /// Raw `PipeWire` key (`"auto"`, `"hq"`, `"sq"`, `"mq"`).
    pub key: String,
}

/// Parsed `PipeWire` audio state for one Bluetooth or USB device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioState {
    /// Target address (`AA:BB:CC:DD:EE:FF` or `usb:VID:PID`).
    pub address: String,
    /// `PipeWire` card name (`bluez_card.*` / `alsa_card.*`).
    pub card_name: Option<String>,
    /// Card display description.
    pub card_description: Option<String>,
    /// Currently active `PipeWire` profile name.
    pub active_profile: Option<String>,
    /// Currently active `PipeWire` profile description.
    pub active_profile_description: Option<String>,
    /// Available `PipeWire` profiles (excluding `off` and unavailable).
    pub profiles: Vec<AudioProfileOption>,
    /// Primary output sink node ID.
    pub node_id: Option<u64>,
    /// Primary output sink object serial (guards stale `pw-cli set-param` writes).
    pub node_serial: Option<u64>,
    /// Primary output sink state (`running`, `idle`, `suspended`).
    pub node_state: Option<String>,
    /// Active Bluetooth codec slug (`ldac`, `sbc_xq`, `aac`, …).
    pub codec: Option<String>,
    /// Active sample rate in Hz (`48000`, `96000`, …).
    pub sample_rate: Option<u64>,
    /// Active sample format (`S16LE`, `S24LE`, `F32LE`, …).
    pub sample_format: Option<String>,
    /// Active LDAC quality numeric value.
    pub ldac_quality: Option<i64>,
    /// Available LDAC quality options from `PropInfo`.
    pub ldac_quality_options: Vec<LdacQualityOption>,
    /// Active `PipeWire` output sink `node.name` entries.
    pub output_names: Vec<String>,
    /// Active `PipeWire` input source `node.name` entries.
    pub input_names: Vec<String>,
}

impl AudioState {
    /// Construct an empty [`AudioState`] for `address`.
    #[must_use]
    pub fn empty(address: &str) -> Self {
        Self {
            address: address.to_owned(),
            card_name: None,
            card_description: None,
            active_profile: None,
            active_profile_description: None,
            profiles: Vec::new(),
            node_id: None,
            node_serial: None,
            node_state: None,
            codec: None,
            sample_rate: None,
            sample_format: None,
            ldac_quality: None,
            ldac_quality_options: Vec::new(),
            output_names: Vec::new(),
            input_names: Vec::new(),
        }
    }

    /// Return `true` when this state has a matched `PipeWire` card or any active audio node.
    #[must_use]
    pub fn has_audio(&self) -> bool {
        self.card_name.is_some() || !self.output_names.is_empty() || !self.input_names.is_empty()
    }
}

/// One indexed `PipeWire` device entry parsed once from a `pw-dump` snapshot.
#[derive(Debug, Clone)]
pub struct IndexedPwDevice {
    /// `PipeWire` device object ID.
    pub device_id: u64,
    /// Bluetooth MAC address if `api.bluez5.address` is present.
    pub bt_address: Option<String>,
    /// USB vendor ID if `device.vendor.id` is present.
    pub usb_vid: Option<u16>,
    /// USB product ID if `device.product.id` is present.
    pub usb_pid: Option<u16>,
    /// Optional USB serial string (`device.serial`).
    pub usb_serial: Option<String>,
    /// Parsed audio state for this card and its child sink/source nodes.
    pub state: AudioState,
}

/// Single-pass parsed index of a full `pw-dump` document.
#[derive(Debug, Clone, Default)]
pub struct PwDumpIndex {
    /// Indexed `PipeWire` audio devices (Bluetooth + USB/ALSA).
    pub devices: Vec<IndexedPwDevice>,
    /// Raw JSON items retained for MPRIS stream-link traversal.
    pub items: Vec<Value>,
}

impl PwDumpIndex {
    /// Parse a raw `pw-dump` JSON document once into an indexed snapshot.
    ///
    /// # Errors
    ///
    /// Returns [`AudioError::InvalidJson`] if `raw` is not valid `pw-dump` JSON.
    pub fn parse(raw: &str) -> Result<Self, AudioError> {
        let items: Vec<Value> = serde_json::from_str(raw)
            .map_err(|error| AudioError::InvalidJson(format!("invalid pw-dump JSON: {error}")))?;
        Ok(Self::from_items(items))
    }

    /// Build a [`PwDumpIndex`] from already-decoded `pw-dump` JSON items.
    #[must_use]
    pub fn from_items(items: Vec<Value>) -> Self {
        let mut devices: Vec<IndexedPwDevice> =
            items.iter().filter_map(parse_device_item).collect();
        for item in &items {
            attach_node_item(item, &mut devices);
        }
        Self { devices, items }
    }

    /// Look up the [`AudioState`] matching an address (`AA:BB:...` or `usb:VID:PID`).
    #[must_use]
    pub fn find_by_address(&self, address: &str) -> AudioState {
        if let Some((vid, pid)) = parse_usb_address(address) {
            if let Some(dev) = self
                .devices
                .iter()
                .find(|d| d.usb_vid == Some(vid) && d.usb_pid == Some(pid))
            {
                return dev.state.clone();
            }
        } else if let Some(dev) = self.devices.iter().find(|d| {
            d.bt_address
                .as_deref()
                .is_some_and(|mac| mac.eq_ignore_ascii_case(address))
        }) {
            return dev.state.clone();
        }
        AudioState::empty(address)
    }

    /// Look up the [`AudioState`] matching a [`DiscoveredDevice`] by endpoint identity.
    #[must_use]
    pub fn find_for_candidate(&self, candidate: &DiscoveredDevice) -> Option<&IndexedPwDevice> {
        match &candidate.transport {
            DiscoveredTransport::Bluetooth { address, .. } => self.devices.iter().find(|d| {
                d.bt_address
                    .as_deref()
                    .is_some_and(|mac| mac.eq_ignore_ascii_case(address))
            }),
            DiscoveredTransport::UsbHid {
                vid, pid, serial, ..
            }
            | DiscoveredTransport::UsbControl {
                vid, pid, serial, ..
            } => self
                .devices
                .iter()
                .find(|d| {
                    d.usb_vid == Some(*vid)
                        && d.usb_pid == Some(*pid)
                        && serial
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .is_some_and(|s| d.usb_serial.as_deref() == Some(s))
                })
                .or_else(|| {
                    self.devices
                        .iter()
                        .find(|d| d.usb_vid == Some(*vid) && d.usb_pid == Some(*pid))
                }),
            _ => None,
        }
    }

    /// Merge output/input node names and primary audio state across all endpoints of a logical device.
    #[must_use]
    pub fn merged_state_for_candidates(
        &self,
        fallback_address: &str,
        candidates: &[DiscoveredDevice],
    ) -> AudioState {
        let mut primary: Option<AudioState> = None;
        let mut output_names: Vec<String> = Vec::new();
        let mut input_names: Vec<String> = Vec::new();

        for candidate in candidates {
            let Some(dev) = self.find_for_candidate(candidate) else {
                continue;
            };
            for out in &dev.state.output_names {
                if !output_names.contains(out) {
                    output_names.push(out.clone());
                }
            }
            for inp in &dev.state.input_names {
                if !input_names.contains(inp) {
                    input_names.push(inp.clone());
                }
            }
            // Prefer Bluetooth/active running sink over idle fallback if multiple endpoints have cards.
            let should_take = match &primary {
                None => true,
                Some(prev) => {
                    prev.node_state.as_deref() != Some("running")
                        && dev.state.node_state.as_deref() == Some("running")
                }
            };
            if should_take {
                primary = Some(dev.state.clone());
            }
        }

        let mut state = primary.unwrap_or_else(|| self.find_by_address(fallback_address));
        for out in output_names {
            if !state.output_names.contains(&out) {
                state.output_names.push(out);
            }
        }
        for inp in input_names {
            if !state.input_names.contains(&inp) {
                state.input_names.push(inp);
            }
        }
        state
    }
}

/// Parse a `pw-dump` JSON document for a single Bluetooth or USB device address.
///
/// # Errors
///
/// Returns [`AudioError::InvalidJson`] if the JSON cannot be parsed.
pub fn parse_pw_dump(raw: &str, address: &str) -> Result<AudioState, AudioError> {
    let index = PwDumpIndex::parse(raw)?;
    Ok(index.find_by_address(address))
}

fn parse_device_item(item: &Value) -> Option<IndexedPwDevice> {
    if item.get("type").and_then(Value::as_str) != Some("PipeWire:Interface:Device") {
        return None;
    }
    let device_id = item.get("id").and_then(Value::as_u64)?;
    let props = item.pointer("/info/props")?;
    let bt_address = props
        .get("api.bluez5.address")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_uppercase())
        .filter(|s| !s.is_empty());
    let vendor_id = props
        .get("device.vendor.id")
        .and_then(Value::as_str)
        .and_then(parse_hex_id);
    let product_id = props
        .get("device.product.id")
        .and_then(Value::as_str)
        .and_then(parse_hex_id);
    let usb_serial = props
        .get("device.serial")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let address = if let Some(mac) = &bt_address {
        mac.clone()
    } else if let (Some(vid), Some(pid)) = (vendor_id, product_id) {
        format!("usb:{vid:04x}:{pid:04x}")
    } else {
        props
            .get("device.name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let mut state = AudioState::empty(&address);
    populate_device_profiles(item, props, &mut state);
    Some(IndexedPwDevice {
        device_id,
        bt_address,
        usb_vid: vendor_id,
        usb_pid: product_id,
        usb_serial,
        state,
    })
}

fn attach_node_item(item: &Value, devices: &mut [IndexedPwDevice]) {
    if item.get("type").and_then(Value::as_str) != Some("PipeWire:Interface:Node") {
        return;
    }
    let Some(props) = item.pointer("/info/props") else {
        return;
    };
    let Some(dev_id) = props.get("device.id").and_then(Value::as_u64) else {
        return;
    };
    let media_class = props
        .get("media.class")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let node_name = props
        .get("node.name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(indexed) = devices.iter_mut().find(|d| d.device_id == dev_id) else {
        return;
    };

    if media_class.contains("Audio/Sink") || media_class.is_empty() {
        if let Some(mac) = &indexed.bt_address
            && let Some(node_addr) = props.get("api.bluez5.address").and_then(Value::as_str)
            && !node_addr.eq_ignore_ascii_case(mac)
        {
            return;
        }
        if let Some(name) = node_name
            && !indexed.state.output_names.iter().any(|n| n == name)
        {
            indexed.state.output_names.push(name.to_owned());
        }
        if indexed.state.node_id.is_none() {
            populate_sink_node(item, props, &mut indexed.state);
        }
    } else if media_class.contains("Audio/Source") {
        if let Some(name) = node_name
            && !indexed.state.input_names.iter().any(|n| n == name)
        {
            indexed.state.input_names.push(name.to_owned());
        }
        if indexed.state.sample_rate.is_none()
            && let Some(format) = item
                .pointer("/info/params/Format")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
        {
            indexed.state.sample_rate = format.get("rate").and_then(Value::as_u64);
            indexed.state.sample_format = format
                .get("format")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
    }
}

fn parse_hex_id(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u16::from_str_radix(hex, 16).ok()
}

fn parse_usb_address(address: &str) -> Option<(u16, u16)> {
    let rest = address.strip_prefix("usb:")?;
    let (vid, pid) = rest.split_once(':')?;
    Some((parse_hex_id(vid)?, parse_hex_id(pid)?))
}

fn populate_device_profiles(item: &Value, props: &Value, state: &mut AudioState) {
    state.card_name = props
        .get("device.name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    state.card_description = props
        .get("device.description")
        .or_else(|| props.get("device.nick"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(enum_profiles) = item
        .pointer("/info/params/EnumProfile")
        .and_then(Value::as_array)
    {
        for prof in enum_profiles {
            let Some(name) = prof.get("name").and_then(Value::as_str) else {
                continue;
            };
            if name == "off" {
                continue;
            }
            let available = prof
                .get("available")
                .and_then(Value::as_str)
                .unwrap_or("yes");
            if available == "no" || !profile_has_audio_endpoint(prof) {
                continue;
            }
            let description = prof
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or(name)
                .to_owned();
            state.profiles.push(AudioProfileOption {
                name: name.to_owned(),
                description,
            });
        }
    }

    if let Some(active) = item
        .pointer("/info/params/Profile")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    {
        state.active_profile = active
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        state.active_profile_description = active
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                state.active_profile.as_deref().and_then(|name| {
                    state
                        .profiles
                        .iter()
                        .find(|p| p.name == name)
                        .map(|p| p.description.clone())
                })
            });
    }
}

fn populate_sink_node(item: &Value, props: &Value, state: &mut AudioState) {
    state.node_id = item.get("id").and_then(Value::as_u64);
    state.node_serial = props.get("object.serial").and_then(Value::as_u64);
    state.node_state = item
        .pointer("/info/state")
        .and_then(Value::as_str)
        .map(str::to_owned);
    state.codec = props
        .get("api.bluez5.codec")
        .and_then(Value::as_str)
        .map(str::to_lowercase);

    if let Some(format) = item
        .pointer("/info/params/Format")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
    {
        state.sample_rate = format.get("rate").and_then(Value::as_u64);
        state.sample_format = format
            .get("format")
            .and_then(Value::as_str)
            .map(str::to_owned);
    }

    if state.codec.as_deref() == Some("ldac") {
        let (quality, options) = extract_ldac_quality(item);
        state.ldac_quality = quality;
        state.ldac_quality_options = options;
    }
}

fn profile_has_audio_endpoint(profile: &Value) -> bool {
    let Some(classes) = profile.get("classes").and_then(Value::as_array) else {
        return true;
    };
    if classes.is_empty() {
        return true;
    }
    classes.iter().any(|cls| {
        cls.as_array()
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("Audio/Sink") || s.contains("Audio/Source"))
    })
}

/// Extract current numeric LDAC quality and available quality options from a `PipeWire` node's
/// `PropInfo` and `Props` parameters.
#[must_use]
pub fn extract_ldac_quality(node: &Value) -> (Option<i64>, Vec<LdacQualityOption>) {
    let mut options = Vec::new();
    let Some(prop_infos) = node
        .pointer("/info/params/PropInfo")
        .and_then(Value::as_array)
    else {
        return (None, options);
    };
    let mut found_quality = false;
    for info in prop_infos {
        let id_match = info.get("id").and_then(Value::as_str) == Some("quality");
        let desc_match = info.get("description").and_then(Value::as_str) == Some("LDAC quality");
        if !id_match || !desc_match {
            continue;
        }
        found_quality = true;
        if let Some(labels) = info.get("labels").and_then(Value::as_array) {
            let mut idx = 0;
            while idx + 1 < labels.len() {
                if let (Some(val), Some(label)) = (labels[idx].as_i64(), labels[idx + 1].as_str()) {
                    options.push(LdacQualityOption {
                        value: val,
                        key: label.to_owned(),
                    });
                }
                idx += 2;
            }
        }
        break;
    }
    if !found_quality || options.is_empty() {
        return (None, Vec::new());
    }
    let current = node
        .pointer("/info/params/Props")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find_map(|p| p.get("quality").and_then(Value::as_i64))
        });
    (current, options)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn parses_usb_audio_card_sink_and_source_by_vid_pid() {
        let dump = json!([
            {
                "id": 61,
                "type": "PipeWire:Interface:Device",
                "info": {
                    "props": {
                        "device.vendor.id": "0x1532",
                        "device.product.id": "0x0a61",
                        "device.name": "alsa_card.usb-example",
                        "device.description": "USB Audio Headset"
                    },
                    "params": {
                        "EnumProfile": [
                            { "name": "off", "description": "Off", "available": "yes", "classes": [0] },
                            {
                                "name": "output:analog-stereo+input:mono-fallback",
                                "description": "Analog Stereo Output + Mono Input",
                                "available": "unknown",
                                "classes": [2, ["Audio/Source", 1], ["Audio/Sink", 1]]
                            }
                        ],
                        "Profile": [
                            {
                                "name": "output:analog-stereo+input:mono-fallback",
                                "description": "Analog Stereo Output + Mono Input"
                            }
                        ]
                    }
                }
            },
            {
                "id": 63,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "idle",
                    "props": {
                        "device.id": 61,
                        "media.class": "Audio/Sink",
                        "node.name": "alsa_output.usb-example.analog-stereo",
                        "object.serial": 31466
                    },
                    "params": {
                        "Format": [{ "rate": 48_000, "format": "S16LE" }]
                    }
                }
            },
            {
                "id": 64,
                "type": "PipeWire:Interface:Node",
                "info": {
                    "state": "idle",
                    "props": {
                        "device.id": 61,
                        "media.class": "Audio/Source",
                        "node.name": "alsa_input.usb-example.mono-fallback",
                        "object.serial": 31467
                    }
                }
            }
        ])
        .to_string();

        let state = parse_pw_dump(&dump, "usb:1532:0a61").expect("parsed");
        assert_eq!(state.card_name.as_deref(), Some("alsa_card.usb-example"));
        assert_eq!(
            state.active_profile.as_deref(),
            Some("output:analog-stereo+input:mono-fallback")
        );
        assert_eq!(state.node_id, Some(63));
        assert_eq!(state.sample_rate, Some(48_000));
        assert_eq!(state.sample_format.as_deref(), Some("S16LE"));
        assert_eq!(
            state.output_names,
            vec!["alsa_output.usb-example.analog-stereo"]
        );
        assert_eq!(
            state.input_names,
            vec!["alsa_input.usb-example.mono-fallback"]
        );
    }
}
