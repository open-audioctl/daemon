//! Command-line client (`open-audioctl`) speaking D-Bus `v1` to `open-audioctld`
//! and running verified offline driver subcommands (`models`, `mode-dry-run`).

mod format;
mod session;
mod suggest;

use std::collections::HashMap;
use std::process::ExitCode;

use format::{
    OutputFormat, format_overview_human, format_section_human, format_snapshot_output,
    run_offline_mode_dry_run, run_offline_models,
};
use open_audioctl_contract::{
    ActionInput, ControlValue, DBUS_DEVICE_INTERFACE_V1, DBUS_MANAGER_INTERFACE_V1, DBUS_ROOT_PATH,
    DBUS_SERVICE_NAME, DeviceSnapshot, SectionSnapshot,
};
use open_audioctl_daemon::device::device_object_path;
use open_audioctl_daemon::session_locale;
use serde::Serialize;
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{Connection, Proxy};

/// Exit code `2` reserved for CLI syntax/usage errors.
const EXIT_SYNTAX: u8 = 2;
/// Exit code `1` reserved for operational, D-Bus, RPC, or ambiguity refusals.
const EXIT_REFUSAL: u8 = 1;

#[derive(Debug, PartialEq, Eq)]
enum CliCmd {
    Help,
    Session,
    List {
        json: bool,
    },
    Show {
        query: String,
        json: bool,
    },
    Section {
        query: String,
        section: String,
        json: bool,
    },
    Set {
        query: String,
        control: String,
        value_json: String,
        confirm: bool,
        json: bool,
    },
    Invoke {
        query: String,
        action: String,
        option: Option<String>,
        file: Option<String>,
        confirm: bool,
        json: bool,
    },
    Refresh {
        json: bool,
    },
    Proxy {
        action: ProxyAction,
        json: bool,
    },
    Models {
        json: bool,
    },
    Suggest {
        json: bool,
    },
    ModeDryRun {
        driver: String,
        args: Vec<String>,
        json: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
enum ProxyAction {
    Get,
    Set(String),
    Clear,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceListEntry {
    id: String,
    driver_id: String,
    kind: String,
    vendor: String,
    model: String,
    display_name: String,
    address: String,
    connected: bool,
    writable: bool,
    theme_icon: String,
    asset_id: String,
    revision: u64,
    object_path: String,
}

fn parse_cli(raw: &[String]) -> Result<CliCmd, String> {
    if raw.is_empty() || matches!(raw[0].as_str(), "-h" | "--help" | "help") {
        return Ok(CliCmd::Help);
    }
    let cmd = raw[0].as_str();
    let rest = &raw[1..];
    match cmd {
        "session" if rest.is_empty() => Ok(CliCmd::Session),
        "session" => Err("usage: open-audioctl session".to_owned()),
        "list" => parse_flag_only(rest, |json| CliCmd::List { json }),
        "refresh" => parse_flag_only(rest, |json| CliCmd::Refresh { json }),
        "proxy" => parse_proxy(rest),
        "models" => parse_flag_only(rest, |json| CliCmd::Models { json }),
        "suggest" => parse_flag_only(rest, |json| CliCmd::Suggest { json }),
        "show" => parse_show(rest),
        "section" => parse_section(rest),
        "set" => parse_set(rest),
        "invoke" => parse_invoke(rest),
        "mode-dry-run" => parse_mode_dry_run(rest),
        other => Err(format!("unknown command: {other}")),
    }
}

fn parse_flag_only(args: &[String], build: impl FnOnce(bool) -> CliCmd) -> Result<CliCmd, String> {
    let mut json = false;
    for a in args {
        if a == "--json" {
            json = true;
        } else {
            return Err(format!("unexpected argument: {a}"));
        }
    }
    Ok(build(json))
}

fn parse_show(args: &[String]) -> Result<CliCmd, String> {
    let mut json = false;
    let mut pos = Vec::new();
    for a in args {
        if a == "--json" {
            json = true;
        } else if a.starts_with('-') {
            return Err(format!("unknown option for show: {a}"));
        } else {
            pos.push(a.clone());
        }
    }
    if pos.len() != 1 {
        return Err("usage: open-audioctl show <ID> [--json]".to_owned());
    }
    Ok(CliCmd::Show {
        query: pos.remove(0),
        json,
    })
}

fn parse_section(args: &[String]) -> Result<CliCmd, String> {
    let mut json = false;
    let mut pos = Vec::new();
    for a in args {
        if a == "--json" {
            json = true;
        } else if a.starts_with('-') {
            return Err(format!("unknown option for section: {a}"));
        } else {
            pos.push(a.clone());
        }
    }
    if pos.len() != 2 {
        return Err("usage: open-audioctl section <ID> <SECTION> [--json]".to_owned());
    }
    let section = pos.remove(1);
    let query = pos.remove(0);
    Ok(CliCmd::Section {
        query,
        section,
        json,
    })
}

fn parse_set(args: &[String]) -> Result<CliCmd, String> {
    let mut json = false;
    let mut confirm = false;
    let mut pos = Vec::new();
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            "--confirm" => confirm = true,
            other if other.starts_with('-') && pos.len() < 2 => {
                return Err(format!("unknown option for set: {other}"));
            }
            _ => pos.push(a.clone()),
        }
    }
    if pos.len() != 3 {
        return Err(
            "usage: open-audioctl set <ID> <CONTROL> <VALUE_JSON> [--confirm] [--json]".to_owned(),
        );
    }
    let value_json = pos.remove(2);
    let control = pos.remove(1);
    let query = pos.remove(0);
    // Validate JSON syntax before touching D-Bus so syntax mistakes return exit 2.
    if let Err(err) = serde_json::from_str::<ControlValue>(&value_json) {
        return Err(format!("invalid VALUE_JSON: {err}"));
    }
    Ok(CliCmd::Set {
        query,
        control,
        value_json,
        confirm,
        json,
    })
}

fn parse_invoke(args: &[String]) -> Result<CliCmd, String> {
    let mut json = false;
    let mut confirm = false;
    let mut option: Option<String> = None;
    let mut file: Option<String> = None;
    let mut pos = Vec::new();
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--json" => {
                json = true;
                idx += 1;
            }
            "--confirm" => {
                confirm = true;
                idx += 1;
            }
            "--option" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--option requires a value".to_owned());
                };
                option = Some(val.clone());
                idx += 2;
            }
            "--file" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--file requires a path".to_owned());
                };
                file = Some(val.clone());
                idx += 2;
            }
            other if other.starts_with("--option=") => {
                option = Some(other["--option=".len()..].to_owned());
                idx += 1;
            }
            other if other.starts_with("--file=") => {
                file = Some(other["--file=".len()..].to_owned());
                idx += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option for invoke: {other}"));
            }
            _ => {
                pos.push(args[idx].clone());
                idx += 1;
            }
        }
    }
    if pos.len() != 2 {
        return Err(
            "usage: open-audioctl invoke <ID> <ACTION> [--option <VALUE>] [--file <PATH>] [--confirm] [--json]"
                .to_owned(),
        );
    }
    let action = pos.remove(1);
    let query = pos.remove(0);
    Ok(CliCmd::Invoke {
        query,
        action,
        option,
        file,
        confirm,
        json,
    })
}

fn parse_proxy(args: &[String]) -> Result<CliCmd, String> {
    let mut json = false;
    let mut clear = false;
    let mut pos = Vec::new();
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            "--clear" => clear = true,
            other if other.starts_with('-') => {
                return Err(format!("unknown option for proxy: {other}"));
            }
            _ => pos.push(a.clone()),
        }
    }
    if clear && !pos.is_empty() {
        return Err("usage: open-audioctl proxy [<URL> | --clear] [--json]".to_owned());
    }
    if pos.len() > 1 {
        return Err("usage: open-audioctl proxy [<URL> | --clear] [--json]".to_owned());
    }
    let action = if clear {
        ProxyAction::Clear
    } else if let Some(url) = pos.into_iter().next() {
        ProxyAction::Set(url)
    } else {
        ProxyAction::Get
    };
    Ok(CliCmd::Proxy { action, json })
}

fn parse_mode_dry_run(args: &[String]) -> Result<CliCmd, String> {
    let mut json = false;
    let mut pos = Vec::new();
    for a in args {
        if a == "--json" {
            json = true;
        } else if a.starts_with('-') {
            return Err(format!("unknown option for mode-dry-run: {a}"));
        } else {
            pos.push(a.clone());
        }
    }
    if pos.len() < 2 || pos.len() > 4 {
        return Err(
            "usage: open-audioctl mode-dry-run <DRIVER> [MODEL] <MODE> [LEVEL] [--json]".to_owned(),
        );
    }
    let driver = pos.remove(0);
    Ok(CliCmd::ModeDryRun {
        driver,
        args: pos,
        json,
    })
}

fn print_usage() {
    println!(
        "Usage:\n  \
         open-audioctl list [--json]\n  \
         open-audioctl session\n  \
         open-audioctl show <ID> [--json]\n  \
         open-audioctl section <ID> <SECTION> [--json]\n  \
         open-audioctl set <ID> <CONTROL> <VALUE_JSON> [--confirm] [--json]\n  \
         open-audioctl invoke <ID> <ACTION> [--option <VALUE>] [--file <PATH>] [--confirm] [--json]\n  \
         open-audioctl refresh [--json]\n  \
         open-audioctl proxy [<URL> | --clear] [--json]\n  \
         open-audioctl models [--json]\n  \
         open-audioctl suggest [--json]\n  \
         open-audioctl mode-dry-run <DRIVER> [MODEL] <MODE> [LEVEL] [--json]"
    );
}

fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = match parse_cli(&raw_args) {
        Ok(c) => c,
        Err(err) => {
            eprintln!("open-audioctl: {err}");
            return ExitCode::from(EXIT_SYNTAX);
        }
    };

    if matches!(cmd, CliCmd::Help) {
        print_usage();
        return ExitCode::SUCCESS;
    }

    // Offline driver subcommands (never touch hardware or require daemon).
    match &cmd {
        CliCmd::Models { json } => {
            let fmt = if *json {
                OutputFormat::Json
            } else {
                OutputFormat::Human
            };
            return run_offline_models(fmt, EXIT_REFUSAL);
        }
        CliCmd::ModeDryRun { driver, args, json } => {
            let fmt = if *json {
                OutputFormat::Json
            } else {
                OutputFormat::Human
            };
            return run_offline_mode_dry_run(driver, args, fmt, EXIT_REFUSAL);
        }
        _ => {}
    }

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("open-audioctl: failed starting async runtime: {err}");
            return ExitCode::from(EXIT_REFUSAL);
        }
    };

    let result = if cmd == CliCmd::Session {
        let result = runtime.block_on(session::run());
        // A pending Tokio stdin read cannot be cancelled when the bus or output pipe closes.
        runtime.shutdown_background();
        result
    } else {
        runtime
            .block_on(run_dbus_command(cmd))
            .map(|output| println!("{output}"))
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("open-audioctl: {err}");
            ExitCode::from(EXIT_REFUSAL)
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "single flat dispatch across all D-Bus CLI subcommands"
)]
async fn run_dbus_command(cmd: CliCmd) -> Result<String, String> {
    match &cmd {
        CliCmd::Set {
            control,
            confirm: false,
            ..
        } => {
            return Err(format!(
                "refusing CLI write to {control:?} without explicit --confirm"
            ));
        }
        CliCmd::Invoke {
            action,
            confirm: false,
            ..
        } => {
            return Err(format!(
                "refusing CLI action {action:?} without explicit --confirm"
            ));
        }
        _ => {}
    }

    let conn = Connection::session()
        .await
        .map_err(|err| format!("failed connecting to session D-Bus: {err}"))?;
    let locale = session_locale();

    match cmd {
        CliCmd::Suggest { json } => {
            let format = if json {
                OutputFormat::Json
            } else {
                OutputFormat::Human
            };
            suggest::run(&conn, format).await
        }
        CliCmd::Refresh { json } => {
            let mgr = manager_proxy(&conn).await?;
            mgr.call::<_, _, ()>("Refresh", &())
                .await
                .map_err(|err| format!("Refresh failed: {err}"))?;
            let devices = fetch_device_list(&conn).await?;
            if json {
                serde_json::to_string_pretty(&serde_json::json!({
                    "refreshed": true,
                    "devices": devices,
                }))
                .map_err(|err| err.to_string())
            } else {
                Ok(format!("Refreshed ({} devices).", devices.len()))
            }
        }
        CliCmd::Proxy { action, json } => {
            let mgr = manager_proxy_uncached(&conn).await?;
            match &action {
                ProxyAction::Get => {}
                ProxyAction::Set(url) => {
                    mgr.call::<_, _, ()>("SetProxy", &(url.as_str(),))
                        .await
                        .map_err(|err| format!("SetProxy failed: {err}"))?;
                }
                ProxyAction::Clear => {
                    mgr.call::<_, _, ()>("SetProxy", &("",))
                        .await
                        .map_err(|err| format!("SetProxy failed: {err}"))?;
                }
            }
            let proxy: String = mgr
                .get_property("Proxy")
                .await
                .map_err(|err| format!("failed querying Manager1.Proxy: {err}"))?;
            if json {
                serde_json::to_string_pretty(&serde_json::json!({ "proxy": proxy }))
                    .map_err(|err| err.to_string())
            } else if proxy.is_empty() {
                match action {
                    ProxyAction::Clear | ProxyAction::Set(_) => Ok("Proxy cleared.".to_owned()),
                    ProxyAction::Get => Ok("No proxy configured.".to_owned()),
                }
            } else {
                Ok(proxy)
            }
        }
        CliCmd::List { json } => {
            let devices = fetch_device_list(&conn).await?;
            if json {
                serde_json::to_string_pretty(&devices).map_err(|err| err.to_string())
            } else if devices.is_empty() {
                Ok("No devices found.".to_owned())
            } else {
                Ok(devices
                    .iter()
                    .map(|d| {
                        format!(
                            "{}\t{}\t{}\t{}\tconnected={}\twritable={}",
                            d.id, d.driver_id, d.display_name, d.address, d.connected, d.writable
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"))
            }
        }
        CliCmd::Show { query, json } => {
            let dev = resolve_device(&conn, &query).await?;
            let proxy = device_proxy(&conn, &dev.object_path).await?;
            let raw: String = proxy
                .call("GetOverview", &(locale.as_str(),))
                .await
                .map_err(|err| format!("GetOverview failed: {err}"))?;
            let snap: DeviceSnapshot = serde_json::from_str(&raw)
                .map_err(|err| format!("invalid DeviceSnapshot JSON: {err}"))?;
            if json {
                serde_json::to_string_pretty(&snap).map_err(|err| err.to_string())
            } else {
                Ok(format_overview_human(&snap))
            }
        }
        CliCmd::Section {
            query,
            section,
            json,
        } => {
            let dev = resolve_device(&conn, &query).await?;
            let proxy = device_proxy(&conn, &dev.object_path).await?;
            let raw: String = proxy
                .call("ReadSection", &(section.as_str(), locale.as_str()))
                .await
                .map_err(|err| format!("ReadSection failed: {err}"))?;
            let sec: SectionSnapshot = serde_json::from_str(&raw)
                .map_err(|err| format!("invalid SectionSnapshot JSON: {err}"))?;
            if json {
                serde_json::to_string_pretty(&sec).map_err(|err| err.to_string())
            } else {
                Ok(format_section_human(&sec))
            }
        }
        CliCmd::Set {
            query,
            control,
            value_json,
            json,
            ..
        } => {
            let dev = resolve_device(&conn, &query).await?;
            let proxy = device_proxy(&conn, &dev.object_path).await?;
            let raw: String = proxy
                .call(
                    "SetControl",
                    &(control.as_str(), value_json.as_str(), true, locale.as_str()),
                )
                .await
                .map_err(|err| format!("SetControl failed: {err}"))?;
            format_snapshot_output(
                &raw,
                if json {
                    OutputFormat::Json
                } else {
                    OutputFormat::Human
                },
            )
        }
        CliCmd::Invoke {
            query,
            action,
            option,
            file,
            json,
            ..
        } => {
            let dev = resolve_device(&conn, &query).await?;
            let proxy = device_proxy(&conn, &dev.object_path).await?;
            let input = ActionInput {
                option,
                local_file: file,
            };
            let args_json =
                serde_json::to_string(&input).map_err(|err| format!("encode args: {err}"))?;
            let raw: String = proxy
                .call(
                    "InvokeAction",
                    &(action.as_str(), args_json.as_str(), true, locale.as_str()),
                )
                .await
                .map_err(|err| format!("InvokeAction failed: {err}"))?;
            format_snapshot_output(
                &raw,
                if json {
                    OutputFormat::Json
                } else {
                    OutputFormat::Human
                },
            )
        }
        CliCmd::Help | CliCmd::Session | CliCmd::Models { .. } | CliCmd::ModeDryRun { .. } => {
            Ok(String::new())
        }
    }
}

async fn manager_proxy(conn: &Connection) -> Result<Proxy<'_>, String> {
    Proxy::new(
        conn,
        DBUS_SERVICE_NAME,
        DBUS_ROOT_PATH,
        DBUS_MANAGER_INTERFACE_V1,
    )
    .await
    .map_err(|err| format!("failed creating Manager1 proxy: {err}"))
}

async fn manager_proxy_uncached(conn: &Connection) -> Result<Proxy<'_>, String> {
    zbus::proxy::Builder::<Proxy<'_>>::new(conn)
        .destination(DBUS_SERVICE_NAME)
        .map_err(|err| format!("invalid Manager1 destination: {err}"))?
        .path(DBUS_ROOT_PATH)
        .map_err(|err| format!("invalid Manager1 path: {err}"))?
        .interface(DBUS_MANAGER_INTERFACE_V1)
        .map_err(|err| format!("invalid Manager1 interface: {err}"))?
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(|err| format!("failed creating Manager1 proxy: {err}"))
}

async fn device_proxy<'a>(conn: &'a Connection, path: &'a str) -> Result<Proxy<'a>, String> {
    Proxy::new(conn, DBUS_SERVICE_NAME, path, DBUS_DEVICE_INTERFACE_V1)
        .await
        .map_err(|err| format!("failed creating Device1 proxy for {path}: {err}"))
}

async fn fetch_device_entry(conn: &Connection, path: &str) -> Option<DeviceListEntry> {
    let props_proxy = Proxy::new(
        conn,
        DBUS_SERVICE_NAME,
        path,
        "org.freedesktop.DBus.Properties",
    )
    .await
    .ok()?;
    let props: HashMap<String, OwnedValue> = props_proxy
        .call("GetAll", &(DBUS_DEVICE_INTERFACE_V1,))
        .await
        .ok()?;
    let id = prop_str(&props, "Id");
    if id.is_empty() {
        return None;
    }
    Some(DeviceListEntry {
        id,
        driver_id: prop_str(&props, "DriverId"),
        kind: prop_str(&props, "Kind"),
        vendor: prop_str(&props, "Vendor"),
        model: prop_str(&props, "Model"),
        display_name: prop_str(&props, "DisplayName"),
        address: prop_str(&props, "Address"),
        connected: prop_bool(&props, "Connected"),
        writable: prop_bool(&props, "Writable"),
        theme_icon: prop_str(&props, "ThemeIcon"),
        asset_id: prop_str(&props, "AssetId"),
        revision: prop_u64(&props, "Revision"),
        object_path: path.to_owned(),
    })
}

fn prop_str(props: &HashMap<String, OwnedValue>, key: &str) -> String {
    props
        .get(key)
        .and_then(|v| <&str>::try_from(v).ok())
        .map_or_default(str::to_owned)
}

fn prop_bool(props: &HashMap<String, OwnedValue>, key: &str) -> bool {
    props
        .get(key)
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false)
}

fn prop_u64(props: &HashMap<String, OwnedValue>, key: &str) -> u64 {
    props
        .get(key)
        .and_then(|v| u64::try_from(v).ok())
        .unwrap_or(0)
}

async fn fetch_device_list(conn: &Connection) -> Result<Vec<DeviceListEntry>, String> {
    let mgr = manager_proxy(conn).await?;
    let paths: Vec<OwnedObjectPath> = mgr
        .get_property("DevicePaths")
        .await
        .map_err(|err| format!("failed querying open-audioctld DevicePaths: {err}"))?;

    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        // Skip objects that vanished between DevicePaths and GetAll rather than aborting list.
        if let Some(entry) = fetch_device_entry(conn, path.as_str()).await {
            out.push(entry);
        }
    }
    Ok(out)
}

fn pick_device<'a>(
    devices: &'a [DeviceListEntry],
    query: &str,
) -> Result<&'a DeviceListEntry, String> {
    if let Some(exact) = devices.iter().find(|d| d.id == query) {
        return Ok(exact);
    }
    let addr_matches: Vec<&DeviceListEntry> = devices
        .iter()
        .filter(|d| d.address.eq_ignore_ascii_case(query))
        .collect();
    if addr_matches.len() == 1 {
        return Ok(addr_matches[0]);
    }
    if addr_matches.len() > 1 {
        return Err(format!("ambiguous device address selector {query:?}"));
    }
    let name_matches: Vec<&DeviceListEntry> = devices
        .iter()
        .filter(|d| d.display_name.eq_ignore_ascii_case(query))
        .collect();
    if name_matches.len() == 1 {
        return Ok(name_matches[0]);
    }
    if name_matches.len() > 1 {
        return Err(format!("ambiguous device name selector {query:?}"));
    }
    Err(format!("device not found: {query:?}"))
}

async fn resolve_device(conn: &Connection, query: &str) -> Result<DeviceListEntry, String> {
    // Fast path: when query is an exact device ID, probe its deterministic D-Bus path directly
    // in a single GetAll call without enumerating every device on the bus.
    let direct_path = device_object_path(query);
    if let Some(entry) = fetch_device_entry(conn, direct_path.as_str()).await
        && entry.id == query
    {
        return Ok(entry);
    }
    let devices = fetch_device_list(conn).await?;
    pick_device(&devices, query).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_all_subcommands_and_rejects_invalid_syntax() {
        assert_eq!(
            parse_cli(&mk_args(&["list", "--json"])),
            Ok(CliCmd::List { json: true })
        );
        assert_eq!(
            parse_cli(&mk_args(&["show", "dev1", "--json"])),
            Ok(CliCmd::Show {
                query: "dev1".to_owned(),
                json: true
            })
        );
        assert_eq!(
            parse_cli(&mk_args(&["section", "dev1", "system.audio", "--json"])),
            Ok(CliCmd::Section {
                query: "dev1".to_owned(),
                section: "system.audio".to_owned(),
                json: true
            })
        );
        assert_eq!(
            parse_cli(&mk_args(&[
                "set",
                "dev1",
                "gain",
                "24",
                "--confirm",
                "--json"
            ])),
            Ok(CliCmd::Set {
                query: "dev1".to_owned(),
                control: "gain".to_owned(),
                value_json: "24".to_owned(),
                confirm: true,
                json: true
            })
        );
        assert_eq!(
            parse_cli(&mk_args(&[
                "invoke",
                "dev1",
                "fw.install",
                "--option",
                "auto",
                "--file",
                "/tmp/fw.bin",
                "--confirm",
                "--json"
            ])),
            Ok(CliCmd::Invoke {
                query: "dev1".to_owned(),
                action: "fw.install".to_owned(),
                option: Some("auto".to_owned()),
                file: Some("/tmp/fw.bin".to_owned()),
                confirm: true,
                json: true
            })
        );
        assert_eq!(
            parse_cli(&mk_args(&[
                "mode-dry-run",
                "sony",
                "wh-1000xm6",
                "ambient",
                "20",
                "--json"
            ])),
            Ok(CliCmd::ModeDryRun {
                driver: "sony".to_owned(),
                args: mk_args(&["wh-1000xm6", "ambient", "20"]),
                json: true
            })
        );

        assert!(parse_cli(&mk_args(&["unknown"])).is_err());
        assert!(parse_cli(&mk_args(&["set", "dev1", "gain", "{bad"])).is_err());
    }

    #[test]
    fn parses_proxy_subcommand_and_rejects_conflicting_flags() {
        assert_eq!(
            parse_cli(&mk_args(&["proxy"])),
            Ok(CliCmd::Proxy {
                action: ProxyAction::Get,
                json: false
            })
        );
        assert_eq!(
            parse_cli(&mk_args(&["proxy", "--json"])),
            Ok(CliCmd::Proxy {
                action: ProxyAction::Get,
                json: true
            })
        );
        assert_eq!(
            parse_cli(&mk_args(&[
                "proxy",
                "socks5h://user:pass@127.0.0.1:1080",
                "--json"
            ])),
            Ok(CliCmd::Proxy {
                action: ProxyAction::Set("socks5h://user:pass@127.0.0.1:1080".to_owned()),
                json: true
            })
        );
        assert_eq!(
            parse_cli(&mk_args(&["proxy", "--clear", "--json"])),
            Ok(CliCmd::Proxy {
                action: ProxyAction::Clear,
                json: true
            })
        );

        assert!(parse_cli(&mk_args(&["proxy", "http://127.0.0.1:8080", "--clear"])).is_err());
        assert!(parse_cli(&mk_args(&["proxy", "a", "b"])).is_err());
        assert!(parse_cli(&mk_args(&["proxy", "--unknown"])).is_err());
    }

    #[test]
    fn device_selector_resolves_exact_id_unique_address_or_name_and_rejects_ambiguity() {
        let entry = |id: &str, addr: &str, name: &str| DeviceListEntry {
            id: id.to_owned(),
            driver_id: "test".to_owned(),
            kind: "headphones".to_owned(),
            vendor: "test".to_owned(),
            model: "m".to_owned(),
            display_name: name.to_owned(),
            address: addr.to_owned(),
            connected: true,
            writable: true,
            theme_icon: "audio-headphones".to_owned(),
            asset_id: String::new(),
            revision: 1,
            object_path: "/io/github/open_audioctl/devices/d00".to_owned(),
        };
        let list = vec![
            entry("id-1", "AA:BB:CC:DD:EE:01", "Shared Name"),
            entry("id-2", "AA:BB:CC:DD:EE:02", "Shared Name"),
        ];
        assert_eq!(pick_device(&list, "id-1").expect("by id").id, "id-1");
        assert_eq!(
            pick_device(&list, "aa:bb:cc:dd:ee:02").expect("by addr").id,
            "id-2"
        );
        assert!(pick_device(&list, "Shared Name").is_err());
        assert!(pick_device(&list, "missing").is_err());
    }
}
