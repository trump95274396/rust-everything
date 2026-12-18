use crate::error::Result;
use crate::query::{
    CompiledQuery, DupeMode, QueryCancelToken, QueryCoordinator, SearchOptions, SearchResult,
    SortColumn, SortOrder, search_volume, search_volume_with_options,
};
use crate::store::{ApplyUsnStats, NO_PARENT, VolumeIndex, cmp_name_ci, has_cased_unicode};
use ntfs_core::{FileRef, MftEntry, UsnChange};
use parking_lot::RwLock;
use rayon::prelude::*;
use std::collections::HashMap;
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

#[derive(Debug, Clone)]
pub struct MultiSearchIds {
    pub hits: Vec<GlobalEntryId>,
    pub total_matches: usize,
    pub elapsed_us: u64,
    pub cancelled: bool,
    pub highlight_terms: Vec<String>,
    pub index_version: u64,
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
        Some(Self {
            frag: frag.to_string(),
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

#[derive(Debug, Clone, Default)]
struct ExclusionState {
    raw: ExclusionRules,
    normalized: Vec<NormalizedExclusion>,
}

impl ExclusionState {
    fn from_rules(raw: ExclusionRules) -> Self {
        let normalized = raw
            .excluded_path_fragments
            .iter()
            .filter_map(|s| NormalizedExclusion::from_raw(s))
            .collect();
        Self { raw, normalized }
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

/// Thread-safe multi-volume search engine coordinating all NTFS drives, watched folders, and EFU lists.
#[derive(Clone, Default)]
pub struct MultiVolumeEngine {
    volumes: Arc<RwLock<Vec<VolumeIndex>>>,
    exclusions: Arc<RwLock<ExclusionState>>,
    coordinator: QueryCoordinator,
    /// Monotonically increasing revision bumped on every index mutation (drives live GUI auto-refresh!).
    index_version: Arc<AtomicU64>,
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
        *guard = ExclusionState::from_rules(rules);
        self.bump_version();
    }

    pub fn exclusions(&self) -> ExclusionRules {
        self.exclusions.read().raw.clone()
    }

    pub fn is_excluded(&self, full_path: &str) -> bool {
        self.exclusions.read().is_excluded(full_path)
    }

    pub fn upsert_volume(&self, index: VolumeIndex) -> usize {
        let mut guard = self.volumes.write();
        let pos = if let Some(pos) = guard
            .iter()
            .position(|v| v.identity().volume_guid == index.identity().volume_guid)
        {
            guard[pos] = index;
            pos
        } else {
            guard.push(index);
            guard.len() - 1
        };
        self.bump_version();
        pos
    }

    pub fn volume_count(&self) -> usize {
        self.volumes.read().len()
    }

    pub fn total_live_entries(&self) -> usize {
        self.volumes.read().iter().map(|v| v.live_len()).sum()
    }

    pub fn statuses(&self) -> Vec<VolumeStatus> {
        self.volumes
            .read()
            .iter()
            .map(|v| VolumeStatus {
                mount_point: v.identity().mount_point.clone(),
                volume_guid: v.identity().volume_guid.clone(),
                label: v.identity().label.clone(),
                live_entries: v.live_len(),
                memory_bytes: v.memory_stats().total_bytes(),
                usn_journal_id: v.usn_journal_id(),
                last_usn: v.last_usn(),
            })
            .collect()
    }

    pub fn with_volume_mut<R>(
        &self,
        mount_point: &str,
        f: impl FnOnce(&mut VolumeIndex) -> R,
    ) -> Option<R> {
        let mut guard = self.volumes.write();
        let vol = guard.iter_mut().find(|v| {
            !is_virtual_volume_guid(&v.identity().volume_guid)
                && v.identity().mount_point.eq_ignore_ascii_case(mount_point)
        })?;
        let r = f(vol);
        self.bump_version();
        Some(r)
    }

    pub fn with_volume_by_guid_mut<R>(
        &self,
        volume_guid: &str,
        f: impl FnOnce(&mut VolumeIndex) -> R,
    ) -> Option<R> {
        let mut guard = self.volumes.write();
        let vol = guard
            .iter_mut()
            .find(|v| v.identity().volume_guid == volume_guid)?;
        let r = f(vol);
        self.bump_version();
        Some(r)
    }

    pub fn with_all_volumes_mut(&self, mut f: impl FnMut(&mut VolumeIndex)) {
        let mut guard = self.volumes.write();
        for vol in guard.iter_mut() {
            f(vol);
        }
        self.bump_version();
    }

    pub fn materialize_row(&self, gid: GlobalEntryId) -> Option<SearchRow> {
        let guard = self.volumes.read();
        let vol = guard.get(gid.volume_idx as usize)?;
        if (gid.entry_id as usize) >= vol.len_slots() {
            return None;
        }
        let hot = vol.hot_entry(gid.entry_id);
        if hot.is_deleted() {
            return None;
        }
        Some(SearchRow {
            name: vol.name_of(gid.entry_id).to_string(),
            parent_path: vol.parent_path(gid.entry_id),
            full_path: vol.full_path(gid.entry_id),
            extension: vol.extension_of(gid.entry_id).to_string(),
            size: vol.size_of(gid.entry_id),
            mtime: vol.mtime_of(gid.entry_id),
            ctime: vol.ctime_of(gid.entry_id),
            is_dir: hot.is_dir(),
            file_attributes: vol.file_attrs_of(gid.entry_id),
        })
    }

    pub fn search_ids(
        &self,
        raw_query: &str,
        options: SearchOptions,
        cancel: &QueryCancelToken,
    ) -> MultiSearchIds {
        let guard = self.volumes.read();
        let excl = self.exclusions.read();
        let ver = self.index_version();
        Self::search_ids_locked(&guard, &excl, ver, raw_query, options, cancel)
    }

    fn search_ids_locked(
        guard: &[VolumeIndex],
        excl: &ExclusionState,
        ver: u64,
        raw_query: &str,
        options: SearchOptions,
        cancel: &QueryCancelToken,
    ) -> MultiSearchIds {
        let started = Instant::now();
        let compiled = CompiledQuery::parse(raw_query);

        if guard.is_empty() {
            return MultiSearchIds {
                hits: Vec::new(),
                total_matches: 0,
                elapsed_us: started.elapsed().as_micros() as u64,
                cancelled: false,
                highlight_terms: compiled.highlight_terms,
                index_version: ver,
            };
        }

        if guard.len() == 1 && excl.is_empty() {
            let res = search_volume_with_options(&guard[0], &compiled, options, cancel);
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
            };
        }

        let (per_vol_query, dupe_mode, highlight_terms) = compiled.into_for_multi_volume();
        let is_default_name_asc =
            options.sort_col == SortColumn::Name && options.sort_order == SortOrder::Asc;

        // Ultra-fast K-way merge fast path for Name Asc without dupe/exclusions (< 0.1 ms across 2.7M items!).
        if is_default_name_asc && dupe_mode == DupeMode::None && excl.is_empty() {
            let need_end = options.limit.map(|l| options.offset.saturating_add(l));
            let per_vol_opts = SearchOptions {
                offset: 0,
                limit: need_end,
                sort_col: SortColumn::Name,
                sort_order: SortOrder::Asc,
                pinyin_enabled: options.pinyin_enabled,
            };

            let mut per_vol_hits: Vec<Vec<u32>> = Vec::with_capacity(guard.len());
            let mut total_matches: usize = 0;

            for vol in guard.iter() {
                if cancel.is_cancelled() {
                    return MultiSearchIds {
                        hits: Vec::new(),
                        total_matches: 0,
                        elapsed_us: started.elapsed().as_micros() as u64,
                        cancelled: true,
                        highlight_terms,
                        index_version: ver,
                    };
                }
                let res = search_volume_with_options(vol, &per_vol_query, per_vol_opts, cancel);
                if res.cancelled {
                    return MultiSearchIds {
                        hits: Vec::new(),
                        total_matches: 0,
                        elapsed_us: started.elapsed().as_micros() as u64,
                        cancelled: true,
                        highlight_terms,
                        index_version: ver,
                    };
                }
                total_matches += res.total_matches;
                per_vol_hits.push(res.hits);
            }

            let target_take = need_end.unwrap_or(total_matches).min(total_matches);
            let out_cap = options.limit.unwrap_or(total_matches).min(total_matches);
            let mut cursors = vec![0usize; per_vol_hits.len()];
            let mut merged = Vec::with_capacity(out_cap);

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
                            let va = &guard[v];
                            let vb = &guard[bv];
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

            return MultiSearchIds {
                hits: merged,
                total_matches,
                elapsed_us: started.elapsed().as_micros() as u64,
                cancelled: false,
                highlight_terms,
                index_version: ver,
            };
        }

        // General multi-volume path.
        let per_vol_opts = SearchOptions {
            offset: 0,
            limit: None,
            sort_col: SortColumn::Name,
            sort_order: SortOrder::Asc,
            pinyin_enabled: options.pinyin_enabled,
        };
        let mut all_hits: Vec<GlobalEntryId> = Vec::new();
        for (v_idx, vol) in guard.iter().enumerate() {
            if cancel.is_cancelled() {
                return MultiSearchIds {
                    hits: Vec::new(),
                    total_matches: 0,
                    elapsed_us: started.elapsed().as_micros() as u64,
                    cancelled: true,
                    highlight_terms,
                    index_version: ver,
                };
            }
            let vol_res = search_volume_with_options(vol, &per_vol_query, per_vol_opts, cancel);
            if vol_res.cancelled {
                return MultiSearchIds {
                    hits: Vec::new(),
                    total_matches: 0,
                    elapsed_us: started.elapsed().as_micros() as u64,
                    cancelled: true,
                    highlight_terms,
                    index_version: ver,
                };
            }
            for eid in vol_res.hits {
                if !excl.is_empty() && excl.is_excluded(&vol.full_path(eid)) {
                    continue;
                }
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
                let mut counts: HashMap<String, u32> = HashMap::with_capacity(all_hits.len());
                for &gid in &all_hits {
                    let key = guard[gid.volume_idx as usize]
                        .name_of(gid.entry_id)
                        .to_lowercase();
                    *counts.entry(key).or_insert(0) += 1;
                }
                all_hits.retain(|&gid| {
                    let key = guard[gid.volume_idx as usize]
                        .name_of(gid.entry_id)
                        .to_lowercase();
                    counts.get(&key).copied().unwrap_or(0) > 1
                });
            }
            DupeMode::Size => {
                let mut counts: HashMap<u64, u32> = HashMap::with_capacity(all_hits.len());
                for &gid in &all_hits {
                    let vol = &guard[gid.volume_idx as usize];
                    let sz = vol.size_of(gid.entry_id);
                    if sz > 0 && !vol.hot_entry(gid.entry_id).is_dir() {
                        *counts.entry(sz).or_insert(0) += 1;
                    }
                }
                all_hits.retain(|&gid| {
                    let vol = &guard[gid.volume_idx as usize];
                    !vol.hot_entry(gid.entry_id).is_dir()
                        && counts.get(&vol.size_of(gid.entry_id)).copied().unwrap_or(0) > 1
                });
            }
            DupeMode::DateModified => {
                let mut counts: HashMap<i64, u32> = HashMap::with_capacity(all_hits.len());
                for &gid in &all_hits {
                    let mt = guard[gid.volume_idx as usize].mtime_of(gid.entry_id);
                    if mt > 0 {
                        *counts.entry(mt).or_insert(0) += 1;
                    }
                }
                all_hits.retain(|&gid| {
                    let mt = guard[gid.volume_idx as usize].mtime_of(gid.entry_id);
                    counts.get(&mt).copied().unwrap_or(0) > 1
                });
            }
        }

        let desc = options.sort_order == SortOrder::Desc;

        // Precompute cached parent paths once per unique `(volume_idx, parent_id)` when sorting by Path,
        // avoiding O(N log N) path reconstructions and string allocations inside the comparator.
        let path_cache: HashMap<(u16, u32), (String, bool)> =
            if options.sort_col == SortColumn::Path {
                let mut cache: HashMap<(u16, u32), (String, bool)> = HashMap::new();
                for &gid in &all_hits {
                    let vol = &guard[gid.volume_idx as usize];
                    let pid = vol.parent_of(gid.entry_id);
                    let key = if pid == NO_PARENT && gid.entry_id == vol.root_entry_id() {
                        (gid.volume_idx, NO_PARENT)
                    } else if pid == NO_PARENT {
                        (gid.volume_idx, u32::MAX - 1)
                    } else {
                        (gid.volume_idx, pid)
                    };
                    cache.entry(key).or_insert_with(|| {
                        let p = vol.parent_path(gid.entry_id);
                        let cu = has_cased_unicode(&p);
                        (p, cu)
                    });
                }
                cache
            } else {
                HashMap::new()
            };

        all_hits.par_sort_unstable_by(|a, b| {
            let va = &guard[a.volume_idx as usize];
            let vb = &guard[b.volume_idx as usize];
            let ha = va.hot_entry(a.entry_id);
            let hb = vb.hot_entry(b.entry_id);

            let cmp = match options.sort_col {
                SortColumn::Name => match hb.is_dir().cmp(&ha.is_dir()) {
                    std::cmp::Ordering::Equal => {
                        let c = cmp_name_ci(
                            va.name_of(a.entry_id),
                            ha.has_cased_unicode(),
                            vb.name_of(b.entry_id),
                            hb.has_cased_unicode(),
                        );
                        if desc { c.reverse() } else { c }
                    }
                    other => other,
                },
                SortColumn::Size => {
                    let c = va.size_of(a.entry_id).cmp(&vb.size_of(b.entry_id));
                    if desc { c.reverse() } else { c }
                }
                SortColumn::DateModified => {
                    let c = va.mtime_of(a.entry_id).cmp(&vb.mtime_of(b.entry_id));
                    if desc { c.reverse() } else { c }
                }
                SortColumn::DateCreated => {
                    let c = va.ctime_of(a.entry_id).cmp(&vb.ctime_of(b.entry_id));
                    if desc { c.reverse() } else { c }
                }
                SortColumn::Extension => {
                    let ea = va.extension_of(a.entry_id);
                    let eb = vb.extension_of(b.entry_id);
                    let c = cmp_name_ci(
                        ea,
                        ha.has_cased_unicode() && has_cased_unicode(ea),
                        eb,
                        hb.has_cased_unicode() && has_cased_unicode(eb),
                    );
                    if desc { c.reverse() } else { c }
                }
                SortColumn::Attributes => {
                    let c = va.file_attrs_of(a.entry_id).cmp(&vb.file_attrs_of(b.entry_id));
                    if desc { c.reverse() } else { c }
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
                    let (pa, ca) = path_cache
                        .get(&ka)
                        .map(|(s, c)| (s.as_str(), *c))
                        .unwrap_or(("", false));
                    let (pb, cb) = path_cache
                        .get(&kb)
                        .map(|(s, c)| (s.as_str(), *c))
                        .unwrap_or(("", false));
                    let c = cmp_name_ci(pa, ca, pb, cb);
                    if desc { c.reverse() } else { c }
                }
            };
            cmp.then_with(|| a.volume_idx.cmp(&b.volume_idx))
                .then_with(|| a.entry_id.cmp(&b.entry_id))
        });

        let total_matches = all_hits.len();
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
        }
    }

    pub fn search_rows(&self, raw_query: &str, options: SearchOptions) -> MultiSearchResult {
        let token = QueryCancelToken::never();
        // Hold a single read guard across both ID search and row materialization so concurrent
        // `compact_and_resort()` or `upsert_volume()` cannot invalidate `GlobalEntryId` slots.
        let guard = self.volumes.read();
        let excl = self.exclusions.read();
        let ver = self.index_version();
        let ids = Self::search_ids_locked(&guard, &excl, ver, raw_query, options, &token);
        let rows = ids
            .hits
            .into_iter()
            .filter_map(|gid| {
                let vol = guard.get(gid.volume_idx as usize)?;
                if (gid.entry_id as usize) >= vol.len_slots() {
                    return None;
                }
                let hot = vol.hot_entry(gid.entry_id);
                if hot.is_deleted() {
                    return None;
                }
                Some(SearchRow {
                    name: vol.name_of(gid.entry_id).to_string(),
                    parent_path: vol.parent_path(gid.entry_id),
                    full_path: vol.full_path(gid.entry_id),
                    extension: vol.extension_of(gid.entry_id).to_string(),
                    size: vol.size_of(gid.entry_id),
                    mtime: vol.mtime_of(gid.entry_id),
                    ctime: vol.ctime_of(gid.entry_id),
                    is_dir: hot.is_dir(),
                    file_attributes: vol.file_attrs_of(gid.entry_id),
                })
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
}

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
}
