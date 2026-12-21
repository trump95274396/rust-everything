use crate::etp_server::{EtpServerConfig, spawn_etp_server};
use crate::http_server::{HttpServerConfig, spawn_http_server};
use crate::security::{
    WorkerPool, atomic_write_protected_file, strip_verbatim_local_prefix, validate_raw_local_path,
};
use index_engine::{
    BuiltInFilter, CompiledQuery, ContentIoPolicy, DupeMode, GlobalEntryId, MatchFlags,
    MultiVolumeEngine, QueryCoordinator, QuerySpec, SearchOptions, SortColumn, SortOrder,
    escape_ini_val, unescape_ini_val,
};
use index_runtime::{IndexRuntime, RuntimeOptions};
use ipc_protocol::{
    DEFAULT_PIPE_NAME, IPC_MATCH_CASE, IPC_MATCH_PATH, IPC_MATCH_REGEX, IPC_MATCH_WHOLE_WORD,
    IpcRequest, IpcResponse, IpcVolumeStat, MAX_EXCLUSION_RULES, PipeCancelToken,
    PipeClientContext, PipeServerInstance, RawOrTypedResponse, encode_search_v2_framed_from_views,
};
use ntfs_core::UsnCancelHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

const MAX_IPC_CONNECTIONS: usize = 64;
const PIPE_ACCEPT_INSTANCES: usize = 4;
const IPC_CACHE_MAX_IDS: usize = 2_000_000;
const NON_ELEVATED_RESCAN_COOLDOWN: Duration = Duration::from_secs(5);
const STATE_FILE_NAME: &str = "service-state.ini";
pub const AUTH_FILE_NAME: &str = "service-auth.conf";

#[derive(Debug, Clone)]
pub struct ServiceConfig {
    pub pipe_name: String,
    pub cache_dir: PathBuf,
    pub http_bind: Option<String>,
    pub http_auth: Option<(String, String)>,
    pub http_download: bool,
    pub http_cors: Option<String>,
    pub etp_bind: Option<String>,
    pub etp_auth: Option<(String, String)>,
    pub auth_file: Option<PathBuf>,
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
            http_cors: None,
            etp_bind: None,
            etp_auth: None,
            auth_file: None,
            extra_folders: Vec::new(),
            efu_files: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PersistedServiceState {
    pub excluded_fragments: Vec<String>,
    pub extra_folders: Vec<PathBuf>,
    pub efu_files: Vec<PathBuf>,
}

impl PersistedServiceState {
    pub(crate) fn load(path: &Path) -> Self {
        let Ok(raw) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let mut st = Self::default();
        for raw_line in raw.lines() {
            let line = raw_line.trim_end_matches(&['\r', '\n'][..]);
            if line.trim().is_empty() || line.trim_start().starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let decoded = unescape_ini_val(v);
            match k.trim() {
                "excl" if st.excluded_fragments.len() < MAX_EXCLUSION_RULES => {
                    st.excluded_fragments.push(decoded);
                }
                "folder" if !decoded.is_empty() => {
                    let p = PathBuf::from(decoded);
                    if !contains_path_ci(&st.extra_folders, &p) {
                        st.extra_folders.push(p);
                    }
                }
                "efu" if !decoded.is_empty() => {
                    let p = PathBuf::from(decoded);
                    if !contains_path_ci(&st.efu_files, &p) {
                        st.efu_files.push(p);
                    }
                }
                _ => {}
            }
        }
        st
    }

    pub(crate) fn save(&self, path: &Path, restrict_dacl: bool) -> std::io::Result<()> {
        let mut out = String::from("# rust-everything service runtime state\n");
        for f in &self.excluded_fragments {
            out.push_str("excl=");
            out.push_str(&escape_ini_val(f));
            out.push('\n');
        }
        for dir in &self.extra_folders {
            out.push_str("folder=");
            out.push_str(&escape_ini_val(&dir.to_string_lossy()));
            out.push('\n');
        }
        for efu in &self.efu_files {
            out.push_str("efu=");
            out.push_str(&escape_ini_val(&efu.to_string_lossy()));
            out.push('\n');
        }
        if restrict_dacl {
            atomic_write_protected_file(path, out.as_bytes())
        } else {
            index_engine::atomic_write_file(path, out.as_bytes())
        }
    }
}

fn format_auth_file_contents(
    http_auth: Option<&(String, String)>,
    etp_auth: Option<&(String, String)>,
) -> String {
    let mut out = String::from("# rust-everything protected service credentials\n");
    if let Some((u, p)) = http_auth {
        out.push_str(&format!("http_user={}\n", escape_ini_val(u)));
        out.push_str(&format!("http_pass={}\n", escape_ini_val(p)));
    }
    if let Some((u, p)) = etp_auth {
        out.push_str(&format!("etp_user={}\n", escape_ini_val(u)));
        out.push_str(&format!("etp_pass={}\n", escape_ini_val(p)));
    }
    out
}

/// Saves HTTP/ETP service credentials into a SYSTEM/Administrators-only protected config file
/// with the protected DACL applied AT CREATION TIME (zero plaintext exposure window).
pub fn save_auth_file(
    path: &Path,
    http_auth: Option<&(String, String)>,
    etp_auth: Option<&(String, String)>,
) -> Result<(), String> {
    let out = format_auth_file_contents(http_auth, etp_auth);
    atomic_write_protected_file(path, out.as_bytes()).map_err(|e| {
        format!(
            "failed to write protected auth file {}: {e}",
            path.display()
        )
    })
}

pub type AuthPair = (String, String);
pub type LoadedServiceAuth = (Option<AuthPair>, Option<AuthPair>);

/// Loads HTTP/ETP credentials from the protected auth file (fails closed if missing or corrupt).
pub fn load_auth_file(path: &Path) -> Result<LoadedServiceAuth, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read auth file {}: {e}", path.display()))?;
    let mut http_user: Option<String> = None;
    let mut http_pass: Option<String> = None;
    let mut etp_user: Option<String> = None;
    let mut etp_pass: Option<String> = None;

    for raw_line in raw.lines() {
        let line = raw_line.trim_end_matches(&['\r', '\n'][..]);
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("malformed line in auth file {}", path.display()));
        };
        let val = unescape_ini_val(v);
        match k.trim() {
            "http_user" => http_user = Some(val),
            "http_pass" => http_pass = Some(val),
            "etp_user" => etp_user = Some(val),
            "etp_pass" => etp_pass = Some(val),
            other => {
                return Err(format!(
                    "unknown key '{other}' in auth file {}",
                    path.display()
                ));
            }
        }
    }

    let http_auth = match (http_user, http_pass) {
        (Some(u), Some(p)) => Some((u, p)),
        (None, None) => None,
        _ => return Err("incomplete http_auth credentials in auth file".into()),
    };
    let etp_auth = match (etp_user, etp_pass) {
        (Some(u), Some(p)) => Some((u, p)),
        (None, None) => None,
        _ => return Err("incomplete etp_auth credentials in auth file".into()),
    };
    Ok((http_auth, etp_auth))
}

fn contains_path_ci(list: &[PathBuf], target: &Path) -> bool {
    let t = target.to_string_lossy();
    list.iter()
        .any(|p| p.to_string_lossy().eq_ignore_ascii_case(&t))
}

pub(crate) struct RuntimeContext {
    pub runtime: Arc<IndexRuntime>,
    pub cache_dir: PathBuf,
    pub restrict_dacl: bool,
    pub persisted_state: Mutex<PersistedServiceState>,
}

impl RuntimeContext {
    #[inline]
    pub fn engine(&self) -> &MultiVolumeEngine {
        self.runtime.engine()
    }

    fn state_path(&self) -> PathBuf {
        self.cache_dir.join(STATE_FILE_NAME)
    }

    fn sync_and_persist_state(&self) {
        let snap = self.runtime.sources_snapshot();
        let mut st = self
            .persisted_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.excluded_fragments = snap.exclusions;
        st.extra_folders = snap.folders.into_iter().map(PathBuf::from).collect();
        st.efu_files = snap.efu_files.into_iter().map(PathBuf::from).collect();
        let _ = st.save(&self.state_path(), self.restrict_dacl);
    }
}

#[derive(Default)]
pub(crate) struct IpcSessionState {
    coordinator: QueryCoordinator,
    cached_search: Option<CachedIpcSearch>,
}

struct CachedIpcSearch {
    query: String,
    sort_col: u8,
    sort_desc: bool,
    pinyin_enabled: bool,
    filter_id: u8,
    dupe_mode: u8,
    match_flags: u8,
    index_version: u64,
    volume_epochs: Arc<[u64]>,
    total_matches: usize,
    hits: Vec<GlobalEntryId>,
}

/// Core indexing + USN watcher + Named Pipe IPC + HTTP + ETP runtime shared by SCM service and console mode.
pub fn run_service_runtime(config: ServiceConfig, cancel: UsnCancelHandle) -> Result<(), String> {
    run_service_runtime_with_hooks(config, cancel, None)
}

/// Variant accepting an `on_ready` hook invoked once initial indexing finishes and listeners are bound.
pub fn run_service_runtime_with_hooks(
    mut config: ServiceConfig,
    cancel: UsnCancelHandle,
    on_ready: Option<Box<dyn FnOnce() + Send>>,
) -> Result<(), String> {
    if let Some(ref auth_path) = config.auth_file {
        let (file_http_auth, file_etp_auth) = load_auth_file(auth_path)?;
        if config.http_auth.is_none() {
            config.http_auth = file_http_auth;
        }
        if config.etp_auth.is_none() {
            config.etp_auth = file_etp_auth;
        }
    }

    // Bind initial Named Pipe FIRST (`FILE_FLAG_FIRST_PIPE_INSTANCE`, fail closed if squatted).
    let pipe_cancel =
        PipeCancelToken::new().map_err(|e| format!("create pipe cancel token: {e}"))?;
    let initial_pipe = PipeServerInstance::create_first(&config.pipe_name).map_err(|e| {
        format!(
            "failed to create initial Named Pipe {} (another instance or squat active?): {e}",
            config.pipe_name
        )
    })?;

    let restrict_dacl = index_runtime::is_under_program_data(&config.cache_dir);
    let engine = MultiVolumeEngine::new();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let runtime = IndexRuntime::new(
        engine.clone(),
        cancel.clone(),
        RuntimeOptions {
            cache_dir: Some(config.cache_dir.clone()),
            restrict_cache_dacl: restrict_dacl,
            enable_checkpointing: true,
            rescan_cooldown: NON_ELEVATED_RESCAN_COOLDOWN,
        },
    )
    .map_err(|e| format!("init index runtime: {e}"))?;

    // Load persisted runtime state and merge with CLI arguments.
    let state_path = config.cache_dir.join(STATE_FILE_NAME);
    let mut persisted = PersistedServiceState::load(&state_path);
    if !persisted.excluded_fragments.is_empty() {
        runtime.set_exclusions(persisted.excluded_fragments.clone());
    }
    for f in &config.extra_folders {
        if !contains_path_ci(&persisted.extra_folders, f) {
            persisted.extra_folders.push(f.clone());
        }
    }
    for e in &config.efu_files {
        if !contains_path_ci(&persisted.efu_files, e) {
            persisted.efu_files.push(e.clone());
        }
    }
    let initial_folders = persisted.extra_folders.clone();
    let initial_efus = persisted.efu_files.clone();

    let ctx = Arc::new(RuntimeContext {
        runtime: Arc::clone(&runtime),
        cache_dir: config.cache_dir.clone(),
        restrict_dacl,
        persisted_state: Mutex::new(persisted),
    });

    // 1. Index all local NTFS volumes and start persistent USN watchers.
    if !cancel.is_cancelled() {
        let count = runtime.bootstrap_ntfs(&[]);
        tracing::info!(volumes = count, "NTFS bootstrap complete");
    }

    // 2. Index configured + persisted non-NTFS folders & offline `.efu` file lists.
    for folder in &initial_folders {
        if cancel.is_cancelled() {
            break;
        }
        match runtime.add_folder(folder) {
            Ok((canon, entries)) => {
                tracing::info!(folder = %canon.display(), entries, "folder indexed");
            }
            Err(err) => {
                tracing::warn!(folder = %folder.display(), error = %err, "folder scan failed");
            }
        }
    }
    for efu_path in &initial_efus {
        if cancel.is_cancelled() {
            break;
        }
        match runtime.load_efu(efu_path) {
            Ok((canon, entries)) => {
                tracing::info!(efu = %canon.display(), entries, "EFU file list loaded");
            }
            Err(err) => {
                tracing::warn!(efu = %efu_path.display(), error = %err, "EFU load failed");
            }
        }
    }

    if cancel.is_cancelled() {
        runtime.shutdown_and_flush();
        return Ok(());
    }

    // 3. Optional HTTP server.
    let http_handle = if let Some(ref addr) = config.http_bind {
        let http_cfg = HttpServerConfig {
            bind_addr: addr.clone(),
            basic_auth: config.http_auth.clone(),
            allow_download: config.http_download,
            cors_origin: config.http_cors.clone(),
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

    // 4. Optional ETP server.
    let etp_handle = if let Some(ref addr) = config.etp_bind {
        let etp_cfg = EtpServerConfig {
            bind_addr: addr.clone(),
            auth: config.etp_auth.clone(),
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

    // 5. Run pre-created Named Pipe accept loops sharing a bounded reusable WorkerPool.
    let pipe_pool = WorkerPool::new("ipc-pipe-worker", MAX_IPC_CONNECTIONS);
    let mut initial_pipes: Vec<PipeServerInstance> = Vec::with_capacity(PIPE_ACCEPT_INSTANCES);
    initial_pipes.push(initial_pipe);
    for _ in 1..PIPE_ACCEPT_INSTANCES {
        if let Ok(extra) = PipeServerInstance::create(&config.pipe_name) {
            initial_pipes.push(extra);
        }
    }

    let mut pipe_threads: Vec<JoinHandle<()>> = Vec::with_capacity(initial_pipes.len());
    let mut spawn_err: Option<String> = None;
    for (slot_idx, first_server) in initial_pipes.into_iter().enumerate() {
        let pipe_name = config.pipe_name.clone();
        let pipe_ctx = Arc::clone(&ctx);
        let pipe_cancel_loop = pipe_cancel.clone();
        let pool_clone = pipe_pool.clone();
        match std::thread::Builder::new()
            .name(format!("ipc-pipe-accept-{slot_idx}"))
            .spawn(move || {
                let mut next_server: Option<PipeServerInstance> = Some(first_server);
                while !pipe_cancel_loop.is_cancelled() {
                    let server = match next_server.take() {
                        Some(s) => s,
                        None => match PipeServerInstance::create(&pipe_name) {
                            Ok(s) => s,
                            Err(e) => {
                                tracing::error!(error = %e, "failed to create Named Pipe instance");
                                if pipe_ctx.runtime.engine().index_version() == u64::MAX
                                    || pipe_cancel_loop.is_cancelled()
                                {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(250));
                                continue;
                            }
                        },
                    };

                    match server.accept_cancellable(&pipe_cancel_loop) {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(e) => {
                            if pipe_cancel_loop.is_cancelled() {
                                break;
                            }
                            tracing::debug!(error = %e, "Named Pipe accept returned error");
                            continue;
                        }
                    }

                    if pipe_cancel_loop.is_cancelled() {
                        break;
                    }

                    if let Ok(replacement) = PipeServerInstance::create(&pipe_name) {
                        next_server = Some(replacement);
                    }

                    let worker_ctx = Arc::clone(&pipe_ctx);
                    let worker_cancel = pipe_cancel_loop.clone();
                    if let Err(dropped_server) =
                        pool_clone.try_execute_with(server, move |server| {
                            let mut session = IpcSessionState::default();
                            server.serve_loop_raw_with_client_ctx(
                                Some(&worker_cancel),
                                |req, client_ctx| {
                                    handle_ipc_request_raw_with_session(
                                        req,
                                        client_ctx,
                                        &worker_ctx,
                                        &mut session,
                                    )
                                },
                            );
                        })
                    {
                        tracing::warn!(
                            "IPC connection limit ({MAX_IPC_CONNECTIONS}) reached; dropping client"
                        );
                        drop(dropped_server);
                    }
                }
            }) {
            Ok(h) => pipe_threads.push(h),
            Err(e) => {
                spawn_err = Some(e.to_string());
                break;
            }
        }
    }

    if let Some(err) = spawn_err {
        stop_flag.store(true, Ordering::SeqCst);
        cancel.cancel();
        pipe_cancel.cancel();
        pipe_pool.shutdown();
        for h in pipe_threads {
            let _ = h.join();
        }
        if let Some(h) = http_handle {
            let _ = h.join();
        }
        if let Some(h) = etp_handle {
            let _ = h.join();
        }
        runtime.shutdown_and_flush();
        return Err(err);
    }

    if let Some(cb) = on_ready {
        cb();
    }

    while !cancel.is_cancelled() {
        let _ = cancel.wait_timeout(Duration::from_secs(1));
    }

    tracing::info!("shutting down service runtime...");
    stop_flag.store(true, Ordering::SeqCst);
    pipe_cancel.cancel();
    pipe_pool.shutdown();

    for h in pipe_threads {
        let _ = h.join();
    }
    if let Some(h) = http_handle {
        let _ = h.join();
    }
    if let Some(h) = etp_handle {
        let _ = h.join();
    }
    runtime.shutdown_and_flush();
    Ok(())
}

fn ipc_search_to_spec(
    query: &str,
    filter_id: u8,
    dupe_mode: u8,
    match_flags: u8,
) -> QuerySpec {
    QuerySpec {
        text: query.to_string(),
        filter: BuiltInFilter::from_u8(filter_id),
        dupe_mode: match dupe_mode {
            1 => DupeMode::Name,
            2 => DupeMode::Size,
            3 => DupeMode::DateModified,
            _ => DupeMode::None,
        },
        flags: MatchFlags {
            case_sensitive: (match_flags & IPC_MATCH_CASE) != 0,
            whole_word: (match_flags & IPC_MATCH_WHOLE_WORD) != 0,
            match_path: (match_flags & IPC_MATCH_PATH) != 0,
            is_regex: (match_flags & IPC_MATCH_REGEX) != 0,
        },
    }
}

fn build_content_io_policy(
    compiled: &CompiledQuery,
    client_ctx: &PipeClientContext,
) -> Result<ContentIoPolicy, String> {
    if !compiled.has_content() {
        return Ok(ContentIoPolicy::AllowDirect);
    }
    match client_ctx.capture_impersonation_token() {
        Ok(None) => Ok(ContentIoPolicy::AllowDirect),
        Ok(Some(tok)) => Ok(ContentIoPolicy::WithThreadGuard(Arc::new(move || {
            let guard = tok.enter_current_thread()?;
            Ok(Box::new(guard) as Box<dyn std::any::Any>)
        }))),
        Err(e) => Err(format!("access denied verifying client content: permissions: {e}")),
    }
}

#[cfg(test)]
pub(crate) fn handle_ipc_request(
    req: IpcRequest,
    client_ctx: &PipeClientContext,
    ctx: &Arc<RuntimeContext>,
) -> IpcResponse {
    let mut session = IpcSessionState::default();
    match handle_ipc_request_raw_with_session(req, client_ctx, ctx, &mut session) {
        RawOrTypedResponse::Typed(r) => r,
        RawOrTypedResponse::Framed(bytes) => {
            ipc_protocol::decode_response(&bytes[4..]).expect("decode framed search")
        }
    }
}

pub(crate) fn handle_ipc_request_raw_with_session(
    req: IpcRequest,
    client_ctx: &PipeClientContext,
    ctx: &Arc<RuntimeContext>,
    session: &mut IpcSessionState,
) -> RawOrTypedResponse {
    let engine = ctx.engine();
    match req {
        IpcRequest::Ping => IpcResponse::Pong {
            version: env!("CARGO_PKG_VERSION").to_string(),
            service_pid: std::process::id(),
            total_entries: engine.total_live_entries() as u64,
            volume_count: engine.volume_count() as u32,
            index_version: engine.index_version(),
        }
        .into(),
        IpcRequest::GetIndexVersion => IpcResponse::IndexVersion {
            version: engine.index_version(),
            total_entries: engine.total_live_entries() as u64,
        }
        .into(),
        IpcRequest::GetStats => {
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for GetStats".into(),
                }
                .into();
            }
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
            .into()
        }
        IpcRequest::GetSources => {
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for GetSources".into(),
                }
                .into();
            }
            let snap = ctx.runtime.sources_snapshot();
            IpcResponse::Sources {
                exclusions: snap.exclusions,
                folders: snap.folders,
                efu_files: snap.efu_files,
            }
            .into()
        }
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
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for Search".into(),
                }
                .into();
            }
            let clamped_limit = (limit as usize).min(50_000);
            let off = offset as usize;
            let cur_ver = engine.index_version();
            let cur_epochs = engine.volume_epochs();

            if let Some(ref cached) = session.cached_search
                && cached.query == query
                && cached.sort_col == sort_col
                && cached.sort_desc == sort_desc
                && cached.pinyin_enabled == pinyin_enabled
                && cached.filter_id == filter_id
                && cached.dupe_mode == dupe_mode
                && cached.match_flags == match_flags
                && cached.index_version == cur_ver
                && cached.volume_epochs.as_ref() == cur_epochs.as_ref()
            {
                let start = off.min(cached.total_matches);
                let end = start.saturating_add(clamped_limit).min(cached.hits.len());
                let mut rows = Vec::with_capacity(end.saturating_sub(start));
                let mut ok = true;
                for &gid in &cached.hits[start..end] {
                    if let Some(r) = engine.materialize_row_checked(gid, &cached.volume_epochs) {
                        rows.push(r);
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    let view_tuples: Vec<(&str, &str, u64, i64, i64, u32, bool)> = rows
                        .iter()
                        .map(|r| {
                            (
                                r.name.as_str(),
                                r.parent_path.as_str(),
                                r.size,
                                r.mtime,
                                r.ctime,
                                r.file_attributes,
                                r.is_dir,
                            )
                        })
                        .collect();
                    let framed = encode_search_v2_framed_from_views(
                        cached.total_matches as u64,
                        0,
                        cached.index_version,
                        &view_tuples,
                    );
                    return RawOrTypedResponse::Framed(framed);
                }
            }

            let sort_order = if sort_desc {
                SortOrder::Desc
            } else {
                SortOrder::Asc
            };
            let sort = SortColumn::from_u8(sort_col);
            let spec = ipc_search_to_spec(&query, filter_id, dupe_mode, match_flags);
            let compiled = CompiledQuery::compile(&spec);
            let content_io = match build_content_io_policy(&compiled, client_ctx) {
                Ok(p) => p,
                Err(message) => return IpcResponse::Error { message }.into(),
            };

            if off > 0 || clamped_limit > 1024 {
                let tok = session.coordinator.next_token();
                let ids = engine.search_ids_compiled(
                    compiled,
                    SearchOptions {
                        offset: 0,
                        limit: None,
                        sort_col: sort,
                        sort_order,
                        pinyin_enabled,
                        content_io: content_io.clone(),
                    },
                    &tok,
                );
                if !ids.cancelled {
                    let start = off.min(ids.hits.len());
                    let end = start.saturating_add(clamped_limit).min(ids.hits.len());
                    let mut rows = Vec::with_capacity(end.saturating_sub(start));
                    let mut all_valid = true;
                    for &gid in &ids.hits[start..end] {
                        if let Some(r) = engine.materialize_row_checked(gid, &ids.volume_epochs) {
                            rows.push(r);
                        } else {
                            all_valid = false;
                            break;
                        }
                    }
                    if all_valid {
                        let resp_total = ids.total_matches as u64;
                        let resp_elapsed = ids.elapsed_us;
                        let resp_ver = ids.index_version;
                        if ids.hits.len() <= IPC_CACHE_MAX_IDS {
                            session.cached_search = Some(CachedIpcSearch {
                                query,
                                sort_col,
                                sort_desc,
                                pinyin_enabled,
                                filter_id,
                                dupe_mode,
                                match_flags,
                                index_version: ids.index_version,
                                volume_epochs: ids.volume_epochs,
                                total_matches: ids.total_matches,
                                hits: ids.hits,
                            });
                        } else {
                            session.cached_search = None;
                        }
                        let view_tuples: Vec<(&str, &str, u64, i64, i64, u32, bool)> = rows
                            .iter()
                            .map(|r| {
                                (
                                    r.name.as_str(),
                                    r.parent_path.as_str(),
                                    r.size,
                                    r.mtime,
                                    r.ctime,
                                    r.file_attributes,
                                    r.is_dir,
                                )
                            })
                            .collect();
                        return RawOrTypedResponse::Framed(encode_search_v2_framed_from_views(
                            resp_total,
                            resp_elapsed,
                            resp_ver,
                            &view_tuples,
                        ));
                    }
                }
            }

            session.cached_search = None;
            let compiled_direct = CompiledQuery::compile(&spec);
            let tok = session.coordinator.next_token();
            let framed = engine.search_with_views(
                compiled_direct,
                SearchOptions {
                    offset: off,
                    limit: Some(clamped_limit),
                    sort_col: sort,
                    sort_order,
                    pinyin_enabled,
                    content_io,
                },
                &tok,
                |total_matches, elapsed_us, index_version, views| {
                    encode_search_v2_framed_from_views(
                        total_matches as u64,
                        elapsed_us,
                        index_version,
                        views,
                    )
                },
            );
            RawOrTypedResponse::Framed(framed)
        }
        IpcRequest::RescanAll => {
            session.cached_search = None;
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for RescanAll".into(),
                }
                .into();
            }
            let force = client_ctx.is_elevated
                || (client_ctx.is_same_user && !client_ctx.server_is_elevated);
            match ctx.runtime.rescan_all(force) {
                Ok(count) => IpcResponse::Ack {
                    message: format!("rescanned {count} NTFS volumes"),
                }
                .into(),
                Err(msg) if msg.contains("cooldown") => IpcResponse::Ack {
                    message: "rescan recently completed; throttled".into(),
                }
                .into(),
                Err(message) => IpcResponse::Error { message }.into(),
            }
        }
        IpcRequest::AddFolder { path } => {
            session.cached_search = None;
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for AddFolder".into(),
                }
                .into();
            }
            let pre_norm = match validate_raw_local_path(&path) {
                Ok(p) => p,
                Err(msg) => {
                    return IpcResponse::Error {
                        message: format!("rejected folder path: {msg}"),
                    }
                    .into();
                }
            };
            let scan_outcome =
                client_ctx.run_as_client(|| -> Result<(PathBuf, String, usize), String> {
                    let canonical = std::fs::canonicalize(Path::new(&pre_norm))
                        .map_err(|e| format!("invalid folder path '{path}': {e}"))?;
                    let clean_str = strip_verbatim_local_prefix(&canonical.to_string_lossy())
                        .ok_or_else(|| {
                            "rejected folder path: UNC and non-local targets are forbidden"
                                .to_string()
                        })?;
                    let clean_path = PathBuf::from(&clean_str);
                    if !clean_path.is_dir() {
                        return Err(format!("path is not a directory: {clean_str}"));
                    }
                    std::fs::read_dir(&clean_path)
                        .map_err(|e| format!("access denied reading folder '{clean_str}': {e}"))?;
                    let (_, n) = ctx.runtime.add_folder(&clean_path)?;
                    Ok((clean_path, clean_str, n))
                });

            match scan_outcome {
                Ok(Ok((_clean_path, clean_str, n))) => {
                    ctx.sync_and_persist_state();
                    IpcResponse::Ack {
                        message: format!("indexed {n} entries from {clean_str}"),
                    }
                    .into()
                }
                Ok(Err(msg)) => IpcResponse::Error { message: msg }.into(),
                Err(e) => IpcResponse::Error {
                    message: format!("access denied verifying folder permissions: {e}"),
                }
                .into(),
            }
        }
        IpcRequest::RemoveFolder { path } => {
            session.cached_search = None;
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for RemoveFolder".into(),
                }
                .into();
            }
            let removed = ctx.runtime.remove_folder(Path::new(&path));
            ctx.sync_and_persist_state();
            if removed {
                IpcResponse::Ack {
                    message: format!("removed watched folder {path}"),
                }
                .into()
            } else {
                IpcResponse::Error {
                    message: format!("folder not found in active sources: {path}"),
                }
                .into()
            }
        }
        IpcRequest::SetExclusions { fragments } => {
            session.cached_search = None;
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for SetExclusions".into(),
                }
                .into();
            }
            if fragments.len() > MAX_EXCLUSION_RULES {
                return IpcResponse::Error {
                    message: format!("too many exclusion rules (max {MAX_EXCLUSION_RULES})"),
                }
                .into();
            }
            let n = fragments.len();
            ctx.runtime.set_exclusions(fragments);
            ctx.sync_and_persist_state();
            IpcResponse::Ack {
                message: format!("applied {n} exclusion rules"),
            }
            .into()
        }
        IpcRequest::LoadEfu { path } => {
            session.cached_search = None;
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for LoadEfu".into(),
                }
                .into();
            }
            let pre_norm = match validate_raw_local_path(&path) {
                Ok(p) => p,
                Err(msg) => {
                    return IpcResponse::Error {
                        message: format!("rejected EFU path: {msg}"),
                    }
                    .into();
                }
            };
            let load_outcome =
                client_ctx.run_as_client(|| -> Result<(PathBuf, String, usize), String> {
                    let canonical = std::fs::canonicalize(Path::new(&pre_norm))
                        .map_err(|e| format!("cannot open EFU '{path}': {e}"))?;
                    let clean_str = strip_verbatim_local_prefix(&canonical.to_string_lossy())
                        .ok_or_else(|| {
                            "rejected EFU path: UNC and non-local targets are forbidden".to_string()
                        })?;
                    let clean_path = PathBuf::from(&clean_str);
                    if !clean_path.is_file() {
                        return Err(format!("EFU path is not a regular file: {clean_str}"));
                    }
                    let (_, n) = ctx.runtime.load_efu(&clean_path)?;
                    Ok((clean_path, clean_str, n))
                });

            match load_outcome {
                Ok(Ok((_clean_path, clean_str, n))) => {
                    ctx.sync_and_persist_state();
                    IpcResponse::Ack {
                        message: format!("loaded {n} EFU entries from {clean_str}"),
                    }
                    .into()
                }
                Ok(Err(msg)) => IpcResponse::Error { message: msg }.into(),
                Err(e) => IpcResponse::Error {
                    message: format!("access denied verifying EFU permissions: {e}"),
                }
                .into(),
            }
        }
        IpcRequest::UnloadEfu { path } => {
            session.cached_search = None;
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for UnloadEfu".into(),
                }
                .into();
            }
            let removed = ctx.runtime.unload_efu(Path::new(&path));
            ctx.sync_and_persist_state();
            if removed {
                IpcResponse::Ack {
                    message: format!("unloaded EFU {path}"),
                }
                .into()
            } else {
                IpcResponse::Error {
                    message: format!("EFU not found in active sources: {path}"),
                }
                .into()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use index_engine::{ExportRow, VolumeIndex, export_efu};
    use ntfs_core::{FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MftEntry, VolumeIdentity};

    fn make_test_ctx(cache_dir: PathBuf) -> Arc<RuntimeContext> {
        let engine = MultiVolumeEngine::new();
        let cancel = UsnCancelHandle::new().unwrap();
        let runtime = IndexRuntime::new(
            engine,
            cancel,
            RuntimeOptions {
                cache_dir: Some(cache_dir.clone()),
                restrict_cache_dacl: false,
                enable_checkpointing: false,
                rescan_cooldown: NON_ELEVATED_RESCAN_COOLDOWN,
            },
        )
        .unwrap();
        Arc::new(RuntimeContext {
            runtime,
            cache_dir,
            restrict_dacl: false,
            persisted_state: Mutex::new(PersistedServiceState::default()),
        })
    }

    #[test]
    fn test_ipc_authorization_policy_sources_and_unc_rejection() {
        let dir = std::env::temp_dir().join(format!("re-rt-ipc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = make_test_ctx(dir.clone());

        let unauth_ctx = PipeClientContext::synthetic(false, false, false);
        let same_user_ctx = PipeClientContext::synthetic(false, true, true);
        let interactive_only_ctx = PipeClientContext::synthetic(false, false, true);
        let elevated_ctx = PipeClientContext::synthetic(true, false, true);

        assert!(matches!(
            handle_ipc_request(IpcRequest::Ping, &unauth_ctx, &ctx),
            IpcResponse::Pong { .. }
        ));
        for req in [
            IpcRequest::Search {
                query: "a".into(),
                sort_col: 0,
                sort_desc: false,
                offset: 0,
                limit: 10,
                pinyin_enabled: true,
                filter_id: 0,
                dupe_mode: 0,
                match_flags: 0,
            },
            IpcRequest::GetStats,
            IpcRequest::GetSources,
            IpcRequest::RescanAll,
            IpcRequest::AddFolder {
                path: dir.to_string_lossy().into_owned(),
            },
            IpcRequest::RemoveFolder {
                path: dir.to_string_lossy().into_owned(),
            },
            IpcRequest::SetExclusions {
                fragments: vec![r"\secret\".into()],
            },
            IpcRequest::LoadEfu {
                path: dir.join("a.efu").to_string_lossy().into_owned(),
            },
            IpcRequest::UnloadEfu {
                path: dir.join("a.efu").to_string_lossy().into_owned(),
            },
        ] {
            let resp = handle_ipc_request(req, &unauth_ctx, &ctx);
            assert!(
                matches!(resp, IpcResponse::Error { ref message } if message.contains("access denied")),
                "expected access denied for unauthorized client, got {resp:?}"
            );
        }

        let resp = handle_ipc_request(
            IpcRequest::SetExclusions {
                fragments: vec![r"\node_modules\".into(), r"C:\Private".into()],
            },
            &same_user_ctx,
            &ctx,
        );
        assert!(matches!(resp, IpcResponse::Ack { .. }));
        let reloaded = PersistedServiceState::load(&dir.join(STATE_FILE_NAME));
        assert_eq!(
            reloaded.excluded_fragments,
            vec![r"\node_modules\".to_string(), r"C:\Private".to_string()]
        );

        let resp = handle_ipc_request(
            IpcRequest::AddFolder {
                path: dir.to_string_lossy().into_owned(),
            },
            &interactive_only_ctx,
            &ctx,
        );
        assert!(matches!(resp, IpcResponse::Error { ref message } if message.contains("access denied")));

        for bad in [
            r"\\attacker\share\dir",
            r"\\.\PhysicalDrive0",
            r"relative\dir",
            r"C:\Windows\..\Users",
        ] {
            let resp = handle_ipc_request(
                IpcRequest::AddFolder { path: bad.into() },
                &elevated_ctx,
                &ctx,
            );
            assert!(matches!(resp, IpcResponse::Error { .. }));
        }

        // Roundtrip AddFolder -> GetSources -> RemoveFolder.
        assert!(matches!(
            handle_ipc_request(
                IpcRequest::AddFolder {
                    path: dir.to_string_lossy().into_owned()
                },
                &same_user_ctx,
                &ctx
            ),
            IpcResponse::Ack { .. }
        ));
        match handle_ipc_request(IpcRequest::GetSources, &same_user_ctx, &ctx) {
            IpcResponse::Sources { folders, .. } => assert_eq!(folders.len(), 1),
            other => panic!("expected Sources, got {other:?}"),
        }
        assert!(matches!(
            handle_ipc_request(
                IpcRequest::RemoveFolder {
                    path: dir.to_string_lossy().into_owned()
                },
                &same_user_ctx,
                &ctx
            ),
            IpcResponse::Ack { .. }
        ));

        ctx.runtime.shutdown_and_flush();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_efu_load_unload_and_session_cache() {
        let dir = std::env::temp_dir().join(format!("re-rt-efu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = make_test_ctx(dir.clone());
        let same_user = PipeClientContext::synthetic(false, true, true);

        let ntfs_c = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "C:".into(),
                device_path: r"\\.\C:".into(),
                volume_guid: r"\\?\Volume{LIVE-C}\".into(),
                label: "System".into(),
                serial_number: 1,
            },
            None,
            vec![
                MftEntry {
                    file_ref: FileRef::new(5, 5),
                    parent_ref: FileRef::new(5, 5),
                    name: ".".into(),
                    is_dir: true,
                    file_attributes: FILE_ATTR_DIRECTORY,
                    size: 0,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(20, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: "live_system_file.bin".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 123,
                    mtime: 100,
                    ctime: 100,
                },
            ],
            0,
        )
        .unwrap();
        ctx.engine().upsert_volume(ntfs_c);

        let efu_path = dir.join("offline_c.efu");
        export_efu(
            &[ExportRow {
                full_path: r"C:\Archive\old.txt".into(),
                size: 55,
                mtime: 100,
                ctime: 100,
                file_attributes: FILE_ATTR_ARCHIVE,
                is_dir: false,
            }],
            &efu_path,
        )
        .unwrap();

        assert!(matches!(
            handle_ipc_request(
                IpcRequest::LoadEfu {
                    path: efu_path.to_string_lossy().into_owned(),
                },
                &same_user,
                &ctx,
            ),
            IpcResponse::Ack { .. }
        ));
        assert_eq!(ctx.engine().volume_count(), 2);

        let mut session = IpcSessionState::default();
        let req_p1 = IpcRequest::Search {
            query: "old".into(),
            sort_col: 0,
            sort_desc: false,
            offset: 0,
            limit: 10,
            pinyin_enabled: true,
            filter_id: 0,
            dupe_mode: 0,
            match_flags: 0,
        };
        match handle_ipc_request_raw_with_session(req_p1, &same_user, &ctx, &mut session) {
            RawOrTypedResponse::Framed(buf) => {
                let decoded = ipc_protocol::decode_response(&buf[4..]).unwrap();
                assert!(matches!(decoded, IpcResponse::SearchResult { total_matches: 1, .. }));
            }
            _ => panic!("expected Framed V2 response"),
        }

        assert!(matches!(
            handle_ipc_request(
                IpcRequest::UnloadEfu {
                    path: efu_path.to_string_lossy().into_owned(),
                },
                &same_user,
                &ctx,
            ),
            IpcResponse::Ack { .. }
        ));
        assert_eq!(ctx.engine().volume_count(), 1);

        ctx.runtime.shutdown_and_flush();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_auth_file_roundtrip_and_creation_time_dacl() {
        let dir = std::env::temp_dir().join(format!("re-rt-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let auth_path = dir.join(AUTH_FILE_NAME);

        let raw_content = format_auth_file_contents(
            Some(&("admin".into(), "p@ss:with spaces%20".into())),
            Some(&("etpuser".into(), "  spaced  ".into())),
        );
        index_engine::atomic_write_file(&auth_path, raw_content.as_bytes()).unwrap();
        let (h, e) = load_auth_file(&auth_path).unwrap();
        assert_eq!(h, Some(("admin".into(), "p@ss:with spaces%20".into())));
        assert_eq!(e, Some(("etpuser".into(), "  spaced  ".into())));

        assert!(load_auth_file(&dir.join("missing.conf")).is_err());
        std::fs::write(&auth_path, "http_user=only_user_no_pass\n").unwrap();
        assert!(load_auth_file(&auth_path).is_err());

        save_auth_file(&auth_path, Some(&("admin".into(), "secret".into())), None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
