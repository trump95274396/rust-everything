use index_engine::{
    BuiltInFilter, CompiledQuery, ExportRow, IndexHandle, QueryCancelToken, SearchOptions,
    SortColumn, SortOrder, VolumeIndex, export_csv, export_efu, export_txt, format_filetime,
    load_snapshot, local_utc_offset_secs, save_snapshot, search_volume_with_options,
};
use ipc_protocol::{IpcClient, IpcRequest, IpcResponse};
use ntfs_core::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MFT_RECORD_FIRST_USER, MFT_RECORD_ROOT,
    MftAssembleOptions, MftEntry, NtfsError, NtfsVolume, UsnCancelHandle, UsnChange,
    VolumeIdentity, enumerate_ntfs_volumes, normalize_usn_records,
};
use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tracing_subscriber::EnvFilter;

static GLOBAL_CANCEL: OnceLock<UsnCancelHandle> = OnceLock::new();

const DEFAULT_QUERY_LIMIT: u32 = 50;
const DEFAULT_EXPORT_IPC_LIMIT: u32 = 50_000;
const DEFAULT_EXPORT_ETP_LIMIT: u32 = 10_000;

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
                      [--sort name|path|size|dm|dc|ext|attrib] [--desc]
                      [-n <limit>] [--offset <N>] [--no-pinyin] [--details]
                      [--export <out.efu|out.csv|out.txt>]
                      [--etp <host:port> [--etp-auth user:pass]]
  es stats                                       Query live everything-svc status over Named Pipe
  es efu <file.efu>                              Mount an offline .efu file list into everything-svc
  es volumes                                     List mounted local NTFS volumes
  es scan <drive> [--db <path>] [-q <query>] [--sort ...] [--desc] [-n <limit>] [--no-repl]
  es verify <drive>                              Cross-check Raw $MFT parser vs kernel FSCTL_ENUM_USN_DATA
  es load <db_path> [--catchup <drive>] [-q <query>] [-n <limit>] [--no-repl]
  es watch <drive> [--db <path>]                 Zero-CPU live USN Journal watcher (Ctrl+C flushes .db)
  es bench [<drive> | --synthetic <N>] [--db <path>]

TIP: Any unrecognized leading argument is treated as `es query <args...>` just like Voidtools es.exe!
     Use `--` to search literal terms starting with `-` (e.g. `es -- -v`)."#
    );
}

fn run_cli(args: &[String]) -> Result<(), String> {
    match args[0].as_str() {
        "query" | "search" => cmd_service_query(&args[1..]),
        "stats" => cmd_service_stats(),
        "efu" => cmd_load_efu(&args[1..]),
        "volumes" => cmd_volumes(),
        "scan" => cmd_scan(&args[1..]),
        "verify" => cmd_verify(&args[1..]),
        "load" => cmd_load(&args[1..]),
        "watch" => cmd_watch(&args[1..]),
        "bench" => cmd_bench(&args[1..]),
        _ => cmd_service_query(args),
    }
}

fn strip_verbatim_prefix(p: &Path) -> String {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.into_owned()
    }
}

/// Validates and resolves `es efu <file.efu>` to an absolute path so `everything-svc`
/// (whose CWD is `C:\Windows\System32`) locates the exact file the user passed.
fn resolve_efu_arg(args: &[String]) -> Result<String, String> {
    if args.len() != 1 {
        return Err("usage: es efu <file.efu>".into());
    }
    let raw = Path::new(&args[0]);
    if let Ok(canon) = std::fs::canonicalize(raw) {
        return Ok(strip_verbatim_prefix(&canon));
    }
    let abs = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| format!("failed to resolve current directory: {e}"))?
            .join(raw)
    };
    Ok(strip_verbatim_prefix(&abs))
}

fn cmd_load_efu(args: &[String]) -> Result<(), String> {
    let abs_path = resolve_efu_arg(args)?;
    let client = IpcClient::connect_default().map_err(|e| e.to_string())?;
    match client
        .request(&IpcRequest::LoadEfu { path: abs_path })
        .map_err(|e| e.to_string())?
    {
        IpcResponse::Ack { message } => {
            let _ = writeln_stdout(&mut io::stdout().lock(), &message)?;
            Ok(())
        }
        IpcResponse::Error { message } => Err(message),
        other => Err(format!("unexpected IPC response: {other:?}")),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ServiceQueryArgs {
    sort_col: SortColumn,
    sort_desc: bool,
    limit: u32,
    offset: u32,
    pinyin_enabled: bool,
    details: bool,
    filter: BuiltInFilter,
    export_path: Option<PathBuf>,
    etp_addr: Option<String>,
    etp_auth: Option<(String, String)>,
    raw_query: String,
    effective_query: String,
}

fn compose_filtered_query(filter: BuiltInFilter, raw_query: &str) -> String {
    if filter.query_prefix().is_empty() {
        raw_query.to_string()
    } else if raw_query.trim().is_empty() {
        filter.query_prefix().to_string()
    } else {
        format!("{} ({raw_query})", filter.query_prefix())
    }
}

fn parse_service_query_args(args: &[String]) -> Result<ServiceQueryArgs, String> {
    let mut sort_col = SortColumn::Name;
    let mut sort_desc = false;
    let mut explicit_limit: Option<u32> = None;
    let mut offset: u32 = 0;
    let mut pinyin_enabled = true;
    let mut details = false;
    let mut filter = BuiltInFilter::All;
    let mut export_path: Option<PathBuf> = None;
    let mut etp_addr: Option<String> = None;
    let mut etp_auth: Option<(String, String)> = None;
    let mut terms: Vec<String> = Vec::new();
    let mut end_of_opts = false;

    let mut i = 0;
    while i < args.len() {
        if end_of_opts {
            terms.push(args[i].clone());
            i += 1;
            continue;
        }
        match args[i].as_str() {
            "--" => {
                end_of_opts = true;
            }
            "--sort" | "-s" => {
                i += 1;
                let s = args
                    .get(i)
                    .ok_or("--sort requires name|path|size|dm|dc|ext|attrib")?;
                sort_col = SortColumn::parse_str(s).ok_or("invalid --sort column")?;
            }
            "--filter" | "-f" => {
                i += 1;
                let s = args
                    .get(i)
                    .ok_or("--filter requires all|audio|zip|doc|exe|folder|pic|video")?;
                filter = BuiltInFilter::from_key(s).ok_or("invalid --filter")?;
            }
            "--desc" => sort_desc = true,
            "--limit" | "-n" => {
                i += 1;
                let val: u32 = args
                    .get(i)
                    .ok_or("--limit requires a number")?
                    .parse()
                    .map_err(|_| "invalid --limit")?;
                explicit_limit = Some(val);
            }
            "--offset" => {
                i += 1;
                offset = args
                    .get(i)
                    .ok_or("--offset requires a number")?
                    .parse()
                    .map_err(|_| "invalid --offset")?;
            }
            "--export" | "-o" => {
                i += 1;
                export_path = Some(PathBuf::from(
                    args.get(i).ok_or("--export requires an output file path")?,
                ));
            }
            "--etp" => {
                i += 1;
                etp_addr = Some(
                    args.get(i)
                        .ok_or("--etp requires host:port")?
                        .clone(),
                );
            }
            "--etp-auth" => {
                i += 1;
                let pair = args.get(i).ok_or("--etp-auth requires user:pass")?;
                let (u, p) = pair.split_once(':').ok_or("--etp-auth expects user:pass")?;
                etp_auth = Some((u.to_string(), p.to_string()));
            }
            "--no-pinyin" => pinyin_enabled = false,
            "--details" | "-v" => details = true,
            other => terms.push(other.to_string()),
        }
        i += 1;
    }

    let limit = match explicit_limit {
        Some(n) => n,
        None if export_path.is_some() => {
            if etp_addr.is_some() {
                DEFAULT_EXPORT_ETP_LIMIT
            } else {
                DEFAULT_EXPORT_IPC_LIMIT
            }
        }
        None => DEFAULT_QUERY_LIMIT,
    };

    let raw_query = terms.join(" ");
    let effective_query = compose_filtered_query(filter, &raw_query);

    Ok(ServiceQueryArgs {
        sort_col,
        sort_desc,
        limit,
        offset,
        pinyin_enabled,
        details,
        filter,
        export_path,
        etp_addr,
        etp_auth,
        raw_query,
        effective_query,
    })
}

/// Writes one line to `out`, returning `Ok(false)` on `BrokenPipe` so piped commands
/// (`es -n 5000 | Select-Object -First 5`) exit cleanly with status 0 instead of aborting.
fn writeln_stdout(out: &mut impl Write, line: &str) -> Result<bool, String> {
    match writeln!(out, "{line}") {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

struct DisplayRow {
    full_path: String,
    size: u64,
    mtime: i64,
    ctime: i64,
    file_attributes: u32,
    is_dir: bool,
}

fn emit_query_results(
    rows: &[DisplayRow],
    total_matches: u64,
    elapsed_us: Option<u64>,
    details: bool,
    export_path: Option<&Path>,
) -> Result<(), String> {
    if let Some(out_path) = export_path {
        let exp_rows: Vec<ExportRow> = rows
            .iter()
            .map(|r| ExportRow {
                full_path: r.full_path.clone(),
                size: r.size,
                mtime: r.mtime,
                ctime: r.ctime,
                file_attributes: r.file_attributes,
                is_dir: r.is_dir,
            })
            .collect();
        export_by_ext(out_path, &exp_rows)?;
        let msg = format!(
            "Exported {} rows (of {} total matches) to {}",
            exp_rows.len(),
            total_matches,
            out_path.display()
        );
        let _ = writeln_stdout(&mut io::stdout().lock(), &msg)?;
        return Ok(());
    }

    let mut out = io::stdout().lock();
    if details {
        let mut err = io::stderr().lock();
        let _ = match elapsed_us {
            Some(us) => writeln!(
                err,
                "Matched {} items (showing {}) in {:.2} ms",
                total_matches,
                rows.len(),
                us as f64 / 1000.0
            ),
            None => writeln!(err, "Matched {} items (showing {})", total_matches, rows.len()),
        };
        let tz_offset = local_utc_offset_secs();
        for r in rows {
            let kind = if r.is_dir { "<DIR>" } else { "     " };
            let sz = if r.size == 0 && r.is_dir {
                String::new()
            } else {
                format_size(r.size)
            };
            let dm = format_filetime(r.mtime, tz_offset);
            let line = format!("{kind} {sz:>10}  {dm:<16}  {}", r.full_path);
            if !writeln_stdout(&mut out, &line)? {
                return Ok(());
            }
        }
    } else {
        for r in rows {
            if !writeln_stdout(&mut out, &r.full_path)? {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn cmd_service_query(args: &[String]) -> Result<(), String> {
    let parsed = parse_service_query_args(args)?;

    if let Some(ref addr) = parsed.etp_addr {
        let started = Instant::now();
        let need_metadata = parsed.details || parsed.export_path.is_some();
        let (total, rows) = query_etp_remote(
            addr,
            parsed.etp_auth.as_ref(),
            &parsed.effective_query,
            parsed.sort_col,
            parsed.sort_desc,
            parsed.offset,
            parsed.limit,
            need_metadata,
        )?;
        let elapsed_us = started.elapsed().as_micros() as u64;
        return emit_query_results(
            &rows,
            total,
            Some(elapsed_us),
            parsed.details,
            parsed.export_path.as_deref(),
        );
    }

    let client = IpcClient::connect_default().map_err(|e| {
        format!("{e}. Start `everything-svc console` or install the Windows Service first.")
    })?;

    let resp = client
        .request(&IpcRequest::Search {
            query: parsed.effective_query,
            sort_col: parsed.sort_col as u8,
            sort_desc: parsed.sort_desc,
            offset: parsed.offset,
            limit: parsed.limit,
            pinyin_enabled: parsed.pinyin_enabled,
        })
        .map_err(|e| e.to_string())?;

    match resp {
        IpcResponse::SearchResult {
            total_matches,
            elapsed_us,
            rows,
            ..
        } => {
            let display_rows: Vec<DisplayRow> = rows
                .into_iter()
                .map(|r| DisplayRow {
                    full_path: r.full_path,
                    size: r.size,
                    mtime: r.mtime,
                    ctime: r.ctime,
                    file_attributes: r.file_attributes,
                    is_dir: r.is_dir,
                })
                .collect();
            emit_query_results(
                &display_rows,
                total_matches,
                Some(elapsed_us),
                parsed.details,
                parsed.export_path.as_deref(),
            )
        }
        IpcResponse::Error { message } => Err(message),
        other => Err(format!("unexpected IPC response: {other:?}")),
    }
}

fn export_by_ext(path: &Path, rows: &[ExportRow]) -> Result<(), String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("efu")
        .to_ascii_lowercase();
    match ext.as_str() {
        "csv" => export_csv(rows, path).map(|_| ()).map_err(|e| e.to_string()),
        "txt" => export_txt(rows, path).map(|_| ()).map_err(|e| e.to_string()),
        _ => export_efu(rows, path).map(|_| ()).map_err(|e| e.to_string()),
    }
}

fn validate_etp_no_crlf(label: &str, value: &str) -> Result<(), String> {
    if value.contains(['\r', '\n', '\0']) {
        return Err(format!(
            "ETP {label} must not contain CR, LF, or NUL characters"
        ));
    }
    Ok(())
}

/// Reads a single-line (`XYZ text`) or multi-line (`XYZ-...\nXYZ text`) FTP/ETP reply.
fn read_ftp_reply<R: BufRead>(reader: &mut R) -> Result<(u16, String), String> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("ETP read failed: {e}"))?;
    if n == 0 {
        return Err("ETP server closed connection unexpectedly".into());
    }
    let first = line.trim_end_matches(&['\r', '\n'][..]).to_string();
    let bytes = first.as_bytes();
    if bytes.len() < 3 || !bytes[..3].iter().all(u8::is_ascii_digit) {
        return Err(format!("malformed ETP reply: '{first}'"));
    }
    let code: u16 = first[..3]
        .parse()
        .map_err(|_| format!("invalid ETP reply code in '{first}'"))?;

    // Multi-line FTP reply: `XYZ-...` continues until a line starts with `XYZ ` (or equals `XYZ`).
    if bytes.get(3) == Some(&b'-') {
        let end_prefix = format!("{code:03} ");
        let end_exact = format!("{code:03}");
        for _ in 0..1024 {
            line.clear();
            let got = reader
                .read_line(&mut line)
                .map_err(|e| format!("ETP read failed: {e}"))?;
            if got == 0 {
                return Err("ETP server closed connection mid-reply".into());
            }
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            if trimmed.starts_with(&end_prefix) || trimmed == end_exact {
                return Ok((code, trimmed.to_string()));
            }
        }
        return Err("ETP multi-line reply exceeded line limit".into());
    }

    Ok((code, first))
}

fn send_etp_cmd<W: Write, R: BufRead>(
    stream: &mut W,
    reader: &mut R,
    cmd: &str,
) -> Result<(u16, String), String> {
    stream
        .write_all(cmd.as_bytes())
        .and_then(|()| stream.write_all(b"\r\n"))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("ETP write failed: {e}"))?;
    read_ftp_reply(reader)
}

fn connect_tcp_with_timeout(addr: &str, timeout: Duration) -> Result<TcpStream, String> {
    let addrs: Vec<_> = addr
        .to_socket_addrs()
        .map_err(|e| format!("ETP resolve {addr}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("ETP resolve {addr}: no addresses found"));
    }
    let mut last_err = None;
    for sock in addrs {
        match TcpStream::connect_timeout(&sock, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = Some(e),
        }
    }
    Err(format!(
        "ETP connect {addr}: {}",
        last_err.map(|e| e.to_string()).unwrap_or_else(|| "unreachable".into())
    ))
}

fn join_etp_path(cur_path: Option<&str>, name: &str) -> String {
    match cur_path {
        Some(p) if !p.is_empty() => format!("{}\\{}", p.trim_end_matches('\\'), name),
        _ => name.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
fn query_etp_remote(
    addr: &str,
    auth: Option<&(String, String)>,
    query: &str,
    sort_col: SortColumn,
    sort_desc: bool,
    offset: u32,
    limit: u32,
    need_metadata: bool,
) -> Result<(u64, Vec<DisplayRow>), String> {
    validate_etp_no_crlf("query", query)?;
    if let Some((u, p)) = auth {
        validate_etp_no_crlf("username", u)?;
        validate_etp_no_crlf("password", p)?;
    }

    let mut stream = connect_tcp_with_timeout(addr, Duration::from_secs(10))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);

    // Drain single-line or multi-line 220 greeting.
    let (greet_code, greet_msg) = read_ftp_reply(&mut reader)?;
    if !(200..300).contains(&greet_code) {
        return Err(format!("ETP server rejected connection: {greet_msg}"));
    }

    if let Some((u, p)) = auth {
        let (code, msg) = send_etp_cmd(&mut stream, &mut reader, &format!("USER {u}"))?;
        if code == 331 {
            let (pcode, pmsg) = send_etp_cmd(&mut stream, &mut reader, &format!("PASS {p}"))?;
            if !(200..300).contains(&pcode) {
                return Err(format!("ETP login failed: {pmsg}"));
            }
        } else if !(200..300).contains(&code) {
            return Err(format!("ETP USER rejected: {msg}"));
        }
    }

    let sort_token = match (sort_col, sort_desc) {
        (SortColumn::Name, false) => "NAME_ASCENDING",
        (SortColumn::Name, true) => "NAME_DESCENDING",
        (SortColumn::Path, false) => "PATH_ASCENDING",
        (SortColumn::Path, true) => "PATH_DESCENDING",
        (SortColumn::Size, false) => "SIZE_ASCENDING",
        (SortColumn::Size, true) => "SIZE_DESCENDING",
        (SortColumn::DateModified, false) => "DATE_MODIFIED_ASCENDING",
        (SortColumn::DateModified, true) => "DATE_MODIFIED_DESCENDING",
        (SortColumn::DateCreated, false) => "DATE_CREATED_ASCENDING",
        (SortColumn::DateCreated, true) => "DATE_CREATED_DESCENDING",
        (SortColumn::Extension, false) => "EXTENSION_ASCENDING",
        (SortColumn::Extension, true) => "EXTENSION_DESCENDING",
        (SortColumn::Attributes, false) => "ATTRIBUTES_ASCENDING",
        (SortColumn::Attributes, true) => "ATTRIBUTES_DESCENDING",
    };

    // Always request PATH_COLUMN 1 (official Voidtools ETP servers default it to 0!).
    let mut cmds = vec![
        "EVERYTHING PATH_COLUMN 1".to_string(),
        format!("EVERYTHING SORT {sort_token}"),
        format!("EVERYTHING OFFSET {offset}"),
        format!("EVERYTHING COUNT {limit}"),
    ];
    if need_metadata {
        cmds.push("EVERYTHING SIZE_COLUMN 1".to_string());
        cmds.push("EVERYTHING DATE_MODIFIED_COLUMN 1".to_string());
        cmds.push("EVERYTHING DATE_CREATED_COLUMN 1".to_string());
        cmds.push("EVERYTHING ATTRIBUTES_COLUMN 1".to_string());
    }
    cmds.push(format!("EVERYTHING SEARCH {query}"));

    for cmd in &cmds {
        let (code, msg) = send_etp_cmd(&mut stream, &mut reader, cmd)?;
        if !(200..300).contains(&code) {
            return Err(format!("ETP command '{cmd}' failed: {msg}"));
        }
    }

    stream
        .write_all(b"EVERYTHING QUERY\r\n")
        .and_then(|()| stream.flush())
        .map_err(|e| format!("ETP write QUERY failed: {e}"))?;

    // Check initial status line before entering result parsing loop (prevents hanging on 530/502/500).
    let mut line = String::new();
    let first_n = reader
        .read_line(&mut line)
        .map_err(|e| format!("ETP read QUERY status failed: {e}"))?;
    if first_n == 0 {
        return Err("ETP server disconnected after EVERYTHING QUERY".into());
    }
    let first_trimmed = line.trim_end_matches(&['\r', '\n'][..]);
    if first_trimmed.starts_with("200 ") {
        let _ = stream.write_all(b"QUIT\r\n");
        let _ = stream.flush();
        return Ok((0, Vec::new()));
    }
    if !first_trimmed.starts_with("200-") {
        return Err(format!("ETP QUERY failed: {first_trimmed}"));
    }

    let mut total_results: Option<u64> = None;
    let mut rows: Vec<DisplayRow> = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_path: Option<String> = None;
    let mut cur_is_dir = false;
    let mut cur_size: u64 = 0;
    let mut cur_mtime: i64 = 0;
    let mut cur_ctime: i64 = 0;
    let mut cur_attrs: u32 = 0;

    let flush_current = |rows: &mut Vec<DisplayRow>,
                         cur_name: &mut Option<String>,
                         cur_path: &mut Option<String>,
                         cur_is_dir: &mut bool,
                         cur_size: &mut u64,
                         cur_mtime: &mut i64,
                         cur_ctime: &mut i64,
                         cur_attrs: &mut u32| {
        if let Some(name) = cur_name.take() {
            let p = cur_path.take();
            rows.push(DisplayRow {
                full_path: join_etp_path(p.as_deref(), &name),
                size: *cur_size,
                mtime: *cur_mtime,
                ctime: *cur_ctime,
                file_attributes: *cur_attrs,
                is_dir: *cur_is_dir,
            });
            *cur_is_dir = false;
            *cur_size = 0;
            *cur_mtime = 0;
            *cur_ctime = 0;
            *cur_attrs = 0;
        }
    };

    let mut saw_end = false;
    loop {
        line.clear();
        if reader
            .read_line(&mut line)
            .map_err(|e| format!("ETP read query body failed: {e}"))?
            == 0
        {
            break;
        }
        let raw_trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if raw_trimmed.starts_with("200 ") {
            flush_current(
                &mut rows,
                &mut cur_name,
                &mut cur_path,
                &mut cur_is_dir,
                &mut cur_size,
                &mut cur_mtime,
                &mut cur_ctime,
                &mut cur_attrs,
            );
            saw_end = true;
            break;
        }
        let trimmed = raw_trimmed.trim_start();
        if let Some(rest) = trimmed.strip_prefix("TOTALRESULTS ") {
            total_results = rest.trim().parse().ok();
        } else if let Some(rest) = trimmed.strip_prefix("FILE ") {
            flush_current(
                &mut rows,
                &mut cur_name,
                &mut cur_path,
                &mut cur_is_dir,
                &mut cur_size,
                &mut cur_mtime,
                &mut cur_ctime,
                &mut cur_attrs,
            );
            cur_name = Some(rest.to_string());
            cur_is_dir = false;
        } else if let Some(rest) = trimmed.strip_prefix("FOLDER ") {
            flush_current(
                &mut rows,
                &mut cur_name,
                &mut cur_path,
                &mut cur_is_dir,
                &mut cur_size,
                &mut cur_mtime,
                &mut cur_ctime,
                &mut cur_attrs,
            );
            cur_name = Some(rest.to_string());
            cur_is_dir = true;
        } else if let Some(rest) = trimmed.strip_prefix("PATH ") {
            cur_path = Some(rest.to_string());
        } else if let Some(rest) = trimmed.strip_prefix("SIZE ") {
            cur_size = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = trimmed.strip_prefix("DATE_MODIFIED ") {
            cur_mtime = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = trimmed.strip_prefix("DATE_CREATED ") {
            cur_ctime = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = trimmed.strip_prefix("ATTRIBUTES ") {
            cur_attrs = rest.trim().parse().unwrap_or(0);
        }
    }

    let _ = stream.write_all(b"QUIT\r\n");
    let _ = stream.flush();

    if !saw_end {
        return Err("ETP server disconnected before sending '200 End'".into());
    }
    let total = total_results.unwrap_or(rows.len() as u64);
    Ok((total, rows))
}

fn cmd_service_stats() -> Result<(), String> {
    let client = IpcClient::connect_default().map_err(|e| e.to_string())?;
    match client
        .request(&IpcRequest::GetStats)
        .map_err(|e| e.to_string())?
    {
        IpcResponse::Stats {
            service_pid,
            volumes,
        } => {
            let mut out = io::stdout().lock();
            if !writeln_stdout(&mut out, &format!("everything-svc PID: {service_pid}"))? {
                return Ok(());
            }
            if !writeln_stdout(
                &mut out,
                &format!(
                    "{:<16} {:>12} {:>12} {:>16}  GUID",
                    "Mount", "Entries", "Memory(MiB)", "LastUSN"
                ),
            )? {
                return Ok(());
            }
            if !writeln_stdout(&mut out, &"-".repeat(80))? {
                return Ok(());
            }
            let mut total = 0u64;
            for v in volumes {
                total += v.live_entries;
                let line = format!(
                    "{:<16} {:>12} {:>12.2} {:>16}  {}",
                    v.mount_point,
                    v.live_entries,
                    bytes_to_mib(v.memory_bytes),
                    v.last_usn
                        .map(|u| u.to_string())
                        .unwrap_or_else(|| "-".into()),
                    v.volume_guid
                );
                if !writeln_stdout(&mut out, &line)? {
                    return Ok(());
                }
            }
            let _ = writeln_stdout(&mut out, &format!("Total indexed objects: {total}"))?;
            Ok(())
        }
        IpcResponse::Error { message } => Err(message),
        other => Err(format!("unexpected IPC response: {other:?}")),
    }
}

fn cmd_volumes() -> Result<(), String> {
    let vols = enumerate_ntfs_volumes().map_err(|e| e.to_string())?;
    let mut out = io::stdout().lock();
    if vols.is_empty() {
        let _ = writeln_stdout(&mut out, "No NTFS volumes detected.")?;
        return Ok(());
    }
    if !writeln_stdout(
        &mut out,
        &format!("{:<6} {:<18} {:<12} Volume GUID", "Drive", "Label", "Serial"),
    )? {
        return Ok(());
    }
    if !writeln_stdout(&mut out, &"-".repeat(78))? {
        return Ok(());
    }
    for v in vols {
        let line = format!(
            "{:<6} {:<18} {:08X}     {}",
            v.mount_point,
            if v.label.is_empty() { "-" } else { &v.label },
            v.serial_number,
            v.volume_guid
        );
        if !writeln_stdout(&mut out, &line)? {
            return Ok(());
        }
    }
    Ok(())
}

fn cmd_scan(args: &[String]) -> Result<(), String> {
    let drive = args
        .first()
        .ok_or("usage: es scan <drive> [--db <path>] [-q <text>] [--sort name|path|size|dm] [--desc]")?;
    let mut db_path: Option<PathBuf> = None;
    let mut query: Option<String> = None;
    let mut limit: usize = 30;
    let mut sort_col = SortColumn::Name;
    let mut sort_order = SortOrder::Asc;
    let mut pinyin_enabled = true;
    let mut no_repl = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                i += 1;
                db_path = Some(PathBuf::from(args.get(i).ok_or("--db requires a path")?));
            }
            "--query" | "-q" => {
                i += 1;
                query = Some(args.get(i).ok_or("--query requires text")?.clone());
            }
            "--limit" | "-n" => {
                i += 1;
                limit = args
                    .get(i)
                    .ok_or("--limit requires a number")?
                    .parse()
                    .map_err(|_| "invalid --limit value")?;
            }
            "--sort" | "-s" => {
                i += 1;
                sort_col = SortColumn::parse_str(args.get(i).ok_or("--sort requires col")?)
                    .ok_or("invalid --sort column")?;
            }
            "--desc" => sort_order = SortOrder::Desc,
            "--no-pinyin" => pinyin_enabled = false,
            "--no-repl" => no_repl = true,
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let (vol, mut index) = scan_and_build(drive)?;
    let catchup_count = catchup_volume_usn(&vol, &mut index)?;
    if catchup_count > 0 {
        println!("USN scan-window catchup: applied {catchup_count} events");
    }

    print_memory_summary(&index);

    if let Some(ref path) = db_path {
        let save_stats = save_snapshot(&mut index, path).map_err(|e| e.to_string())?;
        println!(
            "Snapshot saved -> {}: {:.2} MiB compressed (ratio {:.2}x) in {:.1} ms",
            path.display(),
            bytes_to_mib(save_stats.compressed_bytes),
            save_stats.compression_ratio(),
            save_stats.elapsed_ms
        );
    }

    let opts = SearchOptions {
        offset: 0,
        limit: Some(limit),
        sort_col,
        sort_order,
        pinyin_enabled,
    };
    if let Some(q) = query {
        run_and_print_query(&index, &q, opts)?;
    } else if !no_repl {
        run_repl(&index, opts)?;
    }

    Ok(())
}

fn cmd_verify(args: &[String]) -> Result<(), String> {
    let drive = args.first().ok_or("usage: es verify <drive>")?;
    let vol = NtfsVolume::open(drive).map_err(|e| e.to_string())?;
    println!(
        "Verifying raw $MFT parser against kernel FSCTL_ENUM_USN_DATA on {} ...",
        vol.identity().mount_point
    );

    let mft_res = vol
        .scan_mft_raw(MftAssembleOptions::default())
        .map_err(|e| e.to_string())?;

    let usn_started = Instant::now();
    let usn_recs = vol.enum_usn_data().map_err(|e| e.to_string())?;
    let usn_ms = usn_started.elapsed().as_secs_f64() * 1000.0;

    let mft_set: HashSet<(u64, u64, String)> = mft_res
        .entries
        .iter()
        .filter(|e| e.file_ref.record_index() >= MFT_RECORD_FIRST_USER)
        .map(|e| (e.file_ref.record_index(), e.parent_ref.record_index(), e.name.clone()))
        .collect();

    let usn_set: HashSet<(u64, u64, String)> = usn_recs
        .iter()
        .filter(|r| r.file_ref.record_index() >= MFT_RECORD_FIRST_USER)
        .map(|r| (r.file_ref.record_index(), r.parent_ref.record_index(), r.name.clone()))
        .collect();

    let matched = mft_set.intersection(&usn_set).count();
    let only_mft: Vec<_> = mft_set.difference(&usn_set).collect();
    let only_usn: Vec<_> = usn_set.difference(&mft_set).collect();

    let union = mft_set.len() + usn_set.len() - matched;
    let accuracy = if union == 0 {
        100.0
    } else {
        (matched as f64 / union as f64) * 100.0
    };

    println!();
    println!("=== Verification Report ({}) ===", vol.identity().mount_point);
    println!(
        "Raw $MFT scan        : {:>9} entries in {:>7.1} ms ({} extents, {:.1} MiB read, {} fixup errs)",
        mft_set.len(),
        mft_res.stats.elapsed_ms,
        mft_res.stats.mft_extents,
        bytes_to_mib(mft_res.stats.mft_bytes_read),
        mft_res.stats.fixup_errors
    );
    println!(
        "FSCTL_ENUM_USN_DATA  : {:>9} entries in {:>7.1} ms",
        usn_set.len(),
        usn_ms
    );
    println!(
        "Speedup              : {:.2}x",
        if mft_res.stats.elapsed_ms > 0.0 {
            usn_ms / mft_res.stats.elapsed_ms
        } else {
            1.0
        }
    );
    println!("Exact match          : {:>9} ({:.4}%)", matched, accuracy);
    println!(
        "Only in Raw $MFT     : {:>9} (often extra hard links or files deleted between scans)",
        only_mft.len()
    );
    println!(
        "Only in Kernel USN   : {:>9} (often files created between scans)",
        only_usn.len()
    );

    if !only_mft.is_empty() {
        println!("\nSample only in Raw $MFT (up to 10):");
        for (rec, par, name) in only_mft.iter().take(10) {
            println!("  frn={rec} parent={par} name={name}");
        }
    }
    if !only_usn.is_empty() {
        println!("\nSample only in Kernel USN (up to 10):");
        for (rec, par, name) in only_usn.iter().take(10) {
            println!("  frn={rec} parent={par} name={name}");
        }
    }

    Ok(())
}

fn cmd_load(args: &[String]) -> Result<(), String> {
    let db_path = PathBuf::from(
        args.first()
            .ok_or("usage: es load <db_path> [--catchup <drive>] [-q <text>] [-n <N>]")?,
    );
    let mut catchup_drive: Option<String> = None;
    let mut query: Option<String> = None;
    let mut limit: usize = 30;
    let mut no_repl = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--catchup" => {
                i += 1;
                catchup_drive = Some(args.get(i).ok_or("--catchup requires a drive")?.clone());
            }
            "--query" | "-q" => {
                i += 1;
                query = Some(args.get(i).ok_or("--query requires text")?.clone());
            }
            "--limit" | "-n" => {
                i += 1;
                limit = args
                    .get(i)
                    .ok_or("--limit requires a number")?
                    .parse()
                    .map_err(|_| "invalid --limit value")?;
            }
            "--no-repl" => no_repl = true,
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let (mut index, load_stats) = load_snapshot(&db_path).map_err(|e| e.to_string())?;
    println!(
        "Loaded snapshot {}: {} entries ({:.2} MiB -> {:.2} MiB) in {:.1} ms (USN cursor: {:?})",
        db_path.display(),
        load_stats.entries,
        bytes_to_mib(load_stats.compressed_bytes),
        bytes_to_mib(load_stats.uncompressed_bytes),
        load_stats.elapsed_ms,
        index.last_usn()
    );

    if let Some(ref drive) = catchup_drive {
        let vol = NtfsVolume::open(drive).map_err(|e| e.to_string())?;
        // Verify volume GUID matches before replaying USN delta so cross-volume records never corrupt the index!
        if index.identity().volume_guid != vol.identity().volume_guid {
            return Err(format!(
                "snapshot volume GUID '{}' ({}) does not match target drive '{}' ('{}'); refusing USN catchup",
                index.identity().volume_guid,
                index.identity().mount_point,
                vol.identity().mount_point,
                vol.identity().volume_guid
            ));
        }
        let started = Instant::now();
        match catchup_volume_usn(&vol, &mut index) {
            Ok(n) => {
                println!(
                    "USN catchup on {}: {} events applied in {:.1} ms (new cursor: {:?})",
                    vol.identity().mount_point,
                    n,
                    started.elapsed().as_secs_f64() * 1000.0,
                    index.last_usn()
                );
            }
            Err(err) => {
                println!("USN catchup failed ({err}); consider running a fresh `scan`.");
            }
        }
    }

    print_memory_summary(&index);

    let opts = SearchOptions {
        offset: 0,
        limit: Some(limit),
        sort_col: SortColumn::Name,
        sort_order: SortOrder::Asc,
        pinyin_enabled: true,
    };
    if let Some(q) = query {
        run_and_print_query(&index, &q, opts)?;
    } else if !no_repl {
        run_repl(&index, opts)?;
    }

    Ok(())
}

fn cmd_watch(args: &[String]) -> Result<(), String> {
    let drive = args
        .first()
        .ok_or("usage: es watch <drive> [--db <path>]")?;
    let mut db_path: Option<PathBuf> = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--db" => {
                i += 1;
                db_path = Some(PathBuf::from(args.get(i).ok_or("--db requires a path")?));
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let vol = NtfsVolume::open(drive).map_err(|e| e.to_string())?;
    let vol_data = vol.volume_data().map_err(|e| e.to_string())?;
    let record_size = vol_data.bytes_per_file_record_segment as usize;

    let index = if let Some(ref path) = db_path
        && path.exists()
    {
        match load_snapshot(path) {
            Ok((mut loaded, stats))
                if loaded.identity().volume_guid == vol.identity().volume_guid =>
            {
                println!(
                    "Warm-loaded {} ({} entries in {:.1} ms); replaying USN delta...",
                    path.display(),
                    stats.entries,
                    stats.elapsed_ms
                );
                match catchup_volume_usn(&vol, &mut loaded) {
                    Ok(n) => {
                        println!("Replayed {n} missed USN events.");
                        loaded
                    }
                    Err(e) => {
                        println!("USN delta stale ({e}); rebuilding from raw $MFT...");
                        let (_, fresh) = scan_and_build(drive)?;
                        fresh
                    }
                }
            }
            Ok(_) => {
                println!("Snapshot volume GUID mismatch; rebuilding from raw $MFT...");
                let (_, fresh) = scan_and_build(drive)?;
                fresh
            }
            Err(e) => {
                println!("Snapshot invalid ({e}); rebuilding from raw $MFT...");
                let (_, fresh) = scan_and_build(drive)?;
                fresh
            }
        }
    } else {
        let (_, fresh) = scan_and_build(drive)?;
        fresh
    };

    let journal_id = index
        .usn_journal_id()
        .ok_or("USN journal is not active on this volume")?;
    let start_usn = index
        .last_usn()
        .ok_or("missing USN cursor after scan/load")?;

    let handle = IndexHandle::new(index);
    let cancel = UsnCancelHandle::new().map_err(|e| e.to_string())?;
    install_ctrl_c_handler(cancel.clone())?;

    println!(
        "Watching {} (journal={:#x}, start_usn={}). Press Ctrl+C to stop cleanly...",
        vol.identity().mount_point,
        journal_id,
        start_usn
    );

    let final_usn = vol
        .watch_usn_journal(journal_id, start_usn, cancel, |next_usn, records| {
            let changes = normalize_usn_records(&records);
            if changes.is_empty() {
                handle.write(|idx| idx.set_usn_cursor(Some(journal_id), Some(next_usn)));
                return;
            }

            match handle.apply_usn_changes(&changes, Some(next_usn)) {
                Ok((stats, hardlinks)) => {
                    for frn in hardlinks {
                        if let Ok(fresh) = vol.sync_single_file_entries(
                            frn.record_index(),
                            record_size,
                            MftAssembleOptions::default(),
                        ) {
                            let _ = handle.sync_frn_entries(frn, &fresh);
                        }
                    }

                    handle.read(|idx| {
                        let mut out = io::stdout().lock();
                        for c in &changes {
                            let line = match c {
                                UsnChange::Create { name, is_dir, .. } => format!(
                                    "[CREATE] {} {}",
                                    if *is_dir { "<DIR>" } else { "     " },
                                    name
                                ),
                                UsnChange::Delete { name, .. } => format!("[DELETE]       {name}"),
                                UsnChange::Rename {
                                    old_name,
                                    new_name,
                                    is_dir,
                                    ..
                                } => format!(
                                    "[RENAME] {} {} -> {}",
                                    if *is_dir { "<DIR>" } else { "     " },
                                    old_name.as_deref().unwrap_or("?"),
                                    new_name
                                ),
                                UsnChange::HardLinkChanged { file_ref } => {
                                    format!("[HLINK ]       frn={}", file_ref.record_index())
                                }
                                UsnChange::MetadataChanged { name, .. } => {
                                    format!("[META  ]       {name}")
                                }
                            };
                            if writeln!(out, "{line}").is_err() {
                                return;
                            }
                        }
                        if stats.compacted {
                            let _ = writeln!(
                                out,
                                "[COMPACT] live_entries={} usn={}",
                                idx.live_len(),
                                next_usn
                            );
                        }
                    });
                }
                Err(err) => {
                    let _ = writeln!(io::stderr(), "failed to apply USN batch: {err}");
                }
            }
        })
        .map_err(|e| e.to_string())?;

    println!("\nWatcher stopped cleanly at USN {final_usn}.");
    if let Some(ref path) = db_path {
        let save_stats = handle
            .write(|idx| save_snapshot(idx, path))
            .map_err(|e| e.to_string())?;
        println!(
            "Saved snapshot {} ({} entries, {:.2} MiB) in {:.1} ms.",
            path.display(),
            save_stats.entries,
            bytes_to_mib(save_stats.compressed_bytes),
            save_stats.elapsed_ms
        );
    }

    Ok(())
}

/// Resolves the snapshot file path for `es bench`, returning `(path, should_delete_after)`.
/// Only auto-created temp snapshots are deleted; user-specified `--db` paths are always preserved!
fn resolve_bench_db(db_path: Option<PathBuf>) -> (PathBuf, bool) {
    match db_path {
        Some(user_path) => (user_path, false),
        None => (
            std::env::temp_dir().join(format!("rust-everything-bench-{}.db", std::process::id())),
            true,
        ),
    }
}

fn cmd_bench(args: &[String]) -> Result<(), String> {
    let mut synthetic_count: Option<usize> = None;
    let mut drive: Option<String> = None;
    let mut db_path: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--synthetic" => {
                i += 1;
                let n: usize = args
                    .get(i)
                    .ok_or("--synthetic requires entry count (e.g. 1000000)")?
                    .parse()
                    .map_err(|_| "invalid --synthetic count")?;
                synthetic_count = Some(n);
            }
            "--db" => {
                i += 1;
                db_path = Some(PathBuf::from(args.get(i).ok_or("--db requires a path")?));
            }
            other if !other.starts_with('-') && drive.is_none() => {
                drive = Some(other.to_string());
            }
            other => return Err(format!("unexpected argument '{other}'")),
        }
        i += 1;
    }

    let mut index = if let Some(n) = synthetic_count {
        println!("Synthesizing {n} realistic NTFS entries (dirs + ASCII + CJK + mixed)...");
        let gen_start = Instant::now();
        let entries = generate_synthetic_mft_entries(n);
        let gen_ms = gen_start.elapsed().as_secs_f64() * 1000.0;

        let build_start = Instant::now();
        let idx = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "S:".into(),
                device_path: r"\\.\S:".into(),
                volume_guid: r"\\?\Volume{SYNTHETIC}\".into(),
                label: "SyntheticBench".into(),
                serial_number: 0x594E_5448,
            },
            None,
            entries,
            0,
        )
        .map_err(|e| e.to_string())?;
        let build_ms = build_start.elapsed().as_secs_f64() * 1000.0;
        println!("Synthetic gen: {gen_ms:.1} ms | Index build + pre-sort: {build_ms:.1} ms");
        idx
    } else if let Some(ref drv) = drive {
        let (_, idx) = scan_and_build(drv)?;
        idx
    } else {
        return Err("usage: es bench [<drive> | --synthetic <N>] [--db <path>]".into());
    };

    print_memory_summary(&index);

    let (bench_db, is_temp_db) = resolve_bench_db(db_path);
    let save_stats = save_snapshot(&mut index, &bench_db).map_err(|e| e.to_string())?;
    let (loaded, load_stats) = load_snapshot(&bench_db).map_err(|e| e.to_string())?;
    println!(
        "Snapshot save : {:>7.1} ms | {:.2} MiB -> {:.2} MiB ({:.2}x LZ4)",
        save_stats.elapsed_ms,
        bytes_to_mib(save_stats.uncompressed_bytes),
        bytes_to_mib(save_stats.compressed_bytes),
        save_stats.compression_ratio()
    );
    println!(
        "Snapshot load : {:>7.1} ms | {} entries verified via CRC32",
        load_stats.elapsed_ms, load_stats.entries
    );
    if is_temp_db {
        let _ = std::fs::remove_file(&bench_db);
    }

    let queries: [(&str, SearchOptions); 12] = [
        ("notepad", SearchOptions { limit: Some(100), ..Default::default() }),
        ("Cargo.toml", SearchOptions { limit: Some(100), ..Default::default() }),
        ("项目规划", SearchOptions { limit: Some(100), ..Default::default() }),
        ("xmgh (Pinyin)", SearchOptions { limit: Some(100), pinyin_enabled: true, ..Default::default() }),
        ("(ext:rs | ext:toml) !test", SearchOptions { limit: Some(100), ..Default::default() }),
        ("note*.exe", SearchOptions { limit: Some(100), ..Default::default() }),
        ("size:>3mb ext:rs", SearchOptions { limit: Some(100), sort_col: SortColumn::Size, sort_order: SortOrder::Desc, ..Default::default() }),
        ("regex:^report_2026_1\\d\\d\\.", SearchOptions { limit: Some(100), ..Default::default() }),
        ("folder: module", SearchOptions { limit: Some(100), ..Default::default() }),
        ("a", SearchOptions { limit: Some(100), ..Default::default() }),
        ("", SearchOptions { limit: Some(100), ..Default::default() }),
        ("", SearchOptions { limit: Some(100), sort_col: SortColumn::Size, sort_order: SortOrder::Desc, ..Default::default() }),
    ];

    let token = QueryCancelToken::never();
    println!();
    println!("{:<32} {:>10} {:>10} {:>10}", "Query", "Matches", "Cold(ms)", "Warm(ms)");
    println!("{}", "-".repeat(66));
    for (idx_q, (label, opts)) in queries.iter().enumerate() {
        let actual_q = if idx_q == 3 { "xmgh" } else { *label };
        let compiled = CompiledQuery::parse(actual_q);
        let cold = search_volume_with_options(&loaded, &compiled, *opts, &token);
        let mut warm_us = Vec::with_capacity(5);
        for _ in 0..5 {
            warm_us.push(search_volume_with_options(&loaded, &compiled, *opts, &token).elapsed_us);
        }
        warm_us.sort_unstable();
        let median_ms = warm_us[warm_us.len() / 2] as f64 / 1000.0;
        let disp = match idx_q {
            10 => "<empty/all Name Asc>",
            11 => "<empty/all Size Desc>",
            _ => *label,
        };
        println!(
            "{:<32} {:>10} {:>10.3} {:>10.3}",
            disp,
            cold.total_matches,
            cold.elapsed_us as f64 / 1000.0,
            median_ms
        );
    }

    Ok(())
}

fn scan_and_build(drive: &str) -> Result<(NtfsVolume, VolumeIndex), String> {
    let vol = NtfsVolume::open(drive).map_err(|e| e.to_string())?;
    let scan = vol
        .scan_mft_raw(MftAssembleOptions::default())
        .map_err(|e| e.to_string())?;

    println!(
        "Raw $MFT scan [{}]: {} entries ({} in-use / {} visited, {} extents, {:.1} MiB read, {} fixup errs) in {:.1} ms",
        scan.identity.mount_point,
        scan.stats.emitted_entries,
        scan.stats.in_use_records,
        scan.stats.total_records_visited,
        scan.stats.mft_extents,
        bytes_to_mib(scan.stats.mft_bytes_read),
        scan.stats.fixup_errors,
        scan.stats.elapsed_ms
    );

    let build_start = Instant::now();
    let index = VolumeIndex::from_mft_entries(scan.identity, scan.usn_anchor, scan.entries, 0)
        .map_err(|e| e.to_string())?;
    let build_ms = build_start.elapsed().as_secs_f64() * 1000.0;
    println!("Index build + pre-sort: {build_ms:.1} ms");

    Ok((vol, index))
}

fn catchup_volume_usn(vol: &NtfsVolume, index: &mut VolumeIndex) -> Result<usize, String> {
    let (Some(journal_id), Some(last_usn)) = (index.usn_journal_id(), index.last_usn()) else {
        return Ok(0);
    };
    let (next_usn, records) = match vol.read_usn_delta(journal_id, last_usn) {
        Ok(res) => res,
        Err(NtfsError::JournalNotActive { .. }) => return Ok(0),
        Err(err) => return Err(err.to_string()),
    };
    let count = records.len();
    let changes = normalize_usn_records(&records);
    let (_, hardlinks) = index
        .apply_usn_changes(&changes, Some(next_usn))
        .map_err(|e| e.to_string())?;

    if !hardlinks.is_empty() {
        let rec_size = vol
            .volume_data()
            .map(|d| d.bytes_per_file_record_segment as usize)
            .unwrap_or(1024);
        for frn in hardlinks {
            if let Ok(fresh) = vol.sync_single_file_entries(
                frn.record_index(),
                rec_size,
                MftAssembleOptions::default(),
            ) {
                let _ = index.sync_frn_entries(frn, &fresh);
            }
        }
    }

    Ok(count)
}

fn print_memory_summary(index: &VolumeIndex) {
    let mem = index.memory_stats();
    let rss = process_working_set_bytes();
    println!(
        "Index memory  : {:.2} MiB ({:.1} B/entry across {} live entries) [arena={:.1}M, hot={:.1}M, cold={:.1}M, frn={:.1}M]{}",
        bytes_to_mib(mem.total_bytes() as u64),
        mem.bytes_per_live_entry(),
        mem.live_entries,
        bytes_to_mib(mem.arena_alloc_bytes as u64),
        bytes_to_mib(mem.hot_bytes as u64),
        bytes_to_mib(mem.cold_bytes as u64),
        bytes_to_mib(mem.frn_lookup_bytes as u64),
        rss.map(|b| format!(" | Process RSS: {:.2} MiB", bytes_to_mib(b)))
            .unwrap_or_default()
    );
}

fn run_and_print_query(index: &VolumeIndex, query_str: &str, opts: SearchOptions) -> Result<(), String> {
    let compiled = CompiledQuery::parse(query_str);
    let res = search_volume_with_options(index, &compiled, opts, &QueryCancelToken::never());
    let mut out = io::stdout().lock();
    let header = format!(
        "Query '{}' -> {} matches (showing {}) in {:.3} ms",
        query_str,
        res.total_matches,
        res.hits.len(),
        res.elapsed_us as f64 / 1000.0
    );
    if !writeln_stdout(&mut out, &header)? {
        return Ok(());
    }
    let tz_offset = local_utc_offset_secs();
    for &id in &res.hits {
        let h = index.hot_entry(id);
        let kind = if h.is_dir() { "<DIR>" } else { "     " };
        let size_str = if h.is_dir() {
            String::new()
        } else {
            format_size(index.size_of(id))
        };
        let dm = format_filetime(index.mtime_of(id), tz_offset);
        let line = format!("  {} {:>10}  {:<16}  {}", kind, size_str, dm, index.full_path(id));
        if !writeln_stdout(&mut out, &line)? {
            return Ok(());
        }
    }
    Ok(())
}

fn run_repl(index: &VolumeIndex, opts: SearchOptions) -> Result<(), String> {
    println!("\nInteractive search REPL (type query, e.g. `(ext:rs | ext:toml) !target`, or `:q` to quit):");
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if matches!(trimmed, ":q" | ":quit" | "exit") {
            break;
        }
        run_and_print_query(index, trimmed, opts)?;
        if write!(stdout, "\nsearch> ").is_err() || stdout.flush().is_err() {
            break;
        }
    }
    Ok(())
}

fn generate_synthetic_mft_entries(count: usize) -> Vec<MftEntry> {
    let mut entries = Vec::with_capacity(count);
    entries.push(MftEntry {
        file_ref: FileRef::new(MFT_RECORD_ROOT, 5),
        parent_ref: FileRef::new(MFT_RECORD_ROOT, 5),
        name: ".".into(),
        is_dir: true,
        file_attributes: FILE_ATTR_DIRECTORY,
        size: 0,
        mtime: 133_800_000_000_000_000,
        ctime: 133_800_000_000_000_000,
    });

    let top_dirs = [
        "Windows",
        "Users",
        "Program Files",
        "Projects",
        "Workspaces",
        "Documents",
        "Games",
        "Tools",
    ];
    let sub_dirs = [
        "System32",
        "src",
        "core",
        "module_alpha",
        "module_beta",
        "target",
        "assets",
        "docs",
        "项目文档",
        "构建产物",
    ];
    let exts = ["rs", "toml", "dll", "exe", "json", "md", "docx", "png", "log", "txt"];
    let stems = [
        "main",
        "lib",
        "config",
        "service",
        "handler",
        "worker",
        "cache",
        "index",
        "report_2026",
        "项目规划",
        "季度报告_2026",
        "test_fixture",
        "notepad",
        "Cargo",
    ];

    let dir_target = (count / 20).clamp(16, 60_000);
    let mut next_frn: u64 = 100;
    let mut dir_frns: Vec<u64> = Vec::with_capacity(dir_target);

    for d in 0..dir_target {
        let frn = next_frn;
        next_frn += 1;
        let parent = if d < top_dirs.len() {
            MFT_RECORD_ROOT
        } else {
            dir_frns[d % dir_frns.len()]
        };
        let name = if d < top_dirs.len() {
            top_dirs[d].to_string()
        } else {
            format!("{}_{}", sub_dirs[d % sub_dirs.len()], d)
        };
        entries.push(MftEntry {
            file_ref: FileRef::new(frn, 1),
            parent_ref: FileRef::new(parent, 1),
            name,
            is_dir: true,
            file_attributes: FILE_ATTR_DIRECTORY,
            size: 0,
            mtime: 133_800_000_000_000_000 + d as i64,
            ctime: 133_800_000_000_000_000,
        });
        dir_frns.push(frn);
    }

    let remaining = count.saturating_sub(entries.len());
    for i in 0..remaining {
        let frn = next_frn;
        next_frn += 1;
        let parent = dir_frns[i % dir_frns.len()];
        let stem = stems[i % stems.len()];
        let ext = exts[(i / 7) % exts.len()];
        let name = if i == 0 {
            "notepad.exe".to_string()
        } else if i == 1 {
            "Cargo.toml".to_string()
        } else {
            format!("{stem}_{i}.{ext}")
        };
        entries.push(MftEntry {
            file_ref: FileRef::new(frn, 1),
            parent_ref: FileRef::new(parent, 1),
            name,
            is_dir: false,
            file_attributes: FILE_ATTR_ARCHIVE,
            size: ((i as u64).wrapping_mul(131_542_391) % (4 * 1024 * 1024)) + 64,
            mtime: 133_800_000_000_000_000 + i as i64,
            ctime: 133_800_000_000_000_000,
        });
    }

    entries
}

fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(windows)]
fn process_working_set_bytes() -> Option<u64> {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;

    let mut pmc = PROCESS_MEMORY_COUNTERS::default();
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
    };
    ok.ok().map(|_| pmc.WorkingSetSize as u64)
}

#[cfg(not(windows))]
fn process_working_set_bytes() -> Option<u64> {
    None
}

#[cfg(windows)]
fn install_ctrl_c_handler(cancel: UsnCancelHandle) -> Result<(), String> {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    use windows::core::BOOL;

    let _ = GLOBAL_CANCEL.set(cancel);

    unsafe extern "system" fn handler(_ctrl_type: u32) -> BOOL {
        if let Some(c) = GLOBAL_CANCEL.get() {
            c.cancel();
            BOOL(1)
        } else {
            BOOL(0)
        }
    }

    unsafe { SetConsoleCtrlHandler(Some(handler), true) }.map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(not(windows))]
fn install_ctrl_c_handler(_cancel: UsnCancelHandle) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn sv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn test_filter_wraps_or_query_in_parens_and_supports_double_dash() {
        let parsed = parse_service_query_args(&sv(&[
            "--filter",
            "doc",
            "--",
            "-v",
            "|",
            "--sort",
        ]))
        .expect("parse");
        assert!(!parsed.details, "-- must stop flag parsing");
        assert_eq!(parsed.raw_query, "-v | --sort");
        assert_eq!(
            parsed.effective_query,
            format!("{} (-v | --sort)", BuiltInFilter::Document.query_prefix())
        );

        // --export without -n should not truncate to 50.
        let exp = parse_service_query_args(&sv(&["--export", "out.csv", "foo"])).expect("export");
        assert_eq!(exp.limit, DEFAULT_EXPORT_IPC_LIMIT);

        let exp_etp =
            parse_service_query_args(&sv(&["--etp", "127.0.0.1:2121", "--export", "out.efu"]))
                .expect("etp export");
        assert_eq!(exp_etp.limit, DEFAULT_EXPORT_ETP_LIMIT);

        // Explicit -n overrides export default.
        let exp_explicit =
            parse_service_query_args(&sv(&["--export", "out.txt", "-n", "12"])).expect("explicit");
        assert_eq!(exp_explicit.limit, 12);
    }

    #[test]
    fn test_resolve_efu_arg_absolutizes_and_rejects_extra_args() {
        assert!(resolve_efu_arg(&[]).is_err());
        assert!(resolve_efu_arg(&sv(&["a.efu", "extra.efu"])).is_err());

        let resolved = resolve_efu_arg(&sv(&["relative_list.efu"])).expect("resolve");
        assert!(
            Path::new(&resolved).is_absolute(),
            "expected absolute path, got {resolved}"
        );
        assert!(resolved.ends_with("relative_list.efu"));
    }

    #[test]
    fn test_bench_db_preserves_user_supplied_path() {
        let user = PathBuf::from(r"C:\tmp\my_keep.db");
        let (p, del) = resolve_bench_db(Some(user.clone()));
        assert_eq!(p, user);
        assert!(!del, "user --db must NEVER be deleted");

        let (_tmp, del_tmp) = resolve_bench_db(None);
        assert!(del_tmp, "auto-generated temp bench db should be cleaned up");
    }

    #[test]
    fn test_etp_remote_multiline_greeting_path_column_empty_path_and_errors() {
        // Reject CRLF injection before connecting.
        assert!(
            query_etp_remote(
                "127.0.0.1:1",
                None,
                "foo\r\nQUIT",
                SortColumn::Name,
                false,
                0,
                10,
                false
            )
            .is_err()
        );
        assert!(
            query_etp_remote(
                "127.0.0.1:1",
                Some(&("user\r\n".into(), "pass".into())),
                "foo",
                SortColumn::Name,
                false,
                0,
                10,
                false
            )
            .is_err()
        );

        // Mock server 1: multi-line 220- banner, verifies PATH_COLUMN 1 & metadata columns, returns empty-path + normal-path rows.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.write_all(b"220-Welcome line 1\r\n220-Welcome line 2\r\n220 Ready\r\n")
                .unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut saw_path_col = false;
            let mut saw_size_col = false;
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let cmd = line.trim();
                if cmd == "EVERYTHING PATH_COLUMN 1" {
                    saw_path_col = true;
                    s.write_all(b"200 OK\r\n").unwrap();
                } else if cmd == "EVERYTHING SIZE_COLUMN 1" {
                    saw_size_col = true;
                    s.write_all(b"200 OK\r\n").unwrap();
                } else if cmd == "EVERYTHING QUERY" {
                    assert!(saw_path_col, "client MUST send EVERYTHING PATH_COLUMN 1");
                    assert!(saw_size_col, "client MUST send EVERYTHING SIZE_COLUMN 1 for details/export");
                    s.write_all(
                        b"200-Query results\r\n TOTALRESULTS 2\r\n ITEMCOUNT 2\r\n FILE bare.txt\r\n SIZE 11\r\n FILE doc.md\r\n PATH C:\\Work\r\n SIZE 222\r\n DATE_MODIFIED 133800000000000000\r\n DATE_CREATED 133700000000000000\r\n ATTRIBUTES 32\r\n200 End\r\n",
                    )
                    .unwrap();
                } else if cmd == "QUIT" {
                    s.write_all(b"221 Bye\r\n").unwrap();
                    break;
                } else {
                    s.write_all(b"200 OK\r\n").unwrap();
                }
                s.flush().unwrap();
            }
        });

        let (total, rows) = query_etp_remote(
            &addr.to_string(),
            None,
            "doc",
            SortColumn::Name,
            false,
            0,
            10,
            true,
        )
        .expect("etp query ok");
        assert_eq!(total, 2);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].full_path, "bare.txt", "empty PATH must not emit leading backslash");
        assert_eq!(rows[0].size, 11);
        assert_eq!(rows[1].full_path, r"C:\Work\doc.md");
        assert_eq!(rows[1].size, 222);
        assert_eq!(rows[1].file_attributes, 32);
        srv.join().unwrap();

        // Mock server 2: returns 530 on EVERYTHING command -> client must fail promptly instead of hanging.
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = std::thread::spawn(move || {
            let (mut s, _) = listener2.accept().unwrap();
            s.write_all(b"220 Auth required\r\n").unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            let _ = r.read_line(&mut line);
            s.write_all(b"530 Please login with USER and PASS\r\n").unwrap();
            s.flush().unwrap();
        });

        let err = query_etp_remote(
            &addr2.to_string(),
            None,
            "test",
            SortColumn::Name,
            false,
            0,
            10,
            false,
        )
        .err()
        .expect("must return Err on 530");
        assert!(err.contains("530"), "unexpected error: {err}");
        srv2.join().unwrap();
    }

    #[test]
    fn test_writeln_stdout_handles_broken_pipe_cleanly() {
        struct BrokenPipeWriter;
        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut w = BrokenPipeWriter;
        assert!(!writeln_stdout(&mut w, "hello").unwrap());
    }
}
