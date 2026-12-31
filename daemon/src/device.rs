//! D-Bus device object path encoding, wire helpers, and typed `io.github.open_audioctl.Error.*` mapping.

use std::fmt;

use open_audioctl_contract::{ContractError, ContractErrorCode, DeviceKind};
use zbus::zvariant::OwnedObjectPath;

/// Encode a `device_id` as `/io/github/open_audioctl/devices/d<lowercase-hex-utf8>`.
///
/// The encoding is strictly injective and guaranteed to produce a valid D-Bus object path
/// for any non-empty UTF-8 device identifier.
#[must_use]
pub fn device_object_path(device_id: &str) -> OwnedObjectPath {
    use std::fmt::Write as _;

    let mut path = String::with_capacity(
        "/io/github/open_audioctl/devices/d".len() + device_id.len().saturating_mul(2),
    );
    path.push_str("/io/github/open_audioctl/devices/d");
    for byte in device_id.as_bytes() {
        let _ = write!(&mut path, "{byte:02x}");
    }
    OwnedObjectPath::try_from(path).unwrap_or_else(|_| {
        // "/io/github/open_audioctl/devices/d" + hex digits is always valid D-Bus path syntax.
        OwnedObjectPath::default()
    })
}

/// Wire `snake_case` representation of [`DeviceKind`] matching `device.schema.json`.
#[must_use]
pub const fn device_kind_wire_name(kind: DeviceKind) -> &'static str {
    match kind {
        DeviceKind::Earbuds => "earbuds",
        DeviceKind::Headset => "headset",
        DeviceKind::Microphone => "microphone",
        DeviceKind::AudioInterface => "audio_interface",
        DeviceKind::Speaker => "speaker",
        DeviceKind::Dongle => "dongle",
        DeviceKind::Headphones | _ => "headphones",
    }
}

/// Typed D-Bus error translating [`ContractErrorCode`] into `io.github.open_audioctl.Error.<CODE>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonDbusError {
    /// Machine-readable contract error code.
    pub code: ContractErrorCode,
    /// Human-readable error message.
    pub message: String,
}

impl DaemonDbusError {
    /// Construct a new D-Bus error.
    #[must_use]
    pub fn new(code: ContractErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// Fully qualified D-Bus error name (`io.github.open_audioctl.Error.<CODE>`).
    #[must_use]
    pub fn dbus_error_name(&self) -> String {
        format!("io.github.open_audioctl.Error.{}", self.code.as_str())
    }
}

impl From<ContractError> for DaemonDbusError {
    fn from(err: ContractError) -> Self {
        Self {
            code: err.code,
            message: err.message,
        }
    }
}

impl fmt::Display for DaemonDbusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for DaemonDbusError {}

impl zbus::DBusError for DaemonDbusError {
    fn create_reply(&self, msg: &zbus::message::Header<'_>) -> zbus::Result<zbus::Message> {
        let name_str = self.dbus_error_name();
        let name =
            zbus::names::ErrorName::try_from(name_str.as_str()).map_err(zbus::Error::from)?;
        zbus::Message::error(msg, name)?.build(&(&self.message,))
    }

    fn name(&self) -> zbus::names::ErrorName<'_> {
        let static_name = match self.code {
            ContractErrorCode::InvalidArgs => "io.github.open_audioctl.Error.INVALID_ARGS",
            ContractErrorCode::UnknownDevice => "io.github.open_audioctl.Error.UNKNOWN_DEVICE",
            ContractErrorCode::UnknownSection => "io.github.open_audioctl.Error.UNKNOWN_SECTION",
            ContractErrorCode::UnknownControl => "io.github.open_audioctl.Error.UNKNOWN_CONTROL",
            ContractErrorCode::ConfirmationRequired => {
                "io.github.open_audioctl.Error.CONFIRMATION_REQUIRED"
            }
            ContractErrorCode::ReadOnly => "io.github.open_audioctl.Error.READ_ONLY",
            ContractErrorCode::PreconditionFailed => {
                "io.github.open_audioctl.Error.PRECONDITION_FAILED"
            }
            ContractErrorCode::Busy => "io.github.open_audioctl.Error.BUSY",
            ContractErrorCode::TransportError => "io.github.open_audioctl.Error.TRANSPORT_ERROR",
            ContractErrorCode::ProtocolError => "io.github.open_audioctl.Error.PROTOCOL_ERROR",
            ContractErrorCode::Timeout => "io.github.open_audioctl.Error.TIMEOUT",
            ContractErrorCode::Cancelled => "io.github.open_audioctl.Error.CANCELLED",
            ContractErrorCode::InternalError | _ => "io.github.open_audioctl.Error.INTERNAL_ERROR",
        };
        zbus::names::ErrorName::from_static_str_unchecked(static_name)
    }

    fn description(&self) -> Option<&str> {
        Some(&self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::DBusError as _;

    #[test]
    fn device_object_path_encodes_utf8_injectively() {
        let p1 = device_object_path("sony:AA:BB:CC:DD:EE:FF");
        let p2 = device_object_path("sony:AA_BB_CC_DD_EE_FF");
        assert!(
            p1.as_str()
                .starts_with("/io/github/open_audioctl/devices/d")
        );
        assert_ne!(p1, p2);
    }

    #[test]
    fn dbus_error_names_match_contract_codes() {
        let err = DaemonDbusError::from(ContractError::confirmation_required("reset"));
        assert_eq!(
            err.name().as_str(),
            "io.github.open_audioctl.Error.CONFIRMATION_REQUIRED"
        );
    }
}
