//! System battery metric construction and vendor TWS battery cache merging.

use open_audioctl_contract::{
    DiscoveredDevice, DiscoveredTransport, Locale, Metric, MetricKind, MetricState,
};

use crate::audio;
use crate::tws_cache::{CellFreshness, CellReading, EarbudBattery, format_cell_tooltip};

use super::Supervisor;

impl Supervisor {
    pub(super) async fn build_system_metrics(
        &self,
        device_id: &str,
        descriptor_address: &str,
        candidates: &[DiscoveredDevice],
        locale: &Locale,
    ) -> Vec<Metric> {
        let mut st = self.state.write().await;
        for candidate in candidates {
            if let DiscoveredTransport::Bluetooth {
                address,
                battery_percent,
                ..
            } = &candidate.transport
            {
                let mac = address.to_ascii_uppercase();
                if let Some(tws) = st.discovery.tws_batteries.get(&mac).copied()
                    && !tws.is_empty()
                {
                    let merged = st.tws_cache.update_with_fallback(
                        device_id,
                        Some(&mac),
                        tws.into_earbud_battery(),
                    );
                    return merged.to_metrics(locale);
                }
                if st.tws_cache.has_non_empty(device_id, &[mac.as_str()]) {
                    let merged = st.tws_cache.update_with_fallback(
                        device_id,
                        Some(&mac),
                        EarbudBattery::empty(),
                    );
                    return merged.to_metrics(locale);
                }
                if let Some(pct) = battery_percent {
                    return vec![audio::build_single_battery_metric(*pct, locale)];
                }
            }
        }
        let (_, fallback_keys) = collect_tws_lookup_keys(descriptor_address, candidates);
        let fallback_refs: Vec<&str> = fallback_keys.iter().map(String::as_str).collect();
        if st.tws_cache.has_non_empty(device_id, &fallback_refs) {
            let merged = st.tws_cache.update_with_fallbacks(
                device_id,
                &fallback_refs,
                EarbudBattery::empty(),
            );
            return merged.to_metrics(locale);
        }
        Vec::new()
    }

    /// Merge live vendor TWS battery metrics (`battery_left`, `battery_right`, `battery_case`)
    /// with live `BlueZ` Fast Pair readings and persistent `TwsBatteryCache`, filling unavailable
    /// or omitted cells with cached last-known values and persisting fresh live readings.
    pub(super) async fn merge_vendor_tws_metrics(
        &self,
        device_id: &str,
        descriptor_address: &str,
        candidates: &[DiscoveredDevice],
        locale: &Locale,
        metrics: &mut Vec<Metric>,
    ) {
        let Some(mut live) = extract_live_tws_from_metrics(metrics) else {
            return;
        };

        let (bt_macs, fallback_keys) = collect_tws_lookup_keys(descriptor_address, candidates);

        let merged = {
            let mut st = self.state.write().await;
            for mac in &bt_macs {
                if let Some(bt_tws) = st.discovery.tws_batteries.get(mac).copied() {
                    fill_missing_live_from_bluez(&mut live, bt_tws);
                }
            }
            let fallback_refs: Vec<&str> = fallback_keys.iter().map(String::as_str).collect();
            st.tws_cache
                .update_with_fallbacks(device_id, &fallback_refs, live)
        };

        apply_merged_tws_to_metrics(metrics, merged, locale);
    }
}

fn extract_live_tws_from_metrics(metrics: &[Metric]) -> Option<EarbudBattery> {
    let has_tws = metrics.iter().any(|m| {
        m.kind == MetricKind::Battery
            && matches!(
                m.id.as_str(),
                "battery_left" | "battery_right" | "battery_case"
            )
    });
    if !has_tws {
        return None;
    }

    let mut live = EarbudBattery::empty();
    for m in metrics {
        if m.kind != MetricKind::Battery
            || matches!(m.state, MetricState::Unavailable | MetricState::Cached)
        {
            continue;
        }
        let Some(pct) = m.percent else {
            continue;
        };
        let charging = m.charging.unwrap_or(m.state == MetricState::Charging);
        match m.id.as_str() {
            "battery_left" => {
                live.left = Some(pct);
                live.left_live = true;
                live.left_charging = charging;
            }
            "battery_right" => {
                live.right = Some(pct);
                live.right_live = true;
                live.right_charging = charging;
            }
            "battery_case" => {
                live.case = Some(pct);
                live.case_live = true;
                live.case_charging = charging;
            }
            _ => {}
        }
    }
    Some(live)
}

fn collect_tws_lookup_keys(
    descriptor_address: &str,
    candidates: &[DiscoveredDevice],
) -> (Vec<String>, Vec<String>) {
    let mut fallback_keys: Vec<String> = Vec::with_capacity(candidates.len() + 1);
    if !descriptor_address.trim().is_empty() {
        fallback_keys.push(descriptor_address.to_owned());
    }
    let mut bt_macs: Vec<String> = Vec::new();
    if descriptor_address.contains(':') && !descriptor_address.starts_with("usb:") {
        bt_macs.push(descriptor_address.to_ascii_uppercase());
    }
    for candidate in candidates {
        match &candidate.transport {
            DiscoveredTransport::Bluetooth { address, .. } => {
                let mac = address.to_ascii_uppercase();
                if !bt_macs.contains(&mac) {
                    bt_macs.push(mac.clone());
                }
                if !fallback_keys.contains(&mac) {
                    fallback_keys.push(mac);
                }
            }
            DiscoveredTransport::UsbHid { address, .. }
            | DiscoveredTransport::UsbControl { address, .. }
                if !fallback_keys.contains(address) =>
            {
                fallback_keys.push(address.clone());
            }
            _ => {}
        }
    }
    (bt_macs, fallback_keys)
}

fn fill_missing_live_from_bluez(
    live: &mut EarbudBattery,
    bt_tws: crate::discovery::BluezTwsBattery,
) {
    if live.left.is_none()
        && let Some(pct) = bt_tws.left
    {
        live.left = Some(pct);
        live.left_live = true;
        live.left_charging = bt_tws.left_charging;
    }
    if live.right.is_none()
        && let Some(pct) = bt_tws.right
    {
        live.right = Some(pct);
        live.right_live = true;
        live.right_charging = bt_tws.right_charging;
    }
    if live.case.is_none()
        && let Some(pct) = bt_tws.case
    {
        live.case = Some(pct);
        live.case_live = true;
        live.case_charging = bt_tws.case_charging;
    }
}

fn apply_merged_tws_to_metrics(metrics: &mut Vec<Metric>, merged: EarbudBattery, locale: &Locale) {
    let mut has_case_metric = false;
    let mut last_tws_idx: Option<usize> = None;
    for (idx, m) in metrics.iter_mut().enumerate() {
        if m.kind != MetricKind::Battery {
            continue;
        }
        let reading = match m.id.as_str() {
            "battery_left" => {
                last_tws_idx = Some(idx);
                CellReading {
                    percent: merged.left,
                    freshness: if merged.left_live {
                        CellFreshness::Live
                    } else {
                        CellFreshness::Cached
                    },
                    charging: merged.left_charging,
                }
            }
            "battery_right" => {
                last_tws_idx = Some(idx);
                CellReading {
                    percent: merged.right,
                    freshness: if merged.right_live {
                        CellFreshness::Live
                    } else {
                        CellFreshness::Cached
                    },
                    charging: merged.right_charging,
                }
            }
            "battery_case" => {
                has_case_metric = true;
                last_tws_idx = Some(idx);
                CellReading {
                    percent: merged.case,
                    freshness: if merged.case_live {
                        CellFreshness::Live
                    } else {
                        CellFreshness::Cached
                    },
                    charging: merged.case_charging,
                }
            }
            _ => continue,
        };
        patch_unavailable_tws_metric(m, reading, locale);
    }

    if !has_case_metric && let Some(case_metric) = merged.case_metric(locale) {
        let insert_at = last_tws_idx.map_or(metrics.len(), |idx| idx + 1);
        metrics.insert(insert_at, case_metric);
    }
}

fn patch_unavailable_tws_metric(metric: &mut Metric, reading: CellReading, locale: &Locale) {
    if metric.state != MetricState::Unavailable && metric.percent.is_some() {
        return;
    }
    let Some(pct) = reading.percent else {
        return;
    };
    metric.percent = Some(pct);
    metric.value_text = format!("{pct}%");
    metric.charging = Some(reading.charging);
    metric.state = match reading.freshness {
        CellFreshness::Live if reading.charging => MetricState::Charging,
        CellFreshness::Live if pct <= 20 => MetricState::Low,
        CellFreshness::Live => MetricState::Normal,
        CellFreshness::Cached => MetricState::Cached,
    };
    metric.tooltip = format_cell_tooltip(&metric.label, reading, locale);
}
