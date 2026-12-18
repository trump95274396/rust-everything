use index_engine::{
    ExclusionRules, ExportRow, GlobalEntryId, MultiVolumeEngine, QueryCancelToken, SearchOptions,
    SearchRow, SortColumn, SortOrder, VolumeIndex, import_efu, load_snapshot, save_snapshot,
    scan_directory_tree,
};
use ipc_protocol::{DEFAULT_PIPE_NAME, IpcClient, IpcRequest, IpcResponse};
use ntfs_core::{
    MftAssembleOptions, NtfsVolume, UsnCancelHandle, UsnNormalizer, enumerate_ntfs_volumes,
    normalize_usn_records,
};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_APP_SEARCH_DONE: u32 = WM_APP + 1;
pub const WM_APP_INDEX_READY: u32 = WM_APP + 2;
pub const WM_APP_INDEX_CHANGED: u32 = WM_APP + 3;
pub const WM_APP_OP_DONE: u32 = WM_APP + 4;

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
    /// Paged IPC row cache for zero-UAC connection to `everything-svc`, with outage backoff.
    IpcPaged {
        query: QueryParams,
        page_offset: usize,
        page_rows: Vec<SearchRow>,
        last_fail_at: Option<Instant>,
        consecutive_failures: u32,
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
    Degraded {
        reason: String,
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
            Self::Degraded { reason } => format!("索引受限 ({reason})"),
            Self::Initializing => "正在加载索引...".to_string(),
        }
    }
}

enum WorkerCmd {
    Bootstrap {
        force_rescan: bool,
    },
    Search {
        tab_id: u64,
        search_gen: u64,
        params: QueryParams,
        token: QueryCancelToken,
    },
    PushExclusions {
        fragments: Vec<String>,
    },
    AddFolder {
        path: PathBuf,
        notify: bool,
    },
    LoadEfu {
        path: PathBuf,
        notify: bool,
    },
    Shutdown,
}

/// Manages background indexing, Named Pipe IPC probing, per-generation USN watchers,
/// live exclusions/sources, off-thread folder/EFU loading, and off-thread search.
#[derive(Clone)]
pub struct GuiBackend {
    local_engine: MultiVolumeEngine,
    mode: Arc<Mutex<ModeInfo>>,
    latest_results: Arc<Mutex<Option<(u64, u64, ActiveResults)>>>,
    op_notifications: Arc<Mutex<VecDeque<(String, String)>>>,
    use_service: Arc<AtomicBool>,
    exclusions: Arc<Mutex<Vec<String>>>,
    watched_folders: Arc<Mutex<Vec<String>>>,
    efu_files: Arc<Mutex<Vec<String>>>,
    tx: Sender<WorkerCmd>,
    usn_cancel: Arc<Mutex<Option<UsnCancelHandle>>>,
}

impl GuiBackend {
    pub fn start(
        hwnd: HWND,
        initial_exclusions: Vec<String>,
        initial_folders: Vec<String>,
        initial_efus: Vec<String>,
    ) -> Self {
        let local_engine = MultiVolumeEngine::new();
        if !initial_exclusions.is_empty() {
            local_engine.set_exclusions(ExclusionRules {
                excluded_path_fragments: initial_exclusions.clone(),
            });
        }
        let mode = Arc::new(Mutex::new(ModeInfo::Initializing));
        let latest_results: Arc<Mutex<Option<(u64, u64, ActiveResults)>>> =
            Arc::new(Mutex::new(None));
        let op_notifications: Arc<Mutex<VecDeque<(String, String)>>> =
            Arc::new(Mutex::new(VecDeque::new()));
        let use_service = Arc::new(AtomicBool::new(false));
        let exclusions = Arc::new(Mutex::new(initial_exclusions));
        let watched_folders = Arc::new(Mutex::new(initial_folders));
        let efu_files = Arc::new(Mutex::new(initial_efus));
        let usn_cancel: Arc<Mutex<Option<UsnCancelHandle>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel::<WorkerCmd>();

        let eng_bg = local_engine.clone();
        let mode_bg = Arc::clone(&mode);
        let res_bg = Arc::clone(&latest_results);
        let ops_bg = Arc::clone(&op_notifications);
        let svc_flag_bg = Arc::clone(&use_service);
        let excl_bg = Arc::clone(&exclusions);
        let folders_bg = Arc::clone(&watched_folders);
        let efus_bg = Arc::clone(&efu_files);
        let cancel_bg = Arc::clone(&usn_cancel);
        let hwnd_raw = hwnd.0 as usize;

        let _ = std::thread::Builder::new()
            .name("gui-search-worker".into())
            .spawn(move || {
                let mut is_svc = false;

                let run_non_search = |cmd: WorkerCmd, is_svc: &mut bool| -> bool {
                    match cmd {
                        WorkerCmd::Bootstrap { force_rescan } => {
                            let live_excl = excl_bg.lock().clone();
                            let live_folders = folders_bg.lock().clone();
                            let live_efus = efus_bg.lock().clone();
                            *is_svc = bootstrap_backend(
                                &eng_bg,
                                &mode_bg,
                                &cancel_bg,
                                force_rescan,
                                &live_excl,
                                &live_folders,
                                &live_efus,
                            );
                            svc_flag_bg.store(*is_svc, Ordering::Release);
                            post_ui(hwnd_raw, WM_APP_INDEX_READY);
                            true
                        }
                        WorkerCmd::PushExclusions { fragments } => {
                            if *is_svc
                                && let Ok(client) = IpcClient::connect(DEFAULT_PIPE_NAME, 200)
                            {
                                let _ = client.request(&IpcRequest::SetExclusions { fragments });
                            }
                            true
                        }
                        WorkerCmd::AddFolder { path, notify } => {
                            let outcome = add_folder_sync(&eng_bg, *is_svc, &path);
                            match outcome {
                                Ok(msg) => {
                                    if notify {
                                        ops_bg.lock().push_back(("已添加目录索引".into(), msg));
                                        post_ui(hwnd_raw, WM_APP_OP_DONE);
                                    }
                                    post_ui(hwnd_raw, WM_APP_INDEX_READY);
                                }
                                Err(err) => {
                                    if notify {
                                        ops_bg.lock().push_back(("添加目录失败".into(), err));
                                        post_ui(hwnd_raw, WM_APP_OP_DONE);
                                    }
                                }
                            }
                            true
                        }
                        WorkerCmd::LoadEfu { path, notify } => {
                            let outcome = load_efu_sync(&eng_bg, *is_svc, &path);
                            match outcome {
                                Ok(msg) => {
                                    if notify {
                                        ops_bg.lock().push_back(("EFU 加载成功".into(), msg));
                                        post_ui(hwnd_raw, WM_APP_OP_DONE);
                                    }
                                    post_ui(hwnd_raw, WM_APP_INDEX_READY);
                                }
                                Err(err) => {
                                    if notify {
                                        ops_bg.lock().push_back(("EFU 加载失败".into(), err));
                                        post_ui(hwnd_raw, WM_APP_OP_DONE);
                                    }
                                }
                            }
                            true
                        }
                        WorkerCmd::Shutdown => false,
                        WorkerCmd::Search { .. } => true,
                    }
                };

                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        WorkerCmd::Search {
                            mut tab_id,
                            mut search_gen,
                            mut params,
                            mut token,
                        } => {
                            while let Ok(next) = rx.try_recv() {
                                match next {
                                    WorkerCmd::Search {
                                        tab_id: tid,
                                        search_gen: sgen,
                                        params: p,
                                        token: t,
                                    } => {
                                        tab_id = tid;
                                        search_gen = sgen;
                                        params = p;
                                        token = t;
                                    }
                                    other => {
                                        if !run_non_search(other, &mut is_svc) {
                                            return;
                                        }
                                    }
                                }
                            }
                            if token.is_cancelled() {
                                continue;
                            }

                            let next_res = if is_svc {
                                match query_service_page(&params, 0, 256) {
                                    Some(res) => res,
                                    None => ActiveResults {
                                        total_matches: 0,
                                        elapsed_us: 0,
                                        highlight_terms: index_engine::CompiledQuery::parse(
                                            &params.text,
                                        )
                                        .highlight_terms,
                                        source: ResultBacking::IpcPaged {
                                            query: params.clone(),
                                            page_offset: 0,
                                            page_rows: Vec::new(),
                                            last_fail_at: Some(Instant::now()),
                                            consecutive_failures: 1,
                                        },
                                    },
                                }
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

                            *res_bg.lock() = Some((tab_id, search_gen, next_res));
                            post_ui(hwnd_raw, WM_APP_SEARCH_DONE);
                        }
                        other => {
                            if !run_non_search(other, &mut is_svc) {
                                break;
                            }
                        }
                    }
                }
            });

        let backend = Self {
            local_engine,
            mode,
            latest_results,
            op_notifications,
            use_service,
            exclusions,
            watched_folders,
            efu_files,
            tx,
            usn_cancel,
        };
        let _ = backend
            .tx
            .send(WorkerCmd::Bootstrap { force_rescan: false });
        backend
    }

    pub fn request_search(&self, tab_id: u64, search_gen: u64, params: QueryParams) {
        let token = self.local_engine.coordinator().next_token();
        let _ = self.tx.send(WorkerCmd::Search {
            tab_id,
            search_gen,
            params,
            token,
        });
    }

    pub fn request_rescan(&self) {
        let _ = self.tx.send(WorkerCmd::Bootstrap { force_rescan: true });
    }

    /// Takes the latest completed `(tab_id, search_gen, results)` if present.
    /// Returns `None` when a duplicate `WM_APP_SEARCH_DONE` drains an already-consumed result.
    pub fn take_results(&self) -> Option<(u64, u64, ActiveResults)> {
        self.latest_results.lock().take()
    }

    /// Drains pending background operation notifications (`AddFolder`/`LoadEfu`).
    pub fn take_op_notifications(&self) -> Vec<(String, String)> {
        self.op_notifications.lock().drain(..).collect()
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

    /// Updates path exclusion rules in live shared state, the local engine, and the running service (off-thread).
    pub fn set_exclusions(&self, fragments: Vec<String>) {
        *self.exclusions.lock() = fragments.clone();
        self.local_engine.set_exclusions(ExclusionRules {
            excluded_path_fragments: fragments.clone(),
        });
        let _ = self.tx.send(WorkerCmd::PushExclusions { fragments });
    }

    /// Queues mounting an offline `.efu` file list onto the background worker thread (never blocks UI).
    pub fn request_load_efu(&self, path: PathBuf, notify: bool) {
        let p_str = path.to_string_lossy().into_owned();
        {
            let mut efus = self.efu_files.lock();
            if !efus.contains(&p_str) {
                efus.push(p_str);
            }
        }
        let _ = self.tx.send(WorkerCmd::LoadEfu { path, notify });
    }

    /// Queues indexing a watched folder onto the background worker thread (never blocks UI).
    pub fn request_add_folder(&self, path: PathBuf, notify: bool) {
        let p_str = path.to_string_lossy().into_owned();
        {
            let mut folders = self.watched_folders.lock();
            if !folders.contains(&p_str) {
                folders.push(p_str);
            }
        }
        let _ = self.tx.send(WorkerCmd::AddFolder { path, notify });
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

    /// Resolves a row by Virtual ListView index `row_idx` (handles both zero-alloc local and
    /// throttled IPC page cache so service outages never freeze `WM_DRAWITEM`).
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
                last_fail_at,
                consecutive_failures,
            } => {
                if row_idx >= *page_offset && row_idx < *page_offset + page_rows.len() {
                    return page_rows.get(row_idx - *page_offset).cloned();
                }
                if let Some(failed_at) = *last_fail_at {
                    let backoff = ipc_failure_backoff(*consecutive_failures);
                    if failed_at.elapsed() < backoff {
                        return None;
                    }
                }
                let new_offset = row_idx.saturating_sub(64);
                match query_service_page(query, new_offset, 256) {
                    Some(fetched) => {
                        if let ResultBacking::IpcPaged {
                            page_offset: po,
                            page_rows: pr,
                            ..
                        } = fetched.source
                        {
                            *page_offset = po;
                            *page_rows = pr;
                            if let Some(row) =
                                page_rows.get(row_idx.saturating_sub(*page_offset)).cloned()
                            {
                                *last_fail_at = None;
                                *consecutive_failures = 0;
                                return Some(row);
                            }
                            // Service responded, but index shrunk or row is out of range:
                            // throttle retries briefly so paint loop does not hammer IPC.
                            *last_fail_at = Some(Instant::now());
                            *consecutive_failures = (*consecutive_failures).saturating_add(1);
                            return None;
                        }
                        *last_fail_at = Some(Instant::now());
                        *consecutive_failures = (*consecutive_failures).saturating_add(1);
                        None
                    }
                    None => {
                        *last_fail_at = Some(Instant::now());
                        *consecutive_failures = (*consecutive_failures).saturating_add(1);
                        None
                    }
                }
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
        if let Some(handle) = self.usn_cancel.lock().take() {
            handle.cancel();
        }
        let _ = self.tx.send(WorkerCmd::Shutdown);
    }
}

fn ipc_failure_backoff(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(4);
    Duration::from_millis(250u64 << shift) // 250ms, 500ms, 1s, 2s, 4s
}

pub fn post_ui(hwnd_raw: usize, msg: u32) {
    // SAFETY: `PostMessageW` safely queues a custom `WM_APP_*` message to the main UI thread.
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd_raw as *mut _)), msg, WPARAM(0), LPARAM(0));
    }
}

fn add_folder_sync(engine: &MultiVolumeEngine, is_svc: bool, path: &Path) -> Result<String, String> {
    if is_svc {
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
        let vol_idx = u8::try_from(engine.volume_count()).unwrap_or(u8::MAX);
        let idx = scan_directory_tree(path, vol_idx, None).map_err(|e| e.to_string())?;
        let n = idx.live_len();
        engine.upsert_volume(idx);
        Ok(format!("已索引目录 {}（{} 个对象）", path.display(), n))
    }
}

fn load_efu_sync(engine: &MultiVolumeEngine, is_svc: bool, path: &Path) -> Result<String, String> {
    if is_svc {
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
        let vol_idx = u8::try_from(engine.volume_count()).unwrap_or(u8::MAX);
        let idx = import_efu(path, vol_idx).map_err(|e| e.to_string())?;
        let n = idx.live_len();
        engine.upsert_volume(idx);
        Ok(format!("已加载 {n} 条 EFU 记录"))
    }
}

fn query_service_page(params: &QueryParams, offset: usize, limit: usize) -> Option<ActiveResults> {
    let highlight_terms = index_engine::CompiledQuery::parse(&params.text).highlight_terms;
    let req = IpcRequest::Search {
        query: params.text.clone(),
        sort_col: params.sort_col as u8,
        sort_desc: params.sort_order == SortOrder::Desc,
        offset: offset as u32,
        limit: limit as u32,
        pinyin_enabled: params.pinyin_enabled,
    };
    let client = IpcClient::connect(DEFAULT_PIPE_NAME, 200).ok()?;
    let IpcResponse::SearchResult {
        total_matches,
        elapsed_us,
        rows,
        ..
    } = client.request(&req).ok()?
    else {
        return None;
    };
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
    Some(ActiveResults {
        total_matches: total_matches as usize,
        elapsed_us,
        highlight_terms,
        source: ResultBacking::IpcPaged {
            query: params.clone(),
            page_offset: offset,
            page_rows,
            last_fail_at: None,
            consecutive_failures: 0,
        },
    })
}

fn bootstrap_backend(
    engine: &MultiVolumeEngine,
    mode: &Arc<Mutex<ModeInfo>>,
    usn_cancel_slot: &Arc<Mutex<Option<UsnCancelHandle>>>,
    force_rescan: bool,
    live_exclusions: &[String],
    saved_folders: &[String],
    saved_efus: &[String],
) -> bool {
    // Always cancel any prior generation's USN watcher threads before re-bootstrapping.
    if let Some(old_cancel) = usn_cancel_slot.lock().take() {
        old_cancel.cancel();
    }

    if let Ok(client) = IpcClient::connect_default() {
        if force_rescan {
            let _ = client.request(&IpcRequest::RescanAll);
        }
        let _ = client.request(&IpcRequest::SetExclusions {
            fragments: live_exclusions.to_vec(),
        });
        for folder in saved_folders {
            let p = Path::new(folder);
            if p.exists() {
                let _ = client.request(&IpcRequest::AddFolder {
                    path: folder.clone(),
                });
            }
        }
        for efu in saved_efus {
            let p = Path::new(efu);
            if p.exists() {
                let _ = client.request(&IpcRequest::LoadEfu { path: efu.clone() });
            }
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

    engine.set_exclusions(ExclusionRules {
        excluded_path_fragments: live_exclusions.to_vec(),
    });

    let cache_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("rust-everything")
        .join("cache");
    let _ = std::fs::create_dir_all(&cache_dir);

    let generation_cancel = UsnCancelHandle::new().ok();
    if let Some(ref h) = generation_cancel {
        *usn_cancel_slot.lock() = Some(h.clone());
    }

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
                    if loaded.apply_usn_changes(&changes, Some(next_usn)).is_ok() {
                        loaded_opt = Some(loaded);
                    }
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

                    if let (Some(jid), Some(usn), Some(c_w)) =
                        (jid_opt, usn_opt, generation_cancel.clone())
                    {
                        let eng_w = engine.clone();
                        let drv = mount.clone();
                        let _ = std::thread::Builder::new()
                            .name(format!("gui-usn-{drv}"))
                            .spawn(move || {
                                if let Ok(v) = NtfsVolume::open(&drv) {
                                    // Stateful normalizer preserves RENAME_OLD/NEW pairs split across 64 KiB USN reads.
                                    let mut normalizer = UsnNormalizer::new();
                                    let _ = v.watch_usn_journal(jid, usn, c_w, |next, recs| {
                                        let ch = normalizer.normalize_batch(&recs);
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

    // Mount any saved watched folders and offline EFU files locally.
    let mut extra_mounted = 0usize;
    for folder in saved_folders {
        let p = Path::new(folder);
        if p.exists() && add_folder_sync(engine, false, p).is_ok() {
            extra_mounted += 1;
        }
    }
    for efu in saved_efus {
        let p = Path::new(efu);
        if p.exists() && load_efu_sync(engine, false, p).is_ok() {
            extra_mounted += 1;
        }
    }

    if ntfs_ok > 0 {
        *mode.lock() = ModeInfo::DirectNtfs { volumes: ntfs_ok };
        return false;
    }

    let user_dir = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    match scan_directory_tree(Path::new(&user_dir), 0, Some(250_000)) {
        Ok(idx) => {
            engine.upsert_volume(idx);
            *mode.lock() = ModeInfo::FolderFallback {
                folder: user_dir.display().to_string(),
            };
        }
        Err(err) => {
            if extra_mounted > 0 {
                *mode.lock() = ModeInfo::FolderFallback {
                    folder: format!("已加载 {extra_mounted} 个自定义源"),
                };
            } else {
                *mode.lock() = ModeInfo::Degraded {
                    reason: err.to_string(),
                };
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ipc_failure_backoff_exponential_and_capped() {
        assert_eq!(ipc_failure_backoff(1), Duration::from_millis(250));
        assert_eq!(ipc_failure_backoff(2), Duration::from_millis(500));
        assert_eq!(ipc_failure_backoff(3), Duration::from_millis(1000));
        assert_eq!(ipc_failure_backoff(4), Duration::from_millis(2000));
        assert_eq!(ipc_failure_backoff(5), Duration::from_millis(4000));
        assert_eq!(ipc_failure_backoff(99), Duration::from_millis(4000));
    }

    #[test]
    fn test_degraded_mode_is_considered_loaded() {
        let m = ModeInfo::Degraded {
            reason: "access denied".into(),
        };
        assert!(!matches!(m, ModeInfo::Initializing));
        assert!(m.label().contains("access denied"));
    }
}
