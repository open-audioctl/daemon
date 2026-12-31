//! USB `hidraw` / sysfs discovery, HID report descriptor parser, and `udevadm` hotplug watcher.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::time::Duration;

use open_audioctl_contract::{DiscoveredDevice, DiscoveredTransport};
pub use open_audioctl_transport::hid::{HidReport, HidReportKind, parse_hid_reports};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc;
use tokio::time::sleep;

use super::DiscoveryEvent;

/// Construct a deterministic USB endpoint identifier incorporating VID, PID, serial or sysfs port,
/// and USB interface number.
#[must_use]
pub fn format_usb_endpoint_id(
    prefix: &str,
    vid: u16,
    pid: u16,
    serial: Option<&str>,
    sysfs_port: Option<&str>,
    interface_number: Option<u8>,
    fallback_node: &str,
) -> String {
    let ident = serial
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_placeholder_serial(s))
        .or_else(|| sysfs_port.map(str::trim).filter(|s| !s.is_empty()))
        .unwrap_or(fallback_node);
    let iface = interface_number.map_or_else(|| "if?".to_owned(), |n| format!("if{n}"));
    format!("{prefix}:{vid:04x}:{pid:04x}:{ident}:{iface}")
}

fn is_placeholder_serial(serial: &str) -> bool {
    serial.chars().all(|c| c == '0' || c == 'f' || c == 'F')
}

/// Discover connected USB HID (`/sys/class/hidraw`) and USB audio/vendor control endpoints.
#[must_use]
pub fn discover_usb_live() -> Vec<DiscoveredDevice> {
    let mut out = discover_hidraw_under(Path::new("/sys/class/hidraw"));
    let covered_usb_ifaces: BTreeSet<(u16, u16, Option<String>, Option<u8>)> = out
        .iter()
        .filter_map(|d| match &d.transport {
            DiscoveredTransport::UsbHid {
                vid,
                pid,
                sysfs_port,
                interface_number,
                ..
            } => Some((*vid, *pid, sysfs_port.clone(), *interface_number)),
            _ => None,
        })
        .collect();
    out.extend(discover_usb_control_under(
        Path::new("/sys/bus/usb/devices"),
        &covered_usb_ifaces,
    ));
    out
}

fn discover_hidraw_under(root: &Path) -> Vec<DiscoveredDevice> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let hidraw_name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path();
        let device_dir = entry_path.join("device");
        let uevent = fs::read_to_string(device_dir.join("uevent")).unwrap_or_default();
        let hid_id = uevent_value(&uevent, "HID_ID").unwrap_or_default();
        let Some((bus_type, vid, pid)) = parse_hid_id(&hid_id) else {
            continue;
        };
        // Only USB HID (bus type 0x0003).
        if bus_type != 0x0003 {
            continue;
        }
        let product = uevent_value(&uevent, "HID_NAME");
        let descriptor = fs::read(device_dir.join("report_descriptor")).unwrap_or_default();
        let usage_pages = extract_usage_pages(&descriptor);

        let usb_meta = resolve_usb_sysfs_ancestors(&device_dir);
        let interface_number = usb_meta.interface_number;
        let serial = usb_meta.serial;
        let sysfs_port = usb_meta.sysfs_port;
        let product_name = usb_meta.product.or(product);

        let endpoint_id = format_usb_endpoint_id(
            "usb_hid",
            vid,
            pid,
            serial.as_deref(),
            sysfs_port.as_deref(),
            interface_number,
            &hidraw_name,
        );
        devices.push(DiscoveredDevice {
            endpoint_id,
            transport: DiscoveredTransport::UsbHid {
                address: format!("usb:{vid:04x}:{pid:04x}"),
                vid,
                pid,
                serial,
                sysfs_port,
                interface_number,
                usage_pages,
                product: product_name,
                path: Some(format!("/dev/{hidraw_name}")),
            },
        });
    }
    devices
}

fn discover_usb_control_under(
    root: &Path,
    covered_hid: &BTreeSet<(u16, u16, Option<String>, Option<u8>)>,
) -> Vec<DiscoveredDevice> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut devices = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.contains(':') {
            continue;
        }
        let iface_path = entry.path();
        let iface_class = read_trimmed(&iface_path.join("bInterfaceClass"));
        if !matches!(iface_class.as_deref(), Some("01" | "ff" | "FF")) {
            continue;
        }
        let interface_number = read_trimmed(&iface_path.join("bInterfaceNumber"))
            .and_then(|s| u8::from_str_radix(&s, 16).ok());
        let Ok(canon_iface) = fs::canonicalize(&iface_path) else {
            continue;
        };
        let Some(usb_dev_dir) = canon_iface.parent() else {
            continue;
        };
        let Some(vid) = read_trimmed(&usb_dev_dir.join("idVendor"))
            .and_then(|s| u16::from_str_radix(&s, 16).ok())
        else {
            continue;
        };
        let Some(pid) = read_trimmed(&usb_dev_dir.join("idProduct"))
            .and_then(|s| u16::from_str_radix(&s, 16).ok())
        else {
            continue;
        };
        let sysfs_port = usb_dev_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned());
        if covered_hid.contains(&(vid, pid, sysfs_port.clone(), interface_number)) {
            continue;
        }
        let serial = read_trimmed(&usb_dev_dir.join("serial"));
        let product = read_trimmed(&usb_dev_dir.join("product"));
        let endpoint_id = format_usb_endpoint_id(
            "usb_control",
            vid,
            pid,
            serial.as_deref(),
            sysfs_port.as_deref(),
            interface_number,
            &name,
        );
        devices.push(DiscoveredDevice {
            endpoint_id,
            transport: DiscoveredTransport::UsbControl {
                address: format!("usb:{vid:04x}:{pid:04x}"),
                vid,
                pid,
                serial,
                sysfs_port,
                interface_number,
                product,
                path: Some(canon_iface.to_string_lossy().into_owned()),
            },
        });
    }
    devices
}

#[derive(Default)]
struct UsbSysfsMeta {
    interface_number: Option<u8>,
    serial: Option<String>,
    sysfs_port: Option<String>,
    product: Option<String>,
}

fn resolve_usb_sysfs_ancestors(device_dir: &Path) -> UsbSysfsMeta {
    let Ok(mut cur) = fs::canonicalize(device_dir) else {
        return UsbSysfsMeta::default();
    };
    let mut meta = UsbSysfsMeta::default();
    for _ in 0..6 {
        if meta.interface_number.is_none()
            && let Some(raw) = read_trimmed(&cur.join("bInterfaceNumber"))
        {
            meta.interface_number = u8::from_str_radix(&raw, 16).ok();
        }
        if cur.join("idVendor").exists() && cur.join("idProduct").exists() {
            meta.serial = read_trimmed(&cur.join("serial"));
            meta.product = read_trimmed(&cur.join("product"));
            meta.sysfs_port = cur.file_name().map(|n| n.to_string_lossy().into_owned());
            break;
        }
        let Some(parent) = cur.parent() else {
            break;
        };
        cur = parent.to_path_buf();
    }
    meta
}

fn read_trimmed(path: &Path) -> Option<String> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn uevent_value(uevent: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    uevent
        .lines()
        .find_map(|line| line.strip_prefix(&prefix).map(|v| v.trim().to_owned()))
        .filter(|v| !v.is_empty())
}

fn parse_hid_id(raw: &str) -> Option<(u16, u16, u16)> {
    let mut parts = raw.split(':');
    let bus = u16::from_str_radix(parts.next()?, 16).ok()?;
    let vid = u16::from_str_radix(parts.next()?, 16).ok()?;
    let pid = u16::from_str_radix(parts.next()?, 16).ok()?;
    Some((bus, vid, pid))
}

/// Extract unique sorted HID usage pages from a raw HID report descriptor.
#[must_use]
pub fn extract_usage_pages(descriptor: &[u8]) -> Vec<u16> {
    let mut pages = BTreeSet::new();
    for report in parse_hid_reports(descriptor) {
        if report.usage_page != 0 {
            pages.insert(report.usage_page);
        }
    }
    pages.into_iter().collect()
}

/// Spawn a background `udevadm monitor` watcher for USB/hidraw hotplug events (debounced 180 ms).
#[must_use]
pub fn spawn_udev_watcher(tx: mpsc::Sender<DiscoveryEvent>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let Ok(mut child) = Command::new("udevadm")
            .args([
                "monitor",
                "--udev",
                "--subsystem-match=hidraw",
                "--subsystem-match=usb",
            ])
            .env("LC_ALL", "C")
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return;
        };
        let Some(stdout) = child.stdout.take() else {
            return;
        };
        let mut lines = BufReader::new(stdout).lines();
        let mut pending = false;
        loop {
            if pending {
                tokio::select! {
                    () = sleep(Duration::from_millis(180)) => {
                        pending = false;
                        if tx.send(DiscoveryEvent::HardwareChanged).await.is_err() {
                            break;
                        }
                    }
                    line = lines.next_line() => {
                        match line {
                            Ok(Some(_)) => {}
                            _ => break,
                        }
                    }
                }
            } else {
                match lines.next_line().await {
                    Ok(Some(l)) if l.starts_with("UDEV") => pending = true,
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hid_report_descriptor_and_extracts_usage_pages() {
        let desc: &[u8] = &[
            0x06, 0x00, 0xff, // Usage Page (0xFF00)
            0x85, 0x01, // Report ID (1)
            0x75, 0x08, // Report Size (8)
            0x95, 0x3e, // Report Count (62)
            0x81, 0x02, // Input
            0x91, 0x02, // Output
            0xb1, 0x02, // Feature
        ];
        let reports = parse_hid_reports(desc);
        assert_eq!(reports.len(), 3);
        assert_eq!(reports[0].usage_page, 0xff00);
        assert_eq!(reports[0].report_id, Some(1));
        assert_eq!(reports[0].byte_len, 62);
        assert_eq!(reports[0].kind, HidReportKind::Input);
        assert_eq!(reports[1].kind, HidReportKind::Output);
        assert_eq!(reports[2].kind, HidReportKind::Feature);
        assert_eq!(extract_usage_pages(desc), vec![0xff00]);
    }

    #[test]
    fn usb_endpoint_id_always_includes_interface_and_prefers_unique_serial() {
        let with_serial = format_usb_endpoint_id(
            "usb_hid",
            0x1532,
            0x0a61,
            Some("SN-1234"),
            Some("1-2.3"),
            Some(3),
            "hidraw0",
        );
        assert_eq!(with_serial, "usb_hid:1532:0a61:SN-1234:if3");

        let placeholder = format_usb_endpoint_id(
            "usb_hid",
            0x1532,
            0x0a61,
            Some("000000000000"),
            Some("1-2.3"),
            Some(3),
            "hidraw0",
        );
        assert_eq!(placeholder, "usb_hid:1532:0a61:1-2.3:if3");
    }
}
