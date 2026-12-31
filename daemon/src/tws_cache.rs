//! Atomic persistent last-known TWS battery cache per device instance.

use std::collections::BTreeMap;
use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use open_audioctl_contract::{Locale, Metric, MetricKind, MetricState};
use serde::{Deserialize, Serialize};

use crate::audio::i18n;

/// Live or cached multi-cell battery readings for a TWS earbud set.
#[expect(
    clippy::struct_excessive_bools,
    reason = "flat DTO storing live/charging state for left, right, and case battery cells"
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EarbudBattery {
    /// Left earbud charge (`0..=100`).
    pub left: Option<u8>,
    /// Right earbud charge (`0..=100`).
    pub right: Option<u8>,
    /// Charging case charge (`0..=100`).
    pub case: Option<u8>,
    /// Whether `left` is a fresh live reading.
    pub left_live: bool,
    /// Whether `right` is a fresh live reading.
    pub right_live: bool,
    /// Whether `case` is a fresh live reading.
    pub case_live: bool,
    /// Whether `left` is known to be charging.
    pub left_charging: bool,
    /// Whether `right` is known to be charging.
    pub right_charging: bool,
    /// Whether `case` is known to be charging.
    pub case_charging: bool,
}

impl EarbudBattery {
    /// Empty battery reading with all cells unavailable.
    #[must_use]
    pub const fn empty() -> Self {
        Self {
            left: None,
            right: None,
            case: None,
            left_live: false,
            right_live: false,
            case_live: false,
            left_charging: false,
            right_charging: false,
            case_charging: false,
        }
    }

    /// Return `true` when all three cells have no reading.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.left.is_none() && self.right.is_none() && self.case.is_none()
    }

    /// Merge live readings with cached values so absent cells preserve their last-known charge
    /// with `*_live = false`, while `0%` live remains live and unavailable stays `None`.
    #[must_use]
    pub fn merge_with_cached(
        self,
        cached: CachedEarbudBattery,
    ) -> (Self, CachedEarbudBattery, bool) {
        let mut next_cache = cached;
        let mut changed = false;

        let (left, left_live, left_charging) = merge_cell(
            CellInput {
                live: self.left,
                live_charging: self.left_charging,
                cached: cached.left,
                cached_charging: cached.left_charging,
            },
            &mut next_cache.left,
            &mut next_cache.left_charging,
            &mut changed,
        );
        let (right, right_live, right_charging) = merge_cell(
            CellInput {
                live: self.right,
                live_charging: self.right_charging,
                cached: cached.right,
                cached_charging: cached.right_charging,
            },
            &mut next_cache.right,
            &mut next_cache.right_charging,
            &mut changed,
        );
        let (case, case_live, case_charging) = merge_cell(
            CellInput {
                live: self.case,
                live_charging: self.case_charging,
                cached: cached.case,
                cached_charging: cached.case_charging,
            },
            &mut next_cache.case,
            &mut next_cache.case_charging,
            &mut changed,
        );

        (
            Self {
                left,
                right,
                case,
                left_live,
                right_live,
                case_live,
                left_charging,
                right_charging,
                case_charging,
            },
            next_cache,
            changed,
        )
    }

    /// Build contract-compliant [`Metric`] items for each populated TWS cell.
    #[must_use]
    pub fn to_metrics(self, locale: &Locale) -> Vec<Metric> {
        let cat = i18n::resolve(locale);
        let mut out = Vec::new();
        if self.left.is_some() || self.right.is_some() || self.case.is_some() {
            out.push(build_cell_metric(
                "battery_left",
                i18n::tr(&cat, "metric.battery_left.short"),
                i18n::tr(&cat, "metric.battery_left.label"),
                CellReading {
                    percent: self.left,
                    freshness: if self.left_live {
                        CellFreshness::Live
                    } else {
                        CellFreshness::Cached
                    },
                    charging: self.left_charging,
                },
                &cat,
            ));
            out.push(build_cell_metric(
                "battery_right",
                i18n::tr(&cat, "metric.battery_right.short"),
                i18n::tr(&cat, "metric.battery_right.label"),
                CellReading {
                    percent: self.right,
                    freshness: if self.right_live {
                        CellFreshness::Live
                    } else {
                        CellFreshness::Cached
                    },
                    charging: self.right_charging,
                },
                &cat,
            ));
            if let Some(case_metric) = self.case_metric(locale) {
                out.push(case_metric);
            }
        }
        out
    }

    /// Build a standalone localized `battery_case` [`Metric`] when `self.case` is populated.
    #[must_use]
    pub fn case_metric(self, locale: &Locale) -> Option<Metric> {
        self.case?;
        let cat = i18n::resolve(locale);
        Some(build_cell_metric(
            "battery_case",
            i18n::tr(&cat, "metric.battery_case.short"),
            i18n::tr(&cat, "metric.battery_case.label"),
            CellReading {
                percent: self.case,
                freshness: if self.case_live {
                    CellFreshness::Live
                } else {
                    CellFreshness::Cached
                },
                charging: self.case_charging,
            },
            &cat,
        ))
    }
}

/// Whether a battery reading came from a live device query or the persistent cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellFreshness {
    /// Fresh live reading from hardware or `BlueZ`.
    Live,
    /// Last-known reading restored from persistent cache.
    Cached,
}

/// Structured reading for one TWS battery cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CellReading {
    /// Charge percentage (`0..=100`), if known.
    pub percent: Option<u8>,
    /// Whether this reading is live or cached.
    pub freshness: CellFreshness,
    /// Whether the cell is known to be charging.
    pub charging: bool,
}

/// Format a localized battery cell tooltip matching `system.audio` i18n conventions.
#[must_use]
pub fn format_cell_tooltip(label: &str, reading: CellReading, locale: &Locale) -> String {
    let cat = i18n::resolve(locale);
    format_cell_tooltip_with_catalog(label, reading, &cat)
}

fn format_cell_tooltip_with_catalog(
    label: &str,
    reading: CellReading,
    cat: &open_audioctl_contract::ResolvedCatalog<'_>,
) -> String {
    match reading.percent {
        Some(pct) if reading.freshness == CellFreshness::Live => {
            if reading.charging {
                format!(
                    "{label}: {pct}% ({})",
                    i18n::tr(cat, "metric.battery.charging")
                )
            } else {
                format!("{label}: {pct}%")
            }
        }
        Some(pct) => {
            format!(
                "{label}: {pct}% ({})",
                i18n::tr(cat, "metric.battery.cached")
            )
        }
        None => format!("{label}: {}", i18n::tr(cat, "metric.battery.unavailable")),
    }
}

fn build_cell_metric(
    id: &str,
    short_label: &str,
    label: &str,
    reading: CellReading,
    cat: &open_audioctl_contract::ResolvedCatalog<'_>,
) -> Metric {
    match reading.percent {
        Some(pct) if reading.freshness == CellFreshness::Live => {
            let state = if reading.charging {
                MetricState::Charging
            } else if pct <= 20 {
                MetricState::Low
            } else {
                MetricState::Normal
            };
            Metric {
                id: id.to_owned(),
                kind: MetricKind::Battery,
                short_label: short_label.to_owned(),
                label: label.to_owned(),
                value_text: format!("{pct}%"),
                percent: Some(pct),
                state,
                charging: Some(reading.charging),
                tooltip: format_cell_tooltip_with_catalog(label, reading, cat),
            }
        }
        Some(pct) => Metric {
            id: id.to_owned(),
            kind: MetricKind::Battery,
            short_label: short_label.to_owned(),
            label: label.to_owned(),
            value_text: format!("{pct}%"),
            percent: Some(pct),
            state: MetricState::Cached,
            charging: Some(reading.charging),
            tooltip: format_cell_tooltip_with_catalog(label, reading, cat),
        },
        None => Metric {
            id: id.to_owned(),
            kind: MetricKind::Battery,
            short_label: short_label.to_owned(),
            label: label.to_owned(),
            value_text: "—".to_owned(),
            percent: None,
            state: MetricState::Unavailable,
            charging: None,
            tooltip: format_cell_tooltip_with_catalog(label, reading, cat),
        },
    }
}

#[derive(Clone, Copy)]
struct CellInput {
    live: Option<u8>,
    live_charging: bool,
    cached: Option<u8>,
    cached_charging: bool,
}

fn merge_cell(
    input: CellInput,
    slot: &mut Option<u8>,
    slot_charging: &mut bool,
    changed: &mut bool,
) -> (Option<u8>, bool, bool) {
    match input.live.filter(|&v| v <= 100) {
        Some(v) => {
            if *slot != Some(v) || *slot_charging != input.live_charging {
                *slot = Some(v);
                *slot_charging = input.live_charging;
                *changed = true;
            }
            (Some(v), true, input.live_charging)
        }
        None => (
            input.cached,
            false,
            input.cached.is_some() && input.cached_charging,
        ),
    }
}

/// Serialized per-device cached battery entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachedEarbudBattery {
    /// Cached left earbud percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<u8>,
    /// Cached right earbud percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub right: Option<u8>,
    /// Cached case percentage (`0..=100`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case: Option<u8>,
    /// Cached left charging flag.
    #[serde(default)]
    pub left_charging: bool,
    /// Cached right charging flag.
    #[serde(default)]
    pub right_charging: bool,
    /// Cached case charging flag.
    #[serde(default)]
    pub case_charging: bool,
}

impl CachedEarbudBattery {
    /// Return `true` when no battery cell percentage is cached.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.left.is_none() && self.right.is_none() && self.case.is_none()
    }
}

/// Atomic persistent last-known TWS battery store keyed by device instance ID.
#[derive(Debug, Clone, Default)]
pub struct TwsBatteryCache {
    path: Option<PathBuf>,
    entries: BTreeMap<String, CachedEarbudBattery>,
}

impl TwsBatteryCache {
    /// Resolve default `$XDG_STATE_HOME/open-audioctl/tws-battery.json` path.
    #[must_use]
    pub fn default_state_path() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
            && !xdg.trim().is_empty()
        {
            return Some(
                PathBuf::from(xdg)
                    .join("open-audioctl")
                    .join("tws-battery.json"),
            );
        }
        std::env::var("HOME")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .map(|h| PathBuf::from(h).join(".local/state/open-audioctl/tws-battery.json"))
    }

    /// Load the cache from the default XDG state location.
    #[must_use]
    pub fn load_default() -> Self {
        match Self::default_state_path() {
            Some(path) => Self::load_from(&path),
            None => Self::default(),
        }
    }

    /// Load the cache from an explicit file path (missing or malformed files start empty).
    #[must_use]
    pub fn load_from(path: &Path) -> Self {
        let mut cache = Self {
            path: Some(path.to_path_buf()),
            entries: BTreeMap::new(),
        };
        let Ok(raw) = std::fs::read_to_string(path) else {
            return cache;
        };
        let Ok(parsed) = serde_json::from_str::<BTreeMap<String, CachedEarbudBattery>>(&raw) else {
            return cache;
        };
        for (key, mut entry) in parsed {
            entry.left = entry.left.filter(|&v| v <= 100);
            entry.right = entry.right.filter(|&v| v <= 100);
            entry.case = entry.case.filter(|&v| v <= 100);
            if !entry.is_empty() {
                cache.entries.insert(key, entry);
            }
        }
        cache
    }

    /// Retrieve cached entry for `device_key`.
    #[must_use]
    pub fn get(&self, device_key: &str) -> CachedEarbudBattery {
        self.entries.get(device_key).copied().unwrap_or_default()
    }

    /// Return `true` when `device_key` or any of `fallbacks` already holds at least one cell.
    #[must_use]
    pub fn has_non_empty(&self, device_key: &str, fallbacks: &[&str]) -> bool {
        if self.entries.get(device_key).is_some_and(|e| !e.is_empty()) {
            return true;
        }
        self.find_fallback_entry(fallbacks)
            .is_some_and(|(_, entry)| !entry.is_empty())
    }

    /// Merge `live` readings with cache for `device_key` and atomically persist if updated.
    pub fn update(&mut self, device_key: &str, live: EarbudBattery) -> EarbudBattery {
        self.update_with_fallbacks(device_key, &[], live)
    }

    /// Merge `live` readings with cache for `device_key`, falling back to a migrated
    /// `legacy_address` key when `device_key` has no prior entry yet.
    pub fn update_with_fallback(
        &mut self,
        device_key: &str,
        legacy_address: Option<&str>,
        live: EarbudBattery,
    ) -> EarbudBattery {
        match legacy_address {
            Some(addr) => self.update_with_fallbacks(device_key, &[addr], live),
            None => self.update_with_fallbacks(device_key, &[], live),
        }
    }

    /// Merge `live` readings with cache for `device_key`, checking ordered `fallbacks`
    /// (e.g. device address or BT MAC) when `device_key` has no entry yet.
    pub fn update_with_fallbacks(
        &mut self,
        device_key: &str,
        fallbacks: &[&str],
        live: EarbudBattery,
    ) -> EarbudBattery {
        let (current, migrated_from) = if let Some(&entry) = self.entries.get(device_key) {
            (entry, None)
        } else if let Some((matched_key, entry)) = self.find_fallback_entry(fallbacks) {
            (entry, Some(matched_key))
        } else {
            (CachedEarbudBattery::default(), None)
        };

        let (merged, next_cache, changed) = live.merge_with_cached(current);
        if next_cache.is_empty() {
            return merged;
        }
        if changed || migrated_from.is_some() {
            self.entries.insert(device_key.to_owned(), next_cache);
            if let Some(old_key) = migrated_from
                && old_key != device_key
            {
                self.entries.remove(&old_key);
            }
            self.save();
        }
        merged
    }

    fn find_fallback_entry(&self, fallbacks: &[&str]) -> Option<(String, CachedEarbudBattery)> {
        for &raw in fallbacks {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(&entry) = self.entries.get(trimmed) {
                return Some((trimmed.to_owned(), entry));
            }
            if trimmed.bytes().any(|b| b.is_ascii_lowercase()) {
                let upper = trimmed.to_ascii_uppercase();
                if let Some(&entry) = self.entries.get(&upper) {
                    return Some((upper, entry));
                }
            }
        }
        None
    }

    fn save(&self) {
        let Some(path) = &self.path else {
            return;
        };
        if let Some(parent) = path.parent() {
            let existed = parent.exists();
            if let Err(err) = DirBuilder::new().recursive(true).mode(0o700).create(parent) {
                eprintln!("open-audioctld: failed creating battery cache dir: {err}");
                return;
            }
            if !existed
                && let Err(err) = std::fs::set_permissions(parent, Permissions::from_mode(0o700))
            {
                eprintln!("open-audioctld: failed setting battery cache dir permissions: {err}");
            }
        }
        let Ok(text) = serde_json::to_string_pretty(&self.entries) else {
            return;
        };
        let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
        let write_res = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .and_then(|mut file| {
                file.write_all(text.as_bytes())?;
                file.write_all(b"\n")
            });
        if let Err(err) = write_res {
            eprintln!("open-audioctld: failed writing battery cache temp file: {err}");
            if let Err(rm_err) = std::fs::remove_file(&tmp) {
                eprintln!("open-audioctld: failed removing temp battery cache file: {rm_err}");
            }
            return;
        }
        if let Err(err) = std::fs::set_permissions(&tmp, Permissions::from_mode(0o600)) {
            eprintln!("open-audioctld: failed setting battery cache temp permissions: {err}");
            if let Err(rm_err) = std::fs::remove_file(&tmp) {
                eprintln!("open-audioctld: failed removing temp battery cache file: {rm_err}");
            }
            return;
        }
        if let Err(err) = std::fs::rename(&tmp, path) {
            eprintln!("open-audioctld: failed committing battery cache file: {err}");
            if let Err(rm_err) = std::fs::remove_file(&tmp) {
                eprintln!("open-audioctld: failed removing temp battery cache file: {rm_err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use open_audioctl_contract::validate;

    #[test]
    fn merges_live_cached_zero_and_unavailable_distinctly() {
        let dir = std::env::temp_dir().join(format!(
            "open-audioctl-tws-cache-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("tws-battery.json");

        let mut cache = TwsBatteryCache::load_from(&file);
        let first = cache.update(
            "dev-1",
            EarbudBattery {
                left: Some(0),
                right: Some(85),
                case: Some(60),
                left_live: true,
                right_live: true,
                case_live: true,
                left_charging: false,
                right_charging: false,
                case_charging: true,
            },
        );
        assert_eq!(first.left, Some(0));
        assert!(first.left_live);
        assert_eq!(first.case, Some(60));
        assert!(first.case_charging);

        // Reload from disk and provide partial live update: left is now absent -> cached 0%,
        // right is live 80%, case is absent -> cached 60% with charging=true preserved.
        let mut reloaded = TwsBatteryCache::load_from(&file);
        let second = reloaded.update(
            "dev-1",
            EarbudBattery {
                left: None,
                right: Some(80),
                case: None,
                left_live: false,
                right_live: true,
                case_live: false,
                left_charging: false,
                right_charging: false,
                case_charging: false,
            },
        );
        assert_eq!(second.left, Some(0));
        assert!(!second.left_live);
        assert_eq!(second.right, Some(80));
        assert!(second.right_live);
        assert_eq!(second.case, Some(60));
        assert!(!second.case_live);
        assert!(second.case_charging);

        let metrics = second.to_metrics(&Locale::english());
        assert_eq!(metrics.len(), 3);
        assert_eq!(metrics[0].state, MetricState::Cached);
        assert_eq!(metrics[0].percent, Some(0));
        assert_eq!(metrics[1].state, MetricState::Normal);
        assert_eq!(metrics[1].percent, Some(80));
        assert_eq!(metrics[2].state, MetricState::Cached);
        assert_eq!(metrics[2].charging, Some(true));
        validate::validate_metrics(&metrics).expect("metrics satisfy contract");

        // Unavailable cell (never seen) stays Unavailable with None percent.
        let third = reloaded.update(
            "dev-2",
            EarbudBattery {
                left: Some(50),
                right: None,
                case: None,
                left_live: true,
                right_live: false,
                case_live: false,
                left_charging: false,
                right_charging: false,
                case_charging: false,
            },
        );
        let metrics2 = third.to_metrics(&Locale::parse("ru"));
        assert_eq!(metrics2.len(), 2);
        assert_eq!(metrics2[1].state, MetricState::Unavailable);
        assert_eq!(metrics2[1].percent, None);
        validate::validate_metrics(&metrics2).expect("metrics2 satisfy contract");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_private_permissions_skips_empty_entries_and_migrates_legacy_key() {
        let dir = std::env::temp_dir().join(format!(
            "open-audioctl-tws-cache-hardening-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("tws-battery.json");

        // Empty update with fallback must NOT create an empty `{}` entry or touch disk.
        let mut cache = TwsBatteryCache::load_from(&file);
        let empty = cache.update_with_fallback(
            "razer:usb:1532:0a61",
            Some("usb:1532:0a61"),
            EarbudBattery::empty(),
        );
        assert!(empty.is_empty());
        assert!(!file.exists(), "empty update must not create cache file");

        // Seed legacy address key, then migrate on vendor update.
        let seeded = cache.update(
            "usb:1532:0a61",
            EarbudBattery {
                left: Some(90),
                right: Some(82),
                case: Some(64),
                left_live: true,
                right_live: true,
                case_live: true,
                left_charging: false,
                right_charging: false,
                case_charging: true,
            },
        );
        assert_eq!(seeded.case, Some(64));

        // Verify strict 0o700 dir and 0o600 file permissions.
        let dir_mode = std::fs::metadata(&dir)
            .expect("stat dir")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&file)
            .expect("stat file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        let mut reloaded = TwsBatteryCache::load_from(&file);
        let merged = reloaded.update_with_fallback(
            "razer:usb:1532:0a61",
            Some("usb:1532:0a61"),
            EarbudBattery {
                left: Some(97),
                right: None,
                case: None,
                left_live: true,
                right_live: false,
                case_live: false,
                left_charging: false,
                right_charging: false,
                case_charging: false,
            },
        );
        assert_eq!(merged.left, Some(97));
        assert!(merged.left_live);
        assert_eq!(merged.right, Some(82));
        assert!(!merged.right_live);
        assert_eq!(merged.case, Some(64));
        assert!(!merged.case_live);
        assert!(merged.case_charging);

        // Legacy key was removed during migration, and new device_key is persisted.
        let disk_raw = std::fs::read_to_string(&file).expect("read migrated json");
        let parsed: BTreeMap<String, CachedEarbudBattery> =
            serde_json::from_str(&disk_raw).expect("parse migrated json");
        assert!(parsed.contains_key("razer:usb:1532:0a61"));
        assert!(!parsed.contains_key("usb:1532:0a61"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
