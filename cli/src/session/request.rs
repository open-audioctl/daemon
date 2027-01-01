//! NDJSON request boundary. Only the methods below have a D-Bus translation.

use std::num::NonZeroU64;

use open_audioctl_contract::{ActionInput, ControlValue};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer};

#[derive(Deserialize)]
pub(super) struct Request {
    pub id: NonZeroU64,
    #[serde(default)]
    pub locale: String,
    #[serde(flatten)]
    pub method: Method,
}

#[derive(Deserialize)]
#[serde(
    tag = "method",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(super) enum Method {
    List {},
    Refresh {},
    Asset {
        asset_id: Id,
    },
    Overview {
        device_id: Id,
    },
    Section {
        device_id: Id,
        section_id: Id,
    },
    Set {
        device_id: Id,
        control_id: Id,
        #[serde(deserialize_with = "control_value")]
        value: ControlValue,
        #[serde(default)]
        confirmed: bool,
    },
    Invoke {
        device_id: Id,
        action_id: Id,
        #[serde(default, deserialize_with = "action_input")]
        args: ActionInput,
        #[serde(default)]
        confirmed: bool,
    },
    Close {
        device_id: Id,
    },
}

#[derive(Deserialize)]
#[serde(try_from = "String")]
pub(super) struct Id(pub String);

impl TryFrom<String> for Id {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.trim().is_empty() || value.contains('\0') {
            return Err("expected a non-empty identifier without NUL");
        }
        Ok(Self(value))
    }
}

// Serde permits positional sequences for structs. The JSON protocol requires named fields
// for curves, individual slider edits and action arguments.
fn control_value<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ControlValue, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.is_array()
        || ["bands", "extraSliders"].iter().any(|key| {
            value
                .get(key)
                .and_then(serde_json::Value::as_array)
                .is_some_and(|items| items.iter().any(|item| !item.is_object()))
        })
    {
        return Err(D::Error::custom("curve and slider edits must be objects"));
    }
    serde_json::from_value(value).map_err(D::Error::custom)
}
fn action_input<'de, D: Deserializer<'de>>(deserializer: D) -> Result<ActionInput, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    if !value.is_object() {
        return Err(D::Error::custom("args must be an object"));
    }
    serde_json::from_value(value).map_err(D::Error::custom)
}

pub(super) fn error_id(line: &[u8]) -> u64 {
    #[derive(Deserialize)]
    struct Correlation {
        id: NonZeroU64,
    }
    serde_json::from_slice::<Correlation>(line).map_or(0, |request| request.id.get())
}
