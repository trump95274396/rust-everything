use crate::etp_server::{EtpServerConfig, spawn_etp_server};
use crate::http_server::{HttpServerConfig, spawn_http_server};
use index_engine::{
    ExclusionRules, MultiVolumeEngine, SearchOptions, SortColumn, SortOrder, VolumeIndex,
    import_efu, load_snapshot, save_snapshot, scan_directory_tree,
};
use ipc_protocol::{
    DEFAULT_PIPE_NAME, IpcClient, IpcRequest, IpcResponse, IpcRow, IpcVolumeStat,
    PipeServerInstance,
};
use ntfs_core::{
    MftAssembleOptions, NtfsError, NtfsVolume, UsnCancelHandle, VolumeIdentity,
    enumerate_ntfs_volumes, normalize_usn_records,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct ServiceConfig {
    pub pipe_name: String,
    pub cache_dir: PathBuf,
    pub http_bind: Option<String>,
    pub http_auth: Option<(String, String)>,
    pub http_download: bool,
    pub etp_bind: Option<String>,
    pub extra_folders: Vec<PathBuf>,
    pub efu_files: Vec<PathBuf>,
}

impl Default for ServiceConfig {
    fn default() -> Self {
        let base = std::env::var_os("PROGRAMDATA")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Self {
            pipe_name: DEFAULT_PIPE_NAME.to_string(),
            cache_dir: base.join("rust-everything").join("cache"),
            http_bind: None,
            http_auth: None,
            http_download: false,
            etp_bind: None,
            extra_folders: Vec::new(),
            efu_files: Vec::new(),
        }
    }
}

/// Core indexing + USN watcher + Named Pipe IPC + HTTP + ETP runtime shared by SCM service and console mode.
pub fn run_service_runtime(config: ServiceConfig, cancel: UsnCancelHandle) -> Result<(), String> {
    let _ = std::fs::create_dir_all(&config.cache_dir);
    let engine = MultiVolumeEngine::new();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let mut watcher_handles: Vec<JoinHandle<()>> = Vec::new();

    // 1. Index all local NTFS volumes (cold-load `.db` + USN catchup, else raw `$MFT` scan).
    match enumerate_ntfs_volumes() {
        Ok(vols) => {
            for (v_idx, vol_id) in vols.into_iter().enumerate() {
                match load_or_scan_ntfs(&vol_id, v_idx as u8, &config.cache_dir) {
                    Ok((index, record_size)) => {
                        let journal_id = index.usn_journal_id();
                        let start_usn = index.last_usn();
                        let mount = index.identity().mount_point.clone();
                        let live = index.live_len();
                        engine.upsert_volume(index);
                        tracing::info!(volume = %mount, entries = live, "volume online");

                        if let (Some(jid), Some(usn)) = (journal_id, start_usn) {
                            let eng = engine.clone();
                            let c = cancel.clone();
                            let drv = mount.clone();
                            let jh = std::thread::Builder::new()
                                .name(format!("usn-watch-{drv}"))
                                .spawn(move || {
                                    watch_ntfs_loop(&drv, jid, usn, record_size, eng, c);
                                })
                                .map_err(|e| e.to_string())?;
                            watcher_handles.push(jh);
                        }
                    }
                    Err(err) => {
                        tracing::warn!(volume = %vol_id.mount_point, error = %err, "skipped NTFS volume");
                    }
                }
            }
        }
        Err(err) => tracing::warn!(error = %err, "failed to enumerate NTFS volumes"),
    }

    // 2. Index any explicitly configured non-NTFS / custom folders & offline `.efu` file lists.
    for folder in &config.extra_folders {
        match scan_directory_tree(folder, engine.volume_count() as u8, None) {
            Ok(idx) => {
                tracing::info!(folder = %folder.display(), entries = idx.live_len(), "folder indexed");
                engine.upsert_volume(idx);
            }
            Err(err) => {
                tracing::warn!(folder = %folder.display(), error = %err, "folder scan failed");
            }
        }
    }
    for efu_path in &config.efu_files {
        match import_efu(efu_path, engine.volume_count() as u8) {
            Ok(idx) => {
                tracing::info!(efu = %efu_path.display(), entries = idx.live_len(), "EFU file list loaded");
                engine.upsert_volume(idx);
            }
            Err(err) => {
                tracing::warn!(efu = %efu_path.display(), error = %err, "EFU load failed");
            }
        }
    }

    // 3. Optional HTTP Web Search + JSON API + File Download server.
    let http_handle = if let Some(ref addr) = config.http_bind {
        let http_cfg = HttpServerConfig {
            bind_addr: addr.clone(),
            basic_auth: config.http_auth.clone(),
            allow_download: config.http_download,
        };
        match spawn_http_server(http_cfg, engine.clone(), Arc::clone(&stop_flag)) {
            Ok(h) => Some(h),
            Err(e) => {
                tracing::error!(addr = %addr, error = %e, "failed to start HTTP server");
                None
            }
        }
    } else {
        None
    };

    // 4. Optional ETP/FTP remote query server.
    let etp_handle = if let Some(ref addr) = config.etp_bind {
        let etp_cfg = EtpServerConfig {
            bind_addr: addr.clone(),
            auth: config.http_auth.clone(),
        };
        match spawn_etp_server(etp_cfg, engine.clone(), Arc::clone(&stop_flag)) {
            Ok(h) => Some(h),
            Err(e) => {
                tracing::error!(addr = %addr, error = %e, "failed to start ETP server");
                None
            }
        }
    } else {
        None
    };

    // 5. Spawn Named Pipe IPC accept loop in a dedicated thread so `cancel` can wake it cleanly.
    let pipe_name = config.pipe_name.clone();
    let pipe_engine = engine.clone();
    let pipe_stop = Arc::clone(&stop_flag);
    let cache_dir_ipc = config.cache_dir.clone();
    let pipe_thread = std::thread::Builder::new()
        .name("ipc-pipe-accept".into())
        .spawn(move || {
            while !pipe_stop.load(Ordering::Relaxed) {
                let server = match PipeServerInstance::create(&pipe_name) {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::error!(error = %e, "failed to create Named Pipe instance");
                        std::thread::sleep(Duration::from_millis(250));
                        continue;
                    }
                };
                if server.accept().is_err() {
                    continue;
                }
                if pipe_stop.load(Ordering::Relaxed) {
                    break;
                }
                let eng = pipe_engine.clone();
                let cdir = cache_dir_ipc.clone();
                std::thread::spawn(move || {
                    server.serve_loop(|req| handle_ipc_request(req, &eng, &cdir));
                });
            }
        })
        .map_err(|e| e.to_string())?;

    // 6. Block until `cancel` is triggered (SCM STOP or Ctrl+C).
    while !cancel.is_cancelled() {
        std::thread::sleep(Duration::from_millis(150));
    }

    tracing::info!("shutting down service runtime...");
    stop_flag.store(true, Ordering::SeqCst);

    // Poke our own Named Pipe once to unblock `ConnectNamedPipe`.
    let _ = IpcClient::connect(&config.pipe_name, 100);
    let _ = pipe_thread.join();
    if let Some(h) = http_handle {
        let _ = h.join();
    }
    if let Some(h) = etp_handle {
        let _ = h.join();
    }
    for h in watcher_handles {
        let _ = h.join();
    }

    // 7. Flush updated `.db` snapshots atomically on clean exit.
    engine.with_all_volumes_mut(|vol| {
        let guid = &vol.identity().volume_guid;
        if guid.starts_with("folder:") || guid.starts_with("efu:") {
            return;
        }
        let db_path = cache_path_for(&config.cache_dir, vol.identity());
        match save_snapshot(vol, &db_path) {
            Ok(s) => tracing::info!(
                volume = %vol.identity().mount_point,
                entries = s.entries,
                ms = s.elapsed_ms,
                "flushed volume snapshot"
            ),
            Err(e) => tracing::warn!(
                volume = %vol.identity().mount_point,
                error = %e,
                "failed to flush volume snapshot"
            ),
        }
    });

    Ok(())
}

fn cache_path_for(cache_dir: &Path, id: &VolumeIdentity) -> PathBuf {
    let drive_tag = id.mount_point.trim_end_matches(':');
    cache_dir.join(format!("vol_{drive_tag}_{:08x}.db", id.serial_number))
}

fn load_or_scan_ntfs(
    vol_id: &VolumeIdentity,
    volume_idx: u8,
    cache_dir: &Path,
) -> Result<(VolumeIndex, usize), String> {
    let vol = NtfsVolume::open(&vol_id.mount_point).map_err(|e| e.to_string())?;
    let vdata = vol.volume_data().map_err(|e| e.to_string())?;
    let rec_size = vdata.bytes_per_file_record_segment as usize;
    let db_path = cache_path_for(cache_dir, vol_id);

    if db_path.exists()
        && let Ok((mut loaded, stats)) = load_snapshot(&db_path)
        && loaded.identity().volume_guid == vol_id.volume_guid
        && let (Some(jid), Some(last_usn)) = (loaded.usn_journal_id(), loaded.last_usn())
        && let Ok((next_usn, recs)) = vol.read_usn_delta(jid, last_usn)
    {
        let changes = normalize_usn_records(&recs);
        if let Ok((_, hlinks)) = loaded.apply_usn_changes(&changes, Some(next_usn)) {
            for frn in hlinks {
                if let Ok(fresh) = vol.sync_single_file_entries(
                    frn.record_index(),
                    rec_size,
                    MftAssembleOptions::default(),
                ) {
                    let _ = loaded.sync_frn_entries(frn, &fresh);
                }
            }
            tracing::info!(
                volume = %vol_id.mount_point,
                entries = stats.entries,
                load_ms = stats.elapsed_ms,
                usn_replayed = recs.len(),
                "warm-loaded volume from .db cache"
            );
            return Ok((loaded, rec_size));
        }
    }

    let scan = vol
        .scan_mft_raw(MftAssembleOptions::default())
        .map_err(|e| e.to_string())?;
    let mut index =
        VolumeIndex::from_mft_entries(scan.identity, scan.usn_anchor, scan.entries, volume_idx)
            .map_err(|e| e.to_string())?;

    if let (Some(jid), Some(usn)) = (index.usn_journal_id(), index.last_usn())
        && let Ok((next_usn, recs)) = vol.read_usn_delta(jid, usn)
    {
        let changes = normalize_usn_records(&recs);
        let _ = index.apply_usn_changes(&changes, Some(next_usn));
    }

    let _ = save_snapshot(&mut index, &db_path);
    Ok((index, rec_size))
}

fn watch_ntfs_loop(
    drive: &str,
    mut journal_id: u64,
    mut start_usn: i64,
    record_size: usize,
    engine: MultiVolumeEngine,
    cancel: UsnCancelHandle,
) {
    while !cancel.is_cancelled() {
        let Ok(vol) = NtfsVolume::open(drive) else {
            std::thread::sleep(Duration::from_secs(5));
            continue;
        };

        let res = vol.watch_usn_journal(journal_id, start_usn, cancel.clone(), |next_usn, recs| {
            let changes = normalize_usn_records(&recs);
            if changes.is_empty() {
                engine.with_all_volumes_mut(|v| {
                    if v.identity().mount_point.eq_ignore_ascii_case(drive) {
                        v.set_usn_cursor(Some(journal_id), Some(next_usn));
                    }
                });
                return;
            }
            let hardlinks = engine
                .with_volume_mut(drive, |v| v.apply_usn_changes(&changes, Some(next_usn)))
                .and_then(|r| r.ok())
                .map(|(_, h)| h)
                .unwrap_or_default();
            for frn in hardlinks {
                if let Ok(fresh) = vol.sync_single_file_entries(
                    frn.record_index(),
                    record_size,
                    MftAssembleOptions::default(),
                ) {
                    engine.with_volume_mut(drive, |v| {
                        let _ = v.sync_frn_entries(frn, &fresh);
                    });
                }
            }
        });

        match res {
            Ok(_) => break,
            Err(NtfsError::JournalReset { .. }) => {
                tracing::warn!(volume = %drive, "USN journal reset detected; rescanning $MFT");
                if let Ok(scan) = vol.scan_mft_raw(MftAssembleOptions::default())
                    && let Ok(fresh) = VolumeIndex::from_mft_entries(
                        scan.identity,
                        scan.usn_anchor,
                        scan.entries,
                        0,
                    )
                {
                    if let (Some(j), Some(u)) = (fresh.usn_journal_id(), fresh.last_usn()) {
                        journal_id = j;
                        start_usn = u;
                    }
                    engine.upsert_volume(fresh);
                }
            }
            Err(err) => {
                tracing::warn!(volume = %drive, error = %err, "USN watch error; retrying in 3s");
                std::thread::sleep(Duration::from_secs(3));
            }
        }
    }
}

fn handle_ipc_request(
    req: IpcRequest,
    engine: &MultiVolumeEngine,
    cache_dir: &Path,
) -> IpcResponse {
    match req {
        IpcRequest::Ping => IpcResponse::Pong {
            version: env!("CARGO_PKG_VERSION").to_string(),
            service_pid: std::process::id(),
            total_entries: engine.total_live_entries() as u64,
            volume_count: engine.volume_count() as u32,
            index_version: engine.index_version(),
        },
        IpcRequest::GetIndexVersion => IpcResponse::IndexVersion {
            version: engine.index_version(),
            total_entries: engine.total_live_entries() as u64,
        },
        IpcRequest::GetStats => {
            let volumes = engine
                .statuses()
                .into_iter()
                .map(|s| IpcVolumeStat {
                    mount_point: s.mount_point,
                    volume_guid: s.volume_guid,
                    label: s.label,
                    live_entries: s.live_entries as u64,
                    memory_bytes: s.memory_bytes as u64,
                    last_usn: s.last_usn,
                })
                .collect();
            IpcResponse::Stats {
                service_pid: std::process::id(),
                volumes,
            }
        }
        IpcRequest::Search {
            query,
            sort_col,
            sort_desc,
            offset,
            limit,
            pinyin_enabled,
        } => {
            let res = engine.search_rows(
                &query,
                SearchOptions {
                    offset: offset as usize,
                    limit: Some((limit as usize).min(50_000)),
                    sort_col: SortColumn::from_u8(sort_col),
                    sort_order: if sort_desc {
                        SortOrder::Desc
                    } else {
                        SortOrder::Asc
                    },
                    pinyin_enabled,
                },
            );
            let rows = res
                .rows
                .into_iter()
                .map(|r| IpcRow {
                    name: r.name,
                    parent_path: r.parent_path,
                    full_path: r.full_path,
                    extension: r.extension,
                    size: r.size,
                    mtime: r.mtime,
                    ctime: r.ctime,
                    is_dir: r.is_dir,
                    file_attributes: r.file_attributes,
                })
                .collect();
            IpcResponse::SearchResult {
                total_matches: res.total_matches as u64,
                elapsed_us: res.elapsed_us,
                index_version: res.index_version,
                rows,
            }
        }
        IpcRequest::RescanAll => {
            let mut count = 0usize;
            if let Ok(vols) = enumerate_ntfs_volumes() {
                for (i, v) in vols.into_iter().enumerate() {
                    if let Ok(ntfs) = NtfsVolume::open(&v.mount_point)
                        && let Ok(scan) = ntfs.scan_mft_raw(MftAssembleOptions::default())
                        && let Ok(mut idx) = VolumeIndex::from_mft_entries(
                            scan.identity,
                            scan.usn_anchor,
                            scan.entries,
                            i as u8,
                        )
                    {
                        let _ = save_snapshot(&mut idx, &cache_path_for(cache_dir, &v));
                        engine.upsert_volume(idx);
                        count += 1;
                    }
                }
            }
            IpcResponse::Ack {
                message: format!("rescanned {count} NTFS volumes"),
            }
        }
        IpcRequest::AddFolder { path } => match scan_directory_tree(
            Path::new(&path),
            engine.volume_count() as u8,
            None,
        ) {
            Ok(idx) => {
                let n = idx.live_len();
                engine.upsert_volume(idx);
                IpcResponse::Ack {
                    message: format!("indexed {n} entries from {path}"),
                }
            }
            Err(e) => IpcResponse::Error {
                message: e.to_string(),
            },
        },
        IpcRequest::SetExclusions { fragments } => {
            let n = fragments.len();
            engine.set_exclusions(ExclusionRules {
                excluded_path_fragments: fragments,
            });
            IpcResponse::Ack {
                message: format!("applied {n} exclusion rules"),
            }
        }
        IpcRequest::LoadEfu { path } => {
            match import_efu(Path::new(&path), engine.volume_count() as u8) {
                Ok(idx) => {
                    let n = idx.live_len();
                    engine.upsert_volume(idx);
                    IpcResponse::Ack {
                        message: format!("loaded {n} EFU entries from {path}"),
                    }
                }
                Err(e) => IpcResponse::Error {
                    message: e.to_string(),
                },
            }
        }
    }
}
