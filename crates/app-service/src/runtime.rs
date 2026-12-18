use crate::etp_server::{EtpServerConfig, spawn_etp_server};
use crate::http_server::{HttpServerConfig, spawn_http_server};
use crate::security::{
    ConnectionLimiter, atomic_write_file, atomic_write_protected_file,
    strip_verbatim_local_prefix, validate_raw_local_path,
};
use index_engine::{
    ExclusionRules, MultiVolumeEngine, SearchOptions, SortColumn, SortOrder, VolumeIndex,
    import_efu, load_snapshot, save_snapshot, scan_directory_tree,
};
#[cfg(windows)]
use index_engine::watch_directory_changes;
use ipc_protocol::{
    DEFAULT_PIPE_NAME, IpcRequest, IpcResponse, IpcRow, IpcVolumeStat, MAX_EXCLUSION_RULES,
    PipeCancelToken, PipeClientContext, PipeServerInstance,
};
use ntfs_core::{
    MftAssembleOptions, NtfsError, NtfsVolume, UsnCancelHandle, VolumeIdentity,
    enumerate_ntfs_volumes, normalize_usn_records,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const MAX_IPC_CONNECTIONS: usize = 64;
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
    atomic_write_protected_file(path, out.as_bytes())
        .map_err(|e| format!("failed to write protected auth file {}: {e}", path.display()))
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

pub(crate) struct RuntimeContext {
    pub engine: MultiVolumeEngine,
    pub cache_dir: PathBuf,
    pub cancel: UsnCancelHandle,
    pub rescan_lock: Mutex<()>,
    pub last_rescan: Mutex<Option<Instant>>,
    pub snapshot_lock: Mutex<()>,
    pub persisted_state: Mutex<PersistedServiceState>,
    pub watched_ntfs_guids: Mutex<HashSet<String>>,
    pub watched_folders: Mutex<HashSet<String>>,
    pub watcher_handles: Mutex<Vec<JoinHandle<()>>>,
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
    fn state_path(&self) -> PathBuf {
        self.cache_dir.join(STATE_FILE_NAME)
    }

    fn save_snapshot_serialized(&self, vol: &mut VolumeIndex, db_path: &Path) -> index_engine::Result<index_engine::SnapshotIoStats> {
        let _guard = self
            .snapshot_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
        match std::thread::Builder::new().name(thread_name).spawn(move || {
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
    let pipe_cancel = PipeCancelToken::new().map_err(|e| format!("create pipe cancel token: {e}"))?;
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
        persisted_state: Mutex::new(persisted),
        watched_ntfs_guids: Mutex::new(HashSet::new()),
        watched_folders: Mutex::new(HashSet::new()),
        watcher_handles: Mutex::new(Vec::new()),
    });

    // 1. Index all local NTFS volumes (cold-load `.db` + USN catchup, else raw `$MFT` scan).
    if !cancel.is_cancelled() {
        match enumerate_ntfs_volumes() {
            Ok(vols) => {
                for (v_idx, vol_id) in vols.into_iter().enumerate() {
                    if cancel.is_cancelled() {
                        tracing::info!("shutdown requested during initial NTFS scan");
                        break;
                    }
                    match load_or_scan_ntfs(&vol_id, v_idx as u8, &ctx) {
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
                                    v_idx as u8,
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
        let vol_idx = engine.volume_count() as u8;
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

    // 5. Run cancellable overlapped Named Pipe accept loop with bounded worker concurrency.
    let pipe_name = config.pipe_name.clone();
    let pipe_ctx = Arc::clone(&ctx);
    let pipe_cancel_loop = pipe_cancel.clone();
    let pipe_limiter = ConnectionLimiter::new(MAX_IPC_CONNECTIONS);
    let pipe_thread = match std::thread::Builder::new()
        .name("ipc-pipe-accept".into())
        .spawn(move || {
            let mut next_server: Option<PipeServerInstance> = Some(initial_pipe);
            while !pipe_cancel_loop.is_cancelled() {
                let server = match next_server.take() {
                    Some(s) => s,
                    None => match PipeServerInstance::create(&pipe_name) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::error!(error = %e, "failed to create Named Pipe instance");
                            if cancel_aware_sleep(&pipe_ctx.cancel, Duration::from_millis(250)) {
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

                // Pre-create the replacement pipe instance BEFORE handing off `server`,
                // ensuring instance count never drops to zero (blocks mid-run pipe squatting).
                if let Ok(replacement) = PipeServerInstance::create(&pipe_name) {
                    next_server = Some(replacement);
                }

                let Some(permit) = pipe_limiter.try_acquire() else {
                    tracing::warn!("IPC connection limit ({MAX_IPC_CONNECTIONS}) reached; dropping client");
                    drop(server);
                    continue;
                };

                let worker_ctx = Arc::clone(&pipe_ctx);
                let worker_cancel = pipe_cancel_loop.clone();
                if std::thread::Builder::new()
                    .name("ipc-pipe-worker".into())
                    .spawn(move || {
                        let _permit = permit;
                        server.serve_loop_with_client_ctx(Some(&worker_cancel), |req, client_ctx| {
                            handle_ipc_request(req, client_ctx, &worker_ctx)
                        });
                    })
                    .is_err()
                {
                    tracing::warn!("failed to spawn IPC worker thread");
                }
            }
        }) {
        Ok(h) => h,
        Err(e) => {
            // Cancel and join all already-started servers/watchers before propagating error.
            stop_flag.store(true, Ordering::SeqCst);
            cancel.cancel();
            pipe_cancel.cancel();
            if let Some(h) = http_handle {
                let _ = h.join();
            }
            if let Some(h) = etp_handle {
                let _ = h.join();
            }
            join_all_watchers(&ctx);
            return Err(e.to_string());
        }
    };

    // Signal SCM that initialization is complete and the service is ready.
    if let Some(cb) = on_ready {
        cb();
    }

    // 6. Block until `cancel` is triggered (SCM STOP or Ctrl+C).
    while !cancel.is_cancelled() {
        std::thread::sleep(Duration::from_millis(50));
    }

    tracing::info!("shutting down service runtime...");
    stop_flag.store(true, Ordering::SeqCst);
    pipe_cancel.cancel();

    let _ = pipe_thread.join();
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

/// Sleeps up to `duration`, waking within 100 ms if `cancel` is triggered. Returns `true` if cancelled.
fn cancel_aware_sleep(cancel: &UsnCancelHandle, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if cancel.is_cancelled() {
            return true;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(rem.min(Duration::from_millis(100)));
    }
    cancel.is_cancelled()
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
        if let Some(status) = ctx
            .engine
            .statuses()
            .into_iter()
            .find(|s| s.volume_guid == volume_guid)
            && let (Some(j), Some(u)) = (status.usn_journal_id, status.last_usn)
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
                    ctx.engine.with_volume_by_guid_mut(guid_ref, |v| {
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
                        v.apply_usn_changes(&changes, Some(next_usn))
                            .map(|(_, h)| h)
                            .unwrap_or_default()
                    })
                    .unwrap_or_default();

                for frn in hardlinks {
                    if let Ok(fresh) = vol.sync_single_file_entries(
                        frn.record_index(),
                        record_size,
                        MftAssembleOptions::default(),
                    ) {
                        ctx.engine.with_volume_by_guid_mut(guid_ref, |v| {
                            let _ = v.sync_frn_entries(frn, &fresh);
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
                let rescan_res = vol.scan_mft_raw(MftAssembleOptions::default()).and_then(|scan| {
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
fn watch_folder_loop(root: PathBuf, registry_key: String, volume_idx: u8, ctx: Arc<RuntimeContext>) {
    // Clean up registry key on exit so subsequent `AddFolder` calls can respawn a watcher.
    let _reg_guard = WatcherRegistryGuard {
        ctx: Arc::clone(&ctx),
        key: registry_key,
        is_ntfs: false,
    };
    let mut backoff_secs = 2u64;
    // Use `Option<Instant>` (never `Instant::now() - Duration`) so boot-time QPC < 10s never panics!
    let mut last_rescan: Option<Instant> = None;

    while !ctx.cancel.is_cancelled() {
        let res = watch_directory_changes(&root, ctx.cancel.clone(), |_batch| {
            if ctx.cancel.is_cancelled() {
                return;
            }
            // Debounce rapid bursts to avoid thrashing disk on bulk writes.
            if last_rescan.is_some_and(|t| t.elapsed() < Duration::from_millis(300))
                && cancel_aware_sleep(&ctx.cancel, Duration::from_millis(300))
            {
                return;
            }
            match scan_directory_tree(&root, volume_idx, None) {
                Ok(idx) => {
                    ctx.engine.upsert_volume(idx);
                    last_rescan = Some(Instant::now());
                }
                Err(e) => {
                    tracing::warn!(folder = %root.display(), error = %e, "folder incremental rescan failed");
                }
            }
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
}

pub(crate) fn handle_ipc_request(
    req: IpcRequest,
    client_ctx: &PipeClientContext,
    ctx: &Arc<RuntimeContext>,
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
            if !client_ctx.is_authorized_local_user() {
                return IpcResponse::Error {
                    message: "access denied: local interactive or administrator client required for RescanAll".into(),
                };
            }
            let _guard = ctx.rescan_lock.lock().unwrap_or_else(|e| e.into_inner());
            // Rate-limit non-elevated rescan requests to prevent repeated full-disk scan DoS.
            if !client_ctx.is_elevated && !(client_ctx.is_same_user && !client_ctx.server_is_elevated)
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
                for (i, v) in vols.into_iter().enumerate() {
                    if ctx.cancel.is_cancelled() {
                        break;
                    }
                    if let Ok(ntfs) = NtfsVolume::open(&v.mount_point)
                        && let Ok(vdata) = ntfs.volume_data()
                        && let Ok(scan) = ntfs.scan_mft_raw(MftAssembleOptions::default())
                        && let Ok(mut idx) = VolumeIndex::from_mft_entries(
                            scan.identity,
                            scan.usn_anchor,
                            scan.entries,
                            i as u8,
                        )
                    {
                        let rec_size = vdata.bytes_per_file_record_segment as usize;
                        // Replay scan-window USN events + hardlinks before swapping index!
                        let _ = replay_usn_catchup(&ntfs, &mut idx, rec_size);
                        let _ = ctx.save_snapshot_serialized(&mut idx, &cache_path_for(&ctx.cache_dir, &v));

                        let jid = idx.usn_journal_id();
                        let usn = idx.last_usn();
                        let guid = idx.identity().volume_guid.clone();
                        let mount = idx.identity().mount_point.clone();
                        engine.upsert_volume(idx);

                        // Spawn watcher for newly attached NTFS volumes discovered during RescanAll.
                        if let (Some(j), Some(u)) = (jid, usn) {
                            ctx.spawn_ntfs_watcher_if_needed(guid, mount, i as u8, j, u, rec_size);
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
            let vol_idx = engine.volume_count() as u8;
            // Enforce the client's own NTFS read permissions (impersonating non-elevated interactive
            // clients when running as LocalSystem) so zero-UAC GUI/CLI works without privilege escalation!
            let scan_outcome = client_ctx.run_as_client(|| -> Result<(PathBuf, String, VolumeIndex), String> {
                let canonical = std::fs::canonicalize(Path::new(&pre_norm))
                    .map_err(|e| format!("invalid folder path '{path}': {e}"))?;
                let clean_str = strip_verbatim_local_prefix(&canonical.to_string_lossy())
                    .ok_or_else(|| {
                        "rejected folder path: UNC and non-local targets are forbidden".to_string()
                    })?;
                let clean_path = PathBuf::from(&clean_str);
                if !clean_path.is_dir() {
                    return Err(format!("path is not a directory: {clean_str}"));
                }
                // Explicitly verify the client token has directory enumeration permission.
                std::fs::read_dir(&clean_path)
                    .map_err(|e| format!("access denied reading folder '{clean_str}': {e}"))?;
                let idx = scan_directory_tree(&clean_path, vol_idx, None)
                    .map_err(|e| e.to_string())?;
                Ok((clean_path, clean_str, idx))
            });

            match scan_outcome {
                Ok(Ok((clean_path, clean_str, idx))) => {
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
            let vol_idx = engine.volume_count() as u8;
            // Enforce the client's own NTFS read permissions when opening and importing the `.efu` file.
            let load_outcome = client_ctx.run_as_client(|| -> Result<(PathBuf, String, VolumeIndex), String> {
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
        assert!(matches!(resp, IpcResponse::Ack { .. }), "same_user SetExclusions failed: {resp:?}");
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
            assert!(matches!(resp, IpcResponse::Error { .. }), "bad={bad} -> {resp:?}");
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
                DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, UNPROTECTED_DACL_SECURITY_INFORMATION,
            };
            use windows::core::{PCWSTR, PWSTR};

            save_auth_file(
                &auth_path,
                Some(&("admin".into(), "secret".into())),
                None,
            )
            .unwrap();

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
            assert!(!sddl_str.contains("AU)"), "AU must not have access: {sddl_str}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
