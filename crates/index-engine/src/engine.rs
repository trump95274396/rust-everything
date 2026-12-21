use crate::error::Result;
use crate::query::{
    CompiledQuery, DupeMode, QueryCancelToken, QueryCoordinator, QuerySpec, SearchOptions,
    SearchResult, SortColumn, SortOrder, lowercase_key_cow, search_volume,
    search_volume_with_options_and_exclusions,
};
use crate::snapshot::{PreparedSnapshot, prepare_snapshot_clean};
use crate::store::{
    ApplyUsnStats, ExclusionBitmap, NO_PARENT, VolumeIndex, cmp_name_ci, has_cased_unicode,
};
use ntfs_core::{FileRef, MftEntry, UsnChange};
use parking_lot::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use rayon::prelude::*;
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

/// Thread-safe handle around a single `VolumeIndex`.
#[derive(Clone)]
pub struct IndexHandle {
    inner: Arc<RwLock<VolumeIndex>>,
    coordinator: QueryCoordinator,
}

impl IndexHandle {
    pub fn new(index: VolumeIndex) -> Self {
        Self {
            inner: Arc::new(RwLock::new(index)),
            coordinator: QueryCoordinator::new(),
        }
    }

    pub fn coordinator(&self) -> &QueryCoordinator {
        &self.coordinator
    }

    pub fn search(&self, raw_query: &str, limit: Option<usize>) -> SearchResult {
        let token = self.coordinator.next_token();
        let compiled = CompiledQuery::parse(raw_query);
        let guard = self.inner.read();
        search_volume(&guard, &compiled, limit, &token)
    }

    pub fn apply_usn_changes(
        &self,
        changes: &[UsnChange],
        new_usn: Option<i64>,
    ) -> Result<(ApplyUsnStats, Vec<FileRef>)> {
        let mut guard = self.inner.write();
        let res = guard.apply_usn_changes(changes, new_usn)?;
        tracing::debug!(
            created = res.0.created,
            deleted = res.0.deleted,
            renamed = res.0.renamed,
            compacted = res.0.compacted,
            "applied USN batch"
        );
        Ok(res)
    }

    pub fn sync_frn_entries(&self, file_ref: FileRef, entries: &[MftEntry]) -> Result<()> {
        let mut guard = self.inner.write();
        guard.sync_frn_entries(file_ref, entries)
    }

    pub fn read<R>(&self, f: impl FnOnce(&VolumeIndex) -> R) -> R {
        let guard = self.inner.read();
        f(&guard)
    }

    pub fn write<R>(&self, f: impl FnOnce(&mut VolumeIndex) -> R) -> R {
        let mut guard = self.inner.write();
        f(&mut guard)
    }
}

/// Global identifier referencing an entry inside a [`MultiVolumeEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GlobalEntryId {
    pub volume_idx: u16,
    pub entry_id: u32,
}

/// Materialized display row returned by multi-volume searches, IPC, CLI `es`, ETP, and HTTP API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchRow {
    pub name: String,
    pub parent_path: String,
    pub full_path: String,
    pub extension: String,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub is_dir: bool,
    pub file_attributes: u32,
}

#[derive(Debug, Clone)]
pub struct MultiSearchResult {
    pub rows: Vec<SearchRow>,
    pub total_matches: usize,
    pub elapsed_us: u64,
    pub cancelled: bool,
    pub index_version: u64,
}

/// Borrowed zero-allocation view over an entry for hot render paths (`WM_DRAWITEM`).
pub struct EntryRenderView<'a> {
    pub name: &'a str,
    pub parent_path: &'a str,
    pub full_path: &'a str,
    pub extension: &'a str,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub is_dir: bool,
    pub file_attributes: u32,
    pub depth: u16,
    pub child_count: u32,
}

#[derive(Debug, Clone)]
pub struct MultiSearchIds {
    pub hits: Vec<GlobalEntryId>,
    pub total_matches: usize,
    pub elapsed_us: u64,
    pub cancelled: bool,
    pub highlight_terms: Vec<String>,
    pub index_version: u64,
    /// Snapshot of each volume's `compaction_epoch` when `hits` was produced.
    pub volume_epochs: Arc<[u64]>,
}

#[derive(Debug, Clone)]
pub struct VolumeStatus {
    pub mount_point: String,
    pub volume_guid: String,
    pub label: String,
    pub live_entries: usize,
    pub memory_bytes: usize,
    pub usn_journal_id: Option<u64>,
    pub last_usn: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct ExclusionRules {
    pub excluded_path_fragments: Vec<String>,
}

#[derive(Debug, Clone)]
struct NormalizedExclusion {
    frag: String,
    last_seg: String,
    is_multi_seg: bool,
    anchored_unc: bool,
    anchored_drive: bool,
}

impl NormalizedExclusion {
    fn from_raw(raw: &str) -> Option<Self> {
        let norm = raw.trim().replace('/', "\\").to_lowercase();
        let anchored_unc = norm.starts_with(r"\\");
        let frag = norm.trim_matches('\\');
        if frag.is_empty() {
            return None;
        }
        let bytes = frag.as_bytes();
        let anchored_drive =
            !anchored_unc && bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        let is_multi_seg = frag.contains('\\');
        let last_seg = frag.rsplit('\\').next().unwrap_or(frag).to_string();
        Some(Self {
            frag: frag.to_string(),
            last_seg,
            is_multi_seg,
            anchored_unc,
            anchored_drive,
        })
    }

    fn matches_norm_path(&self, norm_path: &str) -> bool {
        let f = self.frag.as_str();
        let flen = f.len();
        if self.anchored_unc {
            let Some(rest) = norm_path.strip_prefix(r"\\") else {
                return false;
            };
            if !rest.starts_with(f) {
                return false;
            }
            return rest.len() == flen || rest.as_bytes().get(flen) == Some(&b'\\');
        }
        if self.anchored_drive {
            if !norm_path.starts_with(f) {
                return false;
            }
            return norm_path.len() == flen || norm_path.as_bytes().get(flen) == Some(&b'\\');
        }
        let path_bytes = norm_path.as_bytes();
        let mut search_from = 0usize;
        while search_from <= norm_path.len().saturating_sub(flen) {
            let Some(rel) = norm_path[search_from..].find(f) else {
                break;
            };
            let pos = search_from + rel;
            let end = pos + flen;
            let left_ok = pos == 0 || path_bytes[pos - 1] == b'\\';
            let right_ok = end == norm_path.len() || path_bytes[end] == b'\\';
            if left_ok && right_ok {
                return true;
            }
            // Advance past the next backslash so we stay on valid UTF-8 char boundaries.
            match norm_path[pos..].find('\\') {
                Some(sep) => search_from = pos + sep + 1,
                None => break,
            }
        }
        false
    }
}

fn normalize_path_for_exclusion(full_path: &str) -> String {
    let mut s = full_path.replace('/', "\\").to_lowercase();
    while s.len() > 2 && s.ends_with('\\') {
        s.pop();
    }
    s
}

#[derive(Debug, Clone)]
struct ExclusionState {
    rules_gen: u64,
    raw: ExclusionRules,
    normalized: Vec<NormalizedExclusion>,
}

impl Default for ExclusionState {
    fn default() -> Self {
        Self {
            rules_gen: 1,
            raw: ExclusionRules::default(),
            normalized: Vec::new(),
        }
    }
}

impl ExclusionState {
    fn from_rules(raw: ExclusionRules, rules_gen: u64) -> Self {
        let normalized = raw
            .excluded_path_fragments
            .iter()
            .filter_map(|s| NormalizedExclusion::from_raw(s))
            .collect();
        Self {
            rules_gen,
            raw,
            normalized,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.normalized.is_empty()
    }

    fn is_excluded(&self, full_path: &str) -> bool {
        if self.normalized.is_empty() {
            return false;
        }
        let norm = normalize_path_for_exclusion(full_path);
        self.normalized.iter().any(|r| r.matches_norm_path(&norm))
    }

    fn matches_norm_path(&self, norm_path: &str) -> bool {
        self.normalized
            .iter()
            .any(|r| r.matches_norm_path(norm_path))
    }
}

fn get_or_build_exclusion_bitmap(
    vol: &VolumeIndex,
    excl: &ExclusionState,
) -> Option<Arc<ExclusionBitmap>> {
    if excl.is_empty() {
        return None;
    }
    let n = vol.hot.len();
    let mut cache = vol.exclusion_cache.0.lock();
    let (start_idx, mut bits) = if let Some(prev) = cache.as_ref()
        && prev.rules_gen == excl.rules_gen
    {
        if prev.evaluated_len == n {
            return Some(Arc::clone(prev));
        }
        if prev.evaluated_len < n {
            let mut b = prev.bits.clone();
            b.resize(n.div_ceil(64), 0);
            (prev.evaluated_len, b)
        } else {
            (0, vec![0u64; n.div_ceil(64)])
        }
    } else {
        (0, vec![0u64; n.div_ceil(64)])
    };

    // 0 = unknown, 1 = allowed, 2 = excluded.
    // Leave previously deleted slots with bit == 0 as `0` (unknown) because prior passes skip
    // standalone deleted entries; if a live descendant later traverses through one, evaluate it on demand.
    let mut state = vec![0u8; n];
    if start_idx > 0 {
        for (i, slot) in state.iter_mut().enumerate().take(start_idx) {
            let excluded = (bits[i >> 6] & (1u64 << (i & 63))) != 0;
            *slot = if excluded {
                2
            } else if vol.hot[i].is_deleted() {
                0
            } else {
                1
            };
        }
    }

    let mount_is_empty = vol.identity.mount_point.is_empty();
    let norm_mount = normalize_path_for_exclusion(&vol.identity.mount_point);
    let root_id = vol.root_entry_id;
    let mut path_scratch = String::new();
    let mut stack_buf = [0u8; 256];
    let mut chain: Vec<u32> = Vec::with_capacity(32);

    let eval_full_path = |eid: u32, path_scratch: &mut String| -> bool {
        vol.write_full_path(eid, path_scratch);
        let norm = normalize_path_for_exclusion(path_scratch);
        excl.matches_norm_path(&norm)
    };

    let eval_self_only = |eid: u32, path_scratch: &mut String, stack_buf: &mut [u8; 256]| -> bool {
        if eid == root_id {
            return !mount_is_empty && excl.matches_norm_path(&norm_mount);
        }
        let parent = vol.parents[eid as usize];
        let name = vol.name_of(eid);
        if parent == NO_PARENT
            || (parent as usize) >= n
            || (mount_is_empty && parent == root_id)
            || name.contains(['\\', '/'])
        {
            return eval_full_path(eid, path_scratch);
        }
        let name_lower = lowercase_key_cow(name, stack_buf);
        let name_l = name_lower.as_ref();
        let mut need_full = false;
        for rule in &excl.normalized {
            if !rule.is_multi_seg && !rule.anchored_drive && !rule.anchored_unc {
                if rule.frag == name_l {
                    return true;
                }
            } else if rule.last_seg == name_l {
                need_full = true;
                break;
            }
        }
        if !need_full {
            return false;
        }
        eval_full_path(eid, path_scratch)
    };

    for i in start_idx..n {
        if vol.hot[i].is_deleted() || state[i] != 0 {
            continue;
        }
        chain.clear();
        let mut cur = i as u32;
        let mut ancestor_excluded = false;
        let mut broken_chain = false;
        loop {
            if cur == NO_PARENT || (cur as usize) >= n {
                break;
            }
            let st = state[cur as usize];
            if st != 0 {
                ancestor_excluded = st == 2;
                break;
            }
            if chain.len() >= 512 || chain.contains(&cur) {
                broken_chain = true;
                break;
            }
            chain.push(cur);
            if cur == root_id {
                break;
            }
            let p = vol.parents[cur as usize];
            if p == cur {
                broken_chain = true;
                break;
            }
            cur = p;
        }

        let mut excluded = ancestor_excluded;
        for &node in chain.iter().rev() {
            if !excluded {
                excluded = if broken_chain {
                    eval_full_path(node, &mut path_scratch)
                } else {
                    eval_self_only(node, &mut path_scratch, &mut stack_buf)
                };
            }
            let ni = node as usize;
            state[ni] = if excluded { 2 } else { 1 };
            if excluded {
                bits[ni >> 6] |= 1u64 << (ni & 63);
            }
        }
    }

    let bitmap = Arc::new(ExclusionBitmap {
        rules_gen: excl.rules_gen,
        evaluated_len: n,
        bits,
    });
    *cache = Some(Arc::clone(&bitmap));
    Some(bitmap)
}

#[inline]
fn slice_parent_path<'a>(
    vol: &VolumeIndex,
    entry_id: u32,
    name: &str,
    full_path: &'a str,
) -> &'a str {
    let p = vol.parent_of(entry_id);
    if p == NO_PARENT {
        if entry_id == vol.root_entry_id() {
            return "";
        }
        let suffix_len = name.len() + 1;
        if full_path.len() >= suffix_len
            && full_path.as_bytes()[full_path.len() - suffix_len] == b'\\'
        {
            return &full_path[..full_path.len() - suffix_len];
        }
        return if vol.identity().mount_point.is_empty() {
            "<orphan>"
        } else {
            full_path
        };
    }
    if entry_id == vol.root_entry_id()
        || (vol.identity().mount_point.is_empty() && p == vol.root_entry_id())
    {
        return "";
    }
    let suffix_len = name.len() + 1;
    if full_path.len() >= suffix_len && full_path.as_bytes()[full_path.len() - suffix_len] == b'\\'
    {
        &full_path[..full_path.len() - suffix_len]
    } else {
        ""
    }
}

fn materialize_entry_from_volume(
    vol: &VolumeIndex,
    entry_id: u32,
    path_scratch: &mut String,
) -> Option<SearchRow> {
    if (entry_id as usize) >= vol.len_slots() {
        return None;
    }
    let hot = vol.hot_entry(entry_id);
    if hot.is_deleted() {
        return None;
    }
    let name = vol.name_of(entry_id);
    vol.write_full_path(entry_id, path_scratch);
    let parent_path = slice_parent_path(vol, entry_id, name, path_scratch.as_str()).to_string();
    Some(SearchRow {
        name: name.to_string(),
        parent_path,
        full_path: path_scratch.clone(),
        extension: vol.extension_of(entry_id).to_string(),
        size: vol.size_of(entry_id),
        mtime: vol.mtime_of(entry_id),
        ctime: vol.ctime_of(entry_id),
        is_dir: hot.is_dir(),
        file_attributes: vol.file_attrs_of(entry_id),
    })
}

impl ExclusionRules {
    pub fn is_empty(&self) -> bool {
        self.excluded_path_fragments
            .iter()
            .all(|s| NormalizedExclusion::from_raw(s).is_none())
    }

    pub fn is_excluded(&self, full_path: &str) -> bool {
        if self.excluded_path_fragments.is_empty() {
            return false;
        }
        let norm = normalize_path_for_exclusion(full_path);
        self.excluded_path_fragments.iter().any(|frag| {
            NormalizedExclusion::from_raw(frag).is_some_and(|r| r.matches_norm_path(&norm))
        })
    }
}

#[inline]
fn is_virtual_volume_guid(guid: &str) -> bool {
    guid.starts_with("efu:") || guid.starts_with("folder:")
}

type LiveRootsCache = Arc<RwLock<Option<(u64, Arc<[String]>)>>>;
type VolumeSlot = Arc<RwLock<VolumeIndex>>;

/// Thread-safe multi-volume search engine coordinating all NTFS drives, watched folders, and EFU lists.
#[derive(Clone, Default)]
pub struct MultiVolumeEngine {
    volumes: Arc<RwLock<Vec<VolumeSlot>>>,
    exclusions: Arc<RwLock<ExclusionState>>,
    coordinator: QueryCoordinator,
    /// Monotonically increasing revision bumped on every index mutation (drives live GUI auto-refresh!).
    index_version: Arc<AtomicU64>,
    /// Cached normalized local NTFS drive mount points keyed by `index_version`.
    live_roots_cache: LiveRootsCache,
}

impl MultiVolumeEngine {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn coordinator(&self) -> &QueryCoordinator {
        &self.coordinator
    }

    #[inline]
    pub fn index_version(&self) -> u64 {
        self.index_version.load(Ordering::Acquire)
    }

    #[inline]
    pub fn bump_version(&self) -> u64 {
        self.index_version.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn set_exclusions(&self, rules: ExclusionRules) {
        let mut guard = self.exclusions.write();
        let next_gen = guard.rules_gen.wrapping_add(1).max(1);
        *guard = ExclusionState::from_rules(rules, next_gen);
        drop(guard);
        self.bump_version();
    }

    pub fn exclusions(&self) -> ExclusionRules {
        self.exclusions.read().raw.clone()
    }

    pub fn is_excluded(&self, full_path: &str) -> bool {
        self.exclusions.read().is_excluded(full_path)
    }

    /// Returns a stable compact `volume_id` (`0..=255`) for `volume_guid`.
    /// Existing volumes retain their current ID; new volumes claim the lowest free slot.
    pub fn allocate_volume_id_for_guid(&self, volume_guid: &str) -> u8 {
        let guard = self.volumes.read();
        let mut used = [false; 256];
        for v_arc in guard.iter() {
            let v = v_arc.read();
            if v.identity().volume_guid == volume_guid {
                return v.volume_id();
            }
            used[v.volume_id() as usize] = true;
        }
        used.iter()
            .position(|&taken| !taken)
            .unwrap_or(guard.len() & 0xFF) as u8
    }

    /// Returns cached normalized local NTFS & watched-folder root paths (excludes offline `efu:` lists).
    pub fn cached_live_local_roots(&self) -> Arc<[String]> {
        let ver = self.index_version();
        if let Some((cached_ver, ref roots)) = *self.live_roots_cache.read()
            && cached_ver == ver
        {
            return Arc::clone(roots);
        }
        let guard = self.volumes.read();
        let mut roots: Vec<String> = Vec::new();
        for v_arc in guard.iter() {
            let v = v_arc.read();
            let id = v.identity();
            if id.volume_guid.starts_with("efu:") {
                continue;
            }
            let mp = id.mount_point.trim().trim_end_matches('\\');
            if !mp.is_empty() && !roots.iter().any(|r| r.eq_ignore_ascii_case(mp)) {
                roots.push(mp.to_string());
            }
        }
        drop(guard);
        let arc: Arc<[String]> = Arc::from(roots.into_boxed_slice());
        *self.live_roots_cache.write() = Some((ver, Arc::clone(&arc)));
        arc
    }

    pub fn volume_epochs(&self) -> Arc<[u64]> {
        let guard = self.volumes.read();
        let epochs: Vec<u64> = guard
            .iter()
            .map(|v| {
                let g = v.read();
                ((g.volume_id() as u64) << 48) | (g.compaction_epoch() & 0x0000_FFFF_FFFF_FFFF)
            })
            .collect();
        Arc::from(epochs.into_boxed_slice())
    }

    /// Removes the volume whose `volume_guid` matches `volume_guid`, bumping `index_version`.
    pub fn remove_volume_by_guid(&self, volume_guid: &str) -> bool {
        let mut guard = self.volumes.write();
        let Some(pos) = guard
            .iter()
            .position(|v| v.read().identity().volume_guid == volume_guid)
        else {
            return false;
        };
        guard.remove(pos);
        drop(guard);
        *self.live_roots_cache.write() = None;
        self.bump_version();
        true
    }

    /// Prepares a snapshot for `volume_guid` while minimizing write-lock duration:
    /// compacts under write lock only if needed, then immediately downgrades to a shared read lock
    /// for payload serialization.
    pub fn prepare_volume_snapshot_by_guid(
        &self,
        volume_guid: &str,
    ) -> Result<Option<(String, PreparedSnapshot)>> {
        let target = {
            let guard = self.volumes.read();
            guard
                .iter()
                .find(|v_arc| v_arc.read().identity().volume_guid == volume_guid)
                .cloned()
        };
        let Some(v_arc) = target else {
            return Ok(None);
        };
        let read_guard = {
            let rg = v_arc.read();
            if !rg.needs_compaction() {
                rg
            } else {
                drop(rg);
                let mut wg = v_arc.write();
                if wg.needs_compaction() {
                    wg.compact_and_resort()?;
                }
                RwLockWriteGuard::downgrade(wg)
            }
        };
        let mount = read_guard.identity().mount_point.clone();
        let snap = prepare_snapshot_clean(&read_guard)?;
        Ok(Some((mount, snap)))
    }

    pub fn upsert_volume(&self, mut index: VolumeIndex) -> usize {
        let mut guard = self.volumes.write();
        let guid = index.identity().volume_guid.clone();
        let pos = if let Some(pos) = guard
            .iter()
            .position(|v| v.read().identity().volume_guid == guid)
        {
            let mut slot = guard[pos].write();
            let prev_epoch = slot.compaction_epoch();
            index.advance_compaction_epoch_past(prev_epoch);
            *slot = index;
            pos
        } else {
            guard.push(Arc::new(RwLock::new(index)));
            guard.len() - 1
        };
        drop(guard);
        self.bump_version();
        pos
    }

    pub fn volume_count(&self) -> usize {
        self.volumes.read().len()
    }

    pub fn total_live_entries(&self) -> usize {
        self.volumes
            .read()
            .iter()
            .map(|v| v.read().live_len())
            .sum()
    }

    pub fn statuses(&self) -> Vec<VolumeStatus> {
        let arcs: Vec<Arc<RwLock<VolumeIndex>>> = self.volumes.read().clone();
        arcs.into_iter()
            .map(|v_arc| {
                let v = v_arc.read();
                VolumeStatus {
                    mount_point: v.identity().mount_point.clone(),
                    volume_guid: v.identity().volume_guid.clone(),
                    label: v.identity().label.clone(),
                    live_entries: v.live_len(),
                    memory_bytes: v.memory_stats().total_bytes(),
                    usn_journal_id: v.usn_journal_id(),
                    last_usn: v.last_usn(),
                }
            })
            .collect()
    }

    pub fn volume_usn_cursor(&self, mount_point: &str) -> Option<(Option<u64>, Option<i64>)> {
        let arcs = self.volumes.read().clone();
        for v_arc in arcs {
            let v = v_arc.read();
            if !is_virtual_volume_guid(&v.identity().volume_guid)
                && v.identity().mount_point.eq_ignore_ascii_case(mount_point)
            {
                return Some((v.usn_journal_id(), v.last_usn()));
            }
        }
        None
    }

    pub fn update_usn_cursor_only(
        &self,
        mount_point: &str,
        journal_id: Option<u64>,
        last_usn: Option<i64>,
    ) -> bool {
        let target = {
            let guard = self.volumes.read();
            guard
                .iter()
                .find(|v_arc| {
                    let v = v_arc.read();
                    !is_virtual_volume_guid(&v.identity().volume_guid)
                        && v.identity().mount_point.eq_ignore_ascii_case(mount_point)
                })
                .cloned()
        };
        if let Some(v_arc) = target {
            v_arc.write().set_usn_cursor(journal_id, last_usn);
            true
        } else {
            false
        }
    }

    pub fn with_volume_mut<R>(
        &self,
        mount_point: &str,
        f: impl FnOnce(&mut VolumeIndex) -> R,
    ) -> Option<R> {
        let target = {
            let guard = self.volumes.read();
            guard
                .iter()
                .find(|v_arc| {
                    let v = v_arc.read();
                    !is_virtual_volume_guid(&v.identity().volume_guid)
                        && v.identity().mount_point.eq_ignore_ascii_case(mount_point)
                })
                .cloned()?
        };
        let r = f(&mut target.write());
        self.bump_version();
        Some(r)
    }

    pub fn with_volume_by_guid_mut<R>(
        &self,
        volume_guid: &str,
        f: impl FnOnce(&mut VolumeIndex) -> R,
    ) -> Option<R> {
        let r = self.with_volume_by_guid_mut_no_bump(volume_guid, f)?;
        self.bump_version();
        Some(r)
    }

    pub fn with_volume_by_guid_mut_no_bump<R>(
        &self,
        volume_guid: &str,
        f: impl FnOnce(&mut VolumeIndex) -> R,
    ) -> Option<R> {
        let target = {
            let guard = self.volumes.read();
            guard
                .iter()
                .find(|v_arc| v_arc.read().identity().volume_guid == volume_guid)
                .cloned()?
        };
        let r = f(&mut target.write());
        Some(r)
    }

    pub fn with_all_volumes_mut(&self, mut f: impl FnMut(&mut VolumeIndex)) {
        let arcs = self.volumes.read().clone();
        for v_arc in arcs {
            f(&mut v_arc.write());
        }
        self.bump_version();
    }

    pub fn materialize_row(&self, gid: GlobalEntryId) -> Option<SearchRow> {
        let v_arc = self.volumes.read().get(gid.volume_idx as usize)?.clone();
        let vol = v_arc.read();
        let mut scratch = String::new();
        materialize_entry_from_volume(&vol, gid.entry_id, &mut scratch)
    }

    pub fn materialize_row_checked(
        &self,
        gid: GlobalEntryId,
        expected_epochs: &[u64],
    ) -> Option<SearchRow> {
        let expected = *expected_epochs.get(gid.volume_idx as usize)?;
        let v_arc = self.volumes.read().get(gid.volume_idx as usize)?.clone();
        let vol = v_arc.read();
        if vol.compaction_epoch() != expected {
            return None;
        }
        let mut scratch = String::new();
        materialize_entry_from_volume(&vol, gid.entry_id, &mut scratch)
    }

    pub fn with_entry_render_view<R>(
        &self,
        gid: GlobalEntryId,
        expected_epochs: &[u64],
        path_scratch: &mut String,
        f: impl FnOnce(EntryRenderView<'_>) -> R,
    ) -> Option<R> {
        let expected = *expected_epochs.get(gid.volume_idx as usize)?;
        let v_arc = self.volumes.read().get(gid.volume_idx as usize)?.clone();
        let vol = v_arc.read();
        if vol.compaction_epoch() != expected || (gid.entry_id as usize) >= vol.len_slots() {
            return None;
        }
        let hot = vol.hot_entry(gid.entry_id);
        if hot.is_deleted() {
            return None;
        }
        let name = vol.name_of(gid.entry_id);
        vol.write_full_path(gid.entry_id, path_scratch);
        let full_path = path_scratch.as_str();
        let parent_path = slice_parent_path(&vol, gid.entry_id, name, full_path);
        let view = EntryRenderView {
            name,
            parent_path,
            full_path,
            extension: vol.extension_of(gid.entry_id),
            size: vol.size_of(gid.entry_id),
            mtime: vol.mtime_of(gid.entry_id),
            ctime: vol.ctime_of(gid.entry_id),
            is_dir: hot.is_dir(),
            file_attributes: vol.file_attrs_of(gid.entry_id),
            depth: vol.depth_of(gid.entry_id),
            child_count: vol.child_count_of(gid.entry_id),
        };
        Some(f(view))
    }

    pub fn search_ids(
        &self,
        raw_query: &str,
        options: SearchOptions,
        cancel: &QueryCancelToken,
    ) -> MultiSearchIds {
        self.search_ids_spec(&QuerySpec::from_raw(raw_query), options, cancel)
    }

    pub fn search_ids_spec(
        &self,
        spec: &QuerySpec,
        options: SearchOptions,
        cancel: &QueryCancelToken,
    ) -> MultiSearchIds {
        let compiled = CompiledQuery::compile(spec);
        self.search_ids_compiled(compiled, options, cancel)
    }

    pub fn search_ids_compiled(
        &self,
        compiled: CompiledQuery,
        options: SearchOptions,
        cancel: &QueryCancelToken,
    ) -> MultiSearchIds {
        let outer = self.volumes.read();
        let guards: Vec<RwLockReadGuard<'_, VolumeIndex>> =
            outer.iter().map(|v| v.read()).collect();
        let excl = self.exclusions.read();
        let ver = self.index_version();
        Self::search_ids_locked(&guards, &excl, ver, compiled, options, cancel)
    }

    fn search_ids_locked(
        guards: &[RwLockReadGuard<'_, VolumeIndex>],
        excl: &ExclusionState,
        ver: u64,
        compiled: CompiledQuery,
        options: SearchOptions,
        cancel: &QueryCancelToken,
    ) -> MultiSearchIds {
        let started = Instant::now();
        let volume_epochs: Arc<[u64]> = Arc::from(
            guards
                .iter()
                .map(|g| {
                    ((g.volume_id() as u64) << 48) | (g.compaction_epoch() & 0x0000_FFFF_FFFF_FFFF)
                })
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        );

        if guards.is_empty() {
            return MultiSearchIds {
                hits: Vec::new(),
                total_matches: 0,
                elapsed_us: started.elapsed().as_micros() as u64,
                cancelled: false,
                highlight_terms: compiled.highlight_terms,
                index_version: ver,
                volume_epochs,
            };
        }

        let bitmaps: Vec<Option<Arc<ExclusionBitmap>>> = if excl.is_empty() {
            vec![None; guards.len()]
        } else {
            guards
                .par_iter()
                .map(|vol| get_or_build_exclusion_bitmap(vol, excl))
                .collect()
        };

        if guards.len() == 1 {
            let res = search_volume_with_options_and_exclusions(
                &guards[0],
                &compiled,
                options,
                bitmaps[0].as_deref(),
                cancel,
            );
            let hits = res
                .hits
                .into_iter()
                .map(|entry_id| GlobalEntryId {
                    volume_idx: 0,
                    entry_id,
                })
                .collect();
            return MultiSearchIds {
                hits,
                total_matches: res.total_matches,
                elapsed_us: started.elapsed().as_micros() as u64,
                cancelled: res.cancelled,
                highlight_terms: compiled.highlight_terms,
                index_version: ver,
                volume_epochs,
            };
        }

        let (per_vol_query, dupe_mode, highlight_terms) = compiled.into_for_multi_volume();
        let is_default_name_asc =
            options.sort_col == SortColumn::Name && options.sort_order == SortOrder::Asc;

        // Ultra-fast K-way merge fast path for Name Asc without dupe (works with exclusions via ExclusionBitmap!).
        if is_default_name_asc && dupe_mode == DupeMode::None {
            let need_end = options.limit.map(|l| options.offset.saturating_add(l));
            let per_vol_opts = SearchOptions {
                offset: 0,
                limit: need_end,
                sort_col: SortColumn::Name,
                sort_order: SortOrder::Asc,
                pinyin_enabled: options.pinyin_enabled,
                content_io: options.content_io.clone(),
            };

            let results: Vec<SearchResult> = guards
                .par_iter()
                .zip(bitmaps.par_iter())
                .map(|(vol, bm)| {
                    search_volume_with_options_and_exclusions(
                        vol,
                        &per_vol_query,
                        per_vol_opts.clone(),
                        bm.as_deref(),
                        cancel,
                    )
                })
                .collect();

            if cancel.is_cancelled() || results.iter().any(|r| r.cancelled) {
                return MultiSearchIds {
                    hits: Vec::new(),
                    total_matches: 0,
                    elapsed_us: started.elapsed().as_micros() as u64,
                    cancelled: true,
                    highlight_terms,
                    index_version: ver,
                    volume_epochs,
                };
            }

            let mut total_matches: usize = 0;
            let mut per_vol_hits: Vec<Vec<u32>> = Vec::with_capacity(results.len());
            for r in results {
                total_matches += r.total_matches;
                per_vol_hits.push(r.hits);
            }

            if options.limit == Some(0) {
                return MultiSearchIds {
                    hits: Vec::new(),
                    total_matches,
                    elapsed_us: started.elapsed().as_micros() as u64,
                    cancelled: false,
                    highlight_terms,
                    index_version: ver,
                    volume_epochs,
                };
            }

            let target_take = need_end.unwrap_or(total_matches).min(total_matches);
            let out_cap = options.limit.unwrap_or(total_matches).min(total_matches);
            let mut merged = Vec::with_capacity(out_cap);

            if per_vol_hits.len() > 4 {
                struct HeapItem<'a> {
                    vol_idx: usize,
                    cursor: usize,
                    eid: u32,
                    is_dir: bool,
                    name: &'a str,
                    cased_uni: bool,
                }
                impl Eq for HeapItem<'_> {}
                impl PartialEq for HeapItem<'_> {
                    fn eq(&self, other: &Self) -> bool {
                        self.cmp(other) == std::cmp::Ordering::Equal
                    }
                }
                impl Ord for HeapItem<'_> {
                    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
                        match other.is_dir.cmp(&self.is_dir) {
                            std::cmp::Ordering::Equal => {
                                cmp_name_ci(self.name, self.cased_uni, other.name, other.cased_uni)
                                    .then_with(|| self.vol_idx.cmp(&other.vol_idx))
                            }
                            ord => ord,
                        }
                    }
                }
                impl PartialOrd for HeapItem<'_> {
                    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
                        Some(self.cmp(other))
                    }
                }
                let mut heap: BinaryHeap<Reverse<HeapItem<'_>>> =
                    BinaryHeap::with_capacity(per_vol_hits.len());
                for (v, hits) in per_vol_hits.iter().enumerate() {
                    if let Some(&eid) = hits.first() {
                        let g = &guards[v];
                        let h = g.hot_entry(eid);
                        heap.push(Reverse(HeapItem {
                            vol_idx: v,
                            cursor: 0,
                            eid,
                            is_dir: h.is_dir(),
                            name: g.name_of(eid),
                            cased_uni: h.has_cased_unicode(),
                        }));
                    }
                }
                for emitted in 0..target_take {
                    let Some(Reverse(top)) = heap.pop() else {
                        break;
                    };
                    if emitted >= options.offset {
                        merged.push(GlobalEntryId {
                            volume_idx: top.vol_idx as u16,
                            entry_id: top.eid,
                        });
                    }
                    let next_c = top.cursor + 1;
                    if let Some(&next_eid) = per_vol_hits[top.vol_idx].get(next_c) {
                        let g = &guards[top.vol_idx];
                        let h = g.hot_entry(next_eid);
                        heap.push(Reverse(HeapItem {
                            vol_idx: top.vol_idx,
                            cursor: next_c,
                            eid: next_eid,
                            is_dir: h.is_dir(),
                            name: g.name_of(next_eid),
                            cased_uni: h.has_cased_unicode(),
                        }));
                    }
                }
            } else {
                let mut cursors = vec![0usize; per_vol_hits.len()];
                for emitted in 0..target_take {
                    let mut best_v: Option<usize> = None;
                    for v in 0..per_vol_hits.len() {
                        let c = cursors[v];
                        if c >= per_vol_hits[v].len() {
                            continue;
                        }
                        let cand_eid = per_vol_hits[v][c];
                        best_v = match best_v {
                            None => Some(v),
                            Some(bv) => {
                                let best_eid = per_vol_hits[bv][cursors[bv]];
                                let va = &guards[v];
                                let vb = &guards[bv];
                                let ha = va.hot_entry(cand_eid);
                                let hb = vb.hot_entry(best_eid);
                                let ord = match hb.is_dir().cmp(&ha.is_dir()) {
                                    std::cmp::Ordering::Equal => cmp_name_ci(
                                        va.name_of(cand_eid),
                                        ha.has_cased_unicode(),
                                        vb.name_of(best_eid),
                                        hb.has_cased_unicode(),
                                    ),
                                    other => other,
                                };
                                if ord == std::cmp::Ordering::Less {
                                    Some(v)
                                } else {
                                    Some(bv)
                                }
                            }
                        };
                    }
                    let Some(bv) = best_v else {
                        break;
                    };
                    let eid = per_vol_hits[bv][cursors[bv]];
                    cursors[bv] += 1;
                    if emitted >= options.offset {
                        merged.push(GlobalEntryId {
                            volume_idx: bv as u16,
                            entry_id: eid,
                        });
                    }
                }
            }

            return MultiSearchIds {
                hits: merged,
                total_matches,
                elapsed_us: started.elapsed().as_micros() as u64,
                cancelled: false,
                highlight_terms,
                index_version: ver,
                volume_epochs,
            };
        }

        // General multi-volume path (parallel scan across volumes with cached ExclusionBitmap).
        let per_vol_opts = SearchOptions {
            offset: 0,
            limit: None,
            sort_col: SortColumn::Name,
            sort_order: SortOrder::Asc,
            pinyin_enabled: options.pinyin_enabled,
            content_io: options.content_io,
        };
        let results: Vec<SearchResult> = guards
            .par_iter()
            .zip(bitmaps.par_iter())
            .map(|(vol, bm)| {
                search_volume_with_options_and_exclusions(
                    vol,
                    &per_vol_query,
                    per_vol_opts.clone(),
                    bm.as_deref(),
                    cancel,
                )
            })
            .collect();

        if cancel.is_cancelled() || results.iter().any(|r| r.cancelled) {
            return MultiSearchIds {
                hits: Vec::new(),
                total_matches: 0,
                elapsed_us: started.elapsed().as_micros() as u64,
                cancelled: true,
                highlight_terms,
                index_version: ver,
                volume_epochs,
            };
        }

        let total_cap: usize = results.iter().map(|r| r.hits.len()).sum();
        let mut all_hits: Vec<GlobalEntryId> = Vec::with_capacity(total_cap);
        for (v_idx, vol_res) in results.into_iter().enumerate() {
            for eid in vol_res.hits {
                all_hits.push(GlobalEntryId {
                    volume_idx: v_idx as u16,
                    entry_id: eid,
                });
            }
        }

        // Global cross-volume duplicate filter (`dupe:`, `sizedupe:`, `dmdupe:`).
        match dupe_mode {
            DupeMode::None => {}
            DupeMode::Name => {
                let mut counts: HashMap<Cow<'_, str>, u32> = HashMap::with_capacity(all_hits.len());
                let mut stack_buf = [0u8; 256];
                for &gid in &all_hits {
                    let name = guards[gid.volume_idx as usize].name_of(gid.entry_id);
                    let key = lowercase_key_cow(name, &mut stack_buf);
                    if let Some(cnt) = counts.get_mut(key.as_ref()) {
                        *cnt += 1;
                    } else {
                        let owned_key: Cow<'_, str> =
                            if name.is_ascii() && !name.bytes().any(|b| b.is_ascii_uppercase()) {
                                Cow::Borrowed(name)
                            } else {
                                Cow::Owned(key.into_owned())
                            };
                        counts.insert(owned_key, 1);
                    }
                }
                all_hits.retain(|&gid| {
                    let name = guards[gid.volume_idx as usize].name_of(gid.entry_id);
                    let key = lowercase_key_cow(name, &mut stack_buf);
                    counts.get(key.as_ref()).copied().unwrap_or(0) > 1
                });
            }
            DupeMode::Size => {
                let mut counts: HashMap<u64, u32> = HashMap::with_capacity(all_hits.len());
                for &gid in &all_hits {
                    let vol = &guards[gid.volume_idx as usize];
                    let sz = vol.size_of(gid.entry_id);
                    if sz > 0 && !vol.hot_entry(gid.entry_id).is_dir() {
                        *counts.entry(sz).or_insert(0) += 1;
                    }
                }
                all_hits.retain(|&gid| {
                    let vol = &guards[gid.volume_idx as usize];
                    !vol.hot_entry(gid.entry_id).is_dir()
                        && counts.get(&vol.size_of(gid.entry_id)).copied().unwrap_or(0) > 1
                });
            }
            DupeMode::DateModified => {
                let mut counts: HashMap<i64, u32> = HashMap::with_capacity(all_hits.len());
                for &gid in &all_hits {
                    let mt = guards[gid.volume_idx as usize].mtime_of(gid.entry_id);
                    if mt > 0 {
                        *counts.entry(mt).or_insert(0) += 1;
                    }
                }
                all_hits.retain(|&gid| {
                    let mt = guards[gid.volume_idx as usize].mtime_of(gid.entry_id);
                    counts.get(&mt).copied().unwrap_or(0) > 1
                });
            }
        }

        let total_matches = all_hits.len();
        if options.limit == Some(0) {
            all_hits.clear();
            return MultiSearchIds {
                hits: all_hits,
                total_matches,
                elapsed_us: started.elapsed().as_micros() as u64,
                cancelled: false,
                highlight_terms,
                index_version: ver,
                volume_epochs,
            };
        }

        let desc = options.sort_order == SortOrder::Desc;

        // Precompute dense lexicographical `u32` ranks for unique `(volume_idx, parent_id)` keys in parallel
        // so sorting `all_hits` by Path becomes a single integer comparison!
        let path_ranks: HashMap<(u16, u32), u32> = if options.sort_col == SortColumn::Path {
            let mut unique_keys: HashMap<(u16, u32), u32> = HashMap::new();
            for &gid in &all_hits {
                let vol = &guards[gid.volume_idx as usize];
                let pid = vol.parent_of(gid.entry_id);
                let key = if pid == NO_PARENT && gid.entry_id == vol.root_entry_id() {
                    (gid.volume_idx, NO_PARENT)
                } else if pid == NO_PARENT {
                    (gid.volume_idx, u32::MAX - 1)
                } else {
                    (gid.volume_idx, pid)
                };
                unique_keys.entry(key).or_insert(gid.entry_id);
            }
            let mut entries: Vec<((u16, u32), String, bool)> = unique_keys
                .into_par_iter()
                .map(|(key, sample_eid)| {
                    let vol = &guards[key.0 as usize];
                    let p = vol.parent_path(sample_eid);
                    let cu = has_cased_unicode(&p);
                    (key, p, cu)
                })
                .collect();
            entries.par_sort_unstable_by(|(_, pa, ca), (_, pb, cb)| cmp_name_ci(pa, *ca, pb, *cb));
            let mut ranks = HashMap::with_capacity(entries.len());
            for (rank, (key, _, _)) in entries.into_iter().enumerate() {
                ranks.insert(key, rank as u32);
            }
            ranks
        } else {
            HashMap::new()
        };

        let cmp = |a: &GlobalEntryId, b: &GlobalEntryId| {
            let va = &guards[a.volume_idx as usize];
            let vb = &guards[b.volume_idx as usize];
            let ha = va.hot_entry(a.entry_id);
            let hb = vb.hot_entry(b.entry_id);

            let c = match options.sort_col {
                SortColumn::Name => match hb.is_dir().cmp(&ha.is_dir()) {
                    std::cmp::Ordering::Equal => {
                        let o = cmp_name_ci(
                            va.name_of(a.entry_id),
                            ha.has_cased_unicode(),
                            vb.name_of(b.entry_id),
                            hb.has_cased_unicode(),
                        );
                        if desc { o.reverse() } else { o }
                    }
                    other => other,
                },
                SortColumn::Size => {
                    let o = va.size_of(a.entry_id).cmp(&vb.size_of(b.entry_id));
                    if desc { o.reverse() } else { o }
                }
                SortColumn::DateModified => {
                    let o = va.mtime_of(a.entry_id).cmp(&vb.mtime_of(b.entry_id));
                    if desc { o.reverse() } else { o }
                }
                SortColumn::DateCreated => {
                    let o = va.ctime_of(a.entry_id).cmp(&vb.ctime_of(b.entry_id));
                    if desc { o.reverse() } else { o }
                }
                SortColumn::Extension => {
                    let ea = va.extension_of(a.entry_id);
                    let eb = vb.extension_of(b.entry_id);
                    let o = cmp_name_ci(
                        ea,
                        ha.has_cased_unicode() && has_cased_unicode(ea),
                        eb,
                        hb.has_cased_unicode() && has_cased_unicode(eb),
                    );
                    if desc { o.reverse() } else { o }
                }
                SortColumn::Attributes => {
                    let o = va
                        .file_attrs_of(a.entry_id)
                        .cmp(&vb.file_attrs_of(b.entry_id));
                    if desc { o.reverse() } else { o }
                }
                SortColumn::Path => {
                    let ka = {
                        let pid = va.parent_of(a.entry_id);
                        if pid == NO_PARENT && a.entry_id == va.root_entry_id() {
                            (a.volume_idx, NO_PARENT)
                        } else if pid == NO_PARENT {
                            (a.volume_idx, u32::MAX - 1)
                        } else {
                            (a.volume_idx, pid)
                        }
                    };
                    let kb = {
                        let pid = vb.parent_of(b.entry_id);
                        if pid == NO_PARENT && b.entry_id == vb.root_entry_id() {
                            (b.volume_idx, NO_PARENT)
                        } else if pid == NO_PARENT {
                            (b.volume_idx, u32::MAX - 1)
                        } else {
                            (b.volume_idx, pid)
                        }
                    };
                    let ra = path_ranks.get(&ka).copied().unwrap_or(0);
                    let rb = path_ranks.get(&kb).copied().unwrap_or(0);
                    let o = ra.cmp(&rb);
                    if desc { o.reverse() } else { o }
                }
            };
            c.then_with(|| a.volume_idx.cmp(&b.volume_idx))
                .then_with(|| a.entry_id.cmp(&b.entry_id))
        };

        let top_k = options
            .limit
            .map(|l| options.offset.saturating_add(l))
            .filter(|&k| k > 0 && k <= 32_768 && k.saturating_mul(4) < all_hits.len());
        if let Some(k) = top_k {
            all_hits.select_nth_unstable_by(k - 1, cmp);
            all_hits[..k].sort_unstable_by(cmp);
        } else {
            all_hits.par_sort_unstable_by(cmp);
        }

        if options.offset > 0 || options.limit.is_some() {
            let start = options.offset.min(total_matches);
            let end = options
                .limit
                .map(|l| start.saturating_add(l).min(total_matches))
                .unwrap_or(total_matches);
            all_hits = all_hits[start..end].to_vec();
        }

        MultiSearchIds {
            hits: all_hits,
            total_matches,
            elapsed_us: started.elapsed().as_micros() as u64,
            cancelled: false,
            highlight_terms,
            index_version: ver,
            volume_epochs,
        }
    }

    pub fn search_rows(&self, raw_query: &str, options: SearchOptions) -> MultiSearchResult {
        self.search_rows_spec(&QuerySpec::from_raw(raw_query), options)
    }

    pub fn search_rows_spec(&self, spec: &QuerySpec, options: SearchOptions) -> MultiSearchResult {
        let compiled = CompiledQuery::compile(spec);
        self.search_rows_compiled(compiled, options)
    }

    pub fn search_rows_compiled(
        &self,
        compiled: CompiledQuery,
        options: SearchOptions,
    ) -> MultiSearchResult {
        let token = QueryCancelToken::never();
        // Hold per-volume read guards across both ID search and row materialization so concurrent
        // `compact_and_resort()` or `upsert_volume()` cannot invalidate `GlobalEntryId` slots.
        let outer = self.volumes.read();
        let guards: Vec<RwLockReadGuard<'_, VolumeIndex>> =
            outer.iter().map(|v| v.read()).collect();
        let excl = self.exclusions.read();
        let ver = self.index_version();
        let ids = Self::search_ids_locked(&guards, &excl, ver, compiled, options, &token);
        let mut scratch = String::new();
        let rows = ids
            .hits
            .into_iter()
            .filter_map(|gid| {
                let vol = guards.get(gid.volume_idx as usize)?;
                materialize_entry_from_volume(vol, gid.entry_id, &mut scratch)
            })
            .collect();

        MultiSearchResult {
            rows,
            total_matches: ids.total_matches,
            elapsed_us: ids.elapsed_us,
            cancelled: ids.cancelled,
            index_version: ids.index_version,
        }
    }

    /// Runs a compiled query and invokes `on_views` with borrowed zero-allocation [`EntryRenderView`]
    /// tuples while holding volume read locks (eliminating intermediate `SearchRow` / `IpcRow` cloning).
    pub fn search_with_views<R>(
        &self,
        compiled: CompiledQuery,
        options: SearchOptions,
        cancel: &QueryCancelToken,
        on_views: impl FnOnce(usize, u64, u64, &[EntryRenderViewTuple<'_>]) -> R,
    ) -> R {
        let outer = self.volumes.read();
        let guards: Vec<RwLockReadGuard<'_, VolumeIndex>> =
            outer.iter().map(|v| v.read()).collect();
        let excl = self.exclusions.read();
        let ver = self.index_version();
        let ids = Self::search_ids_locked(&guards, &excl, ver, compiled, options, cancel);
        let mut parents_buf = Vec::with_capacity(ids.hits.len());
        let mut metas = Vec::with_capacity(ids.hits.len());
        for gid in ids.hits {
            let Some(vol) = guards.get(gid.volume_idx as usize) else {
                continue;
            };
            if (gid.entry_id as usize) >= vol.len_slots() {
                continue;
            }
            let h = vol.hot_entry(gid.entry_id);
            if h.is_deleted() {
                continue;
            }
            parents_buf.push(vol.parent_path(gid.entry_id));
            metas.push((gid.volume_idx as usize, gid.entry_id, h.is_dir()));
        }
        let views: Vec<EntryRenderViewTuple<'_>> = metas
            .iter()
            .zip(parents_buf.iter())
            .map(|(&(vi, eid, is_dir), parent_path)| {
                let vol = &guards[vi];
                (
                    vol.name_of(eid),
                    parent_path.as_str(),
                    vol.size_of(eid),
                    vol.mtime_of(eid),
                    vol.ctime_of(eid),
                    vol.file_attrs_of(eid),
                    is_dir,
                )
            })
            .collect();
        on_views(ids.total_matches, ids.elapsed_us, ids.index_version, &views)
    }
}

/// Borrowed IPC-friendly row tuple `(name, parent_path, size, mtime, ctime, file_attrs, is_dir)`.
pub type EntryRenderViewTuple<'a> = (&'a str, &'a str, u64, i64, i64, u32, bool);

#[cfg(test)]
mod tests {
    use super::*;
    use ntfs_core::{FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, VolumeIdentity};

    fn mk_test_vol(mount: &str, guid: &str, files: &[&str]) -> VolumeIndex {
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
        for (i, &name) in files.iter().enumerate() {
            entries.push(MftEntry {
                file_ref: FileRef::new(100 + i as u64, 1),
                parent_ref: FileRef::new(5, 5),
                name: name.into(),
                is_dir: false,
                file_attributes: FILE_ATTR_ARCHIVE,
                size: 100 + i as u64,
                mtime: 100,
                ctime: 100,
            });
        }
        VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: mount.into(),
                device_path: mount.into(),
                volume_guid: guid.into(),
                label: mount.into(),
                serial_number: 1,
            },
            None,
            entries,
            0,
        )
        .unwrap()
    }

    #[test]
    fn test_remove_volume_epoch_invalidation_and_heap_kway_merge() {
        let engine = MultiVolumeEngine::new();
        for i in 0..6u8 {
            let letter = (b'C' + i) as char;
            let mount = format!("{letter}:");
            let guid = format!("vol-guid-{i}");
            let mut v = mk_test_vol(&mount, &guid, &[&format!("item_{i}.txt"), "shared.log"]);
            v.set_volume_id(i);
            engine.upsert_volume(v);
        }
        let epochs_before = engine.volume_epochs();
        assert_eq!(epochs_before.len(), 6);

        // > 4 volumes triggers BinaryHeap K-way merge!
        let res = engine.search_rows(
            "item_",
            SearchOptions {
                limit: Some(10),
                ..Default::default()
            },
        );
        assert_eq!(res.total_matches, 6);
        let names: Vec<&str> = res.rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "item_0.txt",
                "item_1.txt",
                "item_2.txt",
                "item_3.txt",
                "item_4.txt",
                "item_5.txt"
            ]
        );

        // Remove 1 volume and add 1 new volume (same length=6): mixed volume_id MUST differ in epoch!
        assert!(engine.remove_volume_by_guid("vol-guid-1"));
        assert!(!engine.remove_volume_by_guid("nonexistent"));
        let mut replacement = mk_test_vol("Z:", "vol-guid-z", &["z.txt"]);
        replacement.set_volume_id(9);
        engine.upsert_volume(replacement);
        let epochs_after = engine.volume_epochs();
        assert_eq!(epochs_after.len(), 6);
        assert_ne!(epochs_before.as_ref(), epochs_after.as_ref());

        // Snapshot downgrade path works on clean and dirty volumes.
        engine.with_volume_by_guid_mut("vol-guid-z", |v| {
            v.apply_usn_changes(
                &[UsnChange::Create {
                    file_ref: FileRef::new(900, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: "dirty.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    timestamp: 123,
                }],
                Some(10),
            )
            .unwrap();
        });
        let (mount, snap) = engine
            .prepare_volume_snapshot_by_guid("vol-guid-z")
            .unwrap()
            .unwrap();
        assert_eq!(mount, "Z:");
        let tmp = std::env::temp_dir().join(format!("re-snap-dg-{}.db", std::process::id()));
        crate::snapshot::write_prepared_snapshot(snap, &tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_exclusion_rules_path_boundaries_unicode_and_empty() {
        let whitespace_only = ExclusionRules {
            excluded_path_fragments: vec!["".into(), "   ".into(), "\t\n".into(), r" \ ".into()],
        };
        assert!(whitespace_only.is_empty());
        assert!(!whitespace_only.is_excluded(r"C:\any\file.txt"));

        let rules = ExclusionRules {
            excluded_path_fragments: vec![
                "".into(),
                "   ".into(),
                r"\".into(),
                r"Temp\".into(),
                r"C:\foo".into(),
                " C:\\Windows ".into(),
                "c:/Übung/".into(),
                r"\\srv\secret".into(),
            ],
        };
        assert!(!rules.is_empty());
        assert!(!rules.is_excluded(r"C:\normal\file.txt"));
        assert!(rules.is_excluded(r"C:\Temp"));
        assert!(rules.is_excluded(r"C:\a\Temp\b.txt"));
        assert!(!rules.is_excluded(r"C:\other\mytemp"));
        assert!(!rules.is_excluded(r"C:\other\temp2\x.txt"));
        assert!(rules.is_excluded(r"C:\foo"));
        assert!(rules.is_excluded(r"C:\foo\bar.txt"));
        assert!(!rules.is_excluded(r"C:\foobar\baz.txt"));
        assert!(rules.is_excluded(r"C:\Windows\notepad.exe"));
        assert!(!rules.is_excluded(r"C:\WindowsOld\notepad.exe"));
        assert!(rules.is_excluded(r"C:\übung\notes.txt"));
        assert!(rules.is_excluded(r"\\SRV\secret\a.txt"));
        assert!(!rules.is_excluded(r"\\SRV\secret2\a.txt"));
        assert!(!rules.is_excluded(r"C:\srv\secret\a.txt"));
    }

    #[test]
    fn test_virtual_volumes_version_bump_and_concurrent_search_rows() {
        let engine = MultiVolumeEngine::new();
        let v0 = engine.index_version();
        engine.upsert_volume(mk_test_vol("C:", r"\\?\Volume{NTFS-C}\", &["live.txt"]));
        engine.upsert_volume(mk_test_vol("C:", "efu:C:\\list.efu", &["efu_only.txt"]));
        assert_eq!(engine.volume_count(), 2);

        // `with_volume_mut("C:")` must target live NTFS volume, not the EFU virtual volume.
        let mut touched_guid = String::new();
        engine.with_volume_mut("C:", |v| {
            touched_guid = v.identity().volume_guid.clone();
        });
        assert_eq!(touched_guid, r"\\?\Volume{NTFS-C}\");

        // `with_volume_by_guid_mut` targets the virtual volume explicitly.
        let mut efu_touched = false;
        engine.with_volume_by_guid_mut("efu:C:\\list.efu", |_| efu_touched = true);
        assert!(efu_touched);

        // `with_all_volumes_mut` bumps index_version.
        let before = engine.index_version();
        assert!(before > v0);
        engine.with_all_volumes_mut(|_| {});
        assert!(engine.index_version() > before);

        // Concurrent `search_rows` + `compact_and_resort` / `upsert_volume` never panics.
        let e1 = engine.clone();
        let writer = std::thread::spawn(move || {
            for i in 0..40 {
                let name = format!("f_{i}.txt");
                e1.upsert_volume(mk_test_vol(
                    "C:",
                    r"\\?\Volume{NTFS-C}\",
                    &["live.txt", &name],
                ));
                e1.with_volume_mut("C:", |v| {
                    let _ = v.compact_and_resort();
                });
            }
        });
        for _ in 0..80 {
            let res = engine.search_rows(
                "",
                SearchOptions {
                    sort_col: SortColumn::Path,
                    sort_order: SortOrder::Asc,
                    ..Default::default()
                },
            );
            assert!(res.total_matches >= 1);
        }
        writer.join().unwrap();
    }

    #[test]
    fn test_exclusion_bitmap_matches_full_rules_and_tail_append() {
        let entries = vec![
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
                file_ref: FileRef::new(10, 1),
                parent_ref: FileRef::new(5, 5),
                name: "Windows".into(),
                is_dir: true,
                file_attributes: FILE_ATTR_DIRECTORY,
                size: 0,
                mtime: 100,
                ctime: 100,
            },
            MftEntry {
                file_ref: FileRef::new(11, 1),
                parent_ref: FileRef::new(10, 1),
                name: "Temp".into(),
                is_dir: true,
                file_attributes: FILE_ATTR_DIRECTORY,
                size: 0,
                mtime: 100,
                ctime: 100,
            },
            MftEntry {
                file_ref: FileRef::new(12, 1),
                parent_ref: FileRef::new(11, 1),
                name: "deep.log".into(),
                is_dir: false,
                file_attributes: FILE_ATTR_ARCHIVE,
                size: 10,
                mtime: 100,
                ctime: 100,
            },
            MftEntry {
                file_ref: FileRef::new(20, 1),
                parent_ref: FileRef::new(5, 5),
                name: "Work".into(),
                is_dir: true,
                file_attributes: FILE_ATTR_DIRECTORY,
                size: 0,
                mtime: 100,
                ctime: 100,
            },
            MftEntry {
                file_ref: FileRef::new(21, 1),
                parent_ref: FileRef::new(20, 1),
                name: "cache".into(),
                is_dir: true,
                file_attributes: FILE_ATTR_DIRECTORY,
                size: 0,
                mtime: 100,
                ctime: 100,
            },
            MftEntry {
                file_ref: FileRef::new(22, 1),
                parent_ref: FileRef::new(21, 1),
                name: "item.bin".into(),
                is_dir: false,
                file_attributes: FILE_ATTR_ARCHIVE,
                size: 10,
                mtime: 100,
                ctime: 100,
            },
            MftEntry {
                file_ref: FileRef::new(23, 1),
                parent_ref: FileRef::new(20, 1),
                name: "secret.key".into(),
                is_dir: false,
                file_attributes: FILE_ATTR_ARCHIVE,
                size: 10,
                mtime: 100,
                ctime: 100,
            },
            MftEntry {
                file_ref: FileRef::new(24, 1),
                parent_ref: FileRef::new(20, 1),
                name: "keep.rs".into(),
                is_dir: false,
                file_attributes: FILE_ATTR_ARCHIVE,
                size: 10,
                mtime: 100,
                ctime: 100,
            },
        ];
        let mut vol = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "C:".into(),
                device_path: "C:".into(),
                volume_guid: "bm-guid".into(),
                label: "OS".into(),
                serial_number: 1,
            },
            None,
            entries,
            0,
        )
        .unwrap();

        let excl = ExclusionState::from_rules(
            ExclusionRules {
                excluded_path_fragments: vec![
                    r"C:\Windows".into(),
                    r"work\cache".into(),
                    "secret.key".into(),
                    r"\\srv\blocked".into(),
                ],
            },
            7,
        );
        let bm = get_or_build_exclusion_bitmap(&vol, &excl).unwrap();
        for id in 0..vol.len_slots() as u32 {
            assert_eq!(
                bm.is_excluded(id),
                excl.is_excluded(&vol.full_path(id)),
                "mismatch for {}",
                vol.full_path(id)
            );
        }

        // Incremental tail append reuses existing bitmap entries and evaluates new tail slots.
        vol.apply_usn_changes(
            &[
                UsnChange::Create {
                    file_ref: FileRef::new(30, 1),
                    parent_ref: FileRef::new(21, 1),
                    name: "tail_blocked.tmp".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    timestamp: 200,
                },
                UsnChange::Create {
                    file_ref: FileRef::new(31, 1),
                    parent_ref: FileRef::new(20, 1),
                    name: "tail_ok.rs".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    timestamp: 200,
                },
            ],
            None,
        )
        .unwrap();
        let bm2 = get_or_build_exclusion_bitmap(&vol, &excl).unwrap();
        assert_eq!(bm2.evaluated_len, vol.len_slots());
        for id in 0..vol.len_slots() as u32 {
            assert_eq!(
                bm2.is_excluded(id),
                excl.is_excluded(&vol.full_path(id)),
                "tail mismatch for {}",
                vol.full_path(id)
            );
        }
    }

    #[test]
    fn test_single_walk_materialize_matches_full_and_parent_path() {
        let dir = std::env::temp_dir().join(format!("re-single-walk-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let multi_efu = dir.join("multi.efu");
        std::fs::write(
            &multi_efu,
            "Filename,Size,Date Modified,Date Created,Attributes\n\
\"C:\\Docs\\Sub\\a.txt\",12,100,100,32\n\
\"\\\\server\\share\\Dir\\b.txt\",34,100,100,32\n",
        )
        .unwrap();

        let multi_vol = crate::efu::import_efu(&multi_efu, 0).unwrap();
        let mut scratch = String::new();
        for id in 0..multi_vol.len_slots() as u32 {
            let row = materialize_entry_from_volume(&multi_vol, id, &mut scratch).unwrap();
            assert_eq!(row.full_path, multi_vol.full_path(id));
            assert_eq!(row.parent_path, multi_vol.parent_path(id));
        }

        let single_vol = mk_test_vol("D:", "single-walk-d", &["top.txt"]);
        for id in 0..single_vol.len_slots() as u32 {
            let row = materialize_entry_from_volume(&single_vol, id, &mut scratch).unwrap();
            assert_eq!(row.full_path, single_vol.full_path(id));
            assert_eq!(row.parent_path, single_vol.parent_path(id));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_upsert_volume_advances_compaction_epoch_and_invalidates_stale_ids() {
        let engine = MultiVolumeEngine::new();
        let vol1 = mk_test_vol("C:", "replace-guid", &["alpha.txt", "beta.txt"]);
        let init_epoch = vol1.compaction_epoch();
        engine.upsert_volume(vol1);

        let cancel = QueryCancelToken::never();
        let ids1 = engine.search_ids("alpha.txt", SearchOptions::default(), &cancel);
        assert_eq!(ids1.hits.len(), 1);
        assert_eq!(ids1.volume_epochs[0], init_epoch);
        let stale_gid = ids1.hits[0];
        assert!(
            engine
                .materialize_row_checked(stale_gid, &ids1.volume_epochs)
                .is_some()
        );

        let vol2 = mk_test_vol(
            "C:",
            "replace-guid",
            &["000_first.txt", "alpha.txt", "beta.txt"],
        );
        assert_eq!(vol2.compaction_epoch(), init_epoch);
        engine.upsert_volume(vol2);

        let new_epochs = engine.volume_epochs();
        assert!(
            new_epochs[0] > ids1.volume_epochs[0],
            "expected monotonic compaction_epoch > {}, got {}",
            ids1.volume_epochs[0],
            new_epochs[0]
        );
        assert!(
            engine
                .materialize_row_checked(stale_gid, &ids1.volume_epochs)
                .is_none(),
            "materialize_row_checked must reject stale volume_epochs after upsert_volume"
        );
        let mut scratch = String::new();
        assert!(
            engine
                .with_entry_render_view(stale_gid, &ids1.volume_epochs, &mut scratch, |_| 1usize)
                .is_none(),
            "with_entry_render_view must reject stale volume_epochs after upsert_volume"
        );
    }

    #[test]
    fn test_exclusion_bitmap_walks_through_deleted_intermediate_directories() {
        let entries = vec![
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
                file_ref: FileRef::new(10, 1),
                parent_ref: FileRef::new(5, 5),
                name: "Secret".into(),
                is_dir: true,
                file_attributes: FILE_ATTR_DIRECTORY,
                size: 0,
                mtime: 100,
                ctime: 100,
            },
            MftEntry {
                file_ref: FileRef::new(11, 1),
                parent_ref: FileRef::new(10, 1),
                name: "DeletedSub".into(),
                is_dir: true,
                file_attributes: FILE_ATTR_DIRECTORY,
                size: 0,
                mtime: 100,
                ctime: 100,
            },
            MftEntry {
                file_ref: FileRef::new(12, 1),
                parent_ref: FileRef::new(11, 1),
                name: "LiveLeaf".into(),
                is_dir: true,
                file_attributes: FILE_ATTR_DIRECTORY,
                size: 0,
                mtime: 100,
                ctime: 100,
            },
            MftEntry {
                file_ref: FileRef::new(13, 1),
                parent_ref: FileRef::new(11, 1),
                name: "under_deleted.txt".into(),
                is_dir: false,
                file_attributes: FILE_ATTR_ARCHIVE,
                size: 42,
                mtime: 100,
                ctime: 100,
            },
        ];
        let mut vol = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "C:".into(),
                device_path: "C:".into(),
                volume_guid: "deleted-mid-guid".into(),
                label: "OS".into(),
                serial_number: 1,
            },
            None,
            entries,
            0,
        )
        .unwrap();

        vol.apply_usn_changes(
            &[UsnChange::Delete {
                file_ref: FileRef::new(11, 1),
                parent_ref: FileRef::new(10, 1),
                name: "DeletedSub".into(),
            }],
            None,
        )
        .unwrap();

        let excl = ExclusionState::from_rules(
            ExclusionRules {
                excluded_path_fragments: vec!["secret".into()],
            },
            1,
        );
        let bm = get_or_build_exclusion_bitmap(&vol, &excl).unwrap();
        for id in 0..vol.len_slots() as u32 {
            if !vol.hot_entry(id).is_deleted() {
                assert_eq!(
                    bm.is_excluded(id),
                    excl.is_excluded(&vol.full_path(id)),
                    "mismatch for live descendant under deleted intermediate dir: {}",
                    vol.full_path(id)
                );
            }
        }

        vol.apply_usn_changes(
            &[UsnChange::Create {
                file_ref: FileRef::new(99, 1),
                parent_ref: FileRef::new(12, 1),
                name: "tail_under_deleted_ancestor.txt".into(),
                is_dir: false,
                file_attributes: FILE_ATTR_ARCHIVE,
                timestamp: 300,
            }],
            None,
        )
        .unwrap();
        let bm2 = get_or_build_exclusion_bitmap(&vol, &excl).unwrap();
        for id in 0..vol.len_slots() as u32 {
            if !vol.hot_entry(id).is_deleted() {
                assert_eq!(
                    bm2.is_excluded(id),
                    excl.is_excluded(&vol.full_path(id)),
                    "incremental tail mismatch for: {}",
                    vol.full_path(id)
                );
            }
        }
    }
}
