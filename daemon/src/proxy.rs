//! Outbound proxy URL validation, credential redaction, and `daemon.toml` persistence.

use std::fmt;
use std::fs::{DirBuilder, OpenOptions, Permissions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use open_audioctl_contract::{ContractError, ContractErrorCode};
use open_audioctl_transport::proxy::parse_proxy_url;
pub use open_audioctl_transport::proxy::{OPEN_AUDIOCTL_PROXY_ENV, redact_proxy_url};
use serde::Deserialize;

/// Explicit startup CLI `--proxy` override state.
#[derive(Clone, PartialEq, Eq, Default)]
pub enum ProxyOverride {
    /// `--proxy` was not passed; fall back to `OPEN_AUDIOCTL_PROXY` and `daemon.toml`.
    #[default]
    Unset,
    /// `--proxy ""` was passed; explicitly disable proxying regardless of env or `daemon.toml`.
    Disabled,
    /// `--proxy <URL>` was passed with a validated outbound proxy URL.
    Url(String),
}

impl fmt::Debug for ProxyOverride {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unset => f.write_str("Unset"),
            Self::Disabled => f.write_str("Disabled"),
            Self::Url(url) => f.debug_tuple("Url").field(&redact_proxy_url(url)).finish(),
        }
    }
}

static NEXT_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Default, Deserialize)]
struct DaemonTomlFile {
    #[serde(default)]
    proxy: Option<String>,
    #[serde(default)]
    network: Option<NetworkSection>,
}

#[derive(Debug, Default, Deserialize)]
struct NetworkSection {
    #[serde(default)]
    proxy: Option<String>,
}

/// Validate a non-empty outbound proxy URL and return its normalized trimmed form.
///
/// Accepted schemes are `http://`, `https://`, `socks5://`, and `socks5h://` with a non-empty
/// host, optional valid port (`1..=65535`), and no internal whitespace or control characters.
/// Error messages never include raw credentials or the raw input string.
///
/// # Errors
///
/// Returns [`ContractErrorCode::InvalidArgs`] if `raw` is empty, contains control characters or
/// internal whitespace, uses an unsupported scheme, or lacks a valid host/port.
pub fn validate_proxy_url(raw: &str) -> Result<String, ContractError> {
    let parsed = parse_proxy_url(raw).map_err(|_| {
        ContractError::invalid_args(
            "invalid proxy URL: expected http://, https://, socks5://, or socks5h:// with a valid host",
        )
    })?;
    if parsed.scheme.bytes().any(|b| b.is_ascii_uppercase()) {
        let rest = &parsed.raw[parsed.scheme.len()..];
        Ok(format!("{}{rest}", parsed.scheme.to_ascii_lowercase()))
    } else {
        Ok(parsed.raw.to_owned())
    }
}

/// Parse a proxy setting where an empty (or space-only) string clears the proxy (`Ok(None)`)
/// and any non-empty string must satisfy [`validate_proxy_url`].
///
/// # Errors
///
/// Returns [`ContractErrorCode::InvalidArgs`] if `raw` contains control characters or is an
/// invalid non-empty proxy URL.
pub fn parse_proxy_setting(raw: &str) -> Result<Option<String>, ContractError> {
    if raw.chars().any(char::is_control) {
        return Err(ContractError::invalid_args(
            "invalid proxy URL: control characters are not allowed",
        ));
    }
    if raw.trim().is_empty() {
        return Ok(None);
    }
    validate_proxy_url(raw).map(Some)
}

/// Resolve the default `$XDG_CONFIG_HOME/open-audioctl/daemon.toml` path
/// (falling back to `$HOME/.config/open-audioctl/daemon.toml`).
#[must_use]
pub fn default_daemon_config_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
        && !xdg.trim().is_empty()
    {
        return Some(PathBuf::from(xdg).join("open-audioctl").join("daemon.toml"));
    }
    std::env::var("HOME")
        .ok()
        .filter(|h| !h.trim().is_empty())
        .map(|h| PathBuf::from(h).join(".config/open-audioctl/daemon.toml"))
}

/// Load and validate the persisted proxy URL from `daemon.toml`.
///
/// Supports both `[network] proxy = "..."` and top-level `proxy = "..."`. Missing, empty,
/// malformed, or invalid entries return `None` without ever logging raw credentials.
#[must_use]
pub fn load_proxy_from_file(path: &Path) -> Option<String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            eprintln!("open-audioctld: failed reading {}: {err}", path.display());
            return None;
        }
    };

    let Ok(parsed) = toml::from_str::<DaemonTomlFile>(&raw) else {
        eprintln!(
            "open-audioctld: ignoring malformed daemon config {}",
            path.display()
        );
        return None;
    };

    let configured = parsed.network.and_then(|n| n.proxy).or(parsed.proxy);
    let raw_proxy = configured?;
    if raw_proxy.trim().is_empty() {
        return None;
    }
    if let Ok(url) = validate_proxy_url(&raw_proxy) {
        Some(url)
    } else {
        eprintln!(
            "open-audioctld: ignoring invalid proxy setting in {}",
            path.display()
        );
        None
    }
}

/// Atomically persist or clear the proxy URL in `daemon.toml` with strict `0700` directory and
/// `0600` file permissions.
///
/// # Errors
///
/// Returns [`ContractErrorCode::InvalidArgs`] if `proxy` is `Some` and invalid, or
/// [`ContractErrorCode::InternalError`] if writing or renaming the file fails.
pub fn save_proxy_to_file(path: &Path, proxy: Option<&str>) -> Result<(), ContractError> {
    let validated = match proxy {
        Some(raw) => Some(validate_proxy_url(raw)?),
        None => None,
    };

    let mut table = load_existing_table(path);
    table.remove("proxy");

    if let Some(url) = validated {
        set_network_proxy(&mut table, url);
        write_table_atomic(path, &table)
    } else {
        if let Some(toml::Value::Table(network)) = table.get_mut("network") {
            network.remove("proxy");
            if network.is_empty() {
                table.remove("network");
            }
        }
        if table.is_empty() {
            match std::fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(ContractError::new(
                    ContractErrorCode::InternalError,
                    format!("failed removing cleared daemon config: {err}"),
                )),
            }
        } else {
            write_table_atomic(path, &table)
        }
    }
}

/// Resolve the effective startup proxy following precedence:
/// CLI `--proxy` > `OPEN_AUDIOCTL_PROXY` env var > `daemon.toml`.
#[must_use]
pub fn resolve_startup_proxy(
    cli_proxy: &ProxyOverride,
    config_path: Option<&Path>,
) -> Option<String> {
    resolve_startup_proxy_with(cli_proxy, config_path, |key| std::env::var(key).ok())
}

fn resolve_startup_proxy_with(
    cli_proxy: &ProxyOverride,
    config_path: Option<&Path>,
    read_env: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    match cli_proxy {
        ProxyOverride::Url(raw) => return validate_proxy_url(raw).ok(),
        ProxyOverride::Disabled => return None,
        ProxyOverride::Unset => {}
    }
    if let Some(raw_env) = read_env(OPEN_AUDIOCTL_PROXY_ENV)
        && !raw_env.trim().is_empty()
    {
        return if let Ok(url) = validate_proxy_url(&raw_env) {
            Some(url)
        } else {
            eprintln!(
                "open-audioctld: ignoring invalid {OPEN_AUDIOCTL_PROXY_ENV} environment variable"
            );
            None
        };
    }
    config_path.and_then(load_proxy_from_file)
}

fn load_existing_table(path: &Path) -> toml::Table {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| toml::from_str::<toml::Table>(&raw).ok())
        .unwrap_or_default()
}

fn set_network_proxy(table: &mut toml::Table, url: String) {
    if let Some(toml::Value::Table(network)) = table.get_mut("network") {
        network.insert("proxy".to_owned(), toml::Value::String(url));
    } else {
        let mut network = toml::Table::new();
        network.insert("proxy".to_owned(), toml::Value::String(url));
        table.insert("network".to_owned(), toml::Value::Table(network));
    }
}

fn remove_temp_file(path: &Path) {
    if let Err(err) = std::fs::remove_file(path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "open-audioctld: failed removing temp daemon config {}: {err}",
            path.display()
        );
    }
}

fn write_table_atomic(path: &Path, table: &toml::Table) -> Result<(), ContractError> {
    if let Some(parent) = path.parent() {
        let existed = parent.exists();
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .map_err(|err| {
                ContractError::new(
                    ContractErrorCode::InternalError,
                    format!("failed creating daemon config dir: {err}"),
                )
            })?;
        if !existed {
            std::fs::set_permissions(parent, Permissions::from_mode(0o700)).map_err(|err| {
                ContractError::new(
                    ContractErrorCode::InternalError,
                    format!("failed setting daemon config dir permissions: {err}"),
                )
            })?;
        }
    }

    let serialized = toml::to_string_pretty(table).map_err(|err| {
        ContractError::new(
            ContractErrorCode::InternalError,
            format!("failed serializing daemon config: {err}"),
        )
    })?;

    let seq = NEXT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("toml.tmp.{}.{seq}", std::process::id()));
    let write_res = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut file| file.write_all(serialized.as_bytes()));
    if let Err(err) = write_res {
        remove_temp_file(&tmp);
        return Err(ContractError::new(
            ContractErrorCode::InternalError,
            format!("failed writing daemon config temp file: {err}"),
        ));
    }
    if let Err(err) = std::fs::set_permissions(&tmp, Permissions::from_mode(0o600)) {
        remove_temp_file(&tmp);
        return Err(ContractError::new(
            ContractErrorCode::InternalError,
            format!("failed setting daemon config temp permissions: {err}"),
        ));
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        remove_temp_file(&tmp);
        return Err(ContractError::new(
            ContractErrorCode::InternalError,
            format!("failed committing daemon config file: {err}"),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "open-audioctl-proxy-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn validates_supported_proxy_urls_and_rejects_malformed_inputs() {
        for valid in [
            "http://127.0.0.1:8080",
            "https://proxy.example.com:443",
            "socks5://127.0.0.1:1080",
            "socks5h://alice:s3cr3t@127.0.0.1:1080",
            "socks5h://[::1]:1080",
            "http://proxy.local/",
            " http://127.0.0.1:8080 ",
        ] {
            assert_eq!(
                validate_proxy_url(valid).expect("valid proxy URL"),
                valid.trim()
            );
        }
        assert_eq!(
            validate_proxy_url("HTTP://proxy.local:8080").expect("uppercase scheme"),
            "http://proxy.local:8080"
        );
        assert_eq!(parse_proxy_setting("").expect("empty clears"), None);
        assert_eq!(parse_proxy_setting("   ").expect("spaces clear"), None);

        for invalid in [
            "",
            "   ",
            "127.0.0.1:8080",
            "ftp://127.0.0.1:21",
            "socks4://127.0.0.1:1080",
            "http://",
            "http://:8080",
            "http://user:pass@",
            "http://user:pass@:8080",
            "http://bad host:8080",
            "http://127.0.0.1:8080\r\n",
            "http://127.0.0.1:0",
            "http://127.0.0.1:99999",
            "http://127.0.0.1:abc",
            "http://127.0.0.1:",
            "http://[::1",
            "http://[not-ipv6]:8080",
            "http://127.0.0.1\\@evil.com",
        ] {
            let err = validate_proxy_url(invalid).expect_err(&format!("must reject {invalid:?}"));
            assert_eq!(err.code, ContractErrorCode::InvalidArgs);
            assert!(
                !err.message.contains("pass"),
                "error message must never leak credentials: {}",
                err.message
            );
        }
        assert!(parse_proxy_setting("http://127.0.0.1:8080\n").is_err());
    }

    #[test]
    fn redacts_proxy_userinfo_without_leaking_credentials() {
        assert_eq!(
            redact_proxy_url("socks5h://alice:s3cr3t@127.0.0.1:1080"),
            "socks5h://[redacted]@127.0.0.1:1080"
        );
        assert_eq!(
            redact_proxy_url("http://user:p@ss@proxy.local:8080/path"),
            "http://[redacted]@proxy.local:8080/path"
        );
        assert_eq!(
            redact_proxy_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080"
        );
        assert_eq!(redact_proxy_url(""), "");
        assert_eq!(redact_proxy_url("raw-secret-no-scheme"), "[redacted]");
        assert_eq!(
            redact_proxy_url("http://alice:s3cr3t@127.0.0.1:8080\n"),
            "[redacted]"
        );
        let override_dbg = format!(
            "{:?}",
            ProxyOverride::Url("socks5h://alice:s3cr3t@127.0.0.1:1080".to_owned())
        );
        assert!(override_dbg.contains("[redacted]@127.0.0.1:1080"));
        assert!(!override_dbg.contains("alice"));
        assert!(!override_dbg.contains("s3cr3t"));
    }

    #[test]
    fn persists_daemon_toml_atomically_with_private_permissions_and_clears_cleanly() {
        let root = temp_dir("persist");
        let cfg_dir = root.join("open-audioctl");
        let cfg_file = cfg_dir.join("daemon.toml");

        assert_eq!(load_proxy_from_file(&cfg_file), None);

        save_proxy_to_file(&cfg_file, Some("socks5h://alice:s3cr3t@127.0.0.1:1080"))
            .expect("save proxy");

        let dir_mode = std::fs::metadata(&cfg_dir)
            .expect("stat dir")
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&cfg_file)
            .expect("stat file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);

        assert_eq!(
            load_proxy_from_file(&cfg_file).as_deref(),
            Some("socks5h://alice:s3cr3t@127.0.0.1:1080")
        );

        // Clearing removes the empty daemon.toml cleanly.
        save_proxy_to_file(&cfg_file, None).expect("clear proxy");
        assert!(!cfg_file.exists());
        assert_eq!(load_proxy_from_file(&cfg_file), None);

        // Also supports hand-edited top-level `proxy = "..."`.
        std::fs::write(&cfg_file, "proxy = \"http://127.0.0.1:8118\"\n").expect("write top-level");
        assert_eq!(
            load_proxy_from_file(&cfg_file).as_deref(),
            Some("http://127.0.0.1:8118")
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn startup_proxy_precedence_prefers_cli_then_env_then_file() {
        let root = temp_dir("precedence");
        let cfg_file = root.join("open-audioctl/daemon.toml");
        save_proxy_to_file(&cfg_file, Some("http://file.proxy:8080")).expect("save file");

        // File only
        assert_eq!(
            resolve_startup_proxy_with(&ProxyOverride::Unset, Some(&cfg_file), |_| None).as_deref(),
            Some("http://file.proxy:8080")
        );
        // Env overrides file
        assert_eq!(
            resolve_startup_proxy_with(&ProxyOverride::Unset, Some(&cfg_file), |k| {
                (k == OPEN_AUDIOCTL_PROXY_ENV).then(|| "socks5h://env.proxy:1080".to_owned())
            })
            .as_deref(),
            Some("socks5h://env.proxy:1080")
        );
        // Empty env falls through to file
        assert_eq!(
            resolve_startup_proxy_with(&ProxyOverride::Unset, Some(&cfg_file), |k| {
                (k == OPEN_AUDIOCTL_PROXY_ENV).then(|| "   ".to_owned())
            })
            .as_deref(),
            Some("http://file.proxy:8080")
        );
        // Invalid env returns None instead of silently leaking/using a different proxy
        assert_eq!(
            resolve_startup_proxy_with(&ProxyOverride::Unset, Some(&cfg_file), |k| {
                (k == OPEN_AUDIOCTL_PROXY_ENV).then(|| "ftp://bad:21".to_owned())
            }),
            None
        );
        // CLI overrides env and file
        assert_eq!(
            resolve_startup_proxy_with(
                &ProxyOverride::Url("https://cli.proxy:8443".to_owned()),
                Some(&cfg_file),
                |_| Some("socks5h://env.proxy:1080".to_owned()),
            )
            .as_deref(),
            Some("https://cli.proxy:8443")
        );
        // CLI `--proxy ""` disables proxy despite env and file
        assert_eq!(
            resolve_startup_proxy_with(&ProxyOverride::Disabled, Some(&cfg_file), |_| {
                Some("socks5h://env.proxy:1080".to_owned())
            }),
            None
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
