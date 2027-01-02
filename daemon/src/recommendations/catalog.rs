//! Match discovered hardware against the generated recommendation catalog.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::LazyLock;

use open_audioctl_contract::{DiscoveredDevice, DiscoveredTransport};
use serde::Deserialize;

static CATALOG: LazyLock<Option<Catalog<'static>>> = LazyLock::new(|| {
    match serde_json::from_str::<Catalog<'static>>(include_str!("catalog.json")) {
        Ok(catalog) if catalog.schema_version == 1 => Some(catalog),
        Ok(catalog) => {
            eprintln!(
                "open-audioctld: unsupported recommendation catalog version {}",
                catalog.schema_version
            );
            None
        }
        Err(error) => {
            eprintln!("open-audioctld: invalid embedded recommendation catalog: {error}");
            None
        }
    }
});

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Catalog<'a> {
    schema_version: u32,
    #[serde(borrow)]
    models: Vec<CatalogEntry<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogEntry<'a> {
    model_id: &'a str,
    driver_id: &'a str,
    #[serde(borrow)]
    rules: Vec<Rule<'a>>,
}

#[derive(Deserialize)]
#[serde(
    tag = "transport",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Rule<'a> {
    Bluetooth {
        role: &'a str,
        names: Vec<String>,
        uuids: Option<Vec<String>>,
        modalias_prefixes: Option<Vec<String>>,
        #[serde(default)]
        require_audio: bool,
        #[serde(default)]
        allow_unnamed: bool,
    },
    UsbHid {
        role: &'a str,
        vid: u16,
        pid: u16,
        interface_number: Option<u8>,
        usage_page: Option<u16>,
    },
    UsbControl {
        role: &'a str,
        vid: u16,
        pid: u16,
        interface_number: Option<u8>,
    },
}

/// The catalog entry and rule selected for an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Deserialize), serde(rename_all = "camelCase"))]
pub(crate) struct Match {
    pub model_id: &'static str,
    pub driver_id: &'static str,
    pub role: &'static str,
    pub transport: &'static str,
}

// Keep conflicts distinct from absent evidence so they also suppress sibling endpoints.
fn evidence(candidate: &DiscoveredDevice) -> Result<Option<Match>, ()> {
    let Some(catalog) = CATALOG.as_ref() else {
        return Ok(None);
    };
    let mut matched = None;
    for model in &catalog.models {
        if let Some((transport, role)) = model.rules.iter().find_map(|rule| rule.matches(candidate))
        {
            if matched.is_some() {
                return Err(());
            }
            matched = Some(Match {
                model_id: model.model_id,
                driver_id: model.driver_id,
                role,
                transport,
            });
        }
    }
    Ok(matched)
}

impl Rule<'static> {
    fn matches(&self, candidate: &DiscoveredDevice) -> Option<(&'static str, &'static str)> {
        match (self, &candidate.transport) {
            (
                Self::Bluetooth {
                    role,
                    names,
                    uuids,
                    modalias_prefixes,
                    require_audio,
                    allow_unnamed,
                },
                DiscoveredTransport::Bluetooth {
                    name,
                    uuids: advertised,
                    modalias,
                    connected: true,
                    blocked: false,
                    ..
                },
            ) => {
                let name = name.trim();
                let name_matches = if name.is_empty() {
                    *allow_unnamed && uuids.is_some()
                } else {
                    names
                        .iter()
                        .any(|allowed| name.eq_ignore_ascii_case(allowed.trim()))
                };
                if name_matches
                    && uuids.as_ref().is_none_or(|required| {
                        required.iter().any(|expected| {
                            advertised
                                .iter()
                                .any(|uuid| uuid.eq_ignore_ascii_case(expected))
                        })
                    })
                    && modalias_prefixes.as_ref().is_none_or(|prefixes| {
                        modalias.as_deref().is_some_and(|alias| {
                            valid_modalias(alias)
                                && prefixes.iter().any(|prefix| {
                                    alias
                                        .get(..prefix.len())
                                        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
                                })
                        })
                    })
                    && (!*require_audio || advertised.iter().any(|uuid| is_audio_uuid(uuid)))
                {
                    Some(("bluetooth", role))
                } else {
                    None
                }
            }
            (
                Self::UsbHid {
                    role,
                    vid,
                    pid,
                    interface_number,
                    usage_page,
                },
                DiscoveredTransport::UsbHid {
                    vid: vendor,
                    pid: product,
                    interface_number: actual_interface,
                    sysfs_port,
                    usage_pages,
                    ..
                },
            ) if vid == vendor
                && pid == product
                && (interface_number.is_none() || interface_number == actual_interface)
                && usage_page
                    .is_none_or(|page| usage_pages.is_empty() || usage_pages.contains(&page))
                && nonempty(sysfs_port.as_deref()).is_some() =>
            {
                Some(("usb_hid", role))
            }
            (
                Self::UsbControl {
                    role,
                    vid,
                    pid,
                    interface_number,
                },
                DiscoveredTransport::UsbControl {
                    vid: vendor,
                    pid: product,
                    interface_number: actual_interface,
                    sysfs_port,
                    ..
                },
            ) if vid == vendor
                && pid == product
                && (interface_number.is_none() || interface_number == actual_interface)
                && nonempty(sysfs_port.as_deref()).is_some() =>
            {
                Some(("usb_control", role))
            }
            _ => None,
        }
    }
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn valid_modalias(alias: &str) -> bool {
    let Some((bus, ids)) = alias.split_once(':') else {
        return false;
    };
    let ids = ids.as_bytes();
    (bus.eq_ignore_ascii_case("usb") || bus.eq_ignore_ascii_case("bluetooth"))
        && ids.len() == 15
        && ids[0].eq_ignore_ascii_case(&b'v')
        && ids[5].eq_ignore_ascii_case(&b'p')
        && ids[10].eq_ignore_ascii_case(&b'd')
        && ids[1..5]
            .iter()
            .chain(&ids[6..10])
            .chain(&ids[11..15])
            .all(u8::is_ascii_hexdigit)
}

fn is_audio_uuid(uuid: &str) -> bool {
    [
        "0000110b-0000-1000-8000-00805f9b34fb",
        "0000111e-0000-1000-8000-00805f9b34fb",
        "00001108-0000-1000-8000-00805f9b34fb",
    ]
    .iter()
    .any(|audio| uuid.eq_ignore_ascii_case(audio))
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum PhysicalEndpoint<'a> {
    UsbPort(&'a str),
    BluetoothAddress(Cow<'a, str>),
    EndpointId(&'a str),
}

fn physical_endpoint(candidate: &DiscoveredDevice) -> PhysicalEndpoint<'_> {
    match &candidate.transport {
        DiscoveredTransport::UsbHid { sysfs_port, .. }
        | DiscoveredTransport::UsbControl { sysfs_port, .. } => nonempty(sysfs_port.as_deref())
            .map_or(
                PhysicalEndpoint::EndpointId(&candidate.endpoint_id),
                PhysicalEndpoint::UsbPort,
            ),
        DiscoveredTransport::Bluetooth { address, .. } if !address.trim().is_empty() => {
            let address = address.trim();
            let address = if address.bytes().any(|byte| byte.is_ascii_lowercase()) {
                Cow::Owned(address.to_ascii_uppercase())
            } else {
                Cow::Borrowed(address)
            };
            PhysicalEndpoint::BluetoothAddress(address)
        }
        _ => PhysicalEndpoint::EndpointId(&candidate.endpoint_id),
    }
}

fn preference(candidate: &DiscoveredDevice, matched: Match) -> (bool, &'static str, &str) {
    (
        matched.role != "dongle" && matched.role != "accessory",
        matched.model_id,
        &candidate.endpoint_id,
    )
}

/// Select one endpoint per driver after discarding ambiguous physical devices.
/// Results are sorted by model ID, with a dongle or accessory preferred for the same driver.
pub(crate) fn recommend(candidates: &[DiscoveredDevice]) -> Vec<(&DiscoveredDevice, Match)> {
    let mut physical: BTreeMap<_, Option<(&DiscoveredDevice, Match)>> = BTreeMap::new();
    for candidate in candidates {
        let incoming = match evidence(candidate) {
            Ok(None) => continue,
            Ok(Some(matched)) => Some((candidate, matched)),
            Err(()) => None,
        };
        physical
            .entry(physical_endpoint(candidate))
            .and_modify(|previous| {
                *previous = match (*previous, incoming) {
                    (Some((first, a)), Some((second, b))) if a.model_id == b.model_id => {
                        if preference(second, b) < preference(first, a) {
                            incoming
                        } else {
                            *previous
                        }
                    }
                    _ => None,
                };
            })
            .or_insert(incoming);
    }

    let mut drivers: BTreeMap<_, (&DiscoveredDevice, Match)> = BTreeMap::new();
    for (candidate, matched) in physical.into_values().flatten() {
        drivers
            .entry(matched.driver_id)
            .and_modify(|(first, selected)| {
                if preference(candidate, matched) < preference(first, *selected) {
                    (*first, *selected) = (candidate, matched);
                }
            })
            .or_insert((candidate, matched));
    }
    let mut recommendations: Vec<_> = drivers.into_values().collect();
    recommendations.sort_unstable_by_key(|(_, matched)| matched.model_id);
    recommendations
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Vector {
        id: String,
        candidates: Vec<DiscoveredDevice>,
        #[serde(bound(deserialize = "Match: Deserialize<'de>"))]
        expected: Vec<Match>,
    }

    #[test]
    fn shared_recommendation_vectors() {
        assert!(CATALOG.is_some(), "generated catalog cannot be loaded");
        let vectors: Vec<Vector> =
            serde_json::from_str(include_str!("../../../tests/fixtures/recommendations.json"))
                .expect("generated recommendation vectors must be valid");
        for vector in vectors {
            let actual: Vec<_> = recommend(&vector.candidates)
                .into_iter()
                .map(|(_, matched)| matched)
                .collect();
            assert_eq!(actual, vector.expected, "{}", vector.id);
        }
    }
}
