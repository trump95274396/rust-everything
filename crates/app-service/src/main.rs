mod etp_server;
mod http_server;
mod runtime;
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
        "--service" => {
            let cfg = parse_config(&args[1..]);
            #[cfg(windows)]
            {
                win_service::run_as_windows_service(cfg)
            }
            #[cfg(not(windows))]
            {
                let _ = cfg;
                Err("Windows Service mode is only supported on Windows".into())
            }
        }
        "console" => run_console(&args[1..]),
        "install" => {
            let cfg = parse_config(&args[1..]);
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
        }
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
  everything-svc install [--http 127.0.0.1:8080] [--http-auth user:pass] [--http-download] [--etp 127.0.0.1:2121]
                                                   Register LocalSystem Windows Service (Admin)
  everything-svc uninstall                         Stop and remove Windows Service (Admin)
  everything-svc start | stop | status             Manage installed Windows Service
  everything-svc console [--http 127.0.0.1:8080] [--http-auth user:pass] [--http-download]
                         [--etp 127.0.0.1:2121] [--cache-dir <dir>] [--folder <path>]... [--efu <file.efu>]...
                                                   Run foreground server in terminal (Ctrl+C to flush & exit)"#
    );
}

fn parse_config(args: &[String]) -> ServiceConfig {
    let mut cfg = ServiceConfig::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--http" => {
                i += 1;
                if let Some(addr) = args.get(i) {
                    cfg.http_bind = Some(addr.clone());
                }
            }
            "--http-auth" => {
                i += 1;
                if let Some(pair) = args.get(i)
                    && let Some((u, p)) = pair.split_once(':')
                {
                    cfg.http_auth = Some((u.to_string(), p.to_string()));
                }
            }
            "--http-download" => {
                cfg.http_download = true;
            }
            "--etp" => {
                i += 1;
                if let Some(addr) = args.get(i) {
                    cfg.etp_bind = Some(addr.clone());
                }
            }
            "--cache-dir" => {
                i += 1;
                if let Some(dir) = args.get(i) {
                    cfg.cache_dir = PathBuf::from(dir);
                }
            }
            "--folder" => {
                i += 1;
                if let Some(path) = args.get(i) {
                    cfg.extra_folders.push(PathBuf::from(path));
                }
            }
            "--efu" => {
                i += 1;
                if let Some(path) = args.get(i) {
                    cfg.efu_files.push(PathBuf::from(path));
                }
            }
            "--pipe" => {
                i += 1;
                if let Some(name) = args.get(i) {
                    cfg.pipe_name = name.clone();
                }
            }
            _ => {}
        }
        i += 1;
    }
    cfg
}

fn run_console(args: &[String]) -> Result<(), String> {
    let cfg = parse_config(args);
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
