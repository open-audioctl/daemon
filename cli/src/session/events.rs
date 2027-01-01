//! Drain the bus while waiting on stdin or a method reply, including during a large refresh.

use std::collections::HashMap;

use futures_util::TryStreamExt;
use open_audioctl_contract::{
    DBUS_DEVICE_INTERFACE_V1, DBUS_MANAGER_INTERFACE_V1, DBUS_ROOT_PATH, DBUS_SERVICE_NAME,
};
use serde::Serialize;
use zbus::fdo::DBusProxy;
use zbus::message::Type;
use zbus::zvariant::Value;
use zbus::{Connection, MatchRule, Message, MessageStream};

#[derive(Serialize)]
#[serde(
    tag = "event",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
enum Event<'a> {
    Owner,
    Devices,
    Overview {
        device_id: &'a str,
    },
    Section {
        device_id: &'a str,
        section_id: &'a str,
    },
}

pub(super) struct Events {
    pub stream: MessageStream,
    pub owner: Option<String>,
    pub replaced: bool,
}

impl Events {
    pub async fn subscribe(conn: &Connection) -> zbus::Result<Self> {
        let bus = DBusProxy::new(conn).await?;
        let stream = MessageStream::from(conn);
        bus.add_match_rule(
            MatchRule::builder()
                .msg_type(Type::Signal)
                .sender("org.freedesktop.DBus")?
                .interface("org.freedesktop.DBus")?
                .member("NameOwnerChanged")?
                .arg(0, DBUS_SERVICE_NAME)?
                .build(),
        )
        .await?;
        bus.add_match_rule(
            MatchRule::builder()
                .msg_type(Type::Signal)
                .sender(DBUS_SERVICE_NAME)?
                .path_namespace(DBUS_ROOT_PATH)?
                .build(),
        )
        .await?;
        let owner = match bus.get_name_owner(DBUS_SERVICE_NAME.try_into()?).await {
            Ok(owner) => Some(owner.to_string()),
            Err(zbus::fdo::Error::NameHasNoOwner(_)) => None,
            Err(err) => return Err(err.into()),
        };
        Ok(Self {
            stream,
            owner,
            replaced: false,
        })
    }

    pub async fn during<T>(&mut self, work: impl Future<Output = T>) -> Result<T, String> {
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                next = self.stream.try_next() => {
                    let message = next.map_err(|err| err.to_string())?.ok_or("session bus closed")?;
                    if message.message_type() == Type::Signal {
                        self.forward(&message)?;
                    }
                }
                result = &mut work => return Ok(result),
            }
        }
    }

    fn forward(&mut self, message: &Message) -> Result<(), String> {
        let header = message.header();
        let (Some(sender), Some(interface), Some(member), Some(path)) = (
            header.sender(),
            header.interface(),
            header.member(),
            header.path(),
        ) else {
            return Ok(());
        };
        let body = message.body();
        if sender.as_str() == "org.freedesktop.DBus"
            && interface == "org.freedesktop.DBus"
            && member == "NameOwnerChanged"
        {
            if let Ok((DBUS_SERVICE_NAME, old, new)) = body.deserialize::<(&str, &str, &str)>() {
                self.replaced |= !old.is_empty();
                self.owner = (!new.is_empty()).then(|| new.to_owned());
                super::emit(&Event::Owner)?;
            }
            return Ok(());
        }
        // A directed signal can arrive without matching the bus subscription.
        if self.owner.as_deref() != Some(sender.as_str()) {
            return Ok(());
        }
        match (interface.as_str(), member.as_str()) {
            (DBUS_MANAGER_INTERFACE_V1, "DriversReloaded") if path.as_str() == DBUS_ROOT_PATH => {
                super::emit(&Event::Devices)?;
            }
            ("org.freedesktop.DBus.Properties", "PropertiesChanged") => {
                if let Ok((iface, changed, invalid)) =
                    body.deserialize::<(&str, HashMap<&str, Value<'_>>, Vec<&str>)>()
                {
                    let relevant = |key: &str| changed.contains_key(key) || invalid.contains(&key);
                    if (iface == DBUS_MANAGER_INTERFACE_V1 && relevant("DevicePaths"))
                        || (iface == DBUS_DEVICE_INTERFACE_V1
                            && (relevant("Connected") || relevant("Writable")))
                    {
                        super::emit(&Event::Devices)?;
                    }
                }
            }
            (DBUS_DEVICE_INTERFACE_V1, kind) => {
                let Some(id) = device_id(path.as_str()) else {
                    return Ok(());
                };
                match kind {
                    "OverviewChanged" => super::emit(&Event::Overview { device_id: &id })?,
                    "SectionChanged" => {
                        if let Ok(section_id) = body.deserialize::<&str>() {
                            super::emit(&Event::Section {
                                device_id: &id,
                                section_id,
                            })?;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }
}

// Device1 signals carry only an object path. Invert the v1 lowercase hex encoding locally
// so invalidations never need a property round trip or depend on a previous list request.
fn device_id(path: &str) -> Option<String> {
    let hex = path
        .strip_prefix(DBUS_ROOT_PATH)?
        .strip_prefix("/devices/d")?;
    let (pairs, remainder) = hex.as_bytes().as_chunks::<2>();
    if pairs.is_empty() || !remainder.is_empty() {
        return None;
    }
    let mut bytes = Vec::with_capacity(pairs.len());
    for pair in pairs {
        bytes.push(u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?);
    }
    String::from_utf8(bytes).ok()
}
