//! Fetch and display the daemon's driver recommendations.

use std::fmt::Write as _;

use open_audioctl_contract::{DBUS_ROOT_PATH, DBUS_SERVICE_NAME};
use serde::Deserialize;
use zbus::{Connection, Error, Proxy, proxy::CacheProperties};

use crate::format::OutputFormat;

const INTERFACE: &str = "io.github.open_audioctl.Recommendations1";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot<'a> {
    schema_version: u32,
    ready: bool,
    #[serde(borrow)]
    recommendations: Vec<Recommendation<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recommendation<'a> {
    driver_id: &'a str,
    model_id: &'a str,
    transport: &'a str,
    role: &'a str,
    state: &'a str,
    reason: &'a str,
}

pub(super) async fn run(conn: &Connection, format: OutputFormat) -> Result<String, String> {
    // The method call itself allows normal D-Bus activation. Skip property caching
    // so the proxy does not send an additional call to the optional interface.
    let proxy = zbus::proxy::Builder::<Proxy<'_>>::new(conn)
        .destination(DBUS_SERVICE_NAME)
        .and_then(|builder| builder.path(DBUS_ROOT_PATH))
        .and_then(|builder| builder.interface(INTERFACE))
        .map_err(|err| format!("invalid Recommendations1 proxy: {err}"))?
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .map_err(|err| format!("failed creating Recommendations1 proxy: {err}"))?;
    let raw: String = proxy
        .call("GetRecommendations", &())
        .await
        .map_err(|err| call_error(&err))?;
    if matches!(format, OutputFormat::Json) {
        return Ok(raw);
    }

    let snapshot: Snapshot<'_> =
        serde_json::from_str(&raw).map_err(|err| format!("invalid recommendations JSON: {err}"))?;
    if snapshot.schema_version != 1 {
        return Err(format!(
            "unsupported recommendations schema version {}",
            snapshot.schema_version
        ));
    }
    if !snapshot.ready {
        return Ok("Device discovery is still in progress. Try again shortly.".to_owned());
    }
    if snapshot.recommendations.is_empty() {
        return Ok("No driver recommendations for connected devices.".to_owned());
    }

    let mut output = String::new();
    for entry in snapshot.recommendations {
        if !output.is_empty() {
            output.push('\n');
        }
        let explanation = explain(entry.reason);
        write!(
            output,
            "{} ({} {}, driver {}) [{} / {}] {explanation}",
            entry.model_id, entry.transport, entry.role, entry.driver_id, entry.state, entry.reason,
        )
        .map_err(|err| format!("failed formatting recommendations: {err}"))?;
    }
    Ok(output)
}

fn call_error(err: &Error) -> String {
    if let Error::MethodError(name, _, _) = err {
        match name.as_str() {
            "org.freedesktop.DBus.Error.UnknownMethod"
            | "org.freedesktop.DBus.Error.UnknownInterface" => {
                return "the running daemon does not support driver recommendations. Update the base package if needed and sign in again after active jobs finish.".to_owned();
            }
            "org.freedesktop.DBus.Error.ServiceUnknown" => {
                return "the daemon is not available on the session bus. Check the base package and its D-Bus service registration.".to_owned();
            }
            _ => {}
        }
    }
    format!("GetRecommendations failed: {err}")
}

fn explain(reason: &str) -> &'static str {
    match reason {
        "driver_missing" => {
            "No driver is registered for this model. Check whether its driver package is installed."
        }
        "ready" => "The driver is attached and ready.",
        "active_job" => {
            "A device operation is in progress. Wait for it to finish before changing the driver."
        }
        "other_owner" => {
            "Another driver owns this device. Check the conflicting driver configuration."
        }
        "user_override" => {
            "A user manifest overrides the packaged driver. Check the user manifest configuration."
        }
        "invalid_manifest" => {
            "The driver manifest was rejected. Check the daemon log for validation details."
        }
        "binary_unavailable" => {
            "The driver executable is unavailable. Check the installed driver files."
        }
        "access_denied" => {
            "The driver could not access the device. Check device permissions and reconnect it."
        }
        "incompatible" => {
            "The driver is incompatible with the daemon. Check for compatible package versions."
        }
        "launch_failed" => "The driver could not start. Check the daemon log for the launch error.",
        "probe_rejected" => {
            "The driver could not confirm support for this device. Reconnect it and check the daemon log if the problem recurs."
        }
        "driver_crashed" => {
            "The driver stopped unexpectedly. Check the daemon log and try reconnecting the device."
        }
        _ => "See the daemon log for details.",
    }
}
