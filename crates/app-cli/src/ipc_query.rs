use crate::args::{
    DEFAULT_QUERY_LIMIT, ServiceQueryArgs, format_query_spec_for_text_protocol,
    resolve_single_path_arg,
};
use crate::etp_client::{export_etp_remote_paged, query_etp_remote};
use crate::render::{DisplayRow, STDOUT_BUF_BYTES, bytes_to_mib, emit_query_results, writeln_stdout};
use index_engine::{
    AppConfig, DupeMode, ExclusionRules, ExportFormat, MultiVolumeEngine, QueryCancelToken,
    QuerySpec, SearchOptions, SortOrder, StreamExporter, load_snapshot,
};
use ipc_protocol::{
    IPC_MATCH_CASE, IPC_MATCH_PATH, IPC_MATCH_REGEX, IPC_MATCH_WHOLE_WORD, IpcClient, IpcError,
    IpcRequest, IpcResponse,
};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

const EXPORT_IPC_PAGE_SIZE: u32 = 10_000;

fn dupe_mode_to_u8(mode: DupeMode) -> u8 {
    match mode {
        DupeMode::None => 0,
        DupeMode::Name => 1,
        DupeMode::Size => 2,
        DupeMode::DateModified => 3,
    }
}

fn match_flags_to_ipc(spec: &QuerySpec) -> u8 {
    let mut bits = 0u8;
    if spec.flags.case_sensitive {
        bits |= IPC_MATCH_CASE;
    }
    if spec.flags.whole_word {
        bits |= IPC_MATCH_WHOLE_WORD;
    }
    if spec.flags.match_path {
        bits |= IPC_MATCH_PATH;
    }
    if spec.flags.is_regex {
        bits |= IPC_MATCH_REGEX;
    }
    bits
}

fn build_ipc_search_request(parsed: &ServiceQueryArgs, offset: u32, limit: u32) -> IpcRequest {
    IpcRequest::Search {
        query: parsed.spec.text.clone(),
        sort_col: parsed.sort_col as u8,
        sort_desc: parsed.sort_desc,
        offset,
        limit,
        pinyin_enabled: parsed.pinyin_enabled,
        filter_id: parsed.spec.filter as u8,
        dupe_mode: dupe_mode_to_u8(parsed.spec.dupe_mode),
        match_flags: match_flags_to_ipc(&parsed.spec),
    }
}

pub fn cmd_load_efu(args: &[String]) -> Result<(), String> {
    let abs_path = resolve_single_path_arg(args, "usage: es efu <file.efu>")?;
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

pub fn cmd_unload_efu(args: &[String]) -> Result<(), String> {
    let abs_path = resolve_single_path_arg(args, "usage: es unload-efu <file.efu>")?;
    let client = IpcClient::connect_default().map_err(|e| e.to_string())?;
    match client
        .request(&IpcRequest::UnloadEfu { path: abs_path })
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

pub fn cmd_remove_folder(args: &[String]) -> Result<(), String> {
    let abs_path = resolve_single_path_arg(args, "usage: es remove-folder <dir>")?;
    let client = IpcClient::connect_default().map_err(|e| e.to_string())?;
    match client
        .request(&IpcRequest::RemoveFolder { path: abs_path })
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

pub fn cmd_sources() -> Result<(), String> {
    let client = IpcClient::connect_default().map_err(|e| e.to_string())?;
    match client
        .request(&IpcRequest::GetSources)
        .map_err(|e| e.to_string())?
    {
        IpcResponse::Sources {
            exclusions,
            folders,
            efu_files,
        } => {
            let mut out = BufWriter::with_capacity(STDOUT_BUF_BYTES, io::stdout().lock());
            if !writeln_stdout(&mut out, &format!("Exclusions ({}):", exclusions.len()))? {
                return Ok(());
            }
            for x in exclusions {
                if !writeln_stdout(&mut out, &format!("  {x}"))? {
                    return Ok(());
                }
            }
            if !writeln_stdout(&mut out, &format!("Watched folders ({}):", folders.len()))? {
                return Ok(());
            }
            for f in folders {
                if !writeln_stdout(&mut out, &format!("  {f}"))? {
                    return Ok(());
                }
            }
            if !writeln_stdout(&mut out, &format!("EFU lists ({}):", efu_files.len()))? {
                return Ok(());
            }
            for e in efu_files {
                if !writeln_stdout(&mut out, &format!("  {e}"))? {
                    return Ok(());
                }
            }
            let _ = out.flush();
            Ok(())
        }
        IpcResponse::Error { message } => Err(message),
        other => Err(format!("unexpected IPC response: {other:?}")),
    }
}

fn load_local_fallback_engine() -> Result<MultiVolumeEngine, String> {
    let engine = MultiVolumeEngine::new();
    let cfg = AppConfig::load_default();
    if !cfg.excluded_fragments.is_empty() {
        engine.set_exclusions(ExclusionRules {
            excluded_path_fragments: cfg.excluded_fragments,
        });
    }

    let mut cache_dirs: Vec<PathBuf> = Vec::new();
    if let Some(pd) = std::env::var_os("PROGRAMDATA") {
        cache_dirs.push(PathBuf::from(pd).join("rust-everything").join("cache"));
    }
    if let Some(la) = std::env::var_os("LOCALAPPDATA") {
        cache_dirs.push(PathBuf::from(la).join("rust-everything").join("cache"));
    }

    let mut loaded_any = false;
    for dir in cache_dirs {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if !(name.starts_with("vol_") && name.ends_with(".db")) {
                continue;
            }
            if let Ok((mut idx, _)) = load_snapshot(&path) {
                let vid = engine.allocate_volume_id_for_guid(&idx.identity().volume_guid);
                idx.set_volume_id(vid);
                engine.upsert_volume(idx);
                loaded_any = true;
            }
        }
        if loaded_any {
            return Ok(engine);
        }
    }

    #[cfg(feature = "offline-tools")]
    {
        use index_engine::VolumeIndex;
        use ntfs_core::{MftAssembleOptions, NtfsVolume, enumerate_ntfs_volumes};

        if let Ok(vols) = enumerate_ntfs_volumes() {
            for v in vols {
                if let Ok(ntfs) = NtfsVolume::open(&v.mount_point)
                    && let Ok(scan) = ntfs.scan_mft_raw(MftAssembleOptions::default())
                {
                    let vid = engine.allocate_volume_id_for_guid(&scan.identity.volume_guid);
                    if let Ok(idx) = VolumeIndex::from_mft_entries(
                        scan.identity,
                        scan.usn_anchor,
                        scan.entries,
                        vid,
                    ) {
                        engine.upsert_volume(idx);
                        loaded_any = true;
                    }
                }
            }
        }
    }

    if loaded_any {
        Ok(engine)
    } else {
        Err("everything-svc is not running and no local snapshot cache or elevated NTFS access is available".into())
    }
}

fn export_local_engine(
    engine: &MultiVolumeEngine,
    parsed: &ServiceQueryArgs,
    out_path: &Path,
) -> Result<(), String> {
    let opts = SearchOptions {
        offset: parsed.offset as usize,
        limit: parsed.limit.map(|n| n as usize),
        sort_col: parsed.sort_col,
        sort_order: if parsed.sort_desc {
            SortOrder::Desc
        } else {
            SortOrder::Asc
        },
        pinyin_enabled: parsed.pinyin_enabled,
        ..Default::default()
    };
    let res = engine.search_ids_spec(&parsed.spec, opts, &QueryCancelToken::never());
    let mut exp = StreamExporter::create(out_path, ExportFormat::from_path(out_path))
        .map_err(|e| e.to_string())?;
    let mut scratch = String::with_capacity(260);
    for gid in res.hits {
        let mut write_res: Option<Result<(), String>> = None;
        let _ = engine.with_entry_render_view(gid, &res.volume_epochs, &mut scratch, |v| {
            write_res = Some(
                exp.write_fields(
                    v.full_path,
                    v.size,
                    v.mtime,
                    v.ctime,
                    v.file_attributes,
                    v.is_dir,
                )
                .map_err(|e| e.to_string()),
            );
        });
        if let Some(Err(e)) = write_res {
            return Err(e);
        }
    }
    let written = exp.finish().map_err(|e| e.to_string())?;
    let msg = format!(
        "Exported {written} rows (of {} total matches) to {}",
        res.total_matches,
        out_path.display()
    );
    let mut out = BufWriter::with_capacity(STDOUT_BUF_BYTES, io::stdout().lock());
    let _ = writeln_stdout(&mut out, &msg)?;
    let _ = out.flush();
    Ok(())
}

fn export_ipc_paged(
    client: &IpcClient,
    parsed: &ServiceQueryArgs,
    out_path: &Path,
) -> Result<(), String> {
    let mut attempts = 0usize;
    loop {
        let mut exp = StreamExporter::create(out_path, ExportFormat::from_path(out_path))
            .map_err(|e| e.to_string())?;
        let mut cur_offset = parsed.offset;
        let mut remaining = parsed.limit.map(u64::from);
        let mut expected_version: Option<u64> = None;
        let mut total_matches: u64 = 0;
        let mut restarted = false;

        loop {
            let page_limit = match remaining {
                Some(0) => break,
                Some(rem) => rem.min(EXPORT_IPC_PAGE_SIZE as u64) as u32,
                None => EXPORT_IPC_PAGE_SIZE,
            };
            let resp = client
                .request(&build_ipc_search_request(parsed, cur_offset, page_limit))
                .map_err(|e| e.to_string())?;

            match resp {
                IpcResponse::SearchResult {
                    index_version,
                    total_matches: total,
                    rows,
                    ..
                } => {
                    total_matches = total;
                    if let Some(ev) = expected_version {
                        if index_version != ev && attempts == 0 {
                            attempts += 1;
                            restarted = true;
                            break;
                        }
                    } else {
                        expected_version = Some(index_version);
                    }

                    let got = rows.len() as u64;
                    for r in rows {
                        exp.write_fields(
                            &r.full_path,
                            r.size,
                            r.mtime,
                            r.ctime,
                            r.file_attributes,
                            r.is_dir,
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    if got == 0 {
                        break;
                    }
                    cur_offset = cur_offset.saturating_add(got as u32);
                    if let Some(ref mut rem) = remaining {
                        *rem = rem.saturating_sub(got);
                    }
                    if cur_offset as u64 >= total_matches {
                        break;
                    }
                }
                IpcResponse::Error { message } => return Err(message),
                other => return Err(format!("unexpected IPC response: {other:?}")),
            }
        }

        if restarted {
            continue;
        }
        let written = exp.finish().map_err(|e| e.to_string())?;
        let msg = format!(
            "Exported {written} rows (of {total_matches} total matches) to {}",
            out_path.display()
        );
        let mut out = BufWriter::with_capacity(STDOUT_BUF_BYTES, io::stdout().lock());
        let _ = writeln_stdout(&mut out, &msg)?;
        let _ = out.flush();
        return Ok(());
    }
}

pub fn cmd_service_query(args: &[String]) -> Result<(), String> {
    let parsed = crate::args::parse_service_query_args(args)?;

    if let Some(ref addr) = parsed.etp_addr {
        let etp_query = format_query_spec_for_text_protocol(&parsed.spec);
        let started = Instant::now();
        if let Some(ref out_path) = parsed.export_path {
            let (written, total) = export_etp_remote_paged(
                addr,
                parsed.etp_auth.as_ref(),
                &etp_query,
                parsed.sort_col,
                parsed.sort_desc,
                parsed.offset,
                parsed.limit,
                out_path,
            )?;
            let msg = format!(
                "Exported {written} rows (of {total} total matches) to {}",
                out_path.display()
            );
            let mut out = BufWriter::with_capacity(STDOUT_BUF_BYTES, io::stdout().lock());
            let _ = writeln_stdout(&mut out, &msg)?;
            let _ = out.flush();
            return Ok(());
        }
        let need_metadata = parsed.details && !parsed.count_only;
        let (total, rows) = query_etp_remote(
            addr,
            parsed.etp_auth.as_ref(),
            &etp_query,
            parsed.sort_col,
            parsed.sort_desc,
            parsed.offset,
            parsed.limit.unwrap_or(DEFAULT_QUERY_LIMIT),
            need_metadata,
        )?;
        let elapsed_us = started.elapsed().as_micros() as u64;
        return emit_query_results(
            &rows,
            total,
            Some(elapsed_us),
            parsed.count_only,
            parsed.details,
            None,
        );
    }

    let client = match IpcClient::connect_default() {
        Ok(c) => c,
        Err(IpcError::ServiceUnavailable(_)) => {
            let engine = load_local_fallback_engine()?;
            if let Some(ref out_path) = parsed.export_path {
                return export_local_engine(&engine, &parsed, out_path);
            }
            let opts = SearchOptions {
                offset: parsed.offset as usize,
                limit: parsed.limit.map(|n| n as usize),
                sort_col: parsed.sort_col,
                sort_order: if parsed.sort_desc {
                    SortOrder::Desc
                } else {
                    SortOrder::Asc
                },
                pinyin_enabled: parsed.pinyin_enabled,
                ..Default::default()
            };
            let res = engine.search_ids_spec(&parsed.spec, opts, &QueryCancelToken::never());
            let mut display_rows = Vec::with_capacity(res.hits.len());
            let mut scratch = String::with_capacity(260);
            for gid in res.hits {
                let _ = engine.with_entry_render_view(gid, &res.volume_epochs, &mut scratch, |v| {
                    display_rows.push(DisplayRow {
                        full_path: v.full_path.to_string(),
                        size: v.size,
                        mtime: v.mtime,
                        ctime: v.ctime,
                        file_attributes: v.file_attributes,
                        is_dir: v.is_dir,
                    });
                });
            }
            return emit_query_results(
                &display_rows,
                res.total_matches as u64,
                Some(res.elapsed_us),
                parsed.count_only,
                parsed.details,
                None,
            );
        }
        Err(e) => {
            return Err(format!(
                "{e}. Start `everything-svc console` or install the Windows Service first."
            ));
        }
    };

    if let Some(ref out_path) = parsed.export_path {
        return export_ipc_paged(&client, &parsed, out_path);
    }

    let resp = client
        .request(&build_ipc_search_request(
            &parsed,
            parsed.offset,
            parsed.limit.unwrap_or(DEFAULT_QUERY_LIMIT),
        ))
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
                parsed.count_only,
                parsed.details,
                None,
            )
        }
        IpcResponse::Error { message } => Err(message),
        other => Err(format!("unexpected IPC response: {other:?}")),
    }
}

pub fn cmd_service_stats() -> Result<(), String> {
    let client = IpcClient::connect_default().map_err(|e| e.to_string())?;
    match client
        .request(&IpcRequest::GetStats)
        .map_err(|e| e.to_string())?
    {
        IpcResponse::Stats {
            service_pid,
            volumes,
        } => {
            let mut out = BufWriter::with_capacity(STDOUT_BUF_BYTES, io::stdout().lock());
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
            let _ = out.flush();
            Ok(())
        }
        IpcResponse::Error { message } => Err(message),
        other => Err(format!("unexpected IPC response: {other:?}")),
    }
}
