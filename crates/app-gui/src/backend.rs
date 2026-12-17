use index_engine::{
    ExclusionRules, ExportRow, GlobalEntryId, MultiVolumeEngine, QueryCancelToken, SearchOptions,
    SearchRow, SortColumn, SortOrder, VolumeIndex, import_efu, load_snapshot, save_snapshot,
    scan_directory_tree,
};
use ipc_protocol::{DEFAULT_PIPE_NAME, IpcClient, IpcRequest, IpcResponse};
use ntfs_core::{
    MftAssembleOptions, NtfsVolume, UsnCancelHandle, enumerate_ntfs_volumes, normalize_usn_records,
};
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_APP_SEARCH_DONE: u32 = WM_APP + 1;
pub const WM_APP_INDEX_READY: u32 = WM_APP + 2;
pub const WM_APP_INDEX_CHANGED: u32 = WM_APP + 3;

#[derive(Debug, Clone)]
pub struct QueryParams {
    pub text: String,
    pub sort_col: SortColumn,
    pub sort_order: SortOrder,
    pub pinyin_enabled: bool,
}

/// Snapshot of the currently displayed search results owned by the UI thread.
pub struct ActiveResults {
    pub total_matches: usize,
    pub elapsed_us: u64,
    pub highlight_terms: Vec<String>,
    pub source: ResultBacking,
}

pub enum ResultBacking {
    /// Zero-allocation ID list into in-process `MultiVolumeEngine`.
    LocalIds(Vec<GlobalEntryId>),
    /// Paged IPC row cache for zero-UAC connection to `everything-svc`.
    IpcPaged {
        query: QueryParams,
        page_offset: usize,
        page_rows: Vec<SearchRow>,
    },
}

impl Default for ActiveResults {
    fn default() -> Self {
        Self {
            total_matches: 0,
            elapsed_us: 0,
            highlight_terms: Vec::new(),
            source: ResultBacking::LocalIds(Vec::new()),
        }
    }
}

#[derive(Debug, Clone)]
pub enum ModeInfo {
    ServiceConnected {
        pid: u32,
        volumes: u32,
        entries: u64,
    },
    DirectNtfs {
        volumes: usize,
    },
    FolderFallback {
        folder: String,
    },
    Initializing,
}

impl ModeInfo {
    pub fn label(&self) -> String {
        match self {
            Self::ServiceConnected { pid, volumes, .. } => {
                format!("后台服务 IPC (PID {pid}, {volumes} 卷)")
            }
            Self::DirectNtfs { volumes } => format!("直读 NTFS ({volumes} 卷)"),
            Self::FolderFallback { folder } => {
                format!("目录模式 ({folder} — 安装后台服务可搜全盘)")
            }
            Self::Initializing => "正在加载索引...".to_string(),
        }
    }
}

enum WorkerCmd {
    Bootstrap { force_rescan: bool },
    Search { params: QueryParams, token: QueryCancelToken },
    Shutdown,
}

/// Manages background indexing, Named Pipe IPC probing, USN watchers, live auto-refresh, and off-thread search.
#[derive(Clone)]
pub struct GuiBackend {
    local_engine: MultiVolumeEngine,
    mode: Arc<Mutex<ModeInfo>>,
    latest_results: Arc<Mutex<ActiveResults>>,
    use_service: Arc<AtomicBool>,
    tx: Sender<WorkerCmd>,
    usn_cancel: UsnCancelHandle,
}

impl GuiBackend {
    pub fn start(hwnd: HWND, initial_exclusions: Vec<String>) -> Self {
        let local_engine = MultiVolumeEngine::new();
        if !initial_exclusions.is_empty() {
            local_engine.set_exclusions(ExclusionRules {
                excluded_path_fragments: initial_exclusions.clone(),
            });
        }
        let mode = Arc::new(Mutex::new(ModeInfo::Initializing));
        let latest_results = Arc::new(Mutex::new(ActiveResults::default()));
        let use_service = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<WorkerCmd>();
        let usn_cancel = UsnCancelHandle::new().expect("CreateEventW failed");

        let eng_bg = local_engine.clone();
        let mode_bg = Arc::clone(&mode);
        let res_bg = Arc::clone(&latest_results);
        let svc_flag_bg = Arc::clone(&use_service);
        let cancel_bg = usn_cancel.clone();
        let init_excl = initial_exclusions;
        let hwnd_raw = hwnd.0 as usize;

        std::thread::Builder::new()
            .name("gui-search-worker".into())
            .spawn(move || {
                let mut is_svc = false;
                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        WorkerCmd::Bootstrap { force_rescan } => {
                            is_svc = bootstrap_backend(
                                &eng_bg,
                                &mode_bg,
                                cancel_bg.clone(),
                                force_rescan,
                                &init_excl,
                            );
                            svc_flag_bg.store(is_svc, Ordering::Release);
                            post_ui(hwnd_raw, WM_APP_INDEX_READY);
                        }
                        WorkerCmd::Search { mut params, mut token } => {
                            while let Ok(next) = rx.try_recv() {
                                match next {
                                    WorkerCmd::Search { params: p, token: t } => {
                                        params = p;
                                        token = t;
                                    }
                                    WorkerCmd::Bootstrap { force_rescan } => {
                                        is_svc = bootstrap_backend(
                                            &eng_bg,
                                            &mode_bg,
                                            cancel_bg.clone(),
                                            force_rescan,
                                            &init_excl,
                                        );
                                        svc_flag_bg.store(is_svc, Ordering::Release);
                                        post_ui(hwnd_raw, WM_APP_INDEX_READY);
                                    }
                                    WorkerCmd::Shutdown => return,
                                }
                            }
                            if token.is_cancelled() {
                                continue;
                            }

                            let next_res = if is_svc {
                                query_service_page(&params, 0, 256)
                            } else {
                                let ids = eng_bg.search_ids(
                                    &params.text,
                                    SearchOptions {
                                        offset: 0,
                                        limit: None,
                                        sort_col: params.sort_col,
                                        sort_order: params.sort_order,
                                        pinyin_enabled: params.pinyin_enabled,
                                    },
                                    &token,
                                );
                                if ids.cancelled {
                                    continue;
                                }
                                ActiveResults {
                                    total_matches: ids.total_matches,
                                    elapsed_us: ids.elapsed_us,
                                    highlight_terms: ids.highlight_terms,
                                    source: ResultBacking::LocalIds(ids.hits),
                                }
                            };

                            *res_bg.lock() = next_res;
                            post_ui(hwnd_raw, WM_APP_SEARCH_DONE);
                        }
                        WorkerCmd::Shutdown => break,
                    }
                }
            })
            .expect("spawn gui worker");

        let backend = Self {
            local_engine,
            mode,
            latest_results,
            use_service,
            tx,
            usn_cancel,
        };
        let _ = backend.tx.send(WorkerCmd::Bootstrap { force_rescan: false });
        backend
    }

    pub fn request_search(&self, params: QueryParams) {
        let token = self.local_engine.coordinator().next_token();
        let _ = self.tx.send(WorkerCmd::Search { params, token });
    }

    pub fn request_rescan(&self) {
        let _ = self.tx.send(WorkerCmd::Bootstrap { force_rescan: true });
    }

    pub fn take_results(&self) -> ActiveResults {
        let mut guard = self.latest_results.lock();
        std::mem::take(&mut *guard)
    }

    pub fn mode_info(&self) -> ModeInfo {
        self.mode.lock().clone()
    }

    pub fn is_loaded(&self) -> bool {
        !matches!(self.mode_info(), ModeInfo::Initializing)
    }

    pub fn total_indexed_entries(&self) -> usize {
        match self.mode_info() {
            ModeInfo::ServiceConnected { entries, .. } => entries as usize,
            _ => self.local_engine.total_live_entries(),
        }
    }

    /// Lightweight index revision poll for real-time USN auto-refresh in the UI.
    pub fn poll_index_version(&self) -> Option<u64> {
        if self.use_service.load(Ordering::Acquire) {
            let client = IpcClient::connect(DEFAULT_PIPE_NAME, 50).ok()?;
            if let Ok(IpcResponse::IndexVersion {
                version,
                total_entries,
            }) = client.request(&IpcRequest::GetIndexVersion)
            {
                let mut m = self.mode.lock();
                if let ModeInfo::ServiceConnected { entries, .. } = &mut *m {
                    *entries = total_entries;
                }
                return Some(version);
            }
            None
        } else {
            Some(self.local_engine.index_version())
        }
    }

    /// Updates path exclusion rules in both the local engine and the running background service.
    pub fn set_exclusions(&self, fragments: Vec<String>) {
        self.local_engine.set_exclusions(ExclusionRules {
            excluded_path_fragments: fragments.clone(),
        });
        if self.use_service.load(Ordering::Acquire)
            && let Ok(client) = IpcClient::connect(DEFAULT_PIPE_NAME, 200)
        {
            let _ = client.request(&IpcRequest::SetExclusions { fragments });
        }
    }

    /// Mounts an offline `.efu` file list into the active index backend.
    pub fn load_efu(&self, path: &Path) -> Result<String, String> {
        if self.use_service.load(Ordering::Acquire) {
            let client = IpcClient::connect(DEFAULT_PIPE_NAME, 300).map_err(|e| e.to_string())?;
            match client
                .request(&IpcRequest::LoadEfu {
                    path: path.to_string_lossy().into_owned(),
                })
                .map_err(|e| e.to_string())?
            {
                IpcResponse::Ack { message } => Ok(message),
                IpcResponse::Error { message } => Err(message),
                other => Err(format!("unexpected response: {other:?}")),
            }
        } else {
            let idx = import_efu(path, self.local_engine.volume_count() as u8)
                .map_err(|e| e.to_string())?;
            let n = idx.live_len();
            self.local_engine.upsert_volume(idx);
            Ok(format!("已加载 {n} 条 EFU 记录"))
        }
    }

    /// Adds a custom watched/non-NTFS folder into the active index backend.
    pub fn add_folder(&self, path: &Path) -> Result<String, String> {
        if self.use_service.load(Ordering::Acquire) {
            let client = IpcClient::connect(DEFAULT_PIPE_NAME, 300).map_err(|e| e.to_string())?;
            match client
                .request(&IpcRequest::AddFolder {
                    path: path.to_string_lossy().into_owned(),
                })
                .map_err(|e| e.to_string())?
            {
                IpcResponse::Ack { message } => Ok(message),
                IpcResponse::Error { message } => Err(message),
                other => Err(format!("unexpected response: {other:?}")),
            }
        } else {
            let idx = scan_directory_tree(path, self.local_engine.volume_count() as u8, None)
                .map_err(|e| e.to_string())?;
            let n = idx.live_len();
            self.local_engine.upsert_volume(idx);
            Ok(format!("已索引目录 {}（{} 个对象）", path.display(), n))
        }
    }

    /// Synchronous query helper used by Voidtools `WM_COPYDATA` IPC and `.efu`/`.csv`/`.txt` export.
    pub fn sync_search(
        &self,
        params: &QueryParams,
        offset: usize,
        limit: usize,
    ) -> (usize, Vec<SearchRow>) {
        if self.use_service.load(Ordering::Acquire) {
            let req = IpcRequest::Search {
                query: params.text.clone(),
                sort_col: params.sort_col as u8,
                sort_desc: params.sort_order == SortOrder::Desc,
                offset: offset as u32,
                limit: limit.min(50_000) as u32,
                pinyin_enabled: params.pinyin_enabled,
            };
            if let Ok(client) = IpcClient::connect(DEFAULT_PIPE_NAME, 250)
                && let Ok(IpcResponse::SearchResult {
                    total_matches,
                    rows,
                    ..
                }) = client.request(&req)
            {
                let out = rows
                    .into_iter()
                    .map(|r| SearchRow {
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
                return (total_matches as usize, out);
            }
            (0, Vec::new())
        } else {
            let res = self.local_engine.search_rows(
                &params.text,
                SearchOptions {
                    offset,
                    limit: Some(limit.min(50_000)),
                    sort_col: params.sort_col,
                    sort_order: params.sort_order,
                    pinyin_enabled: params.pinyin_enabled,
                },
            );
            (res.total_matches, res.rows)
        }
    }

    pub fn fetch_rows_for_export(&self, params: &QueryParams, max_rows: usize) -> Vec<ExportRow> {
        let (_, rows) = self.sync_search(params, 0, max_rows);
        rows.into_iter()
            .map(|r| ExportRow {
                full_path: r.full_path,
                size: r.size,
                mtime: r.mtime,
                ctime: r.ctime,
                file_attributes: r.file_attributes,
                is_dir: r.is_dir,
            })
            .collect()
    }

    /// Resolves a row by Virtual ListView index `row_idx` (handles both zero-alloc local and IPC page cache).
    pub fn get_row(&self, results: &mut ActiveResults, row_idx: usize) -> Option<SearchRow> {
        match &mut results.source {
            ResultBacking::LocalIds(ids) => {
                let &gid = ids.get(row_idx)?;
                self.local_engine.materialize_row(gid)
            }
            ResultBacking::IpcPaged {
                query,
                page_offset,
                page_rows,
            } => {
                if row_idx >= *page_offset && row_idx < *page_offset + page_rows.len() {
                    return page_rows.get(row_idx - *page_offset).cloned();
                }
                let new_offset = row_idx.saturating_sub(64);
                let fetched = query_service_page(query, new_offset, 256);
                if let ResultBacking::IpcPaged {
                    page_offset: po,
                    page_rows: pr,
                    ..
                } = fetched.source
                {
                    *page_offset = po;
                    *page_rows = pr;
                    return page_rows.get(row_idx.saturating_sub(*page_offset)).cloned();
                }
                None
            }
        }
    }

    pub fn diagnostics_summary(&self) -> String {
        match self.mode_info() {
            ModeInfo::ServiceConnected {
                pid,
                volumes,
                entries,
            } => {
                if let Ok(client) = IpcClient::connect_default()
                    && let Ok(IpcResponse::Stats {
                        volumes: vstats, ..
                    }) = client.request(&IpcRequest::GetStats)
                {
                    let mut out = format!(
                        "模式：后台服务 IPC (PID {pid})\n总卷数：{volumes}，总对象：{entries}\n\n"
                    );
                    for v in vstats {
                        out.push_str(&format!(
                            "• {}  对象数: {}  内存: {:.2} MiB  USN: {:?}\n",
                            v.mount_point,
                            v.live_entries,
                            v.memory_bytes as f64 / (1024.0 * 1024.0),
                            v.last_usn
                        ));
                    }
                    return out;
                }
                format!("后台服务 IPC (PID {pid})，共 {entries} 个对象")
            }
            _ => {
                let statuses = self.local_engine.statuses();
                let mut out = format!("模式：{}\n\n", self.mode_info().label());
                for v in statuses {
                    out.push_str(&format!(
                        "• {}  对象数: {}  内存: {:.2} MiB  USN: {:?}\n",
                        v.mount_point,
                        v.live_entries,
                        v.memory_bytes as f64 / (1024.0 * 1024.0),
                        v.last_usn
                    ));
                }
                out
            }
        }
    }

    pub fn shutdown(&self) {
        self.usn_cancel.cancel();
        let _ = self.tx.send(WorkerCmd::Shutdown);
    }
}

pub fn post_ui(hwnd_raw: usize, msg: u32) {
    // SAFETY: `PostMessageW` safely queues a custom `WM_APP_*` message to the main UI thread.
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd_raw as *mut _)), msg, WPARAM(0), LPARAM(0));
    }
}

fn query_service_page(params: &QueryParams, offset: usize, limit: usize) -> ActiveResults {
    let highlight_terms = index_engine::CompiledQuery::parse(&params.text).highlight_terms;
    let req = IpcRequest::Search {
        query: params.text.clone(),
        sort_col: params.sort_col as u8,
        sort_desc: params.sort_order == SortOrder::Desc,
        offset: offset as u32,
        limit: limit as u32,
        pinyin_enabled: params.pinyin_enabled,
    };
    if let Ok(client) = IpcClient::connect(DEFAULT_PIPE_NAME, 200)
        && let Ok(IpcResponse::SearchResult {
            total_matches,
            elapsed_us,
            rows,
            ..
        }) = client.request(&req)
    {
        let page_rows: Vec<SearchRow> = rows
            .into_iter()
            .map(|r| SearchRow {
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
        return ActiveResults {
            total_matches: total_matches as usize,
            elapsed_us,
            highlight_terms,
            source: ResultBacking::IpcPaged {
                query: params.clone(),
                page_offset: offset,
                page_rows,
            },
        };
    }

    ActiveResults::default()
}

fn bootstrap_backend(
    engine: &MultiVolumeEngine,
    mode: &Arc<Mutex<ModeInfo>>,
    cancel: UsnCancelHandle,
    force_rescan: bool,
    initial_exclusions: &[String],
) -> bool {
    if let Ok(client) = IpcClient::connect_default() {
        if force_rescan {
            let _ = client.request(&IpcRequest::RescanAll);
        }
        if !initial_exclusions.is_empty() {
            let _ = client.request(&IpcRequest::SetExclusions {
                fragments: initial_exclusions.to_vec(),
            });
        }
        if let Ok(IpcResponse::Pong {
            service_pid,
            total_entries,
            volume_count,
            ..
        }) = client.request(&IpcRequest::Ping)
        {
            *mode.lock() = ModeInfo::ServiceConnected {
                pid: service_pid,
                volumes: volume_count,
                entries: total_entries,
            };
            return true;
        }
    }

    let cache_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("rust-everything")
        .join("cache");
    let _ = std::fs::create_dir_all(&cache_dir);

    let mut ntfs_ok = 0usize;
    if let Ok(vols) = enumerate_ntfs_volumes() {
        for (i, vid) in vols.into_iter().enumerate() {
            if let Ok(vol) = NtfsVolume::open(&vid.mount_point) {
                let db_path = cache_dir.join(format!(
                    "vol_{}_{:08x}.db",
                    vid.mount_point.trim_end_matches(':'),
                    vid.serial_number
                ));

                let mut loaded_opt = None;
                if !force_rescan
                    && db_path.exists()
                    && let Ok((mut loaded, _)) = load_snapshot(&db_path)
                    && loaded.identity().volume_guid == vid.volume_guid
                    && let (Some(jid), Some(usn)) = (loaded.usn_journal_id(), loaded.last_usn())
                    && let Ok((next_usn, recs)) = vol.read_usn_delta(jid, usn)
                {
                    let changes = normalize_usn_records(&recs);
                    let _ = loaded.apply_usn_changes(&changes, Some(next_usn));
                    loaded_opt = Some(loaded);
                }

                let idx_opt = loaded_opt.or_else(|| {
                    let scan = vol.scan_mft_raw(MftAssembleOptions::default()).ok()?;
                    let mut idx = VolumeIndex::from_mft_entries(
                        scan.identity,
                        scan.usn_anchor,
                        scan.entries,
                        i as u8,
                    )
                    .ok()?;
                    let _ = save_snapshot(&mut idx, &db_path);
                    Some(idx)
                });

                if let Some(idx) = idx_opt {
                    let mount = idx.identity().mount_point.clone();
                    let jid_opt = idx.usn_journal_id();
                    let usn_opt = idx.last_usn();
                    engine.upsert_volume(idx);
                    ntfs_ok += 1;

                    if let (Some(jid), Some(usn)) = (jid_opt, usn_opt) {
                        let eng_w = engine.clone();
                        let c_w = cancel.clone();
                        let drv = mount.clone();
                        let _ = std::thread::Builder::new()
                            .name(format!("gui-usn-{drv}"))
                            .spawn(move || {
                                if let Ok(v) = NtfsVolume::open(&drv) {
                                    let _ = v.watch_usn_journal(jid, usn, c_w, |next, recs| {
                                        let ch = normalize_usn_records(&recs);
                                        if !ch.is_empty() {
                                            eng_w.with_volume_mut(&drv, |vi| {
                                                let _ = vi.apply_usn_changes(&ch, Some(next));
                                            });
                                        }
                                    });
                                }
                            });
                    }
                }
            }
        }
    }

    if ntfs_ok > 0 {
        *mode.lock() = ModeInfo::DirectNtfs { volumes: ntfs_ok };
        return false;
    }

    let user_dir = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    if let Ok(idx) = scan_directory_tree(Path::new(&user_dir), 0, Some(250_000)) {
        engine.upsert_volume(idx);
        *mode.lock() = ModeInfo::FolderFallback {
            folder: user_dir.display().to_string(),
        };
    }
    false
}
