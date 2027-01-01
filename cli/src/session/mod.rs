//! Serial request processing for one panel lifetime and one session-bus sender.

mod events;
mod request;

use std::collections::{HashMap, hash_map::Entry};
use std::io::Write;
use std::time::Duration;

use base64::Engine;
use open_audioctl_contract::{
    DBUS_DEVICE_INTERFACE_V1, DBUS_SERVICE_NAME, DeviceSnapshot, SectionSnapshot, Snapshot,
};
use open_audioctl_daemon::device::device_object_path;
use open_audioctl_daemon::session_locale;
use open_audioctl_daemon::supervisor::process::{MAX_RPC_LINE_BYTES, NORMAL_RPC_TIMEOUT};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use zbus::{Connection, Proxy};

use super::{DeviceListEntry, fetch_device_entry, fetch_device_list, manager_proxy};
use events::Events;
use request::{Id, Method, Request};

#[derive(Serialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum Output {
    Devices(Vec<DeviceListEntry>),
    Snapshot(Snapshot),
    Asset { mime_type: String, data: String },
    Done(bool),
}

#[derive(Serialize)]
#[serde(untagged)]
enum Reply {
    Success { id: u64, result: Output },
    Failure { id: u64, error: String },
}

struct Device {
    path: zbus::zvariant::OwnedObjectPath,
    open: bool,
}

struct Session {
    conn: Connection,
    devices: HashMap<String, Device>,
}

pub(super) async fn run() -> Result<(), String> {
    let conn = zbus::connection::Builder::session()
        .map_err(|err| err.to_string())?
        .method_timeout(NORMAL_RPC_TIMEOUT + Duration::from_secs(5))
        .build()
        .await
        .map_err(|err| format!("connecting to session D-Bus: {err}"))?;
    let mut session = Session {
        conn,
        devices: HashMap::new(),
    };
    let mut events = Events::subscribe(&session.conn)
        .await
        .map_err(|err| format!("subscribing to daemon signals: {err}"))?;
    let result = session.serve(&mut events).await;
    // Dropping the stream prevents queued messages from blocking shutdown replies.
    drop(events.stream);
    if let Some(owner) = events.owner {
        for device in session.devices.values().filter(|d| d.open) {
            if let Err(err) = close(&session.conn, &owner, device.path.as_str()).await {
                eprintln!("open-audioctl: {err}");
            }
        }
    }
    result
}

fn emit(message: &impl Serialize) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    serde_json::to_writer(&mut out, message).map_err(|err| err.to_string())?;
    out.write_all(b"\n")
        .and_then(|()| out.flush())
        .map_err(|err| err.to_string())
}

impl Session {
    async fn serve(&mut self, events: &mut Events) -> Result<(), String> {
        let mut input = BufReader::new(tokio::io::stdin());
        let default_locale = session_locale();
        let mut line = Vec::new();
        let mut discarding = false;
        loop {
            line.clear();
            let mut chunk = (&mut input).take(MAX_RPC_LINE_BYTES as u64 + 1);
            let len = events
                .during(chunk.read_until(b'\n', &mut line))
                .await?
                .map_err(|err| err.to_string())?;
            if std::mem::take(&mut events.replaced) {
                self.devices.clear();
            }
            if len == 0 {
                return Ok(());
            }
            if discarding || (len > MAX_RPC_LINE_BYTES && !line.ends_with(b"\n")) {
                if !discarding {
                    emit(&Reply::Failure {
                        id: 0,
                        error: "request exceeds 4 MiB".to_owned(),
                    })?;
                }
                discarding = !line.ends_with(b"\n");
                continue;
            }
            let request = match serde_json::from_slice::<Request>(&line) {
                Ok(request) => request,
                Err(err) => {
                    emit(&Reply::Failure {
                        id: request::error_id(&line),
                        error: err.to_string(),
                    })?;
                    continue;
                }
            };
            let id = request.id.get();
            let owner = events.owner.clone();
            let locale = if request.locale.is_empty() {
                &default_locale
            } else {
                &request.locale
            };
            let result = events
                .during(self.execute(
                    request.method,
                    owner.as_deref().unwrap_or(DBUS_SERVICE_NAME),
                    locale,
                ))
                .await?;
            let reply = if std::mem::take(&mut events.replaced) {
                self.devices.clear();
                Reply::Failure {
                    id,
                    error: "daemon owner changed during request".to_owned(),
                }
            } else {
                match result {
                    Ok(result) => Reply::Success { id, result },
                    Err(error) => Reply::Failure { id, error },
                }
            };
            emit(&reply)?;
        }
    }

    async fn list(&mut self) -> Result<Output, String> {
        let entries = fetch_device_list(&self.conn).await?;
        self.devices.retain(|_, device| device.open);
        for entry in &entries {
            self.devices
                .entry(entry.id.clone())
                .or_insert_with(|| Device {
                    path: device_object_path(&entry.id),
                    open: false,
                });
        }
        Ok(Output::Devices(entries))
    }

    async fn execute(
        &mut self,
        method: Method,
        owner: &str,
        locale: &str,
    ) -> Result<Output, String> {
        if locale.contains('\0') {
            return Err("invalid locale".to_owned());
        }
        let snapshot = match method {
            Method::List {} => return self.list().await,
            Method::Refresh {} => {
                manager_proxy(&self.conn)
                    .await?
                    .call::<_, _, ()>("Refresh", &())
                    .await
                    .map_err(|err| format!("Refresh failed: {err}"))?;
                return Ok(Output::Done(true));
            }
            Method::Asset {
                asset_id: Id(asset),
            } => {
                let (mime_type, bytes): (String, Vec<u8>) = manager_proxy(&self.conn)
                    .await?
                    .call("GetAsset", &(asset.as_str(),))
                    .await
                    .map_err(|err| format!("GetAsset failed: {err}"))?;
                return Ok(Output::Asset {
                    mime_type,
                    data: base64::engine::general_purpose::STANDARD.encode(bytes),
                });
            }
            Method::Close { device_id: Id(id) } => {
                if let Some(device) = self.devices.get_mut(&id)
                    && device.open
                {
                    close(&self.conn, owner, device.path.as_str()).await?;
                    device.open = false;
                }
                return Ok(Output::Done(true));
            }
            Method::Set {
                confirmed: false, ..
            }
            | Method::Invoke {
                confirmed: false, ..
            } => {
                return Err("set and invoke require confirmed: true".to_owned());
            }
            Method::Overview { device_id } => {
                overview(&self.open(owner, device_id).await?, locale).await?
            }
            Method::Section {
                device_id,
                section_id: Id(section),
            } => {
                let raw: String = self
                    .open(owner, device_id)
                    .await?
                    .call("ReadSection", &(section.as_str(), locale))
                    .await
                    .map_err(|err| format!("ReadSection failed: {err}"))?;
                let section: SectionSnapshot =
                    serde_json::from_str(&raw).map_err(|err| err.to_string())?;
                Snapshot::Section(section)
            }
            Method::Set {
                device_id,
                control_id: Id(control),
                value,
                ..
            } => {
                let proxy = self.open(owner, device_id).await?;
                write(&proxy, "SetControl", &control, &value, locale).await?
            }
            Method::Invoke {
                device_id,
                action_id: Id(action),
                args,
                ..
            } => {
                let proxy = self.open(owner, device_id).await?;
                write(&proxy, "InvokeAction", &action, &args, locale).await?
            }
        };
        Ok(Output::Snapshot(snapshot))
    }

    async fn open<'a>(&'a mut self, owner: &'a str, Id(id): Id) -> Result<Proxy<'a>, String> {
        let device = match self.devices.entry(id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let path = device_object_path(entry.key());
                if fetch_device_entry(&self.conn, path.as_str())
                    .await
                    .is_none_or(|dev| dev.id != *entry.key())
                {
                    return Err("device not found".to_owned());
                }
                entry.insert(Device { path, open: false })
            }
        };
        let proxy = Proxy::new(
            &self.conn,
            owner,
            device.path.as_str(),
            DBUS_DEVICE_INTERFACE_V1,
        )
        .await
        .map_err(|err| err.to_string())?;
        // The daemon records the sender before handing a request to the driver, even on failure.
        device.open = true;
        Ok(proxy)
    }
}

async fn close(conn: &Connection, owner: &str, path: &str) -> Result<(), String> {
    Proxy::new(conn, owner, path, DBUS_DEVICE_INTERFACE_V1)
        .await
        .map_err(|err| err.to_string())?
        .call("CloseSession", &())
        .await
        .map_err(|err| format!("CloseSession failed: {err}"))
}

async fn overview(proxy: &Proxy<'_>, locale: &str) -> Result<Snapshot, String> {
    let raw: String = proxy
        .call("GetOverview", &(locale,))
        .await
        .map_err(|err| format!("GetOverview failed: {err}"))?;
    serde_json::from_str::<DeviceSnapshot>(&raw)
        .map(Snapshot::overview)
        .map_err(|err| err.to_string())
}

async fn write(
    proxy: &Proxy<'_>,
    method: &'static str,
    target: &str,
    value: &impl Serialize,
    locale: &str,
) -> Result<Snapshot, String> {
    let json = serde_json::to_string(value).map_err(|err| err.to_string())?;
    let raw: String = proxy
        .call(method, &(target, json.as_str(), true, locale))
        .await
        .map_err(|err| format!("{method} failed: {err}"))?;
    match serde_json::from_str::<Snapshot>(&raw).map_err(|err| err.to_string())? {
        snap @ Snapshot::Overview(_) => Ok(snap),
        Snapshot::Section(_) => overview(proxy, locale).await.map_err(|err| {
            format!("{method} succeeded but the overview could not be refreshed: {err}")
        }),
    }
}
