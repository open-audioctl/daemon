//! Localization catalog and `CodecMeta` formatting for the built-in `system.audio` provider.

use std::sync::LazyLock;

use open_audioctl_contract::{ConfirmPrompt, Locale, LocaleCatalog, ResolvedCatalog, Severity};

const LOCALES: [(&str, &str); 15] = [
    ("en", include_str!("../../i18n/en.json")),
    ("ru", include_str!("../../i18n/ru.json")),
    ("zh-CN", include_str!("../../i18n/zh-CN.json")),
    ("zh-TW", include_str!("../../i18n/zh-TW.json")),
    ("ja", include_str!("../../i18n/ja.json")),
    ("ko", include_str!("../../i18n/ko.json")),
    ("ar", include_str!("../../i18n/ar.json")),
    ("es", include_str!("../../i18n/es.json")),
    ("fr", include_str!("../../i18n/fr.json")),
    ("de", include_str!("../../i18n/de.json")),
    ("pt", include_str!("../../i18n/pt.json")),
    ("it", include_str!("../../i18n/it.json")),
    ("tr", include_str!("../../i18n/tr.json")),
    ("pl", include_str!("../../i18n/pl.json")),
    ("uk", include_str!("../../i18n/uk.json")),
];

static CATALOG: LazyLock<LocaleCatalog> = LazyLock::new(|| {
    let mut cat = LocaleCatalog::new();
    for (tag, json) in LOCALES {
        if let Err(err) = cat.insert_json(tag, json) {
            eprintln!("open-audioctld: invalid embedded {tag} catalog: {err}");
        }
    }
    cat
});

/// Access the embedded `system.audio` translation catalog.
#[must_use]
pub fn catalog() -> &'static LocaleCatalog {
    &CATALOG
}

/// Resolve translation catalog for `locale`.
#[must_use]
pub fn resolve(locale: &Locale) -> ResolvedCatalog<'static> {
    catalog().for_locale(locale)
}

/// Look up a required key from `cat`, returning `fallback` only if somehow absent.
#[must_use]
pub fn tr<'a>(cat: &'a ResolvedCatalog<'a>, key: &str) -> &'a str {
    cat.get(key).unwrap_or("")
}

/// Parsed `PipeWire` profile classification (`CodecMeta`).
#[expect(
    clippy::struct_excessive_bools,
    reason = "mutually-exclusive profile category flags extracted from PipeWire profile name/description"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileMeta {
    /// Original profile description.
    pub raw_label: String,
    /// Lowercased `PipeWire` profile name.
    pub lower_value: String,
    /// Whether this is an LE Audio BAP duplex (sink+source) profile.
    pub is_bap_duplex: bool,
    /// Whether this is an LE Audio BAP source-only profile.
    pub is_bap_source: bool,
    /// Whether this is a classic HFP/HSP headset profile.
    pub is_headset: bool,
    /// Whether this is a music playback (A2DP / BAP sink) profile.
    pub is_music: bool,
    /// Detected codec display name (e.g. `"LDAC"`, `"SBC-XQ"`, `"AAC"`).
    pub codec: String,
}

/// Extract structured codec and profile category metadata from a `PipeWire` profile entry.
#[must_use]
pub fn extract_profile_meta(value: &str, description: &str) -> ProfileMeta {
    let raw_label = if description.trim().is_empty() {
        value.to_owned()
    } else {
        description.to_owned()
    };
    let lower_label = raw_label.to_ascii_lowercase();
    let lower_value = value.to_ascii_lowercase();

    let is_bap_duplex = lower_value.contains("bap-duplex")
        || lower_label.contains("bap source/sink")
        || (lower_label.contains("duplex") && lower_label.contains("bap"));
    let is_bap_source = !is_bap_duplex
        && (lower_value.contains("bap-source")
            || (lower_label.contains("bap source") && !lower_label.contains("sink")));
    let is_headset = !is_bap_duplex
        && !is_bap_source
        && (lower_value.contains("headset")
            || lower_label.contains("headset")
            || lower_label.contains("hsp/hfp")
            || lower_label.contains("hfp")
            || lower_label.contains("hsp"));
    let is_music = !is_headset
        && !is_bap_duplex
        && !is_bap_source
        && (lower_value.contains("a2dp")
            || lower_value.contains("bap-sink")
            || lower_label.contains("a2dp")
            || lower_label.contains("bap sink")
            || lower_label.contains("high fidelity"));

    let mut codec = extract_codec_from_label(&raw_label).unwrap_or_default();
    if codec.is_empty() {
        detect_codec_from_value(&lower_value).clone_into(&mut codec);
    }

    ProfileMeta {
        raw_label,
        lower_value,
        is_bap_duplex,
        is_bap_source,
        is_headset,
        is_music,
        codec,
    }
}

fn extract_codec_from_label(label: &str) -> Option<String> {
    let lower = label.to_ascii_lowercase();
    if let Some(pos) = lower.find("codec ") {
        let rest = &label[pos + 6..];
        let end = rest.find([')', ',']).unwrap_or(rest.len());
        let candidate = rest[..end].trim();
        if !candidate.is_empty() {
            return Some(candidate.to_owned());
        }
    }
    if let Some(open) = label.find('(')
        && let Some(rel_close) = label[open + 1..].find(')')
    {
        let inner = label[open + 1..open + 1 + rel_close].trim();
        let inner_low = inner.to_ascii_lowercase();
        let generic = matches!(
            inner_low.as_str(),
            "a2dp" | "a2dp sink" | "hsp/hfp" | "hfp" | "hsp"
        );
        if !generic && !inner.is_empty() {
            return Some(inner.to_owned());
        }
    }
    None
}

fn detect_codec_from_value(lower_value: &str) -> &'static str {
    if lower_value.contains("sbc_xq") {
        "SBC-XQ"
    } else if lower_value.contains("ldac") {
        "LDAC"
    } else if lower_value.contains("lc3plus") {
        "LC3plus"
    } else if lower_value.contains("lc3") {
        "LC3"
    } else if lower_value.contains("aptx_hd") {
        "aptX HD"
    } else if lower_value.contains("aptx_ll") {
        "aptX LL"
    } else if lower_value.contains("aptx_adaptive") {
        "aptX Adaptive"
    } else if lower_value.contains("aptx") {
        "aptX"
    } else if lower_value.contains("aac") {
        "AAC"
    } else if lower_value.contains("msbc") {
        "mSBC"
    } else if lower_value.contains("cvsd") {
        "CVSD"
    } else if lower_value.contains("sbc") {
        "SBC"
    } else {
        ""
    }
}

/// Format a localized `PipeWire` profile option label (e.g. `"Music · LDAC"` / `"Музыка · LDAC"`).
#[must_use]
pub fn format_profile_label(cat: &ResolvedCatalog<'_>, meta: &ProfileMeta) -> String {
    if meta.is_bap_duplex {
        let p = tr(cat, "profile.prefix.duplex");
        return if meta.codec.is_empty() {
            format!("{p} · LE Audio")
        } else {
            format!("{p} · {}", meta.codec)
        };
    }
    if meta.is_bap_source {
        let p = tr(cat, "profile.prefix.mic");
        return if meta.codec.is_empty() {
            format!("{p} · LE Audio")
        } else {
            format!("{p} · {}", meta.codec)
        };
    }
    if meta.is_headset {
        let p = tr(cat, "profile.prefix.headset");
        return if meta.codec.is_empty() {
            format!("{p} · HFP")
        } else {
            format!("{p} · {}", meta.codec)
        };
    }
    if meta.is_music {
        let p = tr(cat, "profile.prefix.music");
        return if meta.codec.is_empty() {
            format!("{p} · A2DP")
        } else {
            format!("{p} · {}", meta.codec)
        };
    }
    meta.raw_label.clone()
}

/// Format a localized `PipeWire` profile hint matching legacy `CodecMeta.js`.
#[must_use]
pub fn format_profile_hint(cat: &ResolvedCatalog<'_>, meta: &ProfileMeta) -> Option<String> {
    let norm: String = meta
        .codec
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c == ' ' || c == '_' { '-' } else { c })
        .collect();
    let key = match norm.as_str() {
        "ldac" => Some("hint.codec.ldac"),
        "sbc-xq" => Some("hint.codec.sbc_xq"),
        "aac" => Some("hint.codec.aac"),
        "sbc" => Some("hint.codec.sbc"),
        "lc3" | "lc3plus" if meta.is_bap_duplex => Some("hint.codec.lc3_duplex"),
        "lc3" | "lc3plus" if meta.is_bap_source => Some("hint.codec.lc3_source"),
        "lc3" | "lc3plus" => Some("hint.codec.lc3"),
        "aptx-hd" => Some("hint.codec.aptx_hd"),
        "aptx-ll" => Some("hint.codec.aptx_ll"),
        "aptx-adaptive" => Some("hint.codec.aptx_adaptive"),
        "aptx" => Some("hint.codec.aptx"),
        "msbc" => Some("hint.codec.msbc"),
        "cvsd" => Some("hint.codec.cvsd"),
        "faststream" => Some("hint.codec.faststream"),
        other if other.contains("opus") => Some("hint.codec.opus"),
        _ if meta.lower_value == "off" => Some("hint.profile.off"),
        _ => None,
    };
    key.and_then(|k| cat.get(k)).map(str::to_owned)
}

/// Return an HFP confirmation prompt when switching to a headset profile.
#[must_use]
pub fn hfp_confirm_prompt(cat: &ResolvedCatalog<'_>) -> ConfirmPrompt {
    ConfirmPrompt {
        severity: Severity::Warning,
        text: tr(cat, "confirm.hfp.text").to_owned(),
        confirm_label: tr(cat, "confirm.hfp.ok").to_owned(),
        cancel_label: tr(cat, "confirm.hfp.cancel").to_owned(),
    }
}

/// Localize an LDAC quality label key (`"auto"`, `"hq"`, `"sq"`, `"mq"`).
#[must_use]
pub fn ldac_quality_label(cat: &ResolvedCatalog<'_>, raw_key: &str) -> String {
    match raw_key {
        "auto" => tr(cat, "ldac.auto").to_owned(),
        "hq" => tr(cat, "ldac.hq").to_owned(),
        "sq" => tr(cat, "ldac.sq").to_owned(),
        "mq" => tr(cat, "ldac.mq").to_owned(),
        other => other.to_owned(),
    }
}

/// Localize an LDAC quality hint by numeric quality value or raw key.
#[must_use]
pub fn ldac_quality_hint(cat: &ResolvedCatalog<'_>, raw_key: &str, value: i64) -> Option<String> {
    let key = match raw_key {
        "auto" => Some("ldac.hint.auto"),
        "hq" => Some("ldac.hint.hq"),
        "sq" => Some("ldac.hint.sq"),
        "mq" => Some("ldac.hint.mq"),
        _ => match value {
            0 => Some("ldac.hint.auto"),
            1 => Some("ldac.hint.hq"),
            2 => Some("ldac.hint.sq"),
            3 => Some("ldac.hint.mq"),
            _ => None,
        },
    };
    key.and_then(|k| cat.get(k)).map(str::to_owned)
}

/// Format sample rate cleanly (e.g. `"48 kHz"` / `"96 кГц"` / `"44.1 kHz"`).
#[must_use]
pub fn format_sample_rate(cat: &ResolvedCatalog<'_>, rate_hz: u64) -> String {
    if rate_hz >= 1000 {
        let khz_int = rate_hz / 1000;
        let rem = rate_hz % 1000;
        let unit = tr(cat, "unit.khz");
        if rem == 0 {
            format!("{khz_int} {unit}")
        } else {
            let tenths = rem / 100;
            format!("{khz_int}.{tenths} {unit}")
        }
    } else {
        format!("{rate_hz} {}", tr(cat, "unit.hz"))
    }
}

/// Format a codec slug (`"ldac"`, `"sbc_xq"`, `"aac"`) for display.
#[must_use]
pub fn format_codec_name(raw_codec: &str) -> String {
    match raw_codec.to_ascii_lowercase().as_str() {
        "ldac" => "LDAC".to_owned(),
        "sbc_xq" | "sbc-xq" => "SBC-XQ".to_owned(),
        "sbc" => "SBC".to_owned(),
        "aac" => "AAC".to_owned(),
        "lc3" => "LC3".to_owned(),
        "lc3plus" => "LC3plus".to_owned(),
        "aptx_hd" | "aptx-hd" => "aptX HD".to_owned(),
        "aptx_ll" | "aptx-ll" => "aptX LL".to_owned(),
        "aptx_adaptive" | "aptx-adaptive" => "aptX Adaptive".to_owned(),
        "aptx" => "aptX".to_owned(),
        "msbc" => "mSBC".to_owned(),
        "cvsd" => "CVSD".to_owned(),
        other => other.to_ascii_uppercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_audio_catalog_is_complete() {
        assert_eq!(catalog().locales().len(), 15);
        catalog()
            .validate_completeness()
            .expect("all catalogs match the English keys");
    }

    #[test]
    fn system_audio_resolves_linux_locale_names() {
        for (linux, expected) in [
            ("zh_CN.UTF-8", "zh-CN"),
            ("zh_TW.UTF-8", "zh-TW"),
            ("ja_JP.UTF-8", "ja"),
            ("ko_KR.UTF-8", "ko"),
            ("ar_SA.UTF-8", "ar"),
            ("ru_RU.UTF-8", "ru"),
        ] {
            assert_eq!(
                resolve(&Locale::parse(linux)).locale_tag(),
                expected,
                "{linux}"
            );
        }
    }

    #[test]
    fn codec_meta_formats_profiles_in_en_and_ru() {
        let meta = extract_profile_meta(
            "a2dp-sink",
            "High Fidelity Playback (A2DP Sink, codec LDAC)",
        );
        assert!(meta.is_music);
        assert_eq!(meta.codec, "LDAC");

        let en = resolve(&Locale::parse("en"));
        let ru = resolve(&Locale::parse("ru_RU.UTF-8"));
        assert_eq!(format_profile_label(&en, &meta), "Music · LDAC");
        assert_eq!(format_profile_label(&ru, &meta), "Музыка · LDAC");
        assert!(
            format_profile_hint(&en, &meta)
                .expect("en hint")
                .contains("990 kbps")
        );
        assert!(
            format_profile_hint(&ru, &meta)
                .expect("ru hint")
                .contains("990 кбит/с")
        );
    }
}
