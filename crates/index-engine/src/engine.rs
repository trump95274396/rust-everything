use crate::error::Result;
use crate::query::{
    CompiledQuery, DupeMode, QueryCancelToken, QueryCoordinator, SearchOptions, SearchResult,
    SortColumn, SortOrder, search_volume, search_volume_with_options,
};
use crate::store::{ApplyUsnStats, VolumeIndex, cmp_name_ci};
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

impl ExclusionRules {
    pub fn is_empty(&self) -> bool {
        self.excluded_path_fragments.is_empty()
    }

    pub fn is_excluded(&self, full_path: &str) -> bool {
        if self.excluded_path_fragments.is_empty() {
            return false;
        }
        let lower = full_path.to_ascii_lowercase();
        self.excluded_path_fragments.iter().any(|frag| {
            let f = frag.to_ascii_lowercase();
            lower.contains(&f)
                || f.strip_suffix('\\')
                    .is_some_and(|no_slash| lower.ends_with(no_slash))
        })
    }
}

/// Thread-safe multi-volume search engine coordinating all NTFS drives, watched folders, and EFU lists.
#[derive(Clone, Default)]
pub struct MultiVolumeEngine {
    volumes: Arc<RwLock<Vec<VolumeIndex>>>,
    exclusions: Arc<RwLock<ExclusionRules>>,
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
        self.index_version.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn bump_version(&self) -> u64 {
        self.index_version.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn set_exclusions(&self, rules: ExclusionRules) {
        *self.exclusions.write() = rules;
        self.bump_version();
    }

    pub fn upsert_volume(&self, index: VolumeIndex) -> usize {
        let mut guard = self.volumes.write();
        let pos = if let Some(pos) = guard.iter().position(|v| {
            v.identity().volume_guid == index.identity().volume_guid
                || v.identity()
                    .mount_point
                    .eq_ignore_ascii_case(&index.identity().mount_point)
        }) {
            guard[pos] = index;
            pos
        } else {
            guard.push(index);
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
        let vol = guard
            .iter_mut()
            .find(|v| v.identity().mount_point.eq_ignore_ascii_case(mount_point))?;
        let r = f(vol);
        drop(guard);
        self.bump_version();
        Some(r)
    }

    pub fn with_all_volumes_mut(&self, mut f: impl FnMut(&mut VolumeIndex)) {
        let mut guard = self.volumes.write();
        for vol in guard.iter_mut() {
            f(vol);
        }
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
        let started = Instant::now();
        let compiled = CompiledQuery::parse(raw_query);
        let guard = self.volumes.read();
        let excl = self.exclusions.read();
        let ver = self.index_version();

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
                    let c = va
                        .extension_of(a.entry_id)
                        .to_ascii_lowercase()
                        .cmp(&vb.extension_of(b.entry_id).to_ascii_lowercase());
                    if desc { c.reverse() } else { c }
                }
                SortColumn::Attributes => {
                    let c = va.file_attrs_of(a.entry_id).cmp(&vb.file_attrs_of(b.entry_id));
                    if desc { c.reverse() } else { c }
                }
                SortColumn::Path => {
                    let c = va
                        .parent_path(a.entry_id)
                        .to_ascii_lowercase()
                        .cmp(&vb.parent_path(b.entry_id).to_ascii_lowercase());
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
        let ids = self.search_ids(raw_query, options, &token);
        let guard = self.volumes.read();
        let rows = ids
            .hits
            .into_iter()
            .filter_map(|gid| {
                let vol = guard.get(gid.volume_idx as usize)?;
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
