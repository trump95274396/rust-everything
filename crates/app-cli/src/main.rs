use index_engine::{
    BuiltInFilter, CompiledQuery, ExportRow, IndexHandle, QueryCancelToken, SearchOptions,
    SortColumn, SortOrder, VolumeIndex, export_csv, export_efu, export_txt, format_filetime,
    load_snapshot, save_snapshot, search_volume_with_options,
};
use ipc_protocol::{IpcClient, IpcRequest, IpcResponse};
use ntfs_core::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MFT_RECORD_FIRST_USER, MFT_RECORD_ROOT,
    MftAssembleOptions, MftEntry, NtfsError, NtfsVolume, UsnCancelHandle, UsnChange,
    VolumeIdentity, enumerate_ntfs_volumes, normalize_usn_records,
};
use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;
use tracing_subscriber::EnvFilter;

static GLOBAL_CANCEL: OnceLock<UsnCancelHandle> = OnceLock::new();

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
            eprintln!("error: {msg}");
            1
        }
    };
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

fn print_usage() {
    println!(
        r#"es (rust-everything CLI) — Instant NTFS Search, Verification & Benchmark Tool

USAGE:
  es query <terms...> [--filter all|audio|zip|doc|exe|folder|pic|video]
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

TIP: Any unrecognized leading argument is treated as `es query <args...>` just like Voidtools es.exe!"#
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

fn cmd_load_efu(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("usage: es efu <file.efu>")?;
    let client = IpcClient::connect_default().map_err(|e| e.to_string())?;
    match client
        .request(&IpcRequest::LoadEfu {
            path: path.to_string(),
        })
        .map_err(|e| e.to_string())?
    {
        IpcResponse::Ack { message } => {
            println!("{message}");
            Ok(())
        }
        IpcResponse::Error { message } => Err(message),
        other => Err(format!("unexpected IPC response: {other:?}")),
    }
}

fn cmd_service_query(args: &[String]) -> Result<(), String> {
    let mut sort_col = SortColumn::Name;
    let mut sort_desc = false;
    let mut limit: u32 = 50;
    let mut offset: u32 = 0;
    let mut pinyin_enabled = true;
    let mut details = false;
    let mut filter = BuiltInFilter::All;
    let mut export_path: Option<PathBuf> = None;
    let mut etp_addr: Option<String> = None;
    let mut etp_auth: Option<(String, String)> = None;
    let mut terms: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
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
                limit = args
                    .get(i)
                    .ok_or("--limit requires a number")?
                    .parse()
                    .map_err(|_| "invalid --limit")?;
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

    let raw_query = terms.join(" ");
    let query = if filter.query_prefix().is_empty() {
        raw_query
    } else if raw_query.trim().is_empty() {
        filter.query_prefix().to_string()
    } else {
        format!("{} {raw_query}", filter.query_prefix())
    };

    if let Some(addr) = etp_addr {
        return query_etp_remote(&addr, etp_auth.as_ref(), &query, sort_col, sort_desc, offset, limit);
    }

    let client = IpcClient::connect_default().map_err(|e| {
        format!("{e}. Start `everything-svc console` or install the Windows Service first.")
    })?;

    let resp = client
        .request(&IpcRequest::Search {
            query,
            sort_col: sort_col as u8,
            sort_desc,
            offset,
            limit,
            pinyin_enabled,
        })
        .map_err(|e| e.to_string())?;

    match resp {
        IpcResponse::SearchResult {
            total_matches,
            elapsed_us,
            rows,
            ..
        } => {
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
                export_by_ext(&out_path, &exp_rows)?;
                println!(
                    "Exported {} rows (of {} total matches) to {}",
                    exp_rows.len(),
                    total_matches,
                    out_path.display()
                );
                return Ok(());
            }

            if details {
                eprintln!(
                    "Matched {} items (showing {}) in {:.2} ms",
                    total_matches,
                    rows.len(),
                    elapsed_us as f64 / 1000.0
                );
                for r in rows {
                    let kind = if r.is_dir { "<DIR>" } else { "     " };
                    let sz = if r.size == 0 && r.is_dir {
                        String::new()
                    } else {
                        format_size(r.size)
                    };
                    let dm = format_filetime(r.mtime, 8 * 3600);
                    println!("{kind} {sz:>10}  {dm:<16}  {}", r.full_path);
                }
            } else {
                for r in rows {
                    println!("{}", r.full_path);
                }
            }
            Ok(())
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

fn query_etp_remote(
    addr: &str,
    auth: Option<&(String, String)>,
    query: &str,
    sort_col: SortColumn,
    sort_desc: bool,
    offset: u32,
    limit: u32,
) -> Result<(), String> {
    let mut stream = TcpStream::connect(addr).map_err(|e| format!("ETP connect {addr}: {e}"))?;
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut line = String::new();
    let _ = reader.read_line(&mut line);

    if let Some((u, p)) = auth {
        writeln!(stream, "USER {u}\r").map_err(|e| e.to_string())?;
        line.clear();
        let _ = reader.read_line(&mut line);
        writeln!(stream, "PASS {p}\r").map_err(|e| e.to_string())?;
        line.clear();
        let _ = reader.read_line(&mut line);
        if !line.starts_with("230") {
            return Err(format!("ETP login failed: {}", line.trim()));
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

    for cmd in [
        format!("EVERYTHING SORT {sort_token}"),
        format!("EVERYTHING OFFSET {offset}"),
        format!("EVERYTHING COUNT {limit}"),
        format!("EVERYTHING SEARCH {query}"),
    ] {
        writeln!(stream, "{cmd}\r").map_err(|e| e.to_string())?;
        line.clear();
        let _ = reader.read_line(&mut line);
    }

    writeln!(stream, "EVERYTHING QUERY\r").map_err(|e| e.to_string())?;
    let mut cur_name: Option<String> = None;
    let mut cur_path: Option<String> = None;
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.starts_with("200 End") {
            if let Some(n) = cur_name.take() {
                let p = cur_path.take().unwrap_or_default();
                println!("{}\\{}", p.trim_end_matches('\\'), n);
            }
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("FILE ").or_else(|| trimmed.strip_prefix("FOLDER ")) {
            if let Some(n) = cur_name.take() {
                let p = cur_path.take().unwrap_or_default();
                println!("{}\\{}", p.trim_end_matches('\\'), n);
            }
            cur_name = Some(rest.to_string());
        } else if let Some(rest) = trimmed.strip_prefix("PATH ") {
            cur_path = Some(rest.to_string());
        }
    }
    let _ = writeln!(stream, "QUIT\r");
    Ok(())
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
            println!("everything-svc PID: {service_pid}");
            println!(
                "{:<16} {:>12} {:>12} {:>16}  GUID",
                "Mount", "Entries", "Memory(MiB)", "LastUSN"
            );
            println!("{}", "-".repeat(80));
            let mut total = 0u64;
            for v in volumes {
                total += v.live_entries;
                println!(
                    "{:<16} {:>12} {:>12.2} {:>16}  {}",
                    v.mount_point,
                    v.live_entries,
                    bytes_to_mib(v.memory_bytes),
                    v.last_usn
                        .map(|u| u.to_string())
                        .unwrap_or_else(|| "-".into()),
                    v.volume_guid
                );
            }
            println!("Total indexed objects: {total}");
            Ok(())
        }
        IpcResponse::Error { message } => Err(message),
        other => Err(format!("unexpected IPC response: {other:?}")),
    }
}

fn cmd_volumes() -> Result<(), String> {
    let vols = enumerate_ntfs_volumes().map_err(|e| e.to_string())?;
    if vols.is_empty() {
        println!("No NTFS volumes detected.");
        return Ok(());
    }
    println!("{:<6} {:<18} {:<12} Volume GUID", "Drive", "Label", "Serial");
    println!("{}", "-".repeat(78));
    for v in vols {
        println!(
            "{:<6} {:<18} {:08X}     {}",
            v.mount_point,
            if v.label.is_empty() { "-" } else { &v.label },
            v.serial_number,
            v.volume_guid
        );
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
        run_and_print_query(&index, &q, opts);
    } else if !no_repl {
        run_repl(&index, opts);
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
        run_and_print_query(&index, &q, opts);
    } else if !no_repl {
        run_repl(&index, opts);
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
                        for c in &changes {
                            match c {
                                UsnChange::Create { name, is_dir, .. } => {
                                    println!(
                                        "[CREATE] {} {}",
                                        if *is_dir { "<DIR>" } else { "     " },
                                        name
                                    );
                                }
                                UsnChange::Delete { name, .. } => {
                                    println!("[DELETE]       {name}");
                                }
                                UsnChange::Rename {
                                    old_name,
                                    new_name,
                                    is_dir,
                                    ..
                                } => {
                                    println!(
                                        "[RENAME] {} {} -> {}",
                                        if *is_dir { "<DIR>" } else { "     " },
                                        old_name.as_deref().unwrap_or("?"),
                                        new_name
                                    );
                                }
                                UsnChange::HardLinkChanged { file_ref } => {
                                    println!("[HLINK ]       frn={}", file_ref.record_index());
                                }
                                UsnChange::MetadataChanged { name, .. } => {
                                    println!("[META  ]       {name}");
                                }
                            }
                        }
                        if stats.compacted {
                            println!("[COMPACT] live_entries={} usn={}", idx.live_len(), next_usn);
                        }
                    });
                }
                Err(err) => eprintln!("failed to apply USN batch: {err}"),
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

    let bench_db = db_path.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("rust-everything-bench-{}.db", std::process::id()))
    });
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
    let _ = std::fs::remove_file(&bench_db);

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

fn run_and_print_query(index: &VolumeIndex, query_str: &str, opts: SearchOptions) {
    let compiled = CompiledQuery::parse(query_str);
    let res = search_volume_with_options(index, &compiled, opts, &QueryCancelToken::never());
    println!(
        "Query '{}' -> {} matches (showing {}) in {:.3} ms",
        query_str,
        res.total_matches,
        res.hits.len(),
        res.elapsed_us as f64 / 1000.0
    );
    for &id in &res.hits {
        let h = index.hot_entry(id);
        let kind = if h.is_dir() { "<DIR>" } else { "     " };
        let size_str = if h.is_dir() {
            String::new()
        } else {
            format_size(index.size_of(id))
        };
        let dm = format_filetime(index.mtime_of(id), 8 * 3600);
        println!("  {} {:>10}  {:<16}  {}", kind, size_str, dm, index.full_path(id));
    }
}

fn run_repl(index: &VolumeIndex, opts: SearchOptions) {
    println!("\nInteractive search REPL (type query, e.g. `(ext:rs | ext:toml) !target`, or `:q` to quit):");
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if matches!(trimmed, ":q" | ":quit" | "exit") {
            break;
        }
        run_and_print_query(index, trimmed, opts);
        let _ = write!(stdout, "\nsearch> ");
        let _ = stdout.flush();
    }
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
