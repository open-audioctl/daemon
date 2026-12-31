//! Entrypoint for the `open-audioctld` session daemon.

use std::path::PathBuf;
use std::process::ExitCode;

use open_audioctl_daemon::proxy::{ProxyOverride, parse_proxy_setting, redact_proxy_url};
use open_audioctl_daemon::{default_config_with_proxy, run_daemon, run_once};
use tokio::sync::watch;

struct CliOptions {
    once: bool,
    fixture_dir: Option<PathBuf>,
    cli_proxy: ProxyOverride,
    show_help: bool,
}

fn parse_args(args: &[String]) -> Result<CliOptions, String> {
    let mut opts = CliOptions {
        once: false,
        fixture_dir: None,
        cli_proxy: ProxyOverride::Unset,
        show_help: false,
    };
    let mut idx = 0;
    while idx < args.len() {
        match args[idx].as_str() {
            "--once" => {
                opts.once = true;
                idx += 1;
            }
            "--help" | "-h" => {
                opts.show_help = true;
                idx += 1;
            }
            "--fixture-dir" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--fixture-dir requires a directory path".to_owned());
                };
                if val.trim().is_empty() {
                    return Err("--fixture-dir path must not be empty".to_owned());
                }
                opts.fixture_dir = Some(PathBuf::from(val));
                idx += 2;
            }
            other if other.starts_with("--fixture-dir=") => {
                let val = &other["--fixture-dir=".len()..];
                if val.trim().is_empty() {
                    return Err("--fixture-dir path must not be empty".to_owned());
                }
                opts.fixture_dir = Some(PathBuf::from(val));
                idx += 1;
            }
            "--proxy" => {
                let Some(val) = args.get(idx + 1) else {
                    return Err("--proxy requires a proxy URL".to_owned());
                };
                opts.cli_proxy = parse_cli_proxy_flag(val)?;
                idx += 2;
            }
            other if other.starts_with("--proxy=") => {
                let val = &other["--proxy=".len()..];
                opts.cli_proxy = parse_cli_proxy_flag(val)?;
                idx += 1;
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }
    Ok(opts)
}

fn parse_cli_proxy_flag(val: &str) -> Result<ProxyOverride, String> {
    match parse_proxy_setting(val) {
        Ok(Some(url)) => Ok(ProxyOverride::Url(url)),
        Ok(None) => Ok(ProxyOverride::Disabled),
        Err(err) => Err(format!(
            "invalid --proxy value ({}): {}",
            redact_proxy_url(val),
            err.message
        )),
    }
}

fn print_usage() {
    println!(
        "Usage: open-audioctld [--once] [--fixture-dir <DIR>] [--proxy <URL>]\n\n\
         Options:\n  \
           --once               Run one discovery/probe cycle, print JSON, and exit\n  \
           --fixture-dir <DIR>  Use isolated fixture candidates and audio state (no host I/O)\n  \
           --proxy <URL>        Override outbound proxy URL for drivers (empty clears)\n  \
           -h, --help           Show this help message"
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Ok(o) => o,
        Err(err) => {
            eprintln!("open-audioctld: {err}");
            eprintln!("Run `open-audioctld --help` for usage.");
            return ExitCode::from(2);
        }
    };
    if opts.show_help {
        print_usage();
        return ExitCode::SUCCESS;
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("open-audioctld: failed to start async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };

    let config = default_config_with_proxy(opts.fixture_dir, &opts.cli_proxy);

    if opts.once {
        let devices = runtime.block_on(run_once(config));
        match serde_json::to_string_pretty(&devices) {
            Ok(json) => {
                println!("{json}");
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                eprintln!("open-audioctld: failed serializing discovery output: {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    let result = runtime.block_on(async move {
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            wait_for_shutdown_signal().await;
            if tx.send(true).is_err() {
                // Daemon loop already exited.
            }
        });
        run_daemon(config, rx).await
    });

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("open-audioctld: fatal D-Bus error: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn wait_for_shutdown_signal() {
    let ctrl_c = tokio::signal::ctrl_c();
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut sigterm) => {
            tokio::select! {
                _ = ctrl_c => {}
                _ = sigterm.recv() => {}
            }
        }
        Err(_) => {
            let _ = ctrl_c.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_proxy_flag_and_redacts_invalid_errors() {
        let ok = parse_args(&mk(&["--proxy", "socks5h://u:p@127.0.0.1:1080"])).expect("valid");
        assert_eq!(
            ok.cli_proxy,
            ProxyOverride::Url("socks5h://u:p@127.0.0.1:1080".to_owned())
        );

        let ok_eq = parse_args(&mk(&["--proxy=http://127.0.0.1:8080"])).expect("valid =");
        assert_eq!(
            ok_eq.cli_proxy,
            ProxyOverride::Url("http://127.0.0.1:8080".to_owned())
        );

        let cleared = parse_args(&mk(&["--proxy", ""])).expect("empty clears");
        assert_eq!(cleared.cli_proxy, ProxyOverride::Disabled);

        let err = parse_args(&mk(&["--proxy=ftp://alice:SuperSecret@127.0.0.1:21"]))
            .err()
            .expect("invalid scheme");
        assert!(err.contains("[redacted]@127.0.0.1:21"), "err={err}");
        assert!(!err.contains("SuperSecret"), "must not leak secret: {err}");
    }
}
