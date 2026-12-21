mod args;
mod etp_client;
mod ipc_query;
#[cfg(feature = "offline-tools")]
mod offline_diag;
mod render;

use std::io::{self, Write};
use tracing_subscriber::EnvFilter;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn")),
        )
        .without_time()
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help" | "help") {
        print_usage();
        return;
    }

    let exit_code = match run_cli(&args) {
        Ok(()) => 0,
        Err(msg) => {
            let _ = writeln!(io::stderr(), "error: {msg}");
            1
        }
    };
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

fn print_usage() {
    let mut out = io::stdout().lock();
    let _ = writeln!(
        out,
        r#"es (rust-everything CLI) — Instant NTFS Search, Verification & Benchmark Tool

USAGE:
  es query [options...] [--] <terms...>
                      [--filter all|audio|zip|doc|exe|folder|pic|video]
                      [--dupe name|size|dm|none]
                      [--case|-i] [--ww|--whole-word] [--path] [--regex|-r]
                      [--sort name|path|size|dm|dc|ext|attrib] [--desc]
                      [-n <limit>] [--offset <N>] [-c|--count] [--no-pinyin] [--details]
                      [--export <out.efu|out.csv|out.txt>]
                      [--etp <host:port> [--etp-auth user:pass]]
  es stats                                       Query live everything-svc status over Named Pipe
  es sources                                     List active exclusions, folders, and EFU lists
  es efu <file.efu>                              Mount an offline .efu file list into everything-svc
  es unload-efu <file.efu>                       Unload an EFU file list from everything-svc
  es remove-folder <dir>                         Remove a watched folder from everything-svc"#
    );
    #[cfg(feature = "offline-tools")]
    let _ = writeln!(
        out,
        r#"  es volumes                                     List mounted local NTFS volumes
  es scan <drive> [--db <path>] [-q <query>] [--sort ...] [--desc] [-n <limit>] [--no-repl]
  es verify <drive>                              Cross-check Raw $MFT parser vs kernel FSCTL_ENUM_USN_DATA
  es load <db_path> [--catchup <drive>] [-q <query>] [-n <limit>] [--no-repl]
  es watch <drive> [--db <path>]                 Zero-CPU live USN Journal watcher (Ctrl+C flushes .db)
  es bench [<drive> | --synthetic <N>] [--db <path>]"#
    );
    let _ = writeln!(
        out,
        r#"
TIP: Any unrecognized leading argument is treated as `es query <args...>` just like Voidtools es.exe!
     Use `--` to search literal terms starting with `-` (e.g. `es -- -v`)."#
    );
}

fn run_cli(args: &[String]) -> Result<(), String> {
    match args[0].as_str() {
        "query" | "search" => ipc_query::cmd_service_query(&args[1..]),
        "stats" => ipc_query::cmd_service_stats(),
        "sources" => ipc_query::cmd_sources(),
        "efu" => ipc_query::cmd_load_efu(&args[1..]),
        "unload-efu" => ipc_query::cmd_unload_efu(&args[1..]),
        "remove-folder" => ipc_query::cmd_remove_folder(&args[1..]),
        #[cfg(feature = "offline-tools")]
        "volumes" => offline_diag::cmd_volumes(),
        #[cfg(feature = "offline-tools")]
        "scan" => offline_diag::cmd_scan(&args[1..]),
        #[cfg(feature = "offline-tools")]
        "verify" => offline_diag::cmd_verify(&args[1..]),
        #[cfg(feature = "offline-tools")]
        "load" => offline_diag::cmd_load(&args[1..]),
        #[cfg(feature = "offline-tools")]
        "watch" => offline_diag::cmd_watch(&args[1..]),
        #[cfg(feature = "offline-tools")]
        "bench" => offline_diag::cmd_bench(&args[1..]),
        _ => ipc_query::cmd_service_query(args),
    }
}
