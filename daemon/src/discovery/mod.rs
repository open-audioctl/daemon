//! Hardware discovery for Bluetooth (`BlueZ` D-Bus), USB (`hidraw` / sysfs), and fixture dirs.

mod usb;

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt;
use open_audioctl_contract::{DiscoveredDevice, DiscoveredTransport};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::time::sleep;
use zbus::MatchRule;
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as ZValue};

use crate::tws_cache::EarbudBattery;

pub use usb::{
    HidReport, HidReportKind, discover_usb_live, extract_usage_pages, format_usb_endpoint_id,
    parse_hid_reports, spawn_udev_watcher,
};

/// Multi-cell battery readings exposed via `BlueZ` `org.bluez.Battery1` sub-objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BluezTwsBattery {
    /// Left earbud charge percentage (`0..=100`).
    #[serde(default)]
    pub left: Option<u8>,
    /// Right earbud charge percentage (`0..=100`).
    #[serde(default)]
    pub right: Option<u8>,
    /// Case charge percentage (`0..=100`).
    #[serde(default)]
    pub case: Option<u8>,
    /// Whether left earbud is charging.
    #[serde(default)]
    pub left_charging: bool,
    /// Whether right earbud is charging.
    #[serde(default)]
    pub right_charging: bool,
    /// Whether charging case is charging.
    #[serde(default)]
    pub case_charging: bool,
}

impl BluezTwsBattery {
    /// Return `true` when all cells are absent.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.left.is_none() && self.right.is_none() && self.case.is_none()
    }

    /// Convert to live [`EarbudBattery`] readings.
    #[must_use]
    pub const fn into_earbud_battery(self) -> EarbudBattery {
        EarbudBattery {
            left: self.left,
            right: self.right,
            case: self.case,
            left_live: self.left.is_some(),
            right_live: self.right.is_some(),
            case_live: self.case.is_some(),
            left_charging: self.left_charging,
            right_charging: self.right_charging,
            case_charging: self.case_charging,
        }
    }
}

/// Complete discovery result from one scan cycle.
#[derive(Debug, Clone, Default)]
pub struct DiscoverySnapshot {
    /// Discovered Bluetooth and USB endpoints.
    pub candidates: Vec<DiscoveredDevice>,
    /// Multi-cell `BlueZ` Fast Pair battery readings keyed by uppercase Bluetooth MAC.
    pub tws_batteries: HashMap<String, BluezTwsBattery>,
}

/// Events emitted by background system watchers (`BlueZ`, logind resume, udev hotplug).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiscoveryEvent {
    /// Bluetooth or USB hardware topology changed; rescan endpoints.
    HardwareChanged,
    /// Host resumed from suspend (`PrepareForSleep(false)`); rescan endpoints and audio.
    SystemResumed,
}

/// Discovery source mode.
#[derive(Debug, Clone)]
pub enum DiscoveryMode {
    /// Live Linux `BlueZ` + sysfs/hidraw discovery.
    Live,
    /// Isolated fixture directory (`DIR/candidates.json` + optional `DIR/tws-batteries.json`).
    FixtureDir(PathBuf),
}

/// Run one discovery pass according to `mode`.
pub async fn scan_discovery(mode: &DiscoveryMode) -> DiscoverySnapshot {
    match mode {
        DiscoveryMode::FixtureDir(dir) => discover_from_fixture_dir(dir),
        DiscoveryMode::Live => {
            let mut snap = discover_bluez_live().await;
            let usb_devs = tokio::task::spawn_blocking(discover_usb_live)
                .await
                .unwrap_or_default();
            snap.candidates.extend(usb_devs);
            snap.candidates
                .sort_by(|a, b| a.endpoint_id.cmp(&b.endpoint_id));
            snap
        }
    }
}

/// Load discovery candidates from an isolated fixture directory without touching host hardware.
#[must_use]
pub fn discover_from_fixture_dir(dir: &Path) -> DiscoverySnapshot {
    let candidates = fs::read_to_string(dir.join("candidates.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<Vec<DiscoveredDevice>>(&raw).ok())
        .unwrap_or_default();

    let tws_batteries = fs::read_to_string(dir.join("tws-batteries.json"))
        .ok()
        .and_then(|raw| serde_json::from_str::<HashMap<String, BluezTwsBattery>>(&raw).ok())
        .map_or_default(|map| {
            map.into_iter()
                .map(|(k, v)| (k.to_ascii_uppercase(), v))
                .collect()
        });

    DiscoverySnapshot {
        candidates,
        tws_batteries,
    }
}

type ManagedObjects = HashMap<OwnedObjectPath, HashMap<String, HashMap<String, OwnedValue>>>;

/// Extract multi-cell `org.bluez.Battery1` TWS readings from a `BlueZ` `GetManagedObjects` map.
#[must_use]
pub fn extract_tws_batteries(objects: &ManagedObjects) -> HashMap<String, BluezTwsBattery> {
    let mut map: HashMap<String, BluezTwsBattery> = HashMap::new();
    for (path, ifaces) in objects {
        let Some(props) = ifaces.get("org.bluez.Battery1") else {
            continue;
        };
        let path_str = path.as_str();
        let ident = props
            .get("Identifier")
            .and_then(|v| <&str>::try_from(v).ok())
            .or_else(|| {
                if path_str.ends_with("/battery_left") {
                    Some("left")
                } else if path_str.ends_with("/battery_right") {
                    Some("right")
                } else if path_str.ends_with("/battery_case") {
                    Some("case")
                } else {
                    None
                }
            });
        let Some(ident) = ident else {
            continue;
        };
        let Some(mac) = parse_mac_from_bluez_path(path_str) else {
            continue;
        };
        let percent = props
            .get("Percentage")
            .and_then(|v| u8::try_from(v).ok())
            .filter(|&p| p <= 100);
        let charging = props
            .get("Charging")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let entry = map.entry(mac).or_default();
        match ident {
            "left" => {
                entry.left = percent;
                entry.left_charging = charging;
            }
            "right" => {
                entry.right = percent;
                entry.right_charging = charging;
            }
            "case" => {
                entry.case = percent;
                entry.case_charging = charging;
            }
            _ => {}
        }
    }
    map
}

fn parse_mac_from_bluez_path(path: &str) -> Option<String> {
    let idx = path.find("/dev_")?;
    let rest = &path[idx + 5..];
    let mac_part = rest.split('/').next()?;
    let mac = mac_part.replace('_', ":");
    (mac.len() == 17).then(|| mac.to_ascii_uppercase())
}

/// Extract Bluetooth candidates and TWS batteries from a `BlueZ` `GetManagedObjects` snapshot.
#[must_use]
pub fn parse_bluez_managed_objects(objects: &ManagedObjects) -> DiscoverySnapshot {
    let tws_batteries = extract_tws_batteries(objects);
    let mut candidates = Vec::new();

    for ifaces in objects.values() {
        let Some(dev) = ifaces.get("org.bluez.Device1") else {
            continue;
        };
        let Some(address) = dev
            .get("Address")
            .and_then(|v| <&str>::try_from(v).ok())
            .filter(|s| !s.trim().is_empty())
        else {
            continue;
        };
        let mac = address.to_ascii_uppercase();
        let connected = dev
            .get("Connected")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let paired = dev
            .get("Paired")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        let blocked = dev
            .get("Blocked")
            .and_then(|v| bool::try_from(v).ok())
            .unwrap_or(false);
        if !connected && !paired {
            continue;
        }
        let alias = dev
            .get("Alias")
            .and_then(|v| <&str>::try_from(v).ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        // Only Name originates from the remote device. Alias can be set by the user.
        let name = dev
            .get("Name")
            .and_then(|v| <&str>::try_from(v).ok())
            .unwrap_or_default()
            .trim()
            .to_owned();
        let modalias = dev
            .get("Modalias")
            .and_then(|v| <&str>::try_from(v).ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let uuids = dev
            .get("UUIDs")
            .and_then(|v| Vec::<String>::try_from(v.clone()).ok())
            .unwrap_or_default();
        let company_ids = dev
            .get("ManufacturerData")
            .map_or_default(extract_manufacturer_company_ids);
        let battery_percent = ifaces
            .get("org.bluez.Battery1")
            .and_then(|b| b.get("Percentage"))
            .and_then(|v| u8::try_from(v).ok())
            .filter(|&p| p <= 100);

        candidates.push(DiscoveredDevice {
            endpoint_id: format!("bt:{mac}"),
            transport: DiscoveredTransport::Bluetooth {
                address: mac,
                name,
                alias,
                modalias,
                uuids,
                company_ids,
                connected,
                paired,
                blocked,
                battery_percent,
            },
        });
    }

    DiscoverySnapshot {
        candidates,
        tws_batteries,
    }
}

fn extract_manufacturer_company_ids(value: &OwnedValue) -> Vec<u16> {
    let mut cur: &ZValue<'_> = value;
    while let ZValue::Value(inner) = cur {
        cur = inner;
    }
    let ZValue::Dict(dict) = cur else {
        return Vec::new();
    };
    let mut ids = BTreeSet::new();
    for (k, _) in dict.iter() {
        let mut kc = k;
        while let ZValue::Value(inner) = kc {
            kc = inner;
        }
        if let ZValue::U16(cid) = kc {
            ids.insert(*cid);
        }
    }
    ids.into_iter().collect()
}

async fn discover_bluez_live() -> DiscoverySnapshot {
    // BlueZ is optional. Calling the well-known name can wait for the full
    // activation timeout when the host has no Bluetooth adapter.
    let Ok(Ok(objects)) = tokio::time::timeout(Duration::from_secs(1), bluez_objects()).await
    else {
        return DiscoverySnapshot::default();
    };
    parse_bluez_managed_objects(&objects)
}

async fn bluez_objects() -> zbus::Result<ManagedObjects> {
    let conn = zbus::Connection::system().await?;
    let bus = zbus::fdo::DBusProxy::new(&conn).await?;
    let owner = bus.get_name_owner("org.bluez".try_into()?).await?;
    let proxy = zbus::Proxy::new(&conn, owner, "/", "org.freedesktop.DBus.ObjectManager").await?;
    proxy.call("GetManagedObjects", &()).await
}

/// Spawn a background system-bus watcher listening for `BlueZ` signals (debounced 180 ms)
/// and `systemd-logind` `PrepareForSleep(false)` resume events.
#[must_use]
pub fn spawn_system_bus_watcher(tx: mpsc::Sender<DiscoveryEvent>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(conn) = zbus::Connection::system().await else {
            return;
        };
        let Ok(dbus_proxy) = zbus::fdo::DBusProxy::new(&conn).await else {
            return;
        };

        let rules = [
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.freedesktop.DBus")
                .and_then(|b| b.interface("org.freedesktop.DBus"))
                .and_then(|b| b.member("NameOwnerChanged"))
                .and_then(|b| b.arg(0, "org.bluez"))
                .map(zbus::match_rule::Builder::build),
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.bluez")
                .and_then(|b| b.interface("org.freedesktop.DBus.Properties"))
                .and_then(|b| b.member("PropertiesChanged"))
                .map(zbus::match_rule::Builder::build),
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.bluez")
                .and_then(|b| b.interface("org.freedesktop.DBus.ObjectManager"))
                .and_then(|b| b.member("InterfacesAdded"))
                .map(zbus::match_rule::Builder::build),
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.bluez")
                .and_then(|b| b.interface("org.freedesktop.DBus.ObjectManager"))
                .and_then(|b| b.member("InterfacesRemoved"))
                .map(zbus::match_rule::Builder::build),
            MatchRule::builder()
                .msg_type(zbus::message::Type::Signal)
                .sender("org.freedesktop.login1")
                .and_then(|b| b.interface("org.freedesktop.login1.Manager"))
                .and_then(|b| b.member("PrepareForSleep"))
                .map(zbus::match_rule::Builder::build),
        ];
        for rule in rules.into_iter().flatten() {
            if let Err(err) = dbus_proxy.add_match_rule(rule).await {
                eprintln!("open-audioctld: failed adding system bus match rule: {err}");
            }
        }

        let mut stream = zbus::MessageStream::from(&conn);
        let mut pending_hw = false;
        loop {
            if pending_hw {
                tokio::select! {
                    () = sleep(Duration::from_millis(180)) => {
                        pending_hw = false;
                        if tx.send(DiscoveryEvent::HardwareChanged).await.is_err() {
                            break;
                        }
                    }
                    maybe_msg = stream.next() => {
                        let Some(msg_res) = maybe_msg else { break };
                        if let Ok(msg) = msg_res && is_system_resume_signal(&msg) {
                            pending_hw = false;
                            if tx.send(DiscoveryEvent::SystemResumed).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            } else {
                let Some(msg_res) = stream.next().await else {
                    break;
                };
                let Ok(msg) = msg_res else {
                    continue;
                };
                if is_system_resume_signal(&msg) {
                    if tx.send(DiscoveryEvent::SystemResumed).await.is_err() {
                        break;
                    }
                } else if is_bluez_topology_signal(&msg) {
                    pending_hw = true;
                }
            }
        }
    })
}

fn is_system_resume_signal(msg: &zbus::Message) -> bool {
    let hdr = msg.header();
    let is_prepare = hdr
        .interface()
        .is_some_and(|i| i == "org.freedesktop.login1.Manager")
        && hdr.member().is_some_and(|m| m == "PrepareForSleep");
    if !is_prepare {
        return false;
    }
    matches!(msg.body().deserialize::<bool>(), Ok(false))
}

fn is_bluez_topology_signal(msg: &zbus::Message) -> bool {
    let hdr = msg.header();
    let iface = hdr.interface().map(zbus::names::InterfaceName::as_str);
    let member = hdr.member().map(zbus::names::MemberName::as_str);
    if iface == Some("org.freedesktop.DBus") && member == Some("NameOwnerChanged") {
        return msg
            .body()
            .deserialize::<(&str, &str, &str)>()
            .is_ok_and(|(name, _, _)| name == "org.bluez");
    }
    if matches!(
        (iface, member),
        (
            Some("org.freedesktop.DBus.ObjectManager"),
            Some("InterfacesAdded" | "InterfacesRemoved")
        )
    ) {
        return true;
    }
    if !matches!(
        (iface, member),
        (
            Some("org.freedesktop.DBus.Properties"),
            Some("PropertiesChanged")
        )
    ) {
        return false;
    }
    let Ok((changed_iface, changed, invalidated)) =
        msg.body()
            .deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>()
    else {
        return false;
    };
    matches!(
        changed_iface.as_str(),
        "org.bluez.Device1" | "org.bluez.Battery1"
    ) && changed.keys().chain(&invalidated).any(|key| {
        matches!(
            key.as_str(),
            "Connected"
                | "Blocked"
                | "Paired"
                | "ServicesResolved"
                | "Name"
                | "Alias"
                | "UUIDs"
                | "Modalias"
                | "Percentage"
                | "Charging"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bluez_alias_cannot_supply_a_missing_hardware_name() {
        let properties = HashMap::from([
            (
                "Address".into(),
                OwnedValue::from(zbus::zvariant::Str::from("10:20:30:40:50:60")),
            ),
            (
                "Alias".into(),
                OwnedValue::from(zbus::zvariant::Str::from("Renamed headset")),
            ),
            ("Connected".into(), OwnedValue::from(true)),
        ]);
        let objects = HashMap::from([(
            OwnedObjectPath::try_from("/org/bluez/hci0/dev_10_20_30_40_50_60").expect("path"),
            HashMap::from([("org.bluez.Device1".into(), properties)]),
        )]);
        let snapshot = parse_bluez_managed_objects(&objects);
        let DiscoveredTransport::Bluetooth { name, alias, .. } = &snapshot.candidates[0].transport
        else {
            panic!("expected a Bluetooth candidate");
        };
        assert_eq!(alias.as_deref(), Some("Renamed headset"));
        assert_eq!(name, "");
    }

    #[test]
    fn parses_bluez_objects_and_tws_batteries() {
        let mut objects: ManagedObjects = HashMap::new();
        let mut dev_props: HashMap<String, OwnedValue> = HashMap::new();
        dev_props.insert(
            "Address".into(),
            OwnedValue::from(zbus::zvariant::Str::from("aa:bb:cc:dd:ee:ff")),
        );
        dev_props.insert(
            "Name".into(),
            OwnedValue::from(zbus::zvariant::Str::from("Test Buds")),
        );
        dev_props.insert("Connected".into(), OwnedValue::from(true));
        dev_props.insert("Paired".into(), OwnedValue::from(true));
        dev_props.insert(
            "Modalias".into(),
            OwnedValue::from(zbus::zvariant::Str::from("bluetooth:v054Cp0E00d0100")),
        );
        let mut dev_ifaces = HashMap::new();
        dev_ifaces.insert("org.bluez.Device1".into(), dev_props);
        objects.insert(
            OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF").expect("path"),
            dev_ifaces,
        );

        let mut left_props: HashMap<String, OwnedValue> = HashMap::new();
        left_props.insert("Percentage".into(), OwnedValue::from(88_u8));
        left_props.insert("Charging".into(), OwnedValue::from(false));
        let mut left_ifaces = HashMap::new();
        left_ifaces.insert("org.bluez.Battery1".into(), left_props);
        objects.insert(
            OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/battery_left")
                .expect("path"),
            left_ifaces,
        );

        let mut case_props: HashMap<String, OwnedValue> = HashMap::new();
        case_props.insert("Percentage".into(), OwnedValue::from(64_u8));
        case_props.insert("Charging".into(), OwnedValue::from(true));
        let mut case_ifaces = HashMap::new();
        case_ifaces.insert("org.bluez.Battery1".into(), case_props);
        objects.insert(
            OwnedObjectPath::try_from("/org/bluez/hci0/dev_AA_BB_CC_DD_EE_FF/battery_case")
                .expect("path"),
            case_ifaces,
        );

        let snap = parse_bluez_managed_objects(&objects);
        assert_eq!(snap.candidates.len(), 1);
        assert_eq!(snap.candidates[0].endpoint_id, "bt:AA:BB:CC:DD:EE:FF");
        let tws = snap
            .tws_batteries
            .get("AA:BB:CC:DD:EE:FF")
            .expect("tws entry");
        assert_eq!(tws.left, Some(88));
        assert_eq!(tws.right, None);
        assert_eq!(tws.case, Some(64));
        assert!(tws.case_charging);
    }
}
