//! Human-readable formatting and verified offline driver subcommands (`models`, `mode-dry-run`).

use std::process::{Command, ExitCode};

use open_audioctl_contract::{ControlPayload, DeviceSnapshot, SectionSnapshot, Snapshot};
use open_audioctl_daemon::registry::ManifestRegistry;
use serde_json::Value;

/// Output mode for CLI responses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// Human-readable text summary.
    Human,
    /// Structured JSON on stdout.
    Json,
}

/// Format a [`Snapshot`] JSON string for stdout.
pub fn format_snapshot_output(raw: &str, format: OutputFormat) -> Result<String, String> {
    let snap: Snapshot =
        serde_json::from_str(raw).map_err(|err| format!("invalid Snapshot JSON: {err}"))?;
    match format {
        OutputFormat::Json => serde_json::to_string_pretty(&snap).map_err(|err| err.to_string()),
        OutputFormat::Human => match snap {
            Snapshot::Overview(ov) => Ok(format_overview_human(&ov)),
            Snapshot::Section(sec) => Ok(format_section_human(&sec)),
        },
    }
}

/// Format a [`DeviceSnapshot`] for human-readable stdout, including Notice actions.
#[must_use]
pub fn format_overview_human(snap: &DeviceSnapshot) -> String {
    let mut lines = vec![format!(
        "{} ({}) [driver={}, addr={}, connected={}, writable={}]",
        snap.device.display_name,
        snap.device.id,
        snap.device.driver_id,
        snap.device.address,
        snap.connected,
        snap.writable
    )];
    if let Some(sub) = &snap.subtitle {
        lines.push(format!("  Subtitle: {sub}"));
    }
    if !snap.metrics.is_empty() {
        let m: Vec<String> = snap
            .metrics
            .iter()
            .map(|m| format!("{}={}", m.short_label, m.value_text))
            .collect();
        lines.push(format!("  Metrics: {}", m.join(", ")));
    }
    if !snap.quick_controls.is_empty() {
        lines.push("  Quick controls:".to_owned());
        for c in &snap.quick_controls {
            lines.push(format!(
                "    - {} ({}): writable={}",
                c.id, c.label, c.writable
            ));
        }
    }
    if !snap.notices.is_empty() {
        lines.push("  Notices:".to_owned());
        for n in &snap.notices {
            lines.push(format!("    - [{}] {}", n.id, n.text));
            for a in &n.actions {
                if let Some(act_id) = &a.action_id {
                    lines.push(format!("        action: {act_id} ({})", a.label));
                } else if let Some(sec_id) = &a.section_id {
                    lines.push(format!("        section: {sec_id} ({})", a.label));
                }
            }
        }
    }
    if !snap.sections.is_empty() {
        lines.push("  Sections:".to_owned());
        for s in &snap.sections {
            lines.push(format!("    - {} ({}): {}", s.id, s.title, s.subtitle));
        }
    }
    lines.join("\n")
}

/// Format a [`SectionSnapshot`] for human-readable stdout.
#[must_use]
pub fn format_section_human(sec: &SectionSnapshot) -> String {
    let mut lines = vec![format!("Section {} on {}", sec.section_id, sec.device_id)];
    for n in &sec.notices {
        lines.push(format!("  Notice [{}]: {}", n.id, n.text));
        for a in &n.actions {
            if let Some(act_id) = &a.action_id {
                lines.push(format!("    action: {act_id} ({})", a.label));
            } else if let Some(sec_id) = &a.section_id {
                lines.push(format!("    section: {sec_id} ({})", a.label));
            }
        }
    }
    for g in &sec.groups {
        lines.push(format!("  Group: {}", g.title.as_deref().unwrap_or(&g.id)));
        for c in &g.controls {
            let summary = match &c.payload {
                ControlPayload::Toggle { value } => format!("toggle={value}"),
                ControlPayload::Choice { value, .. } => format!("choice={value}"),
                ControlPayload::Range {
                    value, min, max, ..
                } => {
                    format!("range={value} [{min}..{max}]")
                }
                ControlPayload::Curve {
                    revision, bands, ..
                } => {
                    format!("curve(rev={revision}, bands={})", bands.len())
                }
                ControlPayload::Action { button_label, .. } => {
                    format!("action({button_label})")
                }
                ControlPayload::Progress {
                    state,
                    step_text,
                    percent,
                    ..
                } => format!("progress({state:?} {percent}%: {step_text})"),
                ControlPayload::Text { value, .. } => format!("text={value}"),
                _ => "control".to_owned(),
            };
            lines.push(format!(
                "    - {} ({}): {summary} [writable={}]",
                c.id, c.label, c.writable
            ));
        }
    }
    lines.join("\n")
}

/// Run `models --json` across all verified installed driver manifests without opening sessions.
pub fn run_offline_models(format: OutputFormat, refusal_code: u8) -> ExitCode {
    let registry = ManifestRegistry::system_default();
    let snap = registry.scan();
    let mut all_models: Vec<Value> = Vec::new();

    for (driver_id, installed) in &snap.drivers {
        match Command::new(&installed.canonical_exec)
            .args(["models", "--json"])
            .output()
        {
            Ok(out) if out.status.success() => match serde_json::from_slice::<Value>(&out.stdout) {
                Ok(Value::Array(items)) => all_models.extend(items),
                Ok(other) => all_models.push(other),
                Err(err) => {
                    eprintln!("open-audioctl: invalid models JSON from {driver_id}: {err}");
                }
            },
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                eprintln!(
                    "open-audioctl: driver {driver_id} models failed: {}",
                    stderr.trim()
                );
            }
            Err(err) => {
                eprintln!("open-audioctl: failed running driver {driver_id}: {err}");
            }
        }
    }

    match format {
        OutputFormat::Json => match serde_json::to_string_pretty(&all_models) {
            Ok(s) => {
                println!("{s}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("open-audioctl: failed formatting models JSON: {err}");
                ExitCode::from(refusal_code)
            }
        },
        OutputFormat::Human => {
            if all_models.is_empty() {
                println!("No models reported by installed drivers.");
            } else {
                for item in &all_models {
                    println!("{item}");
                }
            }
            ExitCode::SUCCESS
        }
    }
}

/// Run `<driver> mode-dry-run [MODEL] <MODE> [LEVEL] [--json]` offline via verified manifest.
pub fn run_offline_mode_dry_run(
    driver: &str,
    args: &[String],
    format: OutputFormat,
    refusal_code: u8,
) -> ExitCode {
    let registry = ManifestRegistry::system_default();
    let snap = registry.scan();
    let Some(installed) = snap.drivers.get(driver) else {
        eprintln!("open-audioctl: driver {driver:?} is not installed");
        return ExitCode::from(refusal_code);
    };

    let mut cmd = Command::new(&installed.canonical_exec);
    cmd.arg("mode-dry-run");
    cmd.args(args);
    if format == OutputFormat::Json {
        cmd.arg("--json");
    }

    match cmd.output() {
        Ok(out) => {
            if !out.stderr.is_empty() {
                eprint!("{}", String::from_utf8_lossy(&out.stderr));
            }
            if out.status.success() {
                print!("{}", String::from_utf8_lossy(&out.stdout));
                ExitCode::SUCCESS
            } else {
                ExitCode::from(normalize_driver_exit_code(out.status.code(), refusal_code))
            }
        }
        Err(err) => {
            eprintln!("open-audioctl: failed executing driver {driver}: {err}");
            ExitCode::from(refusal_code)
        }
    }
}

fn normalize_driver_exit_code(raw: Option<i32>, refusal_code: u8) -> u8 {
    match raw {
        Some(0) => 0,
        Some(2) => 2,
        _ => refusal_code,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_offline_driver_exit_codes_to_0_1_or_2() {
        assert_eq!(normalize_driver_exit_code(Some(0), 1), 0);
        assert_eq!(normalize_driver_exit_code(Some(1), 1), 1);
        assert_eq!(normalize_driver_exit_code(Some(2), 1), 2);
        assert_eq!(normalize_driver_exit_code(Some(42), 1), 1);
        assert_eq!(normalize_driver_exit_code(Some(127), 1), 1);
        assert_eq!(normalize_driver_exit_code(None, 1), 1);
    }
}
