use index_engine::{
    EntryRenderView, ExclusionRules, ExportFormat, GlobalEntryId, MultiVolumeEngine,
    QueryCancelToken, SearchOptions, SearchRow, SortColumn, SortOrder, StreamExporter, VolumeIndex,
    folder_volume_guid, import_efu, load_snapshot, save_snapshot, scan_directory_tree,
};
use ipc_protocol::{DEFAULT_PIPE_NAME, IpcClient, IpcRequest, IpcResponse};
use ntfs_core::{
    MftAssembleOptions, NtfsVolume, UsnCancelHandle, UsnNormalizer, enumerate_ntfs_volumes,
    normalize_usn_records,
};
use parking_lot::Mutex;
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const WM_APP_SEARCH_DONE: u32 = WM_APP + 1;
pub const WM_APP_INDEX_READY: u32 = WM_APP + 2;
pub const WM_APP_INDEX_CHANGED: u32 = WM_APP + 3;
pub const WM_APP_OP_DONE: u32 = WM_APP + 4;
pub const WM_APP_PAGE_READY: u32 = WM_APP + 5;

pub const IPC_PAGE_SIZE: usize = 256;
pub const IPC_MAX_CACHED_PAGES: usize = 8;
const EXPORT_IPC_PAGE_SIZE: u32 = 10_000;

#[derive(Debug, Clone)]
pub struct QueryParams {
    pub text: String,
    pub sort_col: SortColumn,
    pub sort_order: SortOrder,
    pub pinyin_enabled: bool,
}

/// Completed async IPC page payload ready for installation on the UI thread.
pub struct ReadyPage {
    pub tab_id: u64,
    pub search_gen: u64,
    pub page_offset: usize,
    pub total_matches: usize,
    pub index_version: u64,
    pub rows: Option<Vec<SearchRow>>,
}

/// Snapshot of the currently displayed search results owned by the UI thread.
pub struct ActiveResults {
    pub total_matches: usize,
    pub elapsed_us: u64,
    pub highlight_terms: Vec<String>,
    pub index_version: u64,
    pub source: ResultBacking,
}

pub enum ResultBacking {
    /// Zero-allocation ID list into in-process `MultiVolumeEngine`, pinned by volume compaction epochs.
    LocalIds {
        ids: Vec<GlobalEntryId>,
        volume_epochs: Arc<[u64]>,
    },
    /// Async LRU-paged IPC row cache (8 pages × 256 rows) so `WM_DRAWITEM` never blocks on Named Pipe I/O.
    IpcPaged {
        tab_id: u64,
        search_gen: u64,
        query: QueryParams,
        pages: VecDeque<(usize, Vec<SearchRow>)>,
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
            index_version: 0,
            source: ResultBacking::LocalIds {
                ids: Vec::new(),
                volume_epochs: Arc::from([]),
            },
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
    FetchPage {
        tab_id: u64,
        search_gen: u64,
        params: QueryParams,
        page_offset: usize,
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

/// Manages background indexing, persistent Named Pipe IPC sessions, per-generation USN watchers,
/// live exclusions/sources, async page caching, and off-thread search.
#[derive(Clone)]
pub struct GuiBackend {
    hwnd_raw: usize,
    local_engine: MultiVolumeEngine,
    mode: Arc<Mutex<ModeInfo>>,
    latest_results: Arc<Mutex<Option<(u64, u64, ActiveResults)>>>,
    ready_pages: Arc<Mutex<VecDeque<ReadyPage>>>,
    in_flight_pages: Arc<Mutex<HashSet<(u64, u64, usize)>>>,
    op_notifications: Arc<Mutex<VecDeque<(String, String)>>>,
    use_service: Arc<AtomicBool>,
    known_index_version: Arc<AtomicU64>,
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
        let ready_pages: Arc<Mutex<VecDeque<ReadyPage>>> = Arc::new(Mutex::new(VecDeque::new()));
        let in_flight_pages: Arc<Mutex<HashSet<(u64, u64, usize)>>> =
            Arc::new(Mutex::new(HashSet::new()));
        let op_notifications: Arc<Mutex<VecDeque<(String, String)>>> =
            Arc::new(Mutex::new(VecDeque::new()));
        let use_service = Arc::new(AtomicBool::new(false));
        let known_index_version = Arc::new(AtomicU64::new(0));
        let exclusions = Arc::new(Mutex::new(initial_exclusions));
        let watched_folders = Arc::new(Mutex::new(initial_folders));
        let efu_files = Arc::new(Mutex::new(initial_efus));
        let usn_cancel: Arc<Mutex<Option<UsnCancelHandle>>> = Arc::new(Mutex::new(None));
        let (tx, rx) = mpsc::channel::<WorkerCmd>();

        let eng_bg = local_engine.clone();
        let mode_bg = Arc::clone(&mode);
        let res_bg = Arc::clone(&latest_results);
        let pages_bg = Arc::clone(&ready_pages);
        let inflight_bg = Arc::clone(&in_flight_pages);
        let ops_bg = Arc::clone(&op_notifications);
        let svc_flag_bg = Arc::clone(&use_service);
        let idx_ver_bg = Arc::clone(&known_index_version);
        let excl_bg = Arc::clone(&exclusions);
        let folders_bg = Arc::clone(&watched_folders);
        let efus_bg = Arc::clone(&efu_files);
        let cancel_bg = Arc::clone(&usn_cancel);
        let hwnd_raw = hwnd.0 as usize;

        let _ = std::thread::Builder::new()
            .name("gui-search-worker".into())
            .spawn(move || {
                let mut is_svc = false;
                let mut ipc_client: Option<IpcClient> = None;

                let run_non_search = |cmd: WorkerCmd,
                                      is_svc: &mut bool,
                                      ipc_client: &mut Option<IpcClient>|
                 -> bool {
                    match cmd {
                        WorkerCmd::Bootstrap { force_rescan } => {
                            *ipc_client = None;
                            let live_excl = excl_bg.lock().clone();
                            let live_folders = folders_bg.lock().clone();
                            let live_efus = efus_bg.lock().clone();
                            let (connected, persistent) = bootstrap_backend(
                                &eng_bg,
                                &mode_bg,
                                &idx_ver_bg,
                                &cancel_bg,
                                force_rescan,
                                &live_excl,
                                &live_folders,
                                &live_efus,
                            );
                            *is_svc = connected;
                            *ipc_client = persistent;
                            svc_flag_bg.store(*is_svc, Ordering::Release);
                            post_ui(hwnd_raw, WM_APP_INDEX_READY);
                            true
                        }
                        WorkerCmd::FetchPage {
                            tab_id,
                            search_gen,
                            params,
                            page_offset,
                        } => {
                            if !*is_svc {
                                inflight_bg
                                    .lock()
                                    .remove(&(tab_id, search_gen, page_offset));
                                return true;
                            }
                            let fetched = query_service_page_persistent(
                                ipc_client,
                                &params,
                                page_offset,
                                IPC_PAGE_SIZE,
                                250,
                            );
                            let ready = match fetched {
                                Some((total, _elapsed, idx_ver, rows)) => ReadyPage {
                                    tab_id,
                                    search_gen,
                                    page_offset,
                                    total_matches: total,
                                    index_version: idx_ver,
                                    rows: Some(rows),
                                },
                                None => ReadyPage {
                                    tab_id,
                                    search_gen,
                                    page_offset,
                                    total_matches: 0,
                                    index_version: 0,
                                    rows: None,
                                },
                            };
                            inflight_bg
                                .lock()
                                .remove(&(tab_id, search_gen, page_offset));
                            pages_bg.lock().push_back(ready);
                            post_ui(hwnd_raw, WM_APP_PAGE_READY);
                            true
                        }
                        WorkerCmd::PushExclusions { fragments } => {
                            if *is_svc {
                                let _ = ipc_request_with_reconnect(
                                    ipc_client,
                                    &IpcRequest::SetExclusions { fragments },
                                    250,
                                );
                            }
                            true
                        }
                        WorkerCmd::AddFolder { path, notify } => {
                            let outcome = add_folder_sync(&eng_bg, *is_svc, ipc_client, &path);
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
                            let outcome = load_efu_sync(&eng_bg, *is_svc, ipc_client, &path);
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
                                        if !run_non_search(other, &mut is_svc, &mut ipc_client) {
                                            return;
                                        }
                                    }
                                }
                            }
                            if token.is_cancelled() {
                                continue;
                            }

                            let next_res = if is_svc {
                                let highlight_terms =
                                    index_engine::CompiledQuery::parse(&params.text)
                                        .highlight_terms;
                                match query_service_page_persistent(
                                    &mut ipc_client,
                                    &params,
                                    0,
                                    IPC_PAGE_SIZE,
                                    300,
                                ) {
                                    Some((total, elapsed_us, idx_ver, rows)) => {
                                        if idx_ver != 0 {
                                            idx_ver_bg.fetch_max(idx_ver, Ordering::AcqRel);
                                        }
                                        let mut pages =
                                            VecDeque::with_capacity(IPC_MAX_CACHED_PAGES);
                                        pages.push_back((0usize, rows));
                                        ActiveResults {
                                            total_matches: total,
                                            elapsed_us,
                                            highlight_terms,
                                            index_version: idx_ver,
                                            source: ResultBacking::IpcPaged {
                                                tab_id,
                                                search_gen,
                                                query: params.clone(),
                                                pages,
                                                last_fail_at: None,
                                                consecutive_failures: 0,
                                            },
                                        }
                                    }
                                    None => ActiveResults {
                                        total_matches: 0,
                                        elapsed_us: 0,
                                        highlight_terms,
                                        index_version: 0,
                                        source: ResultBacking::IpcPaged {
                                            tab_id,
                                            search_gen,
                                            query: params.clone(),
                                            pages: VecDeque::new(),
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
                                    index_version: ids.index_version,
                                    source: ResultBacking::LocalIds {
                                        ids: ids.hits,
                                        volume_epochs: ids.volume_epochs,
                                    },
                                }
                            };

                            *res_bg.lock() = Some((tab_id, search_gen, next_res));
                            post_ui(hwnd_raw, WM_APP_SEARCH_DONE);
                        }
                        other => {
                            if !run_non_search(other, &mut is_svc, &mut ipc_client) {
                                break;
                            }
                        }
                    }
                }
            });

        let backend = Self {
            hwnd_raw,
            local_engine,
            mode,
            latest_results,
            ready_pages,
            in_flight_pages,
            op_notifications,
            use_service,
            known_index_version,
            exclusions,
            watched_folders,
            efu_files,
            tx,
            usn_cancel,
        };
        let _ = backend.tx.send(WorkerCmd::Bootstrap {
            force_rescan: false,
        });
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

    pub fn push_op_notification(&self, title: String, body: String) {
        self.op_notifications.lock().push_back((title, body));
        post_ui(self.hwnd_raw, WM_APP_OP_DONE);
    }

    /// Takes the latest completed `(tab_id, search_gen, results)` if present.
    pub fn take_results(&self) -> Option<(u64, u64, ActiveResults)> {
        self.latest_results.lock().take()
    }

    /// Drains completed async IPC page fetches ready for UI installation.
    pub fn take_ready_pages(&self) -> Vec<ReadyPage> {
        self.ready_pages.lock().drain(..).collect()
    }

    /// Drains pending background operation notifications (`AddFolder`/`LoadEfu`/async export/rename).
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

    /// Returns the latest observed index revision across IPC or in-process engines.
    pub fn current_index_version(&self) -> u64 {
        if self.use_service.load(Ordering::Acquire) {
            self.known_index_version.load(Ordering::Acquire)
        } else {
            self.local_engine.index_version()
        }
    }

    /// Returns `false` if a tab's local `GlobalEntryId` cache was invalidated by volume compaction or replacement.
    pub fn is_backing_valid(&self, results: &ActiveResults) -> bool {
        match &results.source {
            ResultBacking::LocalIds { volume_epochs, .. } => {
                if volume_epochs.is_empty() {
                    true
                } else {
                    self.local_engine.volume_epochs().as_ref() == volume_epochs.as_ref()
                }
            }
            ResultBacking::IpcPaged { .. } => true,
        }
    }

    /// Lightweight index revision poll reusing a persistent `IpcClient` on `gui-live-refresh`.
    pub fn poll_index_version_persistent(
        &self,
        client_slot: &mut Option<IpcClient>,
    ) -> Option<u64> {
        if self.use_service.load(Ordering::Acquire) {
            let resp = ipc_request_with_reconnect(client_slot, &IpcRequest::GetIndexVersion, 120)?;
            if let IpcResponse::IndexVersion {
                version,
                total_entries,
            } = resp
            {
                self.known_index_version.store(version, Ordering::Release);
                let mut m = self.mode.lock();
                if let ModeInfo::ServiceConnected { entries, .. } = &mut *m {
                    *entries = total_entries;
                }
                return Some(version);
            }
            None
        } else {
            *client_slot = None;
            let ver = self.local_engine.index_version();
            self.known_index_version.store(ver, Ordering::Release);
            Some(ver)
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

    /// Queues mounting an offline `.efu` file list onto the background worker thread.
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

    /// Queues indexing a watched folder onto the background worker thread.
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

    /// Synchronous query helper used by Voidtools `WM_COPYDATA` IPC and bulk selections.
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

    /// Streams unlimited search results directly to disk using `StreamExporter`.
    pub fn export_streaming(&self, params: &QueryParams, out_path: &Path) -> Result<usize, String> {
        let fmt = ExportFormat::from_path(out_path);
        if self.use_service.load(Ordering::Acquire) {
            let mut client: Option<IpcClient> = None;
            let mut attempts = 0usize;
            loop {
                let mut exp = StreamExporter::create(out_path, fmt).map_err(|e| e.to_string())?;
                let mut cur_offset: u32 = 0;
                let mut expected_ver: Option<u64> = None;
                let mut restarted = false;

                loop {
                    let req = IpcRequest::Search {
                        query: params.text.clone(),
                        sort_col: params.sort_col as u8,
                        sort_desc: params.sort_order == SortOrder::Desc,
                        offset: cur_offset,
                        limit: EXPORT_IPC_PAGE_SIZE,
                        pinyin_enabled: params.pinyin_enabled,
                    };
                    let resp = ipc_request_with_reconnect(&mut client, &req, 2_000)
                        .ok_or_else(|| "无法连接到后台服务 everything-svc".to_string())?;
                    match resp {
                        IpcResponse::SearchResult {
                            index_version,
                            total_matches,
                            rows,
                            ..
                        } => {
                            if let Some(ev) = expected_ver {
                                if index_version != ev && attempts == 0 {
                                    attempts += 1;
                                    restarted = true;
                                    break;
                                }
                            } else {
                                expected_ver = Some(index_version);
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
                return exp.finish().map_err(|e| e.to_string());
            }
        } else {
            let res = self.local_engine.search_ids(
                &params.text,
                SearchOptions {
                    offset: 0,
                    limit: None,
                    sort_col: params.sort_col,
                    sort_order: params.sort_order,
                    pinyin_enabled: params.pinyin_enabled,
                },
                &QueryCancelToken::never(),
            );
            let mut exp = StreamExporter::create(out_path, fmt).map_err(|e| e.to_string())?;
            let mut scratch = String::with_capacity(260);
            for gid in res.hits {
                let mut write_err: Option<String> = None;
                let _ = self.local_engine.with_entry_render_view(
                    gid,
                    &res.volume_epochs,
                    &mut scratch,
                    |v| {
                        if let Err(e) = exp.write_fields(
                            v.full_path,
                            v.size,
                            v.mtime,
                            v.ctime,
                            v.file_attributes,
                            v.is_dir,
                        ) {
                            write_err = Some(e.to_string());
                        }
                    },
                );
                if let Some(err) = write_err {
                    return Err(err);
                }
            }
            exp.finish().map_err(|e| e.to_string())
        }
    }

    fn queue_ipc_page_if_needed(
        &self,
        tab_id: u64,
        search_gen: u64,
        query: &QueryParams,
        page_offset: usize,
    ) {
        let key = (tab_id, search_gen, page_offset);
        if self.in_flight_pages.lock().insert(key) {
            let _ = self.tx.send(WorkerCmd::FetchPage {
                tab_id,
                search_gen,
                params: query.clone(),
                page_offset,
            });
        }
    }

    /// Installs a completed async IPC page into `results`'s 8-page LRU cache.
    pub fn apply_ready_page(&self, results: &mut ActiveResults, page: ReadyPage) {
        if let ResultBacking::IpcPaged {
            pages,
            last_fail_at,
            consecutive_failures,
            ..
        } = &mut results.source
        {
            match page.rows {
                Some(rows) => {
                    *last_fail_at = None;
                    *consecutive_failures = 0;
                    results.total_matches = page.total_matches;
                    if page.index_version != 0 {
                        results.index_version = page.index_version;
                    }
                    if let Some(pos) = pages.iter().position(|(off, _)| *off == page.page_offset) {
                        pages.remove(pos);
                    }
                    while pages.len() >= IPC_MAX_CACHED_PAGES {
                        pages.pop_front();
                    }
                    pages.push_back((page.page_offset, rows));
                }
                None => {
                    *last_fail_at = Some(Instant::now());
                    *consecutive_failures = (*consecutive_failures).saturating_add(1);
                }
            }
        }
    }

    /// Zero-allocation borrow helper for hot paint paths (`WM_DRAWITEM`).
    /// For local indices, reads straight from `VolumeIndex` with zero String cloning;
    /// for IPC paged results, serves from the 8-page LRU cache or queues an async page fetch.
    pub fn with_row_view<R>(
        &self,
        results: &mut ActiveResults,
        row_idx: usize,
        path_scratch: &mut String,
        f: impl FnOnce(EntryRenderView<'_>) -> R,
    ) -> Option<R> {
        match &mut results.source {
            ResultBacking::LocalIds { ids, volume_epochs } => {
                let &gid = ids.get(row_idx)?;
                self.local_engine
                    .with_entry_render_view(gid, volume_epochs, path_scratch, f)
            }
            ResultBacking::IpcPaged {
                tab_id,
                search_gen,
                query,
                pages,
                last_fail_at,
                consecutive_failures,
            } => {
                let aligned_offset = (row_idx / IPC_PAGE_SIZE) * IPC_PAGE_SIZE;
                if let Some(pos) = pages.iter().position(|(off, rows)| {
                    row_idx >= *off && row_idx < off.saturating_add(rows.len())
                }) {
                    // Promote hit page to MRU back.
                    let entry = pages.remove(pos)?;
                    let local_i = row_idx - entry.0;
                    let res = entry.1.get(local_i).map(|r| {
                        f(EntryRenderView {
                            name: &r.name,
                            parent_path: &r.parent_path,
                            full_path: &r.full_path,
                            extension: &r.extension,
                            size: r.size,
                            mtime: r.mtime,
                            ctime: r.ctime,
                            is_dir: r.is_dir,
                            file_attributes: r.file_attributes,
                            depth: 0,
                            child_count: 0,
                        })
                    });
                    pages.push_back(entry);
                    return res;
                }

                if let Some(failed_at) = *last_fail_at
                    && failed_at.elapsed() < ipc_failure_backoff(*consecutive_failures)
                {
                    return None;
                }

                self.queue_ipc_page_if_needed(*tab_id, *search_gen, query, aligned_offset);
                let next_offset = aligned_offset.saturating_add(IPC_PAGE_SIZE);
                if next_offset < results.total_matches
                    && !pages.iter().any(|(off, _)| *off == next_offset)
                {
                    self.queue_ipc_page_if_needed(*tab_id, *search_gen, query, next_offset);
                }
                None
            }
        }
    }

    /// Resolves a materialized `SearchRow` without blocking the UI thread on IPC page misses
    /// (queues async prefetch for preview probing during rapid selection changes).
    pub fn get_row_nonblocking(
        &self,
        results: &mut ActiveResults,
        row_idx: usize,
    ) -> Option<SearchRow> {
        match &mut results.source {
            ResultBacking::LocalIds { ids, volume_epochs } => {
                let &gid = ids.get(row_idx)?;
                self.local_engine
                    .materialize_row_checked(gid, volume_epochs)
            }
            ResultBacking::IpcPaged {
                tab_id,
                search_gen,
                query,
                pages,
                last_fail_at,
                consecutive_failures,
            } => {
                let aligned_offset = (row_idx / IPC_PAGE_SIZE) * IPC_PAGE_SIZE;
                if let Some(pos) = pages.iter().position(|(off, rows)| {
                    row_idx >= *off && row_idx < off.saturating_add(rows.len())
                }) {
                    let entry = pages.remove(pos)?;
                    let row = entry.1.get(row_idx - entry.0).cloned();
                    pages.push_back(entry);
                    return row;
                }
                if let Some(failed_at) = *last_fail_at
                    && failed_at.elapsed() < ipc_failure_backoff(*consecutive_failures)
                {
                    return None;
                }
                self.queue_ipc_page_if_needed(*tab_id, *search_gen, query, aligned_offset);
                let next_offset = aligned_offset.saturating_add(IPC_PAGE_SIZE);
                if next_offset < results.total_matches
                    && !pages.iter().any(|(off, _)| *off == next_offset)
                {
                    self.queue_ipc_page_if_needed(*tab_id, *search_gen, query, next_offset);
                }
                None
            }
        }
    }

    /// Resolves a materialized `SearchRow` for explicit user actions (open, reveal, drag, copy,
    /// rename, delete, properties). On an IPC LRU cache miss, synchronously fetches the single
    /// missing page and caches it so off-cache rows are never silently dropped.
    pub fn get_row(&self, results: &mut ActiveResults, row_idx: usize) -> Option<SearchRow> {
        match &mut results.source {
            ResultBacking::LocalIds { ids, volume_epochs } => {
                let &gid = ids.get(row_idx)?;
                self.local_engine
                    .materialize_row_checked(gid, volume_epochs)
            }
            ResultBacking::IpcPaged {
                query,
                pages,
                last_fail_at,
                consecutive_failures,
                ..
            } => {
                let aligned_offset = (row_idx / IPC_PAGE_SIZE) * IPC_PAGE_SIZE;
                if let Some(pos) = pages.iter().position(|(off, rows)| {
                    row_idx >= *off && row_idx < off.saturating_add(rows.len())
                }) {
                    let entry = pages.remove(pos)?;
                    let row = entry.1.get(row_idx - entry.0).cloned();
                    pages.push_back(entry);
                    return row;
                }
                let (total, fetched_rows) = self.sync_search(query, aligned_offset, IPC_PAGE_SIZE);
                if fetched_rows.is_empty() {
                    if row_idx < results.total_matches {
                        *last_fail_at = Some(Instant::now());
                        *consecutive_failures = (*consecutive_failures).saturating_add(1);
                    }
                    return None;
                }
                *last_fail_at = None;
                *consecutive_failures = 0;
                results.total_matches = total;
                if let Some(pos) = pages.iter().position(|(off, _)| *off == aligned_offset) {
                    pages.remove(pos);
                }
                while pages.len() >= IPC_MAX_CACHED_PAGES {
                    pages.pop_front();
                }
                let row = fetched_rows.get(row_idx - aligned_offset).cloned();
                pages.push_back((aligned_offset, fetched_rows));
                row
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

fn ipc_request_with_reconnect(
    client_slot: &mut Option<IpcClient>,
    req: &IpcRequest,
    connect_timeout_ms: u32,
) -> Option<IpcResponse> {
    if let Some(c) = client_slot.as_ref()
        && let Ok(resp) = c.request(req)
    {
        return Some(resp);
    }
    *client_slot = None;
    let client = IpcClient::connect(DEFAULT_PIPE_NAME, connect_timeout_ms).ok()?;
    let resp = client.request(req).ok()?;
    *client_slot = Some(client);
    Some(resp)
}

fn add_folder_sync(
    engine: &MultiVolumeEngine,
    is_svc: bool,
    ipc_client: &mut Option<IpcClient>,
    path: &Path,
) -> Result<String, String> {
    if is_svc {
        let resp = ipc_request_with_reconnect(
            ipc_client,
            &IpcRequest::AddFolder {
                path: path.to_string_lossy().into_owned(),
            },
            300,
        )
        .ok_or_else(|| "无法连接到后台服务 everything-svc".to_string())?;
        match resp {
            IpcResponse::Ack { message } => Ok(message),
            IpcResponse::Error { message } => Err(message),
            other => Err(format!("unexpected response: {other:?}")),
        }
    } else {
        let guid = folder_volume_guid(path);
        let vol_idx = engine.allocate_volume_id_for_guid(&guid);
        let idx = scan_directory_tree(path, vol_idx, None).map_err(|e| e.to_string())?;
        let n = idx.live_len();
        engine.upsert_volume(idx);
        Ok(format!("已索引目录 {}（{} 个对象）", path.display(), n))
    }
}

fn load_efu_sync(
    engine: &MultiVolumeEngine,
    is_svc: bool,
    ipc_client: &mut Option<IpcClient>,
    path: &Path,
) -> Result<String, String> {
    if is_svc {
        let resp = ipc_request_with_reconnect(
            ipc_client,
            &IpcRequest::LoadEfu {
                path: path.to_string_lossy().into_owned(),
            },
            300,
        )
        .ok_or_else(|| "无法连接到后台服务 everything-svc".to_string())?;
        match resp {
            IpcResponse::Ack { message } => Ok(message),
            IpcResponse::Error { message } => Err(message),
            other => Err(format!("unexpected response: {other:?}")),
        }
    } else {
        let guid = format!("efu:{}", path.display());
        let vol_idx = engine.allocate_volume_id_for_guid(&guid);
        let idx = import_efu(path, vol_idx).map_err(|e| e.to_string())?;
        let n = idx.live_len();
        engine.upsert_volume(idx);
        Ok(format!("已加载 {n} 条 EFU 记录"))
    }
}

fn query_service_page_persistent(
    client_slot: &mut Option<IpcClient>,
    params: &QueryParams,
    offset: usize,
    limit: usize,
    connect_timeout_ms: u32,
) -> Option<(usize, u64, u64, Vec<SearchRow>)> {
    let req = IpcRequest::Search {
        query: params.text.clone(),
        sort_col: params.sort_col as u8,
        sort_desc: params.sort_order == SortOrder::Desc,
        offset: offset as u32,
        limit: limit as u32,
        pinyin_enabled: params.pinyin_enabled,
    };
    let IpcResponse::SearchResult {
        index_version,
        total_matches,
        elapsed_us,
        rows,
        ..
    } = ipc_request_with_reconnect(client_slot, &req, connect_timeout_ms)?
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
    Some((total_matches as usize, elapsed_us, index_version, page_rows))
}

#[allow(clippy::too_many_arguments)]
fn bootstrap_backend(
    engine: &MultiVolumeEngine,
    mode: &Arc<Mutex<ModeInfo>>,
    known_index_version: &Arc<AtomicU64>,
    usn_cancel_slot: &Arc<Mutex<Option<UsnCancelHandle>>>,
    force_rescan: bool,
    live_exclusions: &[String],
    saved_folders: &[String],
    saved_efus: &[String],
) -> (bool, Option<IpcClient>) {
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
            index_version,
            ..
        }) = client.request(&IpcRequest::Ping)
        {
            known_index_version.store(index_version, Ordering::Release);
            *mode.lock() = ModeInfo::ServiceConnected {
                pid: service_pid,
                volumes: volume_count,
                entries: total_entries,
            };
            return (true, Some(client));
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
        for vid in vols {
            if let Ok(vol) = NtfsVolume::open(&vid.mount_point) {
                let db_path = cache_dir.join(format!(
                    "vol_{}_{:08x}.db",
                    vid.mount_point.trim_end_matches(':'),
                    vid.serial_number
                ));

                let assigned_id = engine.allocate_volume_id_for_guid(&vid.volume_guid);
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
                        loaded.set_volume_id(assigned_id);
                        loaded_opt = Some(loaded);
                    }
                }

                let idx_opt = loaded_opt.or_else(|| {
                    let scan = vol.scan_mft_raw(MftAssembleOptions::default()).ok()?;
                    let mut idx = VolumeIndex::from_mft_entries(
                        scan.identity,
                        scan.usn_anchor,
                        scan.entries,
                        assigned_id,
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

    let mut extra_mounted = 0usize;
    let mut no_ipc: Option<IpcClient> = None;
    for folder in saved_folders {
        let p = Path::new(folder);
        if p.exists() && add_folder_sync(engine, false, &mut no_ipc, p).is_ok() {
            extra_mounted += 1;
        }
    }
    for efu in saved_efus {
        let p = Path::new(efu);
        if p.exists() && load_efu_sync(engine, false, &mut no_ipc, p).is_ok() {
            extra_mounted += 1;
        }
    }

    if ntfs_ok > 0 {
        *mode.lock() = ModeInfo::DirectNtfs { volumes: ntfs_ok };
        return (false, None);
    }

    let user_dir = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let fallback_vid =
        engine.allocate_volume_id_for_guid(&folder_volume_guid(Path::new(&user_dir)));
    match scan_directory_tree(Path::new(&user_dir), fallback_vid, Some(250_000)) {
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
    (false, None)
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
