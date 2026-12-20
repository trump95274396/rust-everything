use crate::etp_server::{EtpServerConfig, spawn_etp_server};
use crate::http_server::{HttpServerConfig, spawn_http_server};
use crate::security::{
    WorkerPool, atomic_write_file, atomic_write_protected_file, strip_verbatim_local_prefix,
    validate_raw_local_path,
};
#[cfg(windows)]
use index_engine::watch_directory_changes;
use index_engine::{
    ExclusionRules, GlobalEntryId, MultiVolumeEngine, QueryCoordinator, SearchOptions, SortColumn,
    SortOrder, VolumeIndex, folder_volume_guid, import_efu, load_snapshot, prepare_snapshot,
    save_snapshot, scan_directory_tree, write_prepared_snapshot,
};
use ipc_protocol::{
    DEFAULT_PIPE_NAME, IpcRequest, IpcResponse, IpcRow, IpcVolumeStat, MAX_EXCLUSION_RULES,
    PipeCancelToken, PipeClientContext, PipeServerInstance,
};
use ntfs_core::{
    FileRef, MftAssembleOptions, MftEntry, NtfsError, NtfsVolume, UsnCancelHandle, VolumeIdentity,
    enumerate_ntfs_volumes, normalize_usn_records,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MAX_IPC_CONNECTIONS: usize = 64;
const PIPE_ACCEPT_INSTANCES: usize = 4;
const IPC_CACHE_MAX_IDS: usize = 2_000_000;
const CHECKPOINT_POLL_INTERVAL: Duration = Duration::from_secs(60);
const CHECKPOINT_DIRTY_AGE: Duration = Duration::from_secs(300);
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

    pub(crate) fn save(&self, path: &Path) -> std::io::Result<()> {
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
        atomic_write_file(path, out.as_bytes())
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

fn escape_ini_val(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            '\0' => out.push_str("%00"),
            c => out.push(c),
        }
    }
    out
}

fn unescape_ini_val(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn contains_path_ci(list: &[PathBuf], target: &Path) -> bool {
    let t = target.to_string_lossy();
    list.iter()
        .any(|p| p.to_string_lossy().eq_ignore_ascii_case(&t))
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DirtyVolumeEntry {
    pub first_dirty_at: Instant,
    pub generation: u64,
}

pub(crate) struct RuntimeContext {
    pub engine: MultiVolumeEngine,
    pub cache_dir: PathBuf,
    pub cancel: UsnCancelHandle,
    pub rescan_lock: Mutex<()>,
    pub last_rescan: Mutex<Option<Instant>>,
    pub snapshot_lock: Mutex<()>,
    pub dirty_seq: AtomicU64,
    pub dirty_volumes: Mutex<HashMap<String, DirtyVolumeEntry>>,
    pub persisted_state: Mutex<PersistedServiceState>,
    pub watched_ntfs_guids: Mutex<HashSet<String>>,
    pub watched_folders: Mutex<HashSet<String>>,
    pub watcher_handles: Mutex<Vec<JoinHandle<()>>>,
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
    index_version: u64,
    volume_epochs: Arc<[u64]>,
    total_matches: usize,
    hits: Vec<GlobalEntryId>,
}

/// RAII guard removing a watcher key from its registry set whenever the watcher thread exits
/// (so subsequent `RescanAll` or `AddFolder` calls can respawn a watcher).
struct WatcherRegistryGuard {
    ctx: Arc<RuntimeContext>,
    key: String,
    is_ntfs: bool,
}

impl Drop for WatcherRegistryGuard {
    fn drop(&mut self) {
        if self.is_ntfs {
            self.ctx
                .watched_ntfs_guids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.key);
        } else {
            self.ctx
                .watched_folders
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.key);
        }
    }
}

impl RuntimeContext {
    fn mark_volume_dirty(&self, guid: &str) -> u64 {
        let generation = self.dirty_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let mut dirty = self.dirty_volumes.lock().unwrap_or_else(|e| e.into_inner());
        dirty
            .entry(guid.to_string())
            .and_modify(|e| e.generation = generation)
            .or_insert_with(|| DirtyVolumeEntry {
                first_dirty_at: Instant::now(),
                generation,
            });
        generation
    }

    fn current_volume_dirty_gen(&self, guid: &str) -> Option<u64> {
        self.dirty_volumes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(guid)
            .map(|e| e.generation)
    }

    fn clear_volume_dirty_if_gen(&self, guid: &str, expected_gen: u64) -> bool {
        let mut dirty = self.dirty_volumes.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = dirty.get_mut(guid) {
            if entry.generation == expected_gen {
                dirty.remove(guid);
                true
            } else {
                entry.first_dirty_at = Instant::now();
                false
            }
        } else {
            true
        }
    }

    fn clear_volume_dirty(&self, guid: &str) {
        let mut dirty = self.dirty_volumes.lock().unwrap_or_else(|e| e.into_inner());
        dirty.remove(guid);
    }

    fn state_path(&self) -> PathBuf {
        self.cache_dir.join(STATE_FILE_NAME)
    }

    fn save_snapshot_serialized(
        &self,
        vol: &mut VolumeIndex,
        db_path: &Path,
    ) -> index_engine::Result<index_engine::SnapshotIoStats> {
        let _guard = self.snapshot_lock.lock().unwrap_or_else(|e| e.into_inner());
        save_snapshot(vol, db_path)
    }

    fn spawn_ntfs_watcher_if_needed(
        self: &Arc<Self>,
        volume_guid: String,
        drive: String,
        volume_idx: u8,
        journal_id: u64,
        start_usn: i64,
        record_size: usize,
    ) {
        let mut guids = self
            .watched_ntfs_guids
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !guids.insert(volume_guid.clone()) {
            return;
        }
        drop(guids);

        let ctx = Arc::clone(self);
        let guid_on_err = volume_guid.clone();
        let thread_name = format!("usn-watch-{drive}");
        match std::thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                watch_ntfs_loop(
                    volume_guid,
                    drive,
                    volume_idx,
                    journal_id,
                    start_usn,
                    record_size,
                    ctx,
                );
            }) {
            Ok(jh) => {
                self.watcher_handles
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(jh);
            }
            Err(e) => {
                self.watched_ntfs_guids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&guid_on_err);
                tracing::warn!(error = %e, "failed to spawn NTFS USN watcher thread");
            }
        }
    }

    #[cfg(windows)]
    fn spawn_folder_watcher_if_needed(self: &Arc<Self>, root: PathBuf, volume_idx: u8) {
        let key = root.to_string_lossy().to_ascii_lowercase();
        let mut set = self
            .watched_folders
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !set.insert(key.clone()) {
            return;
        }
        drop(set);

        let ctx = Arc::clone(self);
        let key_on_err = key.clone();
        let label = root
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("dir")
            .to_string();
        match std::thread::Builder::new()
            .name(format!("folder-watch-{label}"))
            .spawn(move || {
                watch_folder_loop(root, key, volume_idx, ctx);
            }) {
            Ok(jh) => {
                self.watcher_handles
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(jh);
            }
            Err(e) => {
                self.watched_folders
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&key_on_err);
                tracing::warn!(error = %e, "failed to spawn folder watcher thread");
            }
        }
    }

    #[cfg(not(windows))]
    fn spawn_folder_watcher_if_needed(self: &Arc<Self>, _root: PathBuf, _volume_idx: u8) {}
}

/// Core indexing + USN watcher + Named Pipe IPC + HTTP + ETP runtime shared by SCM service and console mode.
pub fn run_service_runtime(config: ServiceConfig, cancel: UsnCancelHandle) -> Result<(), String> {
    run_service_runtime_with_hooks(config, cancel, None)
}

/// Variant accepting an `on_ready` hook invoked once initial indexing finishes and listeners are bound
/// (used by `win_service::service_main` to transition from `SERVICE_START_PENDING` to `SERVICE_RUNNING`).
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

    // Bind initial Named Pipe FIRST (`FILE_FLAG_FIRST_PIPE_INSTANCE`, fail closed if squatted)
    // before spawning any NTFS/folder watchers or HTTP/ETP threads so early failure leaks nothing.
    let pipe_cancel =
        PipeCancelToken::new().map_err(|e| format!("create pipe cancel token: {e}"))?;
    let initial_pipe = PipeServerInstance::create_first(&config.pipe_name).map_err(|e| {
        format!(
            "failed to create initial Named Pipe {} (another instance or squat active?): {e}",
            config.pipe_name
        )
    })?;

    let _ = std::fs::create_dir_all(&config.cache_dir);
    let engine = MultiVolumeEngine::new();
    let stop_flag = Arc::new(AtomicBool::new(false));

    // Load persisted runtime state (exclusions, folders, EFU lists) and merge with CLI arguments.
    let state_path = config.cache_dir.join(STATE_FILE_NAME);
    let mut persisted = PersistedServiceState::load(&state_path);
    if !persisted.excluded_fragments.is_empty() {
        engine.set_exclusions(ExclusionRules {
            excluded_path_fragments: persisted.excluded_fragments.clone(),
        });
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
        engine: engine.clone(),
        cache_dir: config.cache_dir.clone(),
        cancel: cancel.clone(),
        rescan_lock: Mutex::new(()),
        last_rescan: Mutex::new(None),
        snapshot_lock: Mutex::new(()),
        dirty_seq: AtomicU64::new(0),
        dirty_volumes: Mutex::new(HashMap::new()),
        persisted_state: Mutex::new(persisted),
        watched_ntfs_guids: Mutex::new(HashSet::new()),
        watched_folders: Mutex::new(HashSet::new()),
        watcher_handles: Mutex::new(Vec::new()),
    });

    // 1. Index all local NTFS volumes (cold-load `.db` + USN catchup, else raw `$MFT` scan).
    if !cancel.is_cancelled() {
        match enumerate_ntfs_volumes() {
            Ok(vols) => {
                for vol_id in vols {
                    if cancel.is_cancelled() {
                        tracing::info!("shutdown requested during initial NTFS scan");
                        break;
                    }
                    let v_id = engine.allocate_volume_id_for_guid(&vol_id.volume_guid);
                    match load_or_scan_ntfs(&vol_id, v_id, &ctx) {
                        Ok((index, record_size)) => {
                            let journal_id = index.usn_journal_id();
                            let start_usn = index.last_usn();
                            let mount = index.identity().mount_point.clone();
                            let guid = index.identity().volume_guid.clone();
                            let live = index.live_len();
                            engine.upsert_volume(index);
                            tracing::info!(volume = %mount, entries = live, "volume online");

                            if let (Some(jid), Some(usn)) = (journal_id, start_usn) {
                                ctx.spawn_ntfs_watcher_if_needed(
                                    guid,
                                    mount,
                                    v_id,
                                    jid,
                                    usn,
                                    record_size,
                                );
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
    }

    // 2. Index configured + persisted non-NTFS folders & offline `.efu` file lists.
    for folder in &initial_folders {
        if cancel.is_cancelled() {
            break;
        }
        let folder_guid = folder_volume_guid(folder);
        let vol_idx = engine.allocate_volume_id_for_guid(&folder_guid);
        match scan_directory_tree(folder, vol_idx, None) {
            Ok(idx) => {
                tracing::info!(folder = %folder.display(), entries = idx.live_len(), "folder indexed");
                engine.upsert_volume(idx);
                ctx.spawn_folder_watcher_if_needed(folder.clone(), vol_idx);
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
        let efu_guid = format!("efu:{}", efu_path.display());
        let vol_idx = engine.allocate_volume_id_for_guid(&efu_guid);
        match import_efu(efu_path, vol_idx) {
            Ok(idx) => {
                tracing::info!(efu = %efu_path.display(), entries = idx.live_len(), "EFU file list loaded");
                engine.upsert_volume(idx);
            }
            Err(err) => {
                tracing::warn!(efu = %efu_path.display(), error = %err, "EFU load failed");
            }
        }
    }

    // If cancelled before listeners even start, skip binding and flush cleanly.
    if cancel.is_cancelled() {
        join_all_watchers(&ctx);
        flush_all_snapshots(&ctx);
        return Ok(());
    }

    // 3. Optional HTTP Web Search + JSON API + File Download server.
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

    // 4. Optional ETP/FTP remote query server (independent `--etp-auth`).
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

    // 5. Run 4 pre-created cancellable overlapped Named Pipe accept loops sharing a bounded reusable WorkerPool.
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
                                if cancel_aware_sleep(&pipe_ctx.cancel, Duration::from_millis(250))
                                {
                                    break;
                                }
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

                    // Pre-create replacement instance before handing off `server`.
                    if let Ok(replacement) = PipeServerInstance::create(&pipe_name) {
                        next_server = Some(replacement);
                    }

                    let worker_ctx = Arc::clone(&pipe_ctx);
                    let worker_cancel = pipe_cancel_loop.clone();
                    if let Err(dropped_server) =
                        pool_clone.try_execute_with(server, move |server| {
                            let mut session = IpcSessionState::default();
                            server.serve_loop_with_client_ctx(
                                Some(&worker_cancel),
                                |req, client_ctx| {
                                    handle_ipc_request_with_session(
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
        join_all_watchers(&ctx);
        return Err(err);
    }

    // 5b. Background 60s checkpoint task flushing volumes dirty for >= 5 minutes using two-phase snapshots.
    let ckpt_ctx = Arc::clone(&ctx);
    let ckpt_thread = std::thread::Builder::new()
        .name("snapshot-checkpoint".into())
        .spawn(move || {
            while !ckpt_ctx.cancel.wait_timeout(CHECKPOINT_POLL_INTERVAL) {
                checkpoint_dirty_snapshots(&ckpt_ctx);
            }
        })
        .ok();

    // Signal SCM that initialization is complete and the service is ready.
    if let Some(cb) = on_ready {
        cb();
    }

    // 6. Block cleanly on Win32 event handle until `cancel` is triggered (SCM STOP or Ctrl+C).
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
    if let Some(h) = ckpt_thread {
        let _ = h.join();
    }
    if let Some(h) = http_handle {
        let _ = h.join();
    }
    if let Some(h) = etp_handle {
        let _ = h.join();
    }
    join_all_watchers(&ctx);

    // 7. Flush updated `.db` snapshots atomically on clean exit.
    flush_all_snapshots(&ctx);

    Ok(())
}

fn join_all_watchers(ctx: &RuntimeContext) {
    let handles = {
        let mut guard = ctx
            .watcher_handles
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    };
    for h in handles {
        let _ = h.join();
    }
}

fn flush_all_snapshots(ctx: &RuntimeContext) {
    ctx.engine.with_all_volumes_mut(|vol| {
        let guid = &vol.identity().volume_guid;
        if guid.starts_with("folder:") || guid.starts_with("efu:") {
            return;
        }
        let db_path = cache_path_for(&ctx.cache_dir, vol.identity());
        match ctx.save_snapshot_serialized(vol, &db_path) {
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
}

fn cache_path_for(cache_dir: &Path, id: &VolumeIdentity) -> PathBuf {
    let drive_tag = id.mount_point.trim_end_matches(':');
    cache_dir.join(format!("vol_{drive_tag}_{:08x}.db", id.serial_number))
}

fn checkpoint_dirty_snapshots(ctx: &RuntimeContext) {
    let due_guids: Vec<String> = {
        let now = Instant::now();
        let dirty = ctx.dirty_volumes.lock().unwrap_or_else(|e| e.into_inner());
        dirty
            .iter()
            .filter(|(_, entry)| {
                now.saturating_duration_since(entry.first_dirty_at) >= CHECKPOINT_DIRTY_AGE
            })
            .map(|(g, _)| g.clone())
            .collect()
    };

    for guid in due_guids {
        if ctx.cancel.is_cancelled() {
            break;
        }
        if guid.starts_with("folder:") || guid.starts_with("efu:") {
            ctx.clear_volume_dirty(&guid);
            continue;
        }
        let prep = ctx.engine.with_volume_by_guid_mut_no_bump(&guid, |vol| {
            let snap_gen = ctx.current_volume_dirty_gen(&guid);
            let db_path = cache_path_for(&ctx.cache_dir, vol.identity());
            let mount = vol.identity().mount_point.clone();
            (prepare_snapshot(vol), snap_gen, db_path, mount)
        });
        let Some((snap_res, snap_gen, db_path, mount)) = prep else {
            ctx.clear_volume_dirty(&guid);
            continue;
        };
        match snap_res {
            Ok(snap) => {
                let write_res = {
                    let _guard = ctx.snapshot_lock.lock().unwrap_or_else(|e| e.into_inner());
                    write_prepared_snapshot(snap, &db_path)
                };
                match write_res {
                    Ok(s) => {
                        if let Some(g) = snap_gen {
                            let _ = ctx.clear_volume_dirty_if_gen(&guid, g);
                        }
                        tracing::info!(
                            volume = %mount,
                            entries = s.entries,
                            ms = s.elapsed_ms,
                            "checkpointed dirty volume snapshot"
                        );
                    }
                    Err(e) => {
                        tracing::warn!(volume = %mount, error = %e, "checkpoint snapshot write failed");
                    }
                }
            }
            Err(e) => {
                tracing::warn!(volume = %mount, error = %e, "checkpoint snapshot prepare failed");
            }
        }
    }
}

/// Sleeps up to `duration`, waking immediately if `cancel` is triggered. Returns `true` if cancelled.
fn cancel_aware_sleep(cancel: &UsnCancelHandle, duration: Duration) -> bool {
    cancel.wait_timeout(duration)
}

/// Replays USN delta since `index`'s cursor AND refreshes any hardlink-changed FRNs.
fn replay_usn_catchup(
    vol: &NtfsVolume,
    index: &mut VolumeIndex,
    record_size: usize,
) -> Result<usize, NtfsError> {
    let (Some(jid), Some(usn)) = (index.usn_journal_id(), index.last_usn()) else {
        return Ok(0);
    };
    let (next_usn, recs) = vol.read_usn_delta(jid, usn)?;
    let count = recs.len();
    let changes = normalize_usn_records(&recs);
    if let Ok((_, hlinks)) = index.apply_usn_changes(&changes, Some(next_usn)) {
        for frn in hlinks {
            if let Ok(fresh) = vol.sync_single_file_entries(
                frn.record_index(),
                record_size,
                MftAssembleOptions::default(),
            ) {
                let _ = index.sync_frn_entries(frn, &fresh);
            }
        }
    }
    Ok(count)
}

fn load_or_scan_ntfs(
    vol_id: &VolumeIdentity,
    volume_idx: u8,
    ctx: &RuntimeContext,
) -> Result<(VolumeIndex, usize), String> {
    let vol = NtfsVolume::open(&vol_id.mount_point).map_err(|e| e.to_string())?;
    let vdata = vol.volume_data().map_err(|e| e.to_string())?;
    let rec_size = vdata.bytes_per_file_record_segment as usize;
    let db_path = cache_path_for(&ctx.cache_dir, vol_id);

    if db_path.exists()
        && let Ok((mut loaded, stats)) = load_snapshot(&db_path)
        && loaded.identity().volume_guid == vol_id.volume_guid
        && let Ok(replayed) = replay_usn_catchup(&vol, &mut loaded, rec_size)
    {
        loaded.set_volume_id(volume_idx);
        tracing::info!(
            volume = %vol_id.mount_point,
            entries = stats.entries,
            load_ms = stats.elapsed_ms,
            usn_replayed = replayed,
            "warm-loaded volume from .db cache"
        );
        return Ok((loaded, rec_size));
    }

    let scan = vol
        .scan_mft_raw(MftAssembleOptions::default())
        .map_err(|e| e.to_string())?;
    let mut index =
        VolumeIndex::from_mft_entries(scan.identity, scan.usn_anchor, scan.entries, volume_idx)
            .map_err(|e| e.to_string())?;

    // Replay scan-window USN changes INCLUDING hardlink resyncs!
    let _ = replay_usn_catchup(&vol, &mut index, rec_size);

    let _ = ctx.save_snapshot_serialized(&mut index, &db_path);
    Ok((index, rec_size))
}

fn watch_ntfs_loop(
    volume_guid: String,
    drive: String,
    volume_idx: u8,
    mut journal_id: u64,
    mut start_usn: i64,
    record_size: usize,
    ctx: Arc<RuntimeContext>,
) {
    // Ensure watcher registry entry is cleaned up on ANY exit path so `RescanAll` can respawn it.
    let _reg_guard = WatcherRegistryGuard {
        ctx: Arc::clone(&ctx),
        key: volume_guid.clone(),
        is_ntfs: true,
    };
    let mut backoff_secs = 2u64;

    while !ctx.cancel.is_cancelled() {
        // Synchronize cursor from the live engine in case `RescanAll` updated this volume.
        if let Some((Some(j), Some(u))) = ctx.engine.volume_usn_cursor(&drive)
            && (j != journal_id || u > start_usn)
        {
            journal_id = j;
            start_usn = u;
        }

        let Ok(vol) = NtfsVolume::open(&drive) else {
            if cancel_aware_sleep(&ctx.cancel, Duration::from_secs(backoff_secs)) {
                break;
            }
            backoff_secs = (backoff_secs * 2).min(30);
            continue;
        };

        let latest_usn = AtomicI64::new(start_usn);
        let guid_ref = volume_guid.as_str();
        let res = vol.watch_usn_journal(
            journal_id,
            start_usn,
            ctx.cancel.clone(),
            |next_usn, recs| {
                latest_usn.store(next_usn, Ordering::Relaxed);
                let changes = normalize_usn_records(&recs);
                if changes.is_empty() {
                    ctx.engine.with_volume_by_guid_mut_no_bump(guid_ref, |v| {
                        if v.usn_journal_id() == Some(journal_id)
                            && next_usn > v.last_usn().unwrap_or(i64::MIN)
                        {
                            v.set_usn_cursor(Some(journal_id), Some(next_usn));
                        }
                    });
                    return;
                }
                let hardlinks = ctx
                    .engine
                    .with_volume_by_guid_mut(guid_ref, |v| {
                        // Guard against stale events racing with `RescanAll`.
                        if v.usn_journal_id() != Some(journal_id)
                            || next_usn <= v.last_usn().unwrap_or(i64::MIN)
                        {
                            return Vec::new();
                        }
                        match v.apply_usn_changes(&changes, Some(next_usn)) {
                            Ok((_, h)) => {
                                // Mark dirty under the volume lock so Phase 1 snapshots cannot share a generation.
                                ctx.mark_volume_dirty(guid_ref);
                                h
                            }
                            Err(_) => Vec::new(),
                        }
                    })
                    .unwrap_or_default();

                if !hardlinks.is_empty() {
                    // Fetch fresh MFT entries outside the volume lock to minimize writer hold time.
                    let fetched: Vec<(FileRef, Vec<MftEntry>)> = hardlinks
                        .into_iter()
                        .filter_map(|frn| {
                            vol.sync_single_file_entries(
                                frn.record_index(),
                                record_size,
                                MftAssembleOptions::default(),
                            )
                            .ok()
                            .map(|fresh| (frn, fresh))
                        })
                        .collect();
                    if !fetched.is_empty() {
                        ctx.engine.with_volume_by_guid_mut(guid_ref, |v| {
                            for (frn, fresh) in &fetched {
                                let _ = v.sync_frn_entries(*frn, fresh);
                            }
                            ctx.mark_volume_dirty(guid_ref);
                        });
                    }
                }
            },
        );

        // Always advance `start_usn` to the last processed USN so transient errors never replay from startup.
        start_usn = latest_usn.load(Ordering::Relaxed);

        match res {
            Ok(_) => break,
            Err(NtfsError::JournalNotActive { .. }) => {
                tracing::warn!(volume = %drive, "USN journal is not active; stopping watcher");
                break;
            }
            Err(NtfsError::JournalReset { .. }) => {
                tracing::warn!(volume = %drive, "USN journal reset detected; rescanning $MFT");
                let rescan_res = vol
                    .scan_mft_raw(MftAssembleOptions::default())
                    .and_then(|scan| {
                        let mut fresh = VolumeIndex::from_mft_entries(
                            scan.identity,
                            scan.usn_anchor,
                            scan.entries,
                            volume_idx,
                        )
                        .map_err(|e| NtfsError::Io(std::io::Error::other(e.to_string())))?;
                        let _ = replay_usn_catchup(&vol, &mut fresh, record_size);
                        Ok(fresh)
                    });

                match rescan_res {
                    Ok(fresh) => {
                        let next_cur = (fresh.usn_journal_id(), fresh.last_usn());
                        ctx.engine.upsert_volume(fresh);
                        match next_cur {
                            (Some(j), Some(u)) => {
                                journal_id = j;
                                start_usn = u;
                                backoff_secs = 2;
                            }
                            _ => {
                                tracing::warn!(
                                    volume = %drive,
                                    "USN journal unavailable after rescan; stopping watcher"
                                );
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            volume = %drive,
                            error = %e,
                            retry_secs = backoff_secs,
                            "rescan after JournalReset failed; backing off"
                        );
                        if cancel_aware_sleep(&ctx.cancel, Duration::from_secs(backoff_secs)) {
                            break;
                        }
                        backoff_secs = (backoff_secs * 2).min(30);
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    volume = %drive,
                    error = %err,
                    retry_secs = backoff_secs,
                    "USN watch error; backing off"
                );
                if cancel_aware_sleep(&ctx.cancel, Duration::from_secs(backoff_secs)) {
                    break;
                }
                backoff_secs = (backoff_secs * 2).min(30);
            }
        }
    }
}

#[cfg(windows)]
#[derive(Default)]
struct FolderDirtyState {
    dirty: bool,
    first_dirty: Option<Instant>,
    last_event: Option<Instant>,
    stop: bool,
}

#[cfg(windows)]
fn watch_folder_loop(
    root: PathBuf,
    registry_key: String,
    volume_idx: u8,
    ctx: Arc<RuntimeContext>,
) {
    // Clean up registry key on exit so subsequent `AddFolder` calls can respawn a watcher.
    let _reg_guard = WatcherRegistryGuard {
        ctx: Arc::clone(&ctx),
        key: registry_key,
        is_ntfs: false,
    };
    const QUIET_WINDOW: Duration = Duration::from_millis(300);
    const MAX_DELAY: Duration = Duration::from_millis(1500);

    let debounce = Arc::new((Mutex::new(FolderDirtyState::default()), Condvar::new()));
    let deb_worker = Arc::clone(&debounce);
    let root_worker = root.clone();
    let ctx_worker = Arc::clone(&ctx);
    let worker_handle = std::thread::Builder::new()
        .name("folder-debounce".into())
        .spawn(move || {
            let (lock, cv) = &*deb_worker;
            loop {
                let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !st.dirty && !st.stop {
                    st = cv.wait(st).unwrap_or_else(|e| e.into_inner());
                }
                if st.stop {
                    break;
                }
                loop {
                    if st.stop || ctx_worker.cancel.is_cancelled() {
                        return;
                    }
                    let now = Instant::now();
                    let quiet_due = st.last_event.map(|t| t + QUIET_WINDOW).unwrap_or(now);
                    let max_due = st.first_dirty.map(|t| t + MAX_DELAY).unwrap_or(now);
                    let wake_at = quiet_due.min(max_due);
                    if now >= wake_at {
                        st.dirty = false;
                        st.first_dirty = None;
                        st.last_event = None;
                        break;
                    }
                    let (next_st, _) = cv
                        .wait_timeout(st, wake_at.saturating_duration_since(now))
                        .unwrap_or_else(|e| e.into_inner());
                    st = next_st;
                }
                drop(st);

                if ctx_worker.cancel.is_cancelled() {
                    break;
                }
                match scan_directory_tree(&root_worker, volume_idx, None) {
                    Ok(idx) => {
                        ctx_worker.engine.upsert_volume(idx);
                    }
                    Err(e) => {
                        tracing::warn!(
                            folder = %root_worker.display(),
                            error = %e,
                            "folder incremental rescan failed"
                        );
                    }
                }
            }
        })
        .ok();

    let mut backoff_secs = 2u64;
    while !ctx.cancel.is_cancelled() {
        let deb_cb = Arc::clone(&debounce);
        let res = watch_directory_changes(&root, ctx.cancel.clone(), move |_batch| {
            let now = Instant::now();
            let (lock, cv) = &*deb_cb;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.dirty = true;
            st.first_dirty.get_or_insert(now);
            st.last_event = Some(now);
            cv.notify_one();
        });

        match res {
            Ok(()) => break,
            Err(e) => {
                if ctx.cancel.is_cancelled() || !root.exists() {
                    tracing::warn!(folder = %root.display(), error = %e, "folder watcher exiting");
                    break;
                }
                tracing::warn!(
                    folder = %root.display(),
                    error = %e,
                    retry_secs = backoff_secs,
                    "folder watcher error; backing off"
                );
                if cancel_aware_sleep(&ctx.cancel, Duration::from_secs(backoff_secs)) {
                    break;
                }
                backoff_secs = (backoff_secs * 2).min(30);
            }
        }
    }

    {
        let (lock, cv) = &*debounce;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.stop = true;
        cv.notify_all();
    }
    if let Some(h) = worker_handle {
        let _ = h.join();
    }
}

#[cfg(test)]
pub(crate) fn handle_ipc_request(
    req: IpcRequest,
    client_ctx: &PipeClientContext,
    ctx: &Arc<RuntimeContext>,
) -> IpcResponse {
    let mut session = IpcSessionState::default();
    handle_ipc_request_with_session(req, client_ctx, ctx, &mut session)
}

pub(crate) fn handle_ipc_request_with_session(
    req: IpcRequest,
    client_ctx: &PipeClientContext,
    ctx: &Arc<RuntimeContext>,
    session: &mut IpcSessionState,
) -> IpcResponse {
    let engine = &ctx.engine;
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
            let clamped_limit = (limit as usize).min(50_000);
            let off = offset as usize;
            let cur_ver = engine.index_version();
            let cur_epochs = engine.volume_epochs();

            if let Some(ref cached) = session.cached_search
                && cached.query == query
                && cached.sort_col == sort_col
                && cached.sort_desc == sort_desc
                && cached.pinyin_enabled == pinyin_enabled
                && cached.index_version == cur_ver
                && cached.volume_epochs.as_ref() == cur_epochs.as_ref()
            {
                let start = off.min(cached.total_matches);
                let end = start.saturating_add(clamped_limit).min(cached.hits.len());
                let mut rows = Vec::with_capacity(end.saturating_sub(start));
                let mut ok = true;
                for &gid in &cached.hits[start..end] {
                    if let Some(r) = engine.materialize_row_checked(gid, &cached.volume_epochs) {
                        rows.push(search_row_to_ipc(r));
                    } else {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    return IpcResponse::SearchResult {
                        total_matches: cached.total_matches as u64,
                        elapsed_us: 0,
                        index_version: cached.index_version,
                        rows,
                    };
                }
            }

            let sort_order = if sort_desc {
                SortOrder::Desc
            } else {
                SortOrder::Asc
            };
            let sort = SortColumn::from_u8(sort_col);

            if off > 0 || clamped_limit > 1024 {
                let tok = session.coordinator.next_token();
                let ids = engine.search_ids(
                    &query,
                    SearchOptions {
                        offset: 0,
                        limit: None,
                        sort_col: sort,
                        sort_order,
                        pinyin_enabled,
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
                            rows.push(search_row_to_ipc(r));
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
                                index_version: ids.index_version,
                                volume_epochs: ids.volume_epochs,
                                total_matches: ids.total_matches,
                                hits: ids.hits,
                            });
                        } else {
                            session.cached_search = None;
                        }
                        return IpcResponse::SearchResult {
                            total_matches: resp_total,
                            elapsed_us: resp_elapsed,
                            index_version: resp_ver,
                            rows,
                        };
                    }
                }
            }

            session.cached_search = None;
            let res = engine.search_rows(
                &query,
                SearchOptions {
                    offset: off,
                    limit: Some(clamped_limit),
                    sort_col: sort,
                    sort_order,
                    pinyin_enabled,
                },
            );
            let rows = res.rows.into_iter().map(search_row_to_ipc).collect();
            IpcResponse::SearchResult {
                total_matches: res.total_matches as u64,
                elapsed_us: res.elapsed_us,
                index_version: res.index_version,
                rows,
            }
        }
        IpcRequest::RescanAll => {
            session.cached_search = None;
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for RescanAll".into(),
                };
            }
            let _guard = ctx.rescan_lock.lock().unwrap_or_else(|e| e.into_inner());
            // Rate-limit non-elevated rescan requests to prevent repeated full-disk scan DoS.
            if !client_ctx.is_elevated
                && !(client_ctx.is_same_user && !client_ctx.server_is_elevated)
            {
                let last = ctx.last_rescan.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(ts) = *last
                    && ts.elapsed() < NON_ELEVATED_RESCAN_COOLDOWN
                {
                    return IpcResponse::Ack {
                        message: "rescan recently completed; throttled".into(),
                    };
                }
            }
            let mut count = 0usize;
            if let Ok(vols) = enumerate_ntfs_volumes() {
                for v in vols {
                    if ctx.cancel.is_cancelled() {
                        break;
                    }
                    let v_id = engine.allocate_volume_id_for_guid(&v.volume_guid);
                    if let Ok(ntfs) = NtfsVolume::open(&v.mount_point)
                        && let Ok(vdata) = ntfs.volume_data()
                        && let Ok(scan) = ntfs.scan_mft_raw(MftAssembleOptions::default())
                        && let Ok(mut idx) = VolumeIndex::from_mft_entries(
                            scan.identity,
                            scan.usn_anchor,
                            scan.entries,
                            v_id,
                        )
                    {
                        let rec_size = vdata.bytes_per_file_record_segment as usize;
                        // Replay scan-window USN events + hardlinks before swapping index!
                        let _ = replay_usn_catchup(&ntfs, &mut idx, rec_size);
                        let _ = ctx.save_snapshot_serialized(
                            &mut idx,
                            &cache_path_for(&ctx.cache_dir, &v),
                        );

                        let jid = idx.usn_journal_id();
                        let usn = idx.last_usn();
                        let guid = idx.identity().volume_guid.clone();
                        let mount = idx.identity().mount_point.clone();
                        engine.upsert_volume(idx);
                        ctx.clear_volume_dirty(&guid);

                        // Spawn watcher for newly attached NTFS volumes discovered during RescanAll.
                        if let (Some(j), Some(u)) = (jid, usn) {
                            ctx.spawn_ntfs_watcher_if_needed(guid, mount, v_id, j, u, rec_size);
                        }
                        count += 1;
                    }
                }
            }
            *ctx.last_rescan.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            IpcResponse::Ack {
                message: format!("rescanned {count} NTFS volumes"),
            }
        }
        IpcRequest::AddFolder { path } => {
            session.cached_search = None;
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for AddFolder".into(),
                };
            }
            let pre_norm = match validate_raw_local_path(&path) {
                Ok(p) => p,
                Err(msg) => {
                    return IpcResponse::Error {
                        message: format!("rejected folder path: {msg}"),
                    };
                }
            };
            // Enforce the client's own NTFS read permissions (impersonating non-elevated interactive
            // clients when running as LocalSystem) so zero-UAC GUI/CLI works without privilege escalation!
            let scan_outcome = client_ctx.run_as_client(
                || -> Result<(PathBuf, String, u8, VolumeIndex), String> {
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
                    // Explicitly verify the client token has directory enumeration permission.
                    std::fs::read_dir(&clean_path)
                        .map_err(|e| format!("access denied reading folder '{clean_str}': {e}"))?;
                    let guid = folder_volume_guid(&clean_path);
                    let vol_idx = engine.allocate_volume_id_for_guid(&guid);
                    let idx = scan_directory_tree(&clean_path, vol_idx, None)
                        .map_err(|e| e.to_string())?;
                    Ok((clean_path, clean_str, vol_idx, idx))
                },
            );

            match scan_outcome {
                Ok(Ok((clean_path, clean_str, vol_idx, idx))) => {
                    let n = idx.live_len();
                    engine.upsert_volume(idx);
                    {
                        let mut st = ctx
                            .persisted_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if !contains_path_ci(&st.extra_folders, &clean_path) {
                            st.extra_folders.push(clean_path.clone());
                            let _ = st.save(&ctx.state_path());
                        }
                    }
                    ctx.spawn_folder_watcher_if_needed(clean_path, vol_idx);
                    IpcResponse::Ack {
                        message: format!("indexed {n} entries from {clean_str}"),
                    }
                }
                Ok(Err(msg)) => IpcResponse::Error { message: msg },
                Err(e) => IpcResponse::Error {
                    message: format!("access denied verifying folder permissions: {e}"),
                },
            }
        }
        IpcRequest::SetExclusions { fragments } => {
            session.cached_search = None;
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for SetExclusions".into(),
                };
            }
            if fragments.len() > MAX_EXCLUSION_RULES {
                return IpcResponse::Error {
                    message: format!("too many exclusion rules (max {MAX_EXCLUSION_RULES})"),
                };
            }
            let n = fragments.len();
            engine.set_exclusions(ExclusionRules {
                excluded_path_fragments: fragments.clone(),
            });
            {
                let mut st = ctx
                    .persisted_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                st.excluded_fragments = fragments;
                let _ = st.save(&ctx.state_path());
            }
            IpcResponse::Ack {
                message: format!("applied {n} exclusion rules"),
            }
        }
        IpcRequest::LoadEfu { path } => {
            session.cached_search = None;
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for LoadEfu".into(),
                };
            }
            let pre_norm = match validate_raw_local_path(&path) {
                Ok(p) => p,
                Err(msg) => {
                    return IpcResponse::Error {
                        message: format!("rejected EFU path: {msg}"),
                    };
                }
            };
            // Enforce the client's own NTFS read permissions when opening and importing the `.efu` file.
            let load_outcome =
                client_ctx.run_as_client(|| -> Result<(PathBuf, String, VolumeIndex), String> {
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
                    let guid = format!("efu:{}", clean_path.display());
                    let vol_idx = engine.allocate_volume_id_for_guid(&guid);
                    let idx = import_efu(&clean_path, vol_idx).map_err(|e| e.to_string())?;
                    Ok((clean_path, clean_str, idx))
                });

            match load_outcome {
                Ok(Ok((clean_path, clean_str, idx))) => {
                    let n = idx.live_len();
                    engine.upsert_volume(idx);
                    {
                        let mut st = ctx
                            .persisted_state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if !contains_path_ci(&st.efu_files, &clean_path) {
                            st.efu_files.push(clean_path);
                            let _ = st.save(&ctx.state_path());
                        }
                    }
                    IpcResponse::Ack {
                        message: format!("loaded {n} EFU entries from {clean_str}"),
                    }
                }
                Ok(Err(msg)) => IpcResponse::Error { message: msg },
                Err(e) => IpcResponse::Error {
                    message: format!("access denied verifying EFU permissions: {e}"),
                },
            }
        }
    }
}

#[inline]
fn search_row_to_ipc(r: index_engine::SearchRow) -> IpcRow {
    IpcRow {
        name: r.name,
        parent_path: r.parent_path,
        full_path: r.full_path,
        extension: r.extension,
        size: r.size,
        mtime: r.mtime,
        ctime: r.ctime,
        is_dir: r.is_dir,
        file_attributes: r.file_attributes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use index_engine::{ExportRow, export_efu};
    use ntfs_core::{FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MftEntry};

    fn make_test_ctx(cache_dir: PathBuf) -> Arc<RuntimeContext> {
        Arc::new(RuntimeContext {
            engine: MultiVolumeEngine::new(),
            cache_dir,
            cancel: UsnCancelHandle::new().unwrap(),
            rescan_lock: Mutex::new(()),
            last_rescan: Mutex::new(None),
            snapshot_lock: Mutex::new(()),
            dirty_seq: AtomicU64::new(0),
            dirty_volumes: Mutex::new(HashMap::new()),
            persisted_state: Mutex::new(PersistedServiceState::default()),
            watched_ntfs_guids: Mutex::new(HashSet::new()),
            watched_folders: Mutex::new(HashSet::new()),
            watcher_handles: Mutex::new(Vec::new()),
        })
    }

    #[test]
    fn test_ipc_authorization_policy_same_user_interactive_and_unc_rejection() {
        let dir = std::env::temp_dir().join(format!("re-rt-ipc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = make_test_ctx(dir.clone());

        let unauth_ctx = PipeClientContext::synthetic(false, false, false);
        let same_user_ctx = PipeClientContext::synthetic(false, true, true);
        let interactive_only_ctx = PipeClientContext::synthetic(false, false, true);
        let elevated_ctx = PipeClientContext::synthetic(true, false, true);

        // Unauthorized (non-interactive, non-same-user, non-elevated) can Ping but is denied mutations.
        assert!(matches!(
            handle_ipc_request(IpcRequest::Ping, &unauth_ctx, &ctx),
            IpcResponse::Pong { .. }
        ));
        for req in [
            IpcRequest::RescanAll,
            IpcRequest::AddFolder {
                path: dir.to_string_lossy().into_owned(),
            },
            IpcRequest::SetExclusions {
                fragments: vec![r"\secret\".into()],
            },
            IpcRequest::LoadEfu {
                path: dir.join("a.efu").to_string_lossy().into_owned(),
            },
        ] {
            let resp = handle_ipc_request(req, &unauth_ctx, &ctx);
            assert!(
                matches!(resp, IpcResponse::Error { ref message } if message.contains("access denied")),
                "expected access denied for unauthorized client, got {resp:?}"
            );
        }

        // Same-user client (e.g. non-elevated `console` mode) succeeds on SetExclusions and AddFolder!
        let resp = handle_ipc_request(
            IpcRequest::SetExclusions {
                fragments: vec![r"\node_modules\".into(), r"C:\Private".into()],
            },
            &same_user_ctx,
            &ctx,
        );
        assert!(
            matches!(resp, IpcResponse::Ack { .. }),
            "same_user SetExclusions failed: {resp:?}"
        );
        let reloaded = PersistedServiceState::load(&dir.join(STATE_FILE_NAME));
        assert_eq!(
            reloaded.excluded_fragments,
            vec![r"\node_modules\".to_string(), r"C:\Private".to_string()]
        );

        // Interactive non-elevated client WITHOUT live pipe handle fails closed on AddFolder (impersonation enforced).
        let resp = handle_ipc_request(
            IpcRequest::AddFolder {
                path: dir.to_string_lossy().into_owned(),
            },
            &interactive_only_ctx,
            &ctx,
        );
        assert!(
            matches!(resp, IpcResponse::Error { ref message } if message.contains("access denied")),
            "interactive client without impersonable pipe must fail closed: {resp:?}"
        );

        // Even elevated clients are blocked from passing UNC, device, relative, or `..` paths.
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
            assert!(
                matches!(resp, IpcResponse::Error { .. }),
                "bad={bad} -> {resp:?}"
            );
        }

        // Verify WatcherRegistryGuard cleans up watcher set on exit so respawn is possible.
        {
            ctx.watched_ntfs_guids
                .lock()
                .unwrap()
                .insert("test-guid".into());
            let _g = WatcherRegistryGuard {
                ctx: Arc::clone(&ctx),
                key: "test-guid".into(),
                is_ntfs: true,
            };
            assert!(ctx.watched_ntfs_guids.lock().unwrap().contains("test-guid"));
        }
        assert!(!ctx.watched_ntfs_guids.lock().unwrap().contains("test-guid"));

        ctx.cancel.cancel();
        join_all_watchers(&ctx);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_efu_load_does_not_overwrite_live_ntfs_volume() {
        let dir = std::env::temp_dir().join(format!("re-rt-efu-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = make_test_ctx(dir.clone());
        let same_user_ctx = PipeClientContext::synthetic(false, true, true);

        // Insert a live NTFS C: volume.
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
        ctx.engine.upsert_volume(ntfs_c);

        // Load an EFU whose entries also start with "C:\...".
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

        let resp = handle_ipc_request(
            IpcRequest::LoadEfu {
                path: efu_path.to_string_lossy().into_owned(),
            },
            &same_user_ctx,
            &ctx,
        );
        assert!(matches!(resp, IpcResponse::Ack { .. }), "resp={resp:?}");
        // Both live NTFS C: AND offline EFU must coexist!
        assert_eq!(ctx.engine.volume_count(), 2);
        let live_res = ctx
            .engine
            .search_rows("live_system_file.bin", SearchOptions::default());
        assert_eq!(live_res.total_matches, 1);
        let efu_res = ctx.engine.search_rows("old.txt", SearchOptions::default());
        assert_eq!(efu_res.total_matches, 1);

        ctx.cancel.cancel();
        join_all_watchers(&ctx);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_ipc_session_cache_hit_and_invalidation() {
        let dir = std::env::temp_dir().join(format!("re-rt-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = make_test_ctx(dir.clone());
        let same_user = PipeClientContext::synthetic(false, true, true);

        let mut entries = vec![MftEntry {
            file_ref: FileRef::new(5, 5),
            parent_ref: FileRef::new(5, 5),
            name: ".".into(),
            is_dir: true,
            file_attributes: FILE_ATTR_DIRECTORY,
            size: 0,
            mtime: 100,
            ctime: 100,
        }];
        for i in 0..10u64 {
            entries.push(MftEntry {
                file_ref: FileRef::new(20 + i, 1),
                parent_ref: FileRef::new(5, 5),
                name: format!("item_{i:02}.txt"),
                is_dir: false,
                file_attributes: FILE_ATTR_ARCHIVE,
                size: 100 + i,
                mtime: 100,
                ctime: 100,
            });
        }
        let vol = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "C:".into(),
                device_path: "C:".into(),
                volume_guid: "cache-test-guid".into(),
                label: "OS".into(),
                serial_number: 1,
            },
            None,
            entries,
            0,
        )
        .unwrap();
        ctx.engine.upsert_volume(vol);

        let mut session = IpcSessionState::default();
        // First paged query (offset > 0) populates session cache.
        let r1 = handle_ipc_request_with_session(
            IpcRequest::Search {
                query: "ext:txt".into(),
                sort_col: 0,
                sort_desc: false,
                offset: 2,
                limit: 3,
                pinyin_enabled: true,
            },
            &same_user,
            &ctx,
            &mut session,
        );
        assert!(session.cached_search.is_some());
        match r1 {
            IpcResponse::SearchResult {
                total_matches,
                rows,
                ..
            } => {
                assert_eq!(total_matches, 10);
                assert_eq!(rows.len(), 3);
                assert_eq!(rows[0].name, "item_02.txt");
            }
            other => panic!("unexpected {other:?}"),
        }

        // Second page hits cache (`elapsed_us == 0`).
        let r2 = handle_ipc_request_with_session(
            IpcRequest::Search {
                query: "ext:txt".into(),
                sort_col: 0,
                sort_desc: false,
                offset: 5,
                limit: 3,
                pinyin_enabled: true,
            },
            &same_user,
            &ctx,
            &mut session,
        );
        match r2 {
            IpcResponse::SearchResult {
                elapsed_us, rows, ..
            } => {
                assert_eq!(elapsed_us, 0);
                assert_eq!(rows.len(), 3);
                assert_eq!(rows[0].name, "item_05.txt");
            }
            other => panic!("unexpected {other:?}"),
        }

        // `bump_version` invalidates the cache on next request; `SetExclusions` clears it immediately.
        ctx.engine.bump_version();
        let r3 = handle_ipc_request_with_session(
            IpcRequest::Search {
                query: "ext:txt".into(),
                sort_col: 0,
                sort_desc: false,
                offset: 1,
                limit: 2,
                pinyin_enabled: true,
            },
            &same_user,
            &ctx,
            &mut session,
        );
        assert!(matches!(
            r3,
            IpcResponse::SearchResult {
                total_matches: 10,
                ..
            }
        ));

        let _ = handle_ipc_request_with_session(
            IpcRequest::SetExclusions {
                fragments: vec!["item_00.txt".into()],
            },
            &same_user,
            &ctx,
            &mut session,
        );
        assert!(session.cached_search.is_none());
        let r4 = handle_ipc_request_with_session(
            IpcRequest::Search {
                query: "ext:txt".into(),
                sort_col: 0,
                sort_desc: false,
                offset: 1,
                limit: 2,
                pinyin_enabled: true,
            },
            &same_user,
            &ctx,
            &mut session,
        );
        assert!(matches!(
            r4,
            IpcResponse::SearchResult {
                total_matches: 9,
                ..
            }
        ));

        ctx.cancel.cancel();
        join_all_watchers(&ctx);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_auth_file_roundtrip_and_creation_time_dacl() {
        let dir = std::env::temp_dir().join(format!("re-rt-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let auth_path = dir.join(AUTH_FILE_NAME);

        // Verify serialization roundtrip with special characters (colons, spaces, percent signs).
        let raw_content = format_auth_file_contents(
            Some(&("admin".into(), "p@ss:with spaces%20".into())),
            Some(&("etpuser".into(), "  spaced  ".into())),
        );
        atomic_write_file(&auth_path, raw_content.as_bytes()).unwrap();
        let (h, e) = load_auth_file(&auth_path).unwrap();
        assert_eq!(h, Some(("admin".into(), "p@ss:with spaces%20".into())));
        assert_eq!(e, Some(("etpuser".into(), "  spaced  ".into())));

        // Verify missing/corrupt auth file fails closed.
        assert!(load_auth_file(&dir.join("missing.conf")).is_err());
        std::fs::write(&auth_path, "http_user=only_user_no_pass\n").unwrap();
        assert!(load_auth_file(&auth_path).is_err());

        // Verify save_auth_file creates file WITH protected SY/BA-only DACL at creation time!
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows::Win32::Foundation::{HLOCAL, LocalFree};
            use windows::Win32::Security::Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
                SDDL_REVISION_1, SE_FILE_OBJECT, SetNamedSecurityInfoW,
            };
            use windows::Win32::Security::{
                DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
                UNPROTECTED_DACL_SECURITY_INFORMATION,
            };
            use windows::core::{PCWSTR, PWSTR};

            save_auth_file(&auth_path, Some(&("admin".into(), "secret".into())), None).unwrap();

            let mut wpath: Vec<u16> = auth_path.as_os_str().encode_wide().chain(Some(0)).collect();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            unsafe {
                GetNamedSecurityInfoW(
                    PCWSTR(wpath.as_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    None,
                    None,
                    &mut sd,
                )
                .ok()
                .expect("GetNamedSecurityInfoW");
            }
            let mut sddl_ptr = PWSTR::null();
            unsafe {
                ConvertSecurityDescriptorToStringSecurityDescriptorW(
                    sd,
                    SDDL_REVISION_1,
                    DACL_SECURITY_INFORMATION,
                    &mut sddl_ptr,
                    None,
                )
                .expect("SDDL");
            }
            let sddl_str = unsafe { sddl_ptr.to_string().unwrap() };
            unsafe {
                let _ = LocalFree(Some(HLOCAL(sddl_ptr.0.cast())));
                let _ = LocalFree(Some(HLOCAL(sd.0)));
                // Restore inherited DACL so non-elevated test runner can remove the temp file cleanly.
                let _ = SetNamedSecurityInfoW(
                    PWSTR(wpath.as_mut_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | UNPROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    None,
                    None,
                );
            }
            assert!(sddl_str.contains("SY)"), "expected SY ACE: {sddl_str}");
            assert!(sddl_str.contains("BA)"), "expected BA ACE: {sddl_str}");
            assert!(
                !sddl_str.contains("AU)"),
                "AU must not have access: {sddl_str}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_checkpoint_dirty_snapshots_preserves_concurrent_mutations() {
        let dir = std::env::temp_dir().join(format!("re-rt-dirty-gen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ctx = make_test_ctx(dir.clone());
        let guid = r"\\?\Volume{DIRTY-GEN-TEST}\".to_string();

        let vol = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "Z:".into(),
                device_path: r"\\.\Z:".into(),
                volume_guid: guid.clone(),
                label: "Test".into(),
                serial_number: 0x1234_5678,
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
                    name: "initial.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 10,
                    mtime: 100,
                    ctime: 100,
                },
            ],
            0,
        )
        .unwrap();
        ctx.engine.upsert_volume(vol);

        // 1. Clean checkpoint flushes and removes entry when no concurrent mutation arrives.
        let gen1 = ctx.mark_volume_dirty(&guid);
        ctx.dirty_volumes
            .lock()
            .unwrap()
            .get_mut(&guid)
            .unwrap()
            .first_dirty_at = Instant::now() - CHECKPOINT_DIRTY_AGE - Duration::from_secs(1);
        checkpoint_dirty_snapshots(&ctx);
        assert!(ctx.current_volume_dirty_gen(&guid).is_none());
        let db_path = dir.join("vol_Z_12345678.db");
        assert!(db_path.exists());

        // 2. Concurrent mutation arriving between Phase 1 prepare and Phase 2 clear must stay dirty.
        let gen2 = ctx.mark_volume_dirty(&guid);
        assert!(gen2 > gen1);
        let (snap_res, snap_gen) = ctx
            .engine
            .with_volume_by_guid_mut_no_bump(&guid, |v| {
                let g = ctx.current_volume_dirty_gen(&guid);
                (prepare_snapshot(v), g)
            })
            .unwrap();
        let snap = snap_res.unwrap();
        let snap_gen = snap_gen.unwrap();
        assert_eq!(snap_gen, gen2);

        let gen3 = ctx
            .engine
            .with_volume_by_guid_mut(&guid, |v| {
                v.apply_usn_changes(
                    &[ntfs_core::UsnChange::Create {
                        file_ref: FileRef::new(21, 1),
                        parent_ref: FileRef::new(5, 5),
                        name: "concurrent.txt".into(),
                        is_dir: false,
                        file_attributes: FILE_ATTR_ARCHIVE,
                        timestamp: 200,
                    }],
                    None,
                )
                .unwrap();
                ctx.mark_volume_dirty(&guid)
            })
            .unwrap();
        assert!(gen3 > gen2);

        write_prepared_snapshot(snap, &db_path).unwrap();
        assert!(!ctx.clear_volume_dirty_if_gen(&guid, snap_gen));
        assert_eq!(ctx.current_volume_dirty_gen(&guid), Some(gen3));

        // 3. Backdating and checkpointing again flushes `concurrent.txt` and clears dirty state.
        ctx.dirty_volumes
            .lock()
            .unwrap()
            .get_mut(&guid)
            .unwrap()
            .first_dirty_at = Instant::now() - CHECKPOINT_DIRTY_AGE - Duration::from_secs(1);
        checkpoint_dirty_snapshots(&ctx);
        assert!(ctx.current_volume_dirty_gen(&guid).is_none());
        let (reloaded, _) = load_snapshot(&db_path).unwrap();
        assert_eq!(reloaded.live_len(), 3);

        ctx.cancel.cancel();
        join_all_watchers(&ctx);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
