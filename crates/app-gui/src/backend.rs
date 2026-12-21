use index_engine::{
    CompiledQuery, DupeMode, EntryRenderView, ExclusionRules, ExportFormat, GlobalEntryId,
    MultiVolumeEngine, QueryCancelToken, QuerySpec, SearchOptions, SearchRow, SortColumn,
    SortOrder, StreamExporter, folder_volume_guid, scan_directory_tree,
};
use index_runtime::{IndexRuntime, RuntimeOptions, UsnCancelHandle};
use ipc_protocol::{
    DEFAULT_PIPE_NAME, IPC_MATCH_CASE, IPC_MATCH_PATH, IPC_MATCH_REGEX, IPC_MATCH_WHOLE_WORD,
    IpcClient, IpcRequest, IpcResponse,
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
    pub spec: QuerySpec,
    pub sort_col: SortColumn,
    pub sort_order: SortOrder,
    pub pinyin_enabled: bool,
}

impl QueryParams {
    #[inline]
    pub fn to_ipc_search(&self, offset: u32, limit: u32) -> IpcRequest {
        let mut match_flags = 0u8;
        if self.spec.flags.case_sensitive {
            match_flags |= IPC_MATCH_CASE;
        }
        if self.spec.flags.whole_word {
            match_flags |= IPC_MATCH_WHOLE_WORD;
        }
        if self.spec.flags.match_path {
            match_flags |= IPC_MATCH_PATH;
        }
        if self.spec.flags.is_regex {
            match_flags |= IPC_MATCH_REGEX;
        }
        let dupe_mode = match self.spec.dupe_mode {
            DupeMode::None => 0,
            DupeMode::Name => 1,
            DupeMode::Size => 2,
            DupeMode::DateModified => 3,
        };
        IpcRequest::Search {
            query: self.spec.text.clone(),
            sort_col: self.sort_col as u8,
            sort_desc: self.sort_order == SortOrder::Desc,
            offset,
            limit,
            pinyin_enabled: self.pinyin_enabled,
            filter_id: self.spec.filter as u8,
            dupe_mode,
            match_flags,
        }
    }
}

pub fn query_spec_has_content(spec: &QuerySpec) -> bool {
    !spec.flags.is_regex && CompiledQuery::compile(spec).has_content()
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
    LocalIds {
        ids: Vec<GlobalEntryId>,
        volume_epochs: Arc<[u64]>,
    },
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
    RemoveFolder {
        path: PathBuf,
        notify: bool,
    },
    LoadEfu {
        path: PathBuf,
        notify: bool,
    },
    UnloadEfu {
        path: PathBuf,
        notify: bool,
    },
    Shutdown,
}

/// Manages background indexing (`IndexRuntime` fallback or persistent Named Pipe IPC sessions),
/// live exclusions/sources convergence, async page caching, and off-thread search.
#[derive(Clone)]
pub struct GuiBackend {
    hwnd_raw: usize,
    local_engine: MultiVolumeEngine,
    local_runtime: Arc<Mutex<Option<Arc<IndexRuntime>>>>,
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
        let local_runtime: Arc<Mutex<Option<Arc<IndexRuntime>>>> = Arc::new(Mutex::new(None));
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
        let (tx, rx) = mpsc::channel::<WorkerCmd>();

        let eng_bg = local_engine.clone();
        let rt_bg = Arc::clone(&local_runtime);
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
                            let (connected, persistent, synced_sources) = bootstrap_backend(
                                &eng_bg,
                                &rt_bg,
                                &mode_bg,
                                &idx_ver_bg,
                                force_rescan,
                                &live_excl,
                                &live_folders,
                                &live_efus,
                            );
                            if let Some((se, sf, sefu)) = synced_sources {
                                *excl_bg.lock() = se;
                                *folders_bg.lock() = sf;
                                *efus_bg.lock() = sefu;
                            }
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
                            } else if let Some(rt) = rt_bg.lock().clone() {
                                rt.set_exclusions(fragments);
                            }
                            true
                        }
                        WorkerCmd::AddFolder { path, notify } => {
                            let outcome = add_folder_sync(&rt_bg, *is_svc, ipc_client, &path);
                            sync_sources_mirror(
                                &rt_bg,
                                *is_svc,
                                ipc_client,
                                &excl_bg,
                                &folders_bg,
                                &efus_bg,
                            );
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
                        WorkerCmd::RemoveFolder { path, notify } => {
                            let outcome = remove_folder_sync(&rt_bg, *is_svc, ipc_client, &path);
                            sync_sources_mirror(
                                &rt_bg,
                                *is_svc,
                                ipc_client,
                                &excl_bg,
                                &folders_bg,
                                &efus_bg,
                            );
                            if notify {
                                let (t, m) = match outcome {
                                    Ok(msg) => ("已移除监控目录".into(), msg),
                                    Err(err) => ("移除目录失败".into(), err),
                                };
                                ops_bg.lock().push_back((t, m));
                                post_ui(hwnd_raw, WM_APP_OP_DONE);
                            }
                            post_ui(hwnd_raw, WM_APP_INDEX_READY);
                            true
                        }
                        WorkerCmd::LoadEfu { path, notify } => {
                            let outcome = load_efu_sync(&rt_bg, *is_svc, ipc_client, &path);
                            sync_sources_mirror(
                                &rt_bg,
                                *is_svc,
                                ipc_client,
                                &excl_bg,
                                &folders_bg,
                                &efus_bg,
                            );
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
                        WorkerCmd::UnloadEfu { path, notify } => {
                            let outcome = unload_efu_sync(&rt_bg, *is_svc, ipc_client, &path);
                            sync_sources_mirror(
                                &rt_bg,
                                *is_svc,
                                ipc_client,
                                &excl_bg,
                                &folders_bg,
                                &efus_bg,
                            );
                            if notify {
                                let (t, m) = match outcome {
                                    Ok(msg) => ("已卸载 EFU".into(), msg),
                                    Err(err) => ("卸载 EFU 失败".into(), err),
                                };
                                ops_bg.lock().push_back((t, m));
                                post_ui(hwnd_raw, WM_APP_OP_DONE);
                            }
                            post_ui(hwnd_raw, WM_APP_INDEX_READY);
                            true
                        }
                        WorkerCmd::Shutdown => {
                            if let Some(rt) = rt_bg.lock().take() {
                                rt.shutdown_and_flush();
                            }
                            false
                        }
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
                                    CompiledQuery::compile(&params.spec).highlight_terms;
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
                                let ids = eng_bg.search_ids_spec(
                                    &params.spec,
                                    SearchOptions {
                                        offset: 0,
                                        limit: None,
                                        sort_col: params.sort_col,
                                        sort_order: params.sort_order,
                                        pinyin_enabled: params.pinyin_enabled,
                                        ..Default::default()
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
            local_runtime,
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
        };
        let _ = backend.tx.send(WorkerCmd::Bootstrap {
            force_rescan: false,
        });
        backend
    }

    pub fn active_sources(&self) -> (Vec<String>, Vec<String>, Vec<String>) {
        (
            self.exclusions.lock().clone(),
            self.watched_folders.lock().clone(),
            self.efu_files.lock().clone(),
        )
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

    pub fn take_results(&self) -> Option<(u64, u64, ActiveResults)> {
        self.latest_results.lock().take()
    }

    pub fn take_ready_pages(&self) -> Vec<ReadyPage> {
        self.ready_pages.lock().drain(..).collect()
    }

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

    pub fn current_index_version(&self) -> u64 {
        if self.use_service.load(Ordering::Acquire) {
            self.known_index_version.load(Ordering::Acquire)
        } else {
            self.local_engine.index_version()
        }
    }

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

    pub fn set_exclusions(&self, fragments: Vec<String>) {
        *self.exclusions.lock() = fragments.clone();
        self.local_engine.set_exclusions(ExclusionRules {
            excluded_path_fragments: fragments.clone(),
        });
        let _ = self.tx.send(WorkerCmd::PushExclusions { fragments });
    }

    pub fn request_load_efu(&self, path: PathBuf, notify: bool) {
        let p_str = path.to_string_lossy().into_owned();
        {
            let mut efus = self.efu_files.lock();
            if !efus.iter().any(|s| s.eq_ignore_ascii_case(&p_str)) {
                efus.push(p_str);
            }
        }
        let _ = self.tx.send(WorkerCmd::LoadEfu { path, notify });
    }

    pub fn request_unload_efu(&self, path: PathBuf, notify: bool) {
        let p_str = path.to_string_lossy().into_owned();
        self.efu_files
            .lock()
            .retain(|s| !s.eq_ignore_ascii_case(&p_str));
        let _ = self.tx.send(WorkerCmd::UnloadEfu { path, notify });
    }

    pub fn request_add_folder(&self, path: PathBuf, notify: bool) {
        let p_str = path.to_string_lossy().into_owned();
        {
            let mut folders = self.watched_folders.lock();
            if !folders.iter().any(|s| s.eq_ignore_ascii_case(&p_str)) {
                folders.push(p_str);
            }
        }
        let _ = self.tx.send(WorkerCmd::AddFolder { path, notify });
    }

    pub fn request_remove_folder(&self, path: PathBuf, notify: bool) {
        let p_str = path.to_string_lossy().into_owned();
        self.watched_folders
            .lock()
            .retain(|s| !s.eq_ignore_ascii_case(&p_str));
        let _ = self.tx.send(WorkerCmd::RemoveFolder { path, notify });
    }

    pub fn sync_search(
        &self,
        params: &QueryParams,
        offset: usize,
        limit: usize,
    ) -> (usize, Vec<SearchRow>) {
        if self.use_service.load(Ordering::Acquire) {
            let req = params.to_ipc_search(offset as u32, limit.min(50_000) as u32);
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
            let res = self.local_engine.search_rows_spec(
                &params.spec,
                SearchOptions {
                    offset,
                    limit: Some(limit.min(50_000)),
                    sort_col: params.sort_col,
                    sort_order: params.sort_order,
                    pinyin_enabled: params.pinyin_enabled,
                    ..Default::default()
                },
            );
            (res.total_matches, res.rows)
        }
    }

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
                    let req = params.to_ipc_search(cur_offset, EXPORT_IPC_PAGE_SIZE);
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
            let res = self.local_engine.search_ids_spec(
                &params.spec,
                SearchOptions {
                    offset: 0,
                    limit: None,
                    sort_col: params.sort_col,
                    sort_order: params.sort_order,
                    pinyin_enabled: params.pinyin_enabled,
                    ..Default::default()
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
        if let Some(rt) = self.local_runtime.lock().take() {
            rt.shutdown_and_flush();
        }
        let _ = self.tx.send(WorkerCmd::Shutdown);
    }

    #[cfg(test)]
    pub(crate) fn new_local_test(engine: MultiVolumeEngine) -> Self {
        let (tx, _rx) = mpsc::channel();
        Self {
            hwnd_raw: 0,
            local_engine: engine,
            local_runtime: Arc::new(Mutex::new(None)),
            mode: Arc::new(Mutex::new(ModeInfo::DirectNtfs { volumes: 1 })),
            latest_results: Arc::new(Mutex::new(None)),
            ready_pages: Arc::new(Mutex::new(VecDeque::new())),
            in_flight_pages: Arc::new(Mutex::new(HashSet::new())),
            op_notifications: Arc::new(Mutex::new(VecDeque::new())),
            use_service: Arc::new(AtomicBool::new(false)),
            known_index_version: Arc::new(AtomicU64::new(1)),
            exclusions: Arc::new(Mutex::new(Vec::new())),
            watched_folders: Arc::new(Mutex::new(Vec::new())),
            efu_files: Arc::new(Mutex::new(Vec::new())),
            tx,
        }
    }
}

fn ipc_failure_backoff(consecutive_failures: u32) -> Duration {
    let shift = consecutive_failures.saturating_sub(1).min(4);
    Duration::from_millis(250u64 << shift)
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

fn sync_sources_mirror(
    rt_slot: &Arc<Mutex<Option<Arc<IndexRuntime>>>>,
    is_svc: bool,
    ipc_client: &mut Option<IpcClient>,
    excl_slot: &Arc<Mutex<Vec<String>>>,
    folders_slot: &Arc<Mutex<Vec<String>>>,
    efus_slot: &Arc<Mutex<Vec<String>>>,
) {
    if is_svc {
        if let Some(IpcResponse::Sources {
            exclusions,
            folders,
            efu_files,
        }) = ipc_request_with_reconnect(ipc_client, &IpcRequest::GetSources, 250)
        {
            *excl_slot.lock() = exclusions;
            *folders_slot.lock() = folders;
            *efus_slot.lock() = efu_files;
        }
    } else if let Some(rt) = rt_slot.lock().clone() {
        let snap = rt.sources_snapshot();
        *excl_slot.lock() = snap.exclusions;
        *folders_slot.lock() = snap.folders;
        *efus_slot.lock() = snap.efu_files;
    }
}

fn add_folder_sync(
    rt_slot: &Arc<Mutex<Option<Arc<IndexRuntime>>>>,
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
    } else if let Some(rt) = rt_slot.lock().clone() {
        let (canon, n) = rt.add_folder(path)?;
        Ok(format!("已索引目录 {}（{} 个对象）", canon.display(), n))
    } else {
        Err("本地索引运行时未初始化".into())
    }
}

fn remove_folder_sync(
    rt_slot: &Arc<Mutex<Option<Arc<IndexRuntime>>>>,
    is_svc: bool,
    ipc_client: &mut Option<IpcClient>,
    path: &Path,
) -> Result<String, String> {
    if is_svc {
        let resp = ipc_request_with_reconnect(
            ipc_client,
            &IpcRequest::RemoveFolder {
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
    } else if let Some(rt) = rt_slot.lock().clone() {
        if rt.remove_folder(path) {
            Ok(format!("已移除监控目录 {}", path.display()))
        } else {
            Err(format!("未找到目录源 {}", path.display()))
        }
    } else {
        Err("本地索引运行时未初始化".into())
    }
}

fn load_efu_sync(
    rt_slot: &Arc<Mutex<Option<Arc<IndexRuntime>>>>,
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
    } else if let Some(rt) = rt_slot.lock().clone() {
        let (_, n) = rt.load_efu(path)?;
        Ok(format!("已加载 {n} 条 EFU 记录"))
    } else {
        Err("本地索引运行时未初始化".into())
    }
}

fn unload_efu_sync(
    rt_slot: &Arc<Mutex<Option<Arc<IndexRuntime>>>>,
    is_svc: bool,
    ipc_client: &mut Option<IpcClient>,
    path: &Path,
) -> Result<String, String> {
    if is_svc {
        let resp = ipc_request_with_reconnect(
            ipc_client,
            &IpcRequest::UnloadEfu {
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
    } else if let Some(rt) = rt_slot.lock().clone() {
        if rt.unload_efu(path) {
            Ok(format!("已卸载 EFU {}", path.display()))
        } else {
            Err(format!("未找到 EFU 源 {}", path.display()))
        }
    } else {
        Err("本地索引运行时未初始化".into())
    }
}

fn query_service_page_persistent(
    client_slot: &mut Option<IpcClient>,
    params: &QueryParams,
    offset: usize,
    limit: usize,
    connect_timeout_ms: u32,
) -> Option<(usize, u64, u64, Vec<SearchRow>)> {
    let req = params.to_ipc_search(offset as u32, limit as u32);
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

type SyncedSources = (Vec<String>, Vec<String>, Vec<String>);

#[allow(clippy::too_many_arguments)]
fn bootstrap_backend(
    engine: &MultiVolumeEngine,
    rt_slot: &Arc<Mutex<Option<Arc<IndexRuntime>>>>,
    mode: &Arc<Mutex<ModeInfo>>,
    known_index_version: &Arc<AtomicU64>,
    force_rescan: bool,
    live_exclusions: &[String],
    saved_folders: &[String],
    saved_efus: &[String],
) -> (bool, Option<IpcClient>, Option<SyncedSources>) {
    if let Some(old_rt) = rt_slot.lock().take() {
        old_rt.shutdown_and_flush();
    }

    if let Ok(client) = IpcClient::connect_default() {
        if force_rescan {
            let _ = client.request(&IpcRequest::RescanAll);
        }

        // Source-of-truth convergence: adopt service sources when populated; migrate local config only once if service is empty.
        let mut adopted: Option<SyncedSources> = None;
        if let Ok(IpcResponse::Sources {
            exclusions,
            folders,
            efu_files,
        }) = client.request(&IpcRequest::GetSources)
        {
            if exclusions.is_empty() && folders.is_empty() && efu_files.is_empty() {
                if !live_exclusions.is_empty() {
                    let _ = client.request(&IpcRequest::SetExclusions {
                        fragments: live_exclusions.to_vec(),
                    });
                }
                for folder in saved_folders {
                    if Path::new(folder).exists() {
                        let _ = client.request(&IpcRequest::AddFolder {
                            path: folder.clone(),
                        });
                    }
                }
                for efu in saved_efus {
                    if Path::new(efu).exists() {
                        let _ = client.request(&IpcRequest::LoadEfu { path: efu.clone() });
                    }
                }
                if let Ok(IpcResponse::Sources {
                    exclusions: se,
                    folders: sf,
                    efu_files: sefu,
                }) = client.request(&IpcRequest::GetSources)
                {
                    adopted = Some((se, sf, sefu));
                }
            } else {
                adopted = Some((exclusions, folders, efu_files));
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
            return (true, Some(client), adopted);
        }
    }

    // Standalone local fallback powered by unified `IndexRuntime`.
    let cache_dir = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("rust-everything")
        .join("cache");
    let cancel = match UsnCancelHandle::new() {
        Ok(c) => c,
        Err(e) => {
            *mode.lock() = ModeInfo::Degraded {
                reason: e.to_string(),
            };
            return (false, None, None);
        }
    };
    let rt = match IndexRuntime::new(
        engine.clone(),
        cancel,
        RuntimeOptions {
            cache_dir: Some(cache_dir),
            restrict_cache_dacl: false,
            enable_checkpointing: true,
            rescan_cooldown: Duration::from_secs(5),
        },
    ) {
        Ok(r) => r,
        Err(e) => {
            *mode.lock() = ModeInfo::Degraded {
                reason: e.to_string(),
            };
            return (false, None, None);
        }
    };

    rt.set_exclusions(live_exclusions.to_vec());
    let ntfs_ok = if force_rescan {
        rt.rescan_all(true).unwrap_or(0)
    } else {
        rt.bootstrap_ntfs(&[])
    };

    let mut extra_mounted = 0usize;
    for folder in saved_folders {
        let p = Path::new(folder);
        if p.exists() && rt.add_folder(p).is_ok() {
            extra_mounted += 1;
        }
    }
    for efu in saved_efus {
        let p = Path::new(efu);
        if p.exists() && rt.load_efu(p).is_ok() {
            extra_mounted += 1;
        }
    }
    *rt_slot.lock() = Some(Arc::clone(&rt));

    if ntfs_ok > 0 {
        *mode.lock() = ModeInfo::DirectNtfs { volumes: ntfs_ok };
        return (false, None, None);
    }

    let user_dir = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let fallback_vid = engine.allocate_volume_id_for_guid(&folder_volume_guid(&user_dir));
    match scan_directory_tree(&user_dir, fallback_vid, Some(250_000)) {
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
    (false, None, None)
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

    #[test]
    fn test_query_params_to_ipc_search_preserves_flags() {
        use index_engine::{BuiltInFilter, MatchFlags};
        let qp = QueryParams {
            spec: QuerySpec {
                text: r"^foo\s+bar$".into(),
                filter: BuiltInFilter::Document,
                dupe_mode: DupeMode::Size,
                flags: MatchFlags {
                    case_sensitive: true,
                    whole_word: true,
                    match_path: true,
                    is_regex: true,
                },
            },
            sort_col: SortColumn::Size,
            sort_order: SortOrder::Desc,
            pinyin_enabled: false,
        };
        match qp.to_ipc_search(10, 50) {
            IpcRequest::Search {
                query,
                sort_col,
                sort_desc,
                offset,
                limit,
                pinyin_enabled,
                filter_id,
                dupe_mode,
                match_flags,
            } => {
                assert_eq!(query, r"^foo\s+bar$");
                assert_eq!(sort_col, SortColumn::Size as u8);
                assert!(sort_desc);
                assert_eq!(offset, 10);
                assert_eq!(limit, 50);
                assert!(!pinyin_enabled);
                assert_eq!(filter_id, BuiltInFilter::Document as u8);
                assert_eq!(dupe_mode, 2);
                assert_eq!(
                    match_flags,
                    IPC_MATCH_CASE | IPC_MATCH_WHOLE_WORD | IPC_MATCH_PATH | IPC_MATCH_REGEX
                );
            }
            _ => panic!("expected Search"),
        }
    }
}
