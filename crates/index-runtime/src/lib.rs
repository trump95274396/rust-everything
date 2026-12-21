pub mod dacl;
pub mod folder_pipeline;
pub mod ntfs_pipeline;

pub use dacl::{
    RESTRICTED_ADMIN_SYSTEM_SDDL, RESTRICTED_FILE_SDDL, apply_restricted_file_dacl,
    ensure_dir_with_restricted_dacl, is_under_program_data,
};
pub use ntfs_core::UsnCancelHandle;
pub use ntfs_pipeline::{cache_path_for, flush_all_snapshots};

use index_engine::{
    ExclusionRules, MultiVolumeEngine, VolumeIndex, folder_volume_guid, import_efu,
    scan_directory_tree,
};
use ntfs_core::{VolumeIdentity, enumerate_ntfs_volumes};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Snapshot of active non-NTFS sources and exclusion rules owned by [`IndexRuntime`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourcesSnapshot {
    pub exclusions: Vec<String>,
    pub folders: Vec<String>,
    pub efu_files: Vec<String>,
}

/// Configuration for [`IndexRuntime`].
#[derive(Debug, Clone)]
pub struct RuntimeOptions {
    pub cache_dir: Option<PathBuf>,
    pub restrict_cache_dacl: bool,
    pub enable_checkpointing: bool,
    pub rescan_cooldown: Duration,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            cache_dir: None,
            restrict_cache_dacl: false,
            enable_checkpointing: false,
            rescan_cooldown: Duration::from_secs(10),
        }
    }
}

struct FolderWatchControl {
    cancel: UsnCancelHandle,
    join: Option<JoinHandle<()>>,
}

/// Unified indexing, snapshot checkpointing, live USN/folder watching, and source lifecycle runtime
/// shared by `everything-svc` (`app-service`) and standalone `app-gui`.
pub struct IndexRuntime {
    engine: MultiVolumeEngine,
    opts: RuntimeOptions,
    cancel: UsnCancelHandle,
    snapshot_lock: Arc<Mutex<()>>,
    dirty: Arc<ntfs_pipeline::DirtyTracker>,
    rescan_lock: Mutex<()>,
    last_rescan: Mutex<Option<Instant>>,
    watched_ntfs_guids: Arc<Mutex<HashSet<String>>>,
    ntfs_handles: Mutex<Vec<JoinHandle<()>>>,
    folder_controls: Arc<Mutex<HashMap<String, FolderWatchControl>>>,
    folders: Mutex<Vec<PathBuf>>,
    efu_files: Mutex<Vec<PathBuf>>,
    checkpoint_handle: Mutex<Option<JoinHandle<()>>>,
}

impl IndexRuntime {
    pub fn new(
        engine: MultiVolumeEngine,
        cancel: UsnCancelHandle,
        opts: RuntimeOptions,
    ) -> std::io::Result<Arc<Self>> {
        if let Some(ref dir) = opts.cache_dir {
            dacl::ensure_dir_with_restricted_dacl(dir, opts.restrict_cache_dacl)?;
        }
        Ok(Arc::new(Self {
            engine,
            opts,
            cancel,
            snapshot_lock: Arc::new(Mutex::new(())),
            dirty: Arc::new(ntfs_pipeline::DirtyTracker::default()),
            rescan_lock: Mutex::new(()),
            last_rescan: Mutex::new(None),
            watched_ntfs_guids: Arc::new(Mutex::new(HashSet::new())),
            ntfs_handles: Mutex::new(Vec::new()),
            folder_controls: Arc::new(Mutex::new(HashMap::new())),
            folders: Mutex::new(Vec::new()),
            efu_files: Mutex::new(Vec::new()),
            checkpoint_handle: Mutex::new(None),
        }))
    }

    #[inline]
    pub fn engine(&self) -> &MultiVolumeEngine {
        &self.engine
    }

    #[inline]
    pub fn cache_dir(&self) -> Option<&Path> {
        self.opts.cache_dir.as_deref()
    }

    #[inline]
    pub fn restrict_cache_dacl(&self) -> bool {
        self.opts.restrict_cache_dacl
    }

    /// Discovers NTFS volumes, warm-loads `.db` snapshots or performs parallel `$MFT` scans,
    /// replays USN deltas with FRN size lookup, and starts persistent live USN watchers.
    pub fn bootstrap_ntfs(self: &Arc<Self>, target_drives: &[String]) -> usize {
        let volumes = resolve_target_volumes(target_drives);
        let mut loaded_count = 0usize;

        #[cfg(windows)]
        {
            for vol_id in volumes {
                if self.cancel.is_cancelled() {
                    break;
                }
                let volume_idx = self.engine.allocate_volume_id_for_guid(&vol_id.volume_guid);
                match ntfs_pipeline::load_or_scan_ntfs(
                    &vol_id,
                    volume_idx,
                    self.opts.cache_dir.as_deref(),
                    &self.snapshot_lock,
                ) {
                    Ok((idx, rec_size)) => {
                        let cursor = (idx.usn_journal_id(), idx.last_usn());
                        let entries = idx.live_len();
                        let guid = idx.identity().volume_guid.clone();
                        let drive = idx.identity().mount_point.clone();
                        self.engine.upsert_volume(idx);
                        loaded_count += 1;
                        tracing::info!(volume = %drive, entries, "indexed NTFS volume");
                        if let (Some(jid), Some(usn)) = cursor {
                            self.spawn_ntfs_watcher_if_needed(guid, drive, volume_idx, jid, usn, rec_size);
                        }
                    }
                    Err(e) => {
                        tracing::warn!(volume = %vol_id.mount_point, error = %e, "failed to index NTFS volume");
                    }
                }
            }
        }
        #[cfg(not(windows))]
        let _ = volumes;

        if self.opts.enable_checkpointing && self.opts.cache_dir.is_some() {
            self.start_checkpoint_loop_if_needed();
        }
        loaded_count
    }

    pub fn start_checkpoint_loop_if_needed(self: &Arc<Self>) {
        let mut slot = self
            .checkpoint_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        let Some(cache_dir) = self.opts.cache_dir.clone() else {
            return;
        };
        let rt = Arc::clone(self);
        let jh = std::thread::Builder::new()
            .name("snapshot-checkpoint".into())
            .spawn(move || {
                while !rt.cancel.wait_timeout(ntfs_pipeline::checkpoint_poll_interval()) {
                    ntfs_pipeline::checkpoint_dirty_snapshots(
                        &rt.engine,
                        &cache_dir,
                        &rt.snapshot_lock,
                        &rt.dirty,
                        &rt.cancel,
                    );
                }
            })
            .ok();
        *slot = jh;
    }

    #[cfg(windows)]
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

        let engine = self.engine.clone();
        let cancel = self.cancel.clone();
        let cache_dir = self.opts.cache_dir.clone();
        let snap_lock = Arc::clone(&self.snapshot_lock);
        let dirty = Arc::clone(&self.dirty);
        let reg = Arc::clone(&self.watched_ntfs_guids);
        let guid_exit = volume_guid.clone();
        let guid_err = volume_guid.clone();

        match std::thread::Builder::new()
            .name(format!("usn-watch-{drive}"))
            .spawn(move || {
                ntfs_pipeline::watch_ntfs_loop(
                    volume_guid,
                    drive,
                    volume_idx,
                    journal_id,
                    start_usn,
                    record_size,
                    engine,
                    cancel,
                    cache_dir,
                    snap_lock,
                    dirty,
                    move || {
                        reg.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&guid_exit);
                    },
                );
            }) {
            Ok(jh) => {
                self.ntfs_handles
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(jh);
            }
            Err(e) => {
                self.watched_ntfs_guids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&guid_err);
                tracing::warn!(error = %e, "failed to spawn NTFS USN watcher thread");
            }
        }
    }

    pub fn sources_snapshot(&self) -> SourcesSnapshot {
        let exclusions = self.engine.exclusions().excluded_path_fragments;
        let folders = self
            .folders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        let efu_files = self
            .efu_files
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|p| p.display().to_string())
            .collect();
        SourcesSnapshot {
            exclusions,
            folders,
            efu_files,
        }
    }

    pub fn set_exclusions(&self, fragments: Vec<String>) {
        self.engine.set_exclusions(ExclusionRules {
            excluded_path_fragments: fragments,
        });
    }

    /// Scans `raw_path`, mounts it as a `folder:<canon>` volume, and starts an incremental watcher.
    pub fn add_folder(self: &Arc<Self>, raw_path: &Path) -> Result<(PathBuf, usize), String> {
        let canonical = raw_path
            .canonicalize()
            .map_err(|e| format!("invalid folder path '{}': {e}", raw_path.display()))?;
        if !canonical.is_dir() {
            return Err(format!("not a directory: {}", canonical.display()));
        }
        let guid = folder_volume_guid(&canonical);
        let volume_idx = self.engine.allocate_volume_id_for_guid(&guid);
        let idx = scan_directory_tree(&canonical, volume_idx, None).map_err(|e| e.to_string())?;
        let count = idx.live_len();
        self.engine.upsert_volume(idx);

        {
            let mut list = self.folders.lock().unwrap_or_else(|e| e.into_inner());
            if !list
                .iter()
                .any(|p| p.to_string_lossy().eq_ignore_ascii_case(&canonical.to_string_lossy()))
            {
                list.push(canonical.clone());
            }
        }

        #[cfg(windows)]
        self.spawn_folder_watcher_if_needed(canonical.clone(), volume_idx);
        Ok((canonical, count))
    }

    /// Cancels the folder's watcher thread and removes its `folder:<canon>` volume from the engine.
    pub fn remove_folder(&self, raw_path: &Path) -> bool {
        let canonical = raw_path
            .canonicalize()
            .unwrap_or_else(|_| raw_path.to_path_buf());
        let guid = folder_volume_guid(&canonical);
        let key = canonical.to_string_lossy().to_ascii_lowercase();
        let raw_key = raw_path.to_string_lossy().to_ascii_lowercase();

        let ctrl_opt = {
            let mut map = self
                .folder_controls
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(&key).or_else(|| map.remove(&raw_key))
        };
        if let Some(mut ctrl) = ctrl_opt {
            ctrl.cancel.cancel();
            if let Some(jh) = ctrl.join.take() {
                let _ = jh.join();
            }
        }

        let removed_list = {
            let mut list = self.folders.lock().unwrap_or_else(|e| e.into_inner());
            let before = list.len();
            list.retain(|p| {
                let s = p.to_string_lossy();
                !s.eq_ignore_ascii_case(&canonical.to_string_lossy())
                    && !s.eq_ignore_ascii_case(&raw_path.to_string_lossy())
            });
            list.len() < before
        };
        let removed_vol = self.engine.remove_volume_by_guid(&guid)
            || self
                .engine
                .remove_volume_by_guid(&folder_volume_guid(raw_path));
        removed_list || removed_vol
    }

    #[cfg(windows)]
    fn spawn_folder_watcher_if_needed(self: &Arc<Self>, root: PathBuf, volume_idx: u8) {
        let key = root.to_string_lossy().to_ascii_lowercase();
        let mut map = self
            .folder_controls
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&key) {
            return;
        }
        let Ok(folder_cancel) = UsnCancelHandle::new() else {
            return;
        };
        let fc_thread = folder_cancel.clone();
        let global_cancel = self.cancel.clone();
        let engine = self.engine.clone();
        let controls_ref = Arc::clone(&self.folder_controls);
        let key_exit = key.clone();

        match std::thread::Builder::new()
            .name("folder-watch-mgr".into())
            .spawn(move || {
                folder_pipeline::run_folder_watcher(
                    root,
                    volume_idx,
                    engine,
                    fc_thread,
                    global_cancel,
                    move || {
                        controls_ref
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&key_exit);
                    },
                );
            }) {
            Ok(jh) => {
                map.insert(
                    key,
                    FolderWatchControl {
                        cancel: folder_cancel,
                        join: Some(jh),
                    },
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to spawn folder watcher manager");
            }
        }
    }

    /// Loads an `.efu` CSV file list and mounts it as an `efu:<canon>` volume.
    pub fn load_efu(&self, raw_path: &Path) -> Result<(PathBuf, usize), String> {
        let canonical = raw_path
            .canonicalize()
            .map_err(|e| format!("invalid EFU path '{}': {e}", raw_path.display()))?;
        let guid = format!("efu:{}", canonical.display());
        let volume_idx = self.engine.allocate_volume_id_for_guid(&guid);
        let idx = import_efu(&canonical, volume_idx).map_err(|e| e.to_string())?;
        let count = idx.live_len();
        self.engine.upsert_volume(idx);
        {
            let mut list = self.efu_files.lock().unwrap_or_else(|e| e.into_inner());
            if !list
                .iter()
                .any(|p| p.to_string_lossy().eq_ignore_ascii_case(&canonical.to_string_lossy()))
            {
                list.push(canonical.clone());
            }
        }
        Ok((canonical, count))
    }

    /// Unloads an `.efu` virtual volume from memory and removes it from active sources.
    pub fn unload_efu(&self, raw_path: &Path) -> bool {
        let canonical = raw_path
            .canonicalize()
            .unwrap_or_else(|_| raw_path.to_path_buf());
        let guid_canon = format!("efu:{}", canonical.display());
        let guid_raw = format!("efu:{}", raw_path.display());

        let removed_list = {
            let mut list = self.efu_files.lock().unwrap_or_else(|e| e.into_inner());
            let before = list.len();
            list.retain(|p| {
                let s = p.to_string_lossy();
                !s.eq_ignore_ascii_case(&canonical.to_string_lossy())
                    && !s.eq_ignore_ascii_case(&raw_path.to_string_lossy())
            });
            list.len() < before
        };
        let removed_vol = self.engine.remove_volume_by_guid(&guid_canon)
            || self.engine.remove_volume_by_guid(&guid_raw);
        removed_list || removed_vol
    }

    /// Forces a fresh `$MFT` rescan of all NTFS volumes (serialized + cooldown-protected).
    pub fn rescan_all(self: &Arc<Self>, force_ignore_cooldown: bool) -> Result<usize, String> {
        let Ok(_rescan_guard) = self.rescan_lock.try_lock() else {
            return Err("rescan already in progress".into());
        };
        if !force_ignore_cooldown {
            let mut last = self.last_rescan.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = *last
                && prev.elapsed() < self.opts.rescan_cooldown
            {
                return Err("rescan cooldown active".into());
            }
            *last = Some(Instant::now());
        } else {
            *self.last_rescan.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        }

        let mut rescanned = 0usize;
        #[cfg(windows)]
        {
            for vol_id in enumerate_ntfs_volumes().unwrap_or_default() {
                if self.cancel.is_cancelled() {
                    break;
                }
                let Ok(vol) = ntfs_core::NtfsVolume::open(&vol_id.mount_point) else {
                    continue;
                };
                let Ok(vdata) = vol.volume_data() else {
                    continue;
                };
                let rec_size = vdata.bytes_per_file_record_segment as usize;
                let volume_idx = self.engine.allocate_volume_id_for_guid(&vol_id.volume_guid);
                if let Ok(scan) = vol.scan_mft_raw(ntfs_core::MftAssembleOptions::default())
                    && let Ok(mut idx) = VolumeIndex::from_mft_entries(
                        scan.identity,
                        scan.usn_anchor,
                        scan.entries,
                        volume_idx,
                    )
                {
                    let _ = ntfs_pipeline::replay_usn_catchup(&vol, &mut idx, rec_size);
                    if let Some(ref dir) = self.opts.cache_dir {
                        let db = cache_path_for(dir, idx.identity());
                        let _guard = self.snapshot_lock.lock().unwrap_or_else(|e| e.into_inner());
                        let _ = index_engine::save_snapshot(&mut idx, &db);
                    }
                    let cursor = (idx.usn_journal_id(), idx.last_usn());
                    let guid = idx.identity().volume_guid.clone();
                    let drive = idx.identity().mount_point.clone();
                    self.engine.upsert_volume(idx);
                    self.dirty.clear(&guid);
                    if let (Some(jid), Some(usn)) = cursor {
                        self.spawn_ntfs_watcher_if_needed(guid, drive, volume_idx, jid, usn, rec_size);
                    }
                    rescanned += 1;
                }
            }
        }
        Ok(rescanned)
    }

    /// Cancels all watchers, joins background threads, and flushes `.db` snapshots if `cache_dir` is set.
    pub fn shutdown_and_flush(&self) {
        self.cancel.cancel();

        let folder_ctrls: Vec<FolderWatchControl> = {
            let mut map = self
                .folder_controls
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, v)| v).collect()
        };
        for mut ctrl in folder_ctrls {
            ctrl.cancel.cancel();
            if let Some(jh) = ctrl.join.take() {
                let _ = jh.join();
            }
        }

        if let Some(jh) = self
            .checkpoint_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = jh.join();
        }

        let handles = {
            let mut guard = self.ntfs_handles.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for h in handles {
            let _ = h.join();
        }

        if let Some(ref dir) = self.opts.cache_dir {
            ntfs_pipeline::flush_all_snapshots(&self.engine, dir, &self.snapshot_lock);
        }
    }
}

fn resolve_target_volumes(requested: &[String]) -> Vec<VolumeIdentity> {
    let all = enumerate_ntfs_volumes().unwrap_or_default();
    if requested.is_empty() {
        return all;
    }
    requested
        .iter()
        .filter_map(|req| {
            let norm = req.trim().trim_end_matches(['\\', '/']).to_ascii_uppercase();
            all.iter()
                .find(|v| {
                    v.mount_point.eq_ignore_ascii_case(&norm)
                        || format!("{}:", norm.trim_end_matches(':'))
                            .eq_ignore_ascii_case(&v.mount_point)
                })
                .cloned()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_runtime_folder_and_efu_lifecycle_and_dacl() {
        let dir = std::env::temp_dir().join(format!("re-runtime-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("watched");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("hello.txt"), b"world").unwrap();

        let efu_path = dir.join("sample.efu");
        std::fs::write(
            &efu_path,
            "Filename,Size,Date Modified,Date Created,Attributes\n\"Z:\\docs\\a.pdf\",1024,100,100,32\n",
        )
        .unwrap();

        let engine = MultiVolumeEngine::new();
        let cancel = UsnCancelHandle::new().unwrap();
        let rt = IndexRuntime::new(engine.clone(), cancel, RuntimeOptions::default()).unwrap();

        let (_, fcount) = rt.add_folder(&sub).unwrap();
        assert_eq!(fcount, 2);
        let (_, ecount) = rt.load_efu(&efu_path).unwrap();
        assert!(ecount >= 2);
        assert_eq!(engine.volume_count(), 2);

        let snap = rt.sources_snapshot();
        assert_eq!(snap.folders.len(), 1);
        assert_eq!(snap.efu_files.len(), 1);

        assert!(rt.remove_folder(&sub));
        assert!(rt.unload_efu(&efu_path));
        assert_eq!(engine.volume_count(), 0);
        assert!(rt.sources_snapshot().folders.is_empty());
        assert!(rt.sources_snapshot().efu_files.is_empty());

        rt.shutdown_and_flush();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
