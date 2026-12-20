mod etp_server;
mod http_server;
mod runtime;
mod security;
#[cfg(windows)]
mod win_service;

use crate::runtime::{ServiceConfig, run_service_runtime};
use ntfs_core::UsnCancelHandle;
use std::path::PathBuf;
use std::sync::OnceLock;
use tracing_subscriber::EnvFilter;

static CONSOLE_CANCEL: OnceLock<UsnCancelHandle> = OnceLock::new();

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return;
    }

    let res = match args[0].as_str() {
        "--service" => parse_config(&args[1..]).and_then(|cfg| {
            #[cfg(windows)]
            {
                win_service::run_as_windows_service(cfg)
            }
            #[cfg(not(windows))]
            {
                let _ = cfg;
                Err("Windows Service mode is only supported on Windows".into())
            }
        }),
        "console" => run_console(&args[1..]),
        "install" => parse_config(&args[1..]).and_then(|cfg| {
            #[cfg(windows)]
            {
                win_service::install_service(&cfg).map(|()| {
                    println!(
                        "Installed Windows Service '{}' (auto-start). Run `everything-svc start` to launch.",
                        win_service::SERVICE_NAME
                    );
                })
            }
            #[cfg(not(windows))]
            {
                let _ = cfg;
                Err("Windows Service install is only supported on Windows".into())
            }
        }),
        "uninstall" => {
            #[cfg(windows)]
            {
                win_service::uninstall_service().map(|()| {
                    println!("Uninstalled Windows Service '{}'.", win_service::SERVICE_NAME);
                })
            }
            #[cfg(not(windows))]
            {
                Err("Windows only".into())
            }
        }
        "start" => {
            #[cfg(windows)]
            {
                win_service::start_service().map(|()| {
                    println!("Started Windows Service '{}'.", win_service::SERVICE_NAME);
                })
            }
            #[cfg(not(windows))]
            {
                Err("Windows only".into())
            }
        }
        "stop" => {
            #[cfg(windows)]
            {
                win_service::stop_service().map(|()| {
                    println!("Stopped Windows Service '{}'.", win_service::SERVICE_NAME);
                })
            }
            #[cfg(not(windows))]
            {
                Err("Windows only".into())
            }
        }
        "status" => {
            #[cfg(windows)]
            {
                win_service::query_service_status().map(|st| {
                    println!("Service '{}': {st}", win_service::SERVICE_NAME);
                })
            }
            #[cfg(not(windows))]
            {
                Err("Windows only".into())
            }
        }
        other => Err(format!(
            "unknown command '{other}'. Run `everything-svc --help`."
        )),
    };

    if let Err(msg) = res {
        eprintln!("error: {msg}");
        std::process::exit(1);
    }
}

fn print_usage() {
    println!(
        r#"everything-svc — Rust Everything Background Indexing Service, HTTP & ETP/FTP Server

USAGE:
  everything-svc install [--http 127.0.0.1:8080] [--http-auth user:pass] [--http-download]
                         [--http-cors <origin>] [--etp 127.0.0.1:2121] [--etp-auth user:pass]
                         [--cache-dir <dir>] [--pipe <name>] [--folder <path>]... [--efu <file.efu>]...
                                                   Register LocalSystem Windows Service (Admin)
  everything-svc uninstall                         Stop and remove Windows Service (Admin)
  everything-svc start | stop | status             Manage installed Windows Service
  everything-svc console [--http 127.0.0.1:8080] [--http-auth user:pass] [--http-download]
                         [--http-cors <origin>] [--etp 127.0.0.1:2121] [--etp-auth user:pass]
                         [--auth-file <path>] [--cache-dir <dir>] [--pipe <name>]
                         [--folder <path>]... [--efu <file.efu>]...
                                                   Run foreground server in terminal (Ctrl+C to flush & exit)"#
    );
}

fn parse_auth_pair(flag: &str, pair: &str) -> Result<(String, String), String> {
    if pair.contains(['\r', '\n', '\0']) {
        return Err(format!("{flag} value must not contain control characters"));
    }
    let Some((u, p)) = pair.split_once(':') else {
        return Err(format!(
            "{flag} requires 'user:pass' format (missing ':' separator)"
        ));
    };
    if u.is_empty() {
        return Err(format!("{flag} username must not be empty"));
    }
    Ok((u.to_string(), p.to_string()))
}

fn parse_config(args: &[String]) -> Result<ServiceConfig, String> {
    let mut cfg = ServiceConfig::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--http" => {
                i += 1;
                let addr = args.get(i).ok_or("--http requires <host:port>")?;
                cfg.http_bind = Some(addr.clone());
            }
            "--http-auth" => {
                i += 1;
                let pair = args.get(i).ok_or("--http-auth requires user:pass")?;
                cfg.http_auth = Some(parse_auth_pair("--http-auth", pair)?);
            }
            "--http-download" => {
                cfg.http_download = true;
            }
            "--http-cors" => {
                i += 1;
                let origin = args.get(i).ok_or("--http-cors requires an origin value")?;
                if origin.contains(['\r', '\n', '\0']) {
                    return Err("--http-cors must not contain control characters".into());
                }
                cfg.http_cors = Some(origin.clone());
            }
            "--etp" => {
                i += 1;
                let addr = args.get(i).ok_or("--etp requires <host:port>")?;
                cfg.etp_bind = Some(addr.clone());
            }
            "--etp-auth" => {
                i += 1;
                let pair = args.get(i).ok_or("--etp-auth requires user:pass")?;
                cfg.etp_auth = Some(parse_auth_pair("--etp-auth", pair)?);
            }
            "--auth-file" => {
                i += 1;
                let path = args.get(i).ok_or("--auth-file requires a file path")?;
                cfg.auth_file = Some(PathBuf::from(path));
            }
            "--cache-dir" => {
                i += 1;
                let dir = args.get(i).ok_or("--cache-dir requires a directory path")?;
                cfg.cache_dir = PathBuf::from(dir);
            }
            "--folder" => {
                i += 1;
                let path = args.get(i).ok_or("--folder requires a directory path")?;
                cfg.extra_folders.push(PathBuf::from(path));
            }
            "--efu" => {
                i += 1;
                let path = args.get(i).ok_or("--efu requires a file path")?;
                cfg.efu_files.push(PathBuf::from(path));
            }
            "--pipe" => {
                i += 1;
                let name = args.get(i).ok_or("--pipe requires a pipe name")?;
                cfg.pipe_name = name.clone();
            }
            other => {
                return Err(format!("unknown option '{other}'"));
            }
        }
        i += 1;
    }
    Ok(cfg)
}

fn run_console(args: &[String]) -> Result<(), String> {
    let cfg = parse_config(args)?;
    let cancel = UsnCancelHandle::new().map_err(|e| e.to_string())?;
    install_ctrl_c(cancel.clone())?;
    tracing::info!(
        pipe = %cfg.pipe_name,
        cache_dir = %cfg.cache_dir.display(),
        http = ?cfg.http_bind,
        etp = ?cfg.etp_bind,
        "starting everything-svc in console mode (Ctrl+C to exit)"
    );
    run_service_runtime(cfg, cancel)
}

#[cfg(windows)]
fn install_ctrl_c(cancel: UsnCancelHandle) -> Result<(), String> {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    use windows::core::BOOL;

    let _ = CONSOLE_CANCEL.set(cancel);
    unsafe extern "system" fn handler(_: u32) -> BOOL {
        if let Some(c) = CONSOLE_CANCEL.get() {
            c.cancel();
            BOOL(1)
        } else {
            BOOL(0)
        }
    }
    // SAFETY: Registers Ctrl+C console handler backed by `OnceLock`.
    unsafe { SetConsoleCtrlHandler(Some(handler), true) }.map_err(|e| e.to_string())
}

#[cfg(not(windows))]
fn install_ctrl_c(_: UsnCancelHandle) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_vec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_parse_config_fails_closed_on_malformed_and_unknown_options() {
        // Malformed --http-auth (missing colon) MUST fail closed!
        assert!(
            parse_config(&to_vec(&[
                "--http",
                "127.0.0.1:8080",
                "--http-auth",
                "secret"
            ]))
            .is_err()
        );
        // Missing value MUST fail closed!
        assert!(parse_config(&to_vec(&["--http-auth"])).is_err());
        assert!(parse_config(&to_vec(&["--etp-auth"])).is_err());
        assert!(parse_config(&to_vec(&["--http"])).is_err());
        // Unknown flag MUST fail closed!
        assert!(parse_config(&to_vec(&["--bogus-flag"])).is_err());
        // Empty username rejected.
        assert!(parse_config(&to_vec(&["--http-auth", ":pass"])).is_err());
        assert!(parse_config(&to_vec(&["--etp-auth", ":pass"])).is_err());

        // Valid independent --http-auth & --etp-auth & --http-cors.
        let cfg = parse_config(&to_vec(&[
            "--http",
            "127.0.0.1:8080",
            "--http-auth",
            "webu:webp:colon",
            "--http-download",
            "--http-cors",
            "http://localhost:3000",
            "--etp",
            "127.0.0.1:2121",
            "--etp-auth",
            "etpu:etpp",
        ]))
        .expect("valid config");
        assert_eq!(cfg.http_auth, Some(("webu".into(), "webp:colon".into())));
        assert_eq!(cfg.etp_auth, Some(("etpu".into(), "etpp".into())));
        assert_eq!(cfg.http_cors.as_deref(), Some("http://localhost:3000"));
        assert!(cfg.http_download);
    }
}
