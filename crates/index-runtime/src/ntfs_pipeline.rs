use index_engine::{
    MultiVolumeEngine, VolumeIndex, load_snapshot, save_snapshot, write_prepared_snapshot,
};
use ntfs_core::{
    FileRef, MftAssembleOptions, MftEntry, NtfsError, NtfsVolume, ParseRecordOptions,
    UsnCancelHandle, UsnNormalizer, VolumeIdentity,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CHECKPOINT_DIRTY_AGE: Duration = Duration::from_secs(5 * 60);
const CHECKPOINT_POLL_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
pub(crate) struct DirtyVolumeEntry {
    pub first_dirty_at: Instant,
    pub generation: u64,
}

#[derive(Default)]
pub struct DirtyTracker {
    seq: AtomicU64,
    entries: Mutex<HashMap<String, DirtyVolumeEntry>>,
}

impl DirtyTracker {
    pub fn mark_dirty(&self, guid: &str) -> u64 {
        let generation = self.seq.fetch_add(1, Ordering::AcqRel) + 1;
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(guid.to_string())
            .and_modify(|e| e.generation = generation)
            .or_insert_with(|| DirtyVolumeEntry {
                first_dirty_at: Instant::now(),
                generation,
            });
        generation
    }

    pub fn current_gen(&self, guid: &str) -> Option<u64> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(guid)
            .map(|e| e.generation)
    }

    pub fn clear_if_gen(&self, guid: &str, expected: u64) -> bool {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(guid) {
            if entry.generation == expected {
                map.remove(guid);
                true
            } else {
                entry.first_dirty_at = Instant::now();
                false
            }
        } else {
            true
        }
    }

    pub fn clear(&self, guid: &str) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(guid);
    }

    pub fn due_guids(&self) -> Vec<String> {
        let now = Instant::now();
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, e)| now.saturating_duration_since(e.first_dirty_at) >= CHECKPOINT_DIRTY_AGE)
            .map(|(g, _)| g.clone())
            .collect()
    }
}

pub fn cache_path_for(cache_dir: &Path, id: &VolumeIdentity) -> PathBuf {
    let drive_tag = id.mount_point.trim_end_matches(':');
    cache_dir.join(format!("vol_{drive_tag}_{:08x}.db", id.serial_number))
}

/// Fast FRN-first file size lookup with `std::fs::metadata` fallback.
#[cfg(windows)]
pub fn lookup_file_size(vol: &NtfsVolume, record_size: usize, frn: FileRef, full_path: &str) -> Option<u64> {
    if let Ok(Some(rec)) = vol.read_file_record(
        frn.record_index(),
        record_size,
        ParseRecordOptions::default(),
    ) && (frn.sequence_number() == 0 || rec.sequence_number == frn.sequence_number())
        && let Some(sz) = rec.unnamed_data_size()
    {
        return Some(sz);
    }
    std::fs::metadata(full_path).ok().map(|m| m.len())
}

#[cfg(not(windows))]
pub fn lookup_file_size(_vol: &NtfsVolume, _record_size: usize, _frn: FileRef, full_path: &str) -> Option<u64> {
    std::fs::metadata(full_path).ok().map(|m| m.len())
}

/// Replays USN delta since `index`'s cursor with real-time FRN size lookup and hardlink resyncs.
#[cfg(windows)]
pub fn replay_usn_catchup(
    vol: &NtfsVolume,
    index: &mut VolumeIndex,
    record_size: usize,
) -> Result<usize, NtfsError> {
    let (Some(jid), Some(usn)) = (index.usn_journal_id(), index.last_usn()) else {
        return Ok(0);
    };
    let (next_usn, recs) = vol.read_usn_delta(jid, usn)?;
    let count = recs.len();
    let mut normalizer = UsnNormalizer::new();
    let changes = normalizer.normalize_batch(&recs);
    if let Ok((_, hlinks)) = index.apply_usn_changes_with_size_lookup(
        &changes,
        Some(next_usn),
        |frn, full_path| lookup_file_size(vol, record_size, frn, full_path),
    ) {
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

#[cfg(windows)]
pub fn load_or_scan_ntfs(
    vol_id: &VolumeIdentity,
    volume_idx: u8,
    cache_dir: Option<&Path>,
    snapshot_lock: &Mutex<()>,
) -> Result<(VolumeIndex, usize), String> {
    let vol = NtfsVolume::open(&vol_id.mount_point).map_err(|e| e.to_string())?;
    let vdata = vol.volume_data().map_err(|e| e.to_string())?;
    let rec_size = vdata.bytes_per_file_record_segment as usize;
    let db_path = cache_dir.map(|d| cache_path_for(d, vol_id));

    if let Some(ref db) = db_path
        && db.exists()
        && let Ok((mut loaded, stats)) = load_snapshot(db)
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

    // Replay scan-window USN changes with FRN size lookup and hardlink resyncs.
    let _ = replay_usn_catchup(&vol, &mut index, rec_size);

    if let Some(ref db) = db_path {
        let _guard = snapshot_lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = save_snapshot(&mut index, db);
    }
    Ok((index, rec_size))
}

#[cfg(windows)]
#[allow(clippy::too_many_arguments)]
pub fn watch_ntfs_loop(
    volume_guid: String,
    drive: String,
    volume_idx: u8,
    mut journal_id: u64,
    mut start_usn: i64,
    record_size: usize,
    engine: MultiVolumeEngine,
    cancel: UsnCancelHandle,
    cache_dir: Option<PathBuf>,
    snapshot_lock: Arc<Mutex<()>>,
    dirty: Arc<DirtyTracker>,
    on_exit: impl FnOnce(),
) {
    struct ExitGuard<F: FnOnce()>(Option<F>);
    impl<F: FnOnce()> Drop for ExitGuard<F> {
        fn drop(&mut self) {
            if let Some(f) = self.0.take() {
                f();
            }
        }
    }
    let _exit = ExitGuard(Some(on_exit));
    let mut backoff_secs = 2u64;
    // Persistent normalizer across ALL 64 KiB read batches so split RENAME_OLD/NEW pairs stay paired!
    let mut normalizer = UsnNormalizer::new();

    while !cancel.is_cancelled() {
        if let Some((Some(j), Some(u))) = engine.volume_usn_cursor(&drive)
            && (j != journal_id || u > start_usn)
        {
            if j != journal_id {
                normalizer.clear_pending();
            }
            journal_id = j;
            start_usn = u;
        }

        let Ok(vol) = NtfsVolume::open(&drive) else {
            if cancel.wait_timeout(Duration::from_secs(backoff_secs)) {
                break;
            }
            backoff_secs = (backoff_secs * 2).min(30);
            continue;
        };

        let latest_usn = AtomicI64::new(start_usn);
        let guid_ref = volume_guid.as_str();
        let res = vol.watch_usn_journal(journal_id, start_usn, cancel.clone(), |next_usn, recs| {
            latest_usn.store(next_usn, Ordering::Relaxed);
            let changes = normalizer.normalize_batch(&recs);
            if changes.is_empty() {
                engine.with_volume_by_guid_mut_no_bump(guid_ref, |v| {
                    if v.usn_journal_id() == Some(journal_id)
                        && next_usn > v.last_usn().unwrap_or(i64::MIN)
                    {
                        v.set_usn_cursor(Some(journal_id), Some(next_usn));
                    }
                });
                return;
            }
            let hardlinks = engine
                .with_volume_by_guid_mut(guid_ref, |v| {
                    if v.usn_journal_id() != Some(journal_id)
                        || next_usn <= v.last_usn().unwrap_or(i64::MIN)
                    {
                        return Vec::new();
                    }
                    match v.apply_usn_changes_with_size_lookup(
                        &changes,
                        Some(next_usn),
                        |frn, full_path| lookup_file_size(&vol, record_size, frn, full_path),
                    ) {
                        Ok((_, h)) => {
                            dirty.mark_dirty(guid_ref);
                            h
                        }
                        Err(_) => Vec::new(),
                    }
                })
                .unwrap_or_default();

            if !hardlinks.is_empty() {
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
                    engine.with_volume_by_guid_mut(guid_ref, |v| {
                        for (frn, fresh) in &fetched {
                            let _ = v.sync_frn_entries(*frn, fresh);
                        }
                        dirty.mark_dirty(guid_ref);
                    });
                }
            }
        });

        start_usn = latest_usn.load(Ordering::Relaxed);

        match res {
            Ok(_) => break,
            Err(NtfsError::JournalNotActive { .. }) => {
                tracing::warn!(volume = %drive, "USN journal is not active; stopping watcher");
                break;
            }
            Err(NtfsError::JournalReset { .. }) => {
                normalizer.clear_pending();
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
                    Ok(mut fresh) => {
                        if let Some(ref dir) = cache_dir {
                            let db = cache_path_for(dir, fresh.identity());
                            let _guard = snapshot_lock.lock().unwrap_or_else(|e| e.into_inner());
                            let _ = save_snapshot(&mut fresh, &db);
                        }
                        let next_cur = (fresh.usn_journal_id(), fresh.last_usn());
                        engine.upsert_volume(fresh);
                        dirty.clear(guid_ref);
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
                        if cancel.wait_timeout(Duration::from_secs(backoff_secs)) {
                            break;
                        }
                        backoff_secs = (backoff_secs * 2).min(30);
                    }
                }
            }
            Err(e) => {
                normalizer.clear_pending();
                tracing::warn!(volume = %drive, error = %e, retry_secs = backoff_secs, "USN watcher error; backing off");
                if cancel.wait_timeout(Duration::from_secs(backoff_secs)) {
                    break;
                }
                backoff_secs = (backoff_secs * 2).min(30);
            }
        }
    }
}

pub fn checkpoint_dirty_snapshots(
    engine: &MultiVolumeEngine,
    cache_dir: &Path,
    snapshot_lock: &Mutex<()>,
    dirty: &DirtyTracker,
    cancel: &UsnCancelHandle,
) {
    let due_guids = dirty.due_guids();
    for guid in due_guids {
        if cancel.is_cancelled() {
            break;
        }
        if guid.starts_with("folder:") || guid.starts_with("efu:") {
            dirty.clear(&guid);
            continue;
        }
        let snap_gen = dirty.current_gen(&guid);
        let prep = engine.prepare_volume_snapshot_by_guid(&guid);
        match prep {
            Ok(Some((mount, snap))) => {
                let db_path = engine
                    .statuses()
                    .into_iter()
                    .find(|s| s.volume_guid == guid)
                    .map(|s| {
                        let tag = s.mount_point.trim_end_matches(':');
                        let serial = snap_serial_from_engine(engine, &guid).unwrap_or(0);
                        cache_dir.join(format!("vol_{tag}_{serial:08x}.db"))
                    });
                let Some(db_path) = db_path else {
                    dirty.clear(&guid);
                    continue;
                };
                let write_res = {
                    let _guard = snapshot_lock.lock().unwrap_or_else(|e| e.into_inner());
                    write_prepared_snapshot(snap, &db_path)
                };
                match write_res {
                    Ok(s) => {
                        if let Some(g) = snap_gen {
                            let _ = dirty.clear_if_gen(&guid, g);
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
            Ok(None) => dirty.clear(&guid),
            Err(e) => tracing::warn!(guid = %guid, error = %e, "checkpoint snapshot prepare failed"),
        }
    }
}

fn snap_serial_from_engine(engine: &MultiVolumeEngine, guid: &str) -> Option<u32> {
    engine.with_volume_by_guid_mut_no_bump(guid, |v| v.identity().serial_number)
}

pub fn flush_all_snapshots(
    engine: &MultiVolumeEngine,
    cache_dir: &Path,
    snapshot_lock: &Mutex<()>,
) {
    engine.with_all_volumes_mut(|vol| {
        let guid = &vol.identity().volume_guid;
        if guid.starts_with("folder:") || guid.starts_with("efu:") {
            return;
        }
        let db_path = cache_path_for(cache_dir, vol.identity());
        let _guard = snapshot_lock.lock().unwrap_or_else(|e| e.into_inner());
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
}

pub fn checkpoint_poll_interval() -> Duration {
    CHECKPOINT_POLL_INTERVAL
}
