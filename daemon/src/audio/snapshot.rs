//! Pure synchronous `system.audio` snapshot, section, metric, and local asset builders.

use std::path::PathBuf;

use open_audioctl_contract::{
    AssetData, ChoiceOption, ChoicePresentation, Control, ControlGroup, ControlPayload,
    DeviceDescriptor, DeviceKind, DeviceSnapshot, DeviceVisual, DiscoveredDevice,
    DiscoveredTransport, Locale, Metric, MetricKind, MetricState, Notice, SYSTEM_DRIVER_ID,
    SectionDescriptor, SectionSnapshot, Severity,
};

use super::i18n;
use super::pw_dump::AudioState;
use super::{SYSTEM_AUDIO_SECTION_ID, SYSTEM_LDAC_QUALITY_CONTROL_ID, SYSTEM_PROFILE_CONTROL_ID};

const MAX_LOCAL_ASSET_BYTES: usize = 2 * 1024 * 1024;

/// Build the `"system.audio"` [`SectionDescriptor`] for a device with `PipeWire` state.
#[must_use]
pub fn build_system_audio_section_descriptor(locale: &Locale) -> SectionDescriptor {
    let cat = i18n::resolve(locale);
    SectionDescriptor {
        id: SYSTEM_AUDIO_SECTION_ID.to_owned(),
        title: i18n::tr(&cat, "section.audio.title").to_owned(),
        subtitle: i18n::tr(&cat, "section.audio.subtitle").to_owned(),
        icon: "audio-card".to_owned(),
        badge: false,
        refresh_action_id: None,
    }
}

/// Build a concise localized codec/format subtitle (e.g. `"LDAC · HQ · 96 kHz"` or `"PCM · 48 kHz"`).
#[must_use]
pub fn build_audio_subtitle(state: &AudioState, locale: &Locale) -> Option<String> {
    let cat = i18n::resolve(locale);
    let mut parts = Vec::new();
    if let Some(codec) = &state.codec {
        parts.push(i18n::format_codec_name(codec));
        if codec == "ldac"
            && let Some(q) = state.ldac_quality
            && let Some(opt) = state.ldac_quality_options.iter().find(|o| o.value == q)
        {
            parts.push(opt.key.to_ascii_uppercase());
        }
    } else if state.sample_format.is_some() || state.sample_rate.is_some() {
        parts.push("PCM".to_owned());
    }
    if let Some(rate) = state.sample_rate {
        parts.push(i18n::format_sample_rate(&cat, rate));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Build the contract-compliant `"system.audio"` [`SectionSnapshot`] for `device_id`.
#[expect(
    clippy::too_many_lines,
    reason = "declarative assembly of profile, LDAC quality, and codec/rate/format controls in one section"
)]
#[must_use]
pub fn build_system_audio_section(
    device_id: &str,
    state: &AudioState,
    locale: &Locale,
) -> SectionSnapshot {
    let cat = i18n::resolve(locale);
    let mut section = SectionSnapshot::v1(cat.locale_tag(), device_id, SYSTEM_AUDIO_SECTION_ID);

    let mut stream_controls = Vec::new();
    if !state.profiles.is_empty() {
        let selected = state
            .active_profile
            .as_deref()
            .filter(|active| state.profiles.iter().any(|p| p.name == *active))
            .unwrap_or(state.profiles[0].name.as_str());
        let options = state
            .profiles
            .iter()
            .map(|prof| {
                let meta = i18n::extract_profile_meta(&prof.name, &prof.description);
                let confirm = if meta.is_headset && selected != prof.name {
                    Some(i18n::hfp_confirm_prompt(&cat))
                } else {
                    None
                };
                ChoiceOption {
                    value: prof.name.clone(),
                    label: i18n::format_profile_label(&cat, &meta),
                    hint: i18n::format_profile_hint(&cat, &meta),
                    icon: None,
                    confirm,
                }
            })
            .collect();
        stream_controls.push(Control {
            id: SYSTEM_PROFILE_CONTROL_ID.to_owned(),
            label: i18n::tr(&cat, "control.profile.label").to_owned(),
            hint: None,
            writable: state.card_name.is_some(),
            disabled_reason: if state.card_name.is_some() {
                None
            } else {
                Some(i18n::tr(&cat, "control.profile.unavailable").to_owned())
            },
            confirm: None,
            expects_reconnect: None,
            payload: ControlPayload::Choice {
                value: selected.to_owned(),
                presentation: ChoicePresentation::Dropdown,
                options,
            },
        });
    }

    if state.codec.as_deref() == Some("ldac") && !state.ldac_quality_options.is_empty() {
        let selected_val = state
            .ldac_quality
            .filter(|q| state.ldac_quality_options.iter().any(|o| o.value == *q))
            .unwrap_or(state.ldac_quality_options[0].value);
        let options = state
            .ldac_quality_options
            .iter()
            .map(|opt| ChoiceOption {
                value: opt.value.to_string(),
                label: i18n::ldac_quality_label(&cat, &opt.key),
                hint: i18n::ldac_quality_hint(&cat, &opt.key, opt.value),
                icon: None,
                confirm: None,
            })
            .collect();
        stream_controls.push(Control {
            id: SYSTEM_LDAC_QUALITY_CONTROL_ID.to_owned(),
            label: i18n::tr(&cat, "control.ldac.label").to_owned(),
            hint: Some(i18n::tr(&cat, "control.ldac.hint").to_owned()),
            writable: state.node_id.is_some(),
            disabled_reason: None,
            confirm: None,
            expects_reconnect: None,
            payload: ControlPayload::Choice {
                value: selected_val.to_string(),
                presentation: ChoicePresentation::Dropdown,
                options,
            },
        });
    }

    if !stream_controls.is_empty() {
        section.groups.push(ControlGroup {
            id: "system.stream".to_owned(),
            title: Some(i18n::tr(&cat, "group.stream.title").to_owned()),
            controls: stream_controls,
        });
    }

    let mut detail_controls = Vec::new();
    if let Some(codec) = &state.codec {
        detail_controls.push(Control {
            id: "system.codec".to_owned(),
            label: i18n::tr(&cat, "control.codec.label").to_owned(),
            hint: None,
            writable: false,
            disabled_reason: None,
            confirm: None,
            expects_reconnect: None,
            payload: ControlPayload::Text {
                value: i18n::format_codec_name(codec),
                monospace: Some(true),
                url: None,
            },
        });
    }
    if let Some(rate) = state.sample_rate {
        detail_controls.push(Control {
            id: "system.sample_rate".to_owned(),
            label: i18n::tr(&cat, "control.sample_rate.label").to_owned(),
            hint: None,
            writable: false,
            disabled_reason: None,
            confirm: None,
            expects_reconnect: None,
            payload: ControlPayload::Text {
                value: i18n::format_sample_rate(&cat, rate),
                monospace: Some(true),
                url: None,
            },
        });
    }
    if let Some(fmt) = &state.sample_format {
        detail_controls.push(Control {
            id: "system.sample_format".to_owned(),
            label: i18n::tr(&cat, "control.sample_format.label").to_owned(),
            hint: None,
            writable: false,
            disabled_reason: None,
            confirm: None,
            expects_reconnect: None,
            payload: ControlPayload::Text {
                value: fmt.clone(),
                monospace: Some(true),
                url: None,
            },
        });
    }

    if !detail_controls.is_empty() {
        section.groups.push(ControlGroup {
            id: "system.details".to_owned(),
            title: Some(i18n::tr(&cat, "group.details.title").to_owned()),
            controls: detail_controls,
        });
    }

    section
}

/// Build a [`DeviceDescriptor`] for an unclaimed connected Bluetooth/USB audio device owned by
/// the built-in `"system"` provider.
#[must_use]
pub fn build_system_device_descriptor(
    candidate: &DiscoveredDevice,
    audio_state: &AudioState,
) -> Option<DeviceDescriptor> {
    let (id, display_name, address, kind, theme_icon) = match &candidate.transport {
        DiscoveredTransport::Bluetooth {
            address,
            name,
            alias,
            connected,
            ..
        } => {
            if !*connected || !audio_state.has_audio() {
                return None;
            }
            let label = alias
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(if name.is_empty() { address } else { name })
                .to_owned();
            (
                format!("system:{}", candidate.endpoint_id),
                label,
                address.clone(),
                DeviceKind::Headphones,
                "audio-headphones".to_owned(),
            )
        }
        DiscoveredTransport::UsbHid {
            address, product, ..
        }
        | DiscoveredTransport::UsbControl {
            address, product, ..
        } => {
            if !audio_state.has_audio() {
                return None;
            }
            let label = audio_state
                .card_description
                .as_deref()
                .or(product.as_deref())
                .unwrap_or(address.as_str())
                .to_owned();
            let (kind, icon) =
                if audio_state.output_names.is_empty() && !audio_state.input_names.is_empty() {
                    (DeviceKind::Microphone, "audio-input-microphone".to_owned())
                } else {
                    (DeviceKind::Headset, "audio-headset".to_owned())
                };
            (
                format!("system:{}", candidate.endpoint_id),
                label,
                address.clone(),
                kind,
                icon,
            )
        }
        _ => return None,
    };

    let slug = slugify(&display_name);
    let asset_id = find_local_system_asset_id(&slug);
    Some(DeviceDescriptor {
        id,
        driver_id: SYSTEM_DRIVER_ID.to_owned(),
        kind,
        vendor: SYSTEM_DRIVER_ID.to_owned(),
        model: if slug.is_empty() {
            "generic".to_owned()
        } else {
            slug
        },
        display_name,
        address,
        visual: DeviceVisual {
            theme_icon,
            asset_id,
        },
    })
}

/// Build a [`DeviceSnapshot`] for a built-in `"system"` device.
#[must_use]
pub fn build_system_device_snapshot(
    descriptor: &DeviceDescriptor,
    audio_state: &AudioState,
    metrics: Vec<Metric>,
    locale: &Locale,
) -> DeviceSnapshot {
    let cat = i18n::resolve(locale);
    let mut snap = DeviceSnapshot::v1(cat.locale_tag(), descriptor.clone());
    snap.connected = true;
    snap.writable = audio_state.card_name.is_some();
    snap.subtitle = build_audio_subtitle(audio_state, locale);
    if audio_state.has_audio() {
        snap.subtitle_section_id = Some(SYSTEM_AUDIO_SECTION_ID.to_owned());
        snap.sections
            .push(build_system_audio_section_descriptor(locale));
    }
    if !audio_state.output_names.is_empty() {
        snap.output_names = Some(audio_state.output_names.clone());
    }
    if !audio_state.input_names.is_empty() {
        snap.input_names = Some(audio_state.input_names.clone());
    }
    snap.metrics = metrics;
    snap.notices.push(Notice {
        id: "system.no_driver".to_owned(),
        severity: Severity::Info,
        category: None,
        text: i18n::tr(&cat, "notice.system_only").to_owned(),
        actions: Vec::new(),
    });
    snap
}

/// Build a localized warning [`Notice`] for a cross-driver endpoint conflict.
#[must_use]
pub fn build_disputed_notice(conflicting_drivers: &[String], locale: &Locale) -> Notice {
    let cat = i18n::resolve(locale);
    let prefix = i18n::tr(&cat, "notice.disputed.prefix");
    let suffix = i18n::tr(&cat, "notice.disputed.suffix");
    Notice {
        id: "system.endpoint_conflict".to_owned(),
        severity: Severity::Warning,
        category: None,
        text: format!("{prefix}: {}. {suffix}", conflicting_drivers.join(", ")),
        actions: Vec::new(),
    }
}

/// Build a localized error [`Notice`] for a device whose vendor driver crashed or degraded.
#[must_use]
pub fn build_degraded_notice(driver_id: &str, locale: &Locale) -> Notice {
    let cat = i18n::resolve(locale);
    let msg = i18n::tr(&cat, "notice.driver_degraded");
    Notice {
        id: "system.driver_degraded".to_owned(),
        severity: Severity::Error,
        category: None,
        text: format!("[{driver_id}] {msg}"),
        actions: Vec::new(),
    }
}

/// Build a read-only fallback [`DeviceSnapshot`] when a vendor driver process is degraded.
#[must_use]
pub fn build_degraded_device_snapshot(
    descriptor: &DeviceDescriptor,
    audio_state: &AudioState,
    metrics: Vec<Metric>,
    locale: &Locale,
) -> DeviceSnapshot {
    let cat = i18n::resolve(locale);
    let mut snap = DeviceSnapshot::v1(cat.locale_tag(), descriptor.clone());
    snap.connected = false;
    snap.writable = false;
    snap.subtitle = build_audio_subtitle(audio_state, locale);
    if audio_state.has_audio() {
        snap.subtitle_section_id = Some(SYSTEM_AUDIO_SECTION_ID.to_owned());
        snap.sections
            .push(build_system_audio_section_descriptor(locale));
    }
    if !audio_state.output_names.is_empty() {
        snap.output_names = Some(audio_state.output_names.clone());
    }
    if !audio_state.input_names.is_empty() {
        snap.input_names = Some(audio_state.input_names.clone());
    }
    snap.metrics = metrics;
    snap.notices
        .push(build_degraded_notice(&descriptor.driver_id, locale));
    snap
}

/// Build a single-cell Bluetooth battery [`Metric`] for a `system` device without TWS cells.
#[must_use]
pub fn build_single_battery_metric(percent: u8, locale: &Locale) -> Metric {
    let cat = i18n::resolve(locale);
    let pct = percent.min(100);
    let label = i18n::tr(&cat, "metric.battery.label");
    Metric {
        id: "battery".to_owned(),
        kind: MetricKind::Battery,
        short_label: i18n::tr(&cat, "metric.battery.short").to_owned(),
        label: label.to_owned(),
        value_text: format!("{pct}%"),
        percent: Some(pct),
        state: if pct <= 20 {
            MetricState::Low
        } else {
            MetricState::Normal
        },
        charging: Some(false),
        tooltip: format!("{label}: {pct}%"),
    }
}

/// Look up an optional user-supplied PNG under `$XDG_DATA_HOME/open-audioctl/assets/system/`.
#[must_use]
pub fn load_local_system_asset(asset_id: &str) -> Option<AssetData> {
    let slug = asset_id.strip_prefix("system:")?;
    if !is_safe_asset_slug(slug) {
        return None;
    }
    let dir = local_system_assets_dir()?;
    let path = dir.join(format!("{slug}.png"));
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_LOCAL_ASSET_BYTES as u64 {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return None;
    }
    Some(AssetData {
        mime_type: "image/png".to_owned(),
        bytes,
    })
}

fn find_local_system_asset_id(slug: &str) -> Option<String> {
    if !is_safe_asset_slug(slug) {
        return None;
    }
    let dir = local_system_assets_dir()?;
    let path = dir.join(format!("{slug}.png"));
    path.is_file().then(|| format!("system:{slug}"))
}

fn local_system_assets_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("open-audioctl/assets/system"));
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| PathBuf::from(h).join(".local/share/open-audioctl/assets/system"))
}

fn slugify(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn is_safe_asset_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 64
        && slug
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}
