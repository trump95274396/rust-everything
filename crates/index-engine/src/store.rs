use crate::arena::{NameArena, NameLoc};
use crate::error::Result;
use crate::folder_watch::FolderChange;
use crate::pinyin::compute_pinyin_mask;
use crate::time_util::system_time_to_filetime;
use ntfs_core::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FILE_ATTR_HIDDEN, FILE_ATTR_READONLY,
    FILE_ATTR_REPARSE_POINT, FILE_ATTR_SYSTEM, FileRef, MFT_RECORD_ROOT, MftEntry, UsnChange,
    UsnJournalInfo, VolumeIdentity,
};
use parking_lot::Mutex;
use rayon::prelude::*;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

/// Sentinel `entry_id` indicating no parent (volume root or detached orphan).
pub const NO_PARENT: u32 = u32::MAX;
const EMPTY_SLOT: u32 = u32::MAX;
/// Upper bound on dense FRN lookup table length (16M MFT records => 64 MiB max).
const DENSE_FRN_LIMIT: usize = 16 * 1024 * 1024;
/// Maximum directory depth when reconstructing full paths (guards against transient cycles).
const MAX_PATH_DEPTH: usize = 512;

/// Bitmasks inside `HotEntry::meta_pack`.
pub const META_LEN_MASK: u32 = 0x0000_03FF; // 10 bits (0..=1023)
pub const FLAG_IS_DIR: u32 = 1 << 10;
pub const FLAG_IS_ASCII: u32 = 1 << 11;
pub const FLAG_HAS_CASED_UNICODE: u32 = 1 << 12;
pub const FLAG_DELETED: u32 = 1 << 13;
pub const FLAG_HIDDEN: u32 = 1 << 14;
pub const FLAG_SYSTEM: u32 = 1 << 15;
pub const FLAG_READONLY: u32 = 1 << 16;
pub const FLAG_REPARSE: u32 = 1 << 17;
pub const VOLUME_ID_SHIFT: u32 = 24;

/// Tightly packed 8-byte hot search record (SoA hot array).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct HotEntry {
    pub name_loc: NameLoc,
    pub meta_pack: u32,
}

const _: () = assert!(size_of::<HotEntry>() == 8);

impl HotEntry {
    #[inline]
    pub fn new(
        name_loc: NameLoc,
        name_len: u16,
        name: &str,
        is_dir: bool,
        file_attributes: u32,
        volume_id: u8,
    ) -> Self {
        let mut meta = (name_len as u32) & META_LEN_MASK;
        if is_dir {
            meta |= FLAG_IS_DIR;
        }
        if name.is_ascii() {
            meta |= FLAG_IS_ASCII;
        } else if has_cased_unicode(name) {
            meta |= FLAG_HAS_CASED_UNICODE;
        }
        if (file_attributes & FILE_ATTR_HIDDEN) != 0 {
            meta |= FLAG_HIDDEN;
        }
        if (file_attributes & FILE_ATTR_SYSTEM) != 0 {
            meta |= FLAG_SYSTEM;
        }
        if (file_attributes & FILE_ATTR_READONLY) != 0 {
            meta |= FLAG_READONLY;
        }
        if (file_attributes & FILE_ATTR_REPARSE_POINT) != 0 {
            meta |= FLAG_REPARSE;
        }
        meta |= (volume_id as u32) << VOLUME_ID_SHIFT;
        Self {
            name_loc,
            meta_pack: meta,
        }
    }

    #[inline]
    pub const fn name_len(self) -> usize {
        (self.meta_pack & META_LEN_MASK) as usize
    }

    #[inline]
    pub const fn is_dir(self) -> bool {
        (self.meta_pack & FLAG_IS_DIR) != 0
    }

    #[inline]
    pub const fn is_ascii(self) -> bool {
        (self.meta_pack & FLAG_IS_ASCII) != 0
    }

    #[inline]
    pub const fn has_cased_unicode(self) -> bool {
        (self.meta_pack & FLAG_HAS_CASED_UNICODE) != 0
    }

    #[inline]
    pub const fn is_deleted(self) -> bool {
        (self.meta_pack & FLAG_DELETED) != 0
    }

    #[inline]
    pub const fn volume_id(self) -> u8 {
        (self.meta_pack >> VOLUME_ID_SHIFT) as u8
    }

    #[inline]
    pub fn set_deleted(&mut self) {
        self.meta_pack |= FLAG_DELETED;
    }

    #[inline]
    pub fn update_file_attributes(&mut self, file_attributes: u32) {
        self.meta_pack &= !(FLAG_HIDDEN | FLAG_SYSTEM | FLAG_READONLY | FLAG_REPARSE);
        if (file_attributes & FILE_ATTR_HIDDEN) != 0 {
            self.meta_pack |= FLAG_HIDDEN;
        }
        if (file_attributes & FILE_ATTR_SYSTEM) != 0 {
            self.meta_pack |= FLAG_SYSTEM;
        }
        if (file_attributes & FILE_ATTR_READONLY) != 0 {
            self.meta_pack |= FLAG_READONLY;
        }
        if (file_attributes & FILE_ATTR_REPARSE_POINT) != 0 {
            self.meta_pack |= FLAG_REPARSE;
        }
    }
}

/// Returns true only when `s` contains non-ASCII characters whose Unicode lowercasing differs from themselves
/// (including uppercase and titlecase scalars such as `ῌ` U+1FCC -> U+1FC3).
#[inline]
pub fn has_cased_unicode(s: &str) -> bool {
    s.chars()
        .any(|c| !c.is_ascii() && c.to_lowercase().ne(std::iter::once(c)))
}

/// Formats Windows `FILE_ATTRIBUTE_*` bitmask into compact Everything letters (e.g. `DRHSA`).
pub fn format_attributes(attrs: u32) -> String {
    let mut s = String::with_capacity(6);
    if (attrs & FILE_ATTR_DIRECTORY) != 0 {
        s.push('D');
    }
    if (attrs & FILE_ATTR_READONLY) != 0 {
        s.push('R');
    }
    if (attrs & FILE_ATTR_HIDDEN) != 0 {
        s.push('H');
    }
    if (attrs & FILE_ATTR_SYSTEM) != 0 {
        s.push('S');
    }
    if (attrs & FILE_ATTR_ARCHIVE) != 0 {
        s.push('A');
    }
    if (attrs & FILE_ATTR_REPARSE_POINT) != 0 {
        s.push('L');
    }
    s
}

/// Zero-allocation case-insensitive filename comparison matching Everything's primary sort order.
#[inline]
pub fn cmp_name_ci(a: &str, a_cased_unicode: bool, b: &str, b_cased_unicode: bool) -> Ordering {
    if !a_cased_unicode && !b_cased_unicode {
        let ab = a.as_bytes();
        let bb = b.as_bytes();
        let min_len = ab.len().min(bb.len());
        for i in 0..min_len {
            let ca = ab[i].to_ascii_lowercase();
            let cb = bb[i].to_ascii_lowercase();
            if ca != cb {
                return ca.cmp(&cb);
            }
        }
        ab.len().cmp(&bb.len())
    } else {
        let mut ia = a.chars().flat_map(|c| c.to_lowercase());
        let mut ib = b.chars().flat_map(|c| c.to_lowercase());
        loop {
            match (ia.next(), ib.next()) {
                (Some(ca), Some(cb)) => {
                    if ca != cb {
                        return ca.cmp(&cb);
                    }
                }
                (None, Some(_)) => return Ordering::Less,
                (Some(_), None) => return Ordering::Greater,
                (None, None) => return Ordering::Equal,
            }
        }
    }
}

/// Dense-first FRN record_index -> entry_id lookup with multi-hardlink overflow.
#[derive(Debug, Clone, Default)]
pub struct FrnLookup {
    primary: Vec<u32>,
    sparse: HashMap<u32, u32>,
    overflow: HashMap<u32, Vec<u32>>,
}

impl FrnLookup {
    pub fn with_max_record(max_record_index: u32) -> Self {
        let cap = (max_record_index as usize + 1).min(DENSE_FRN_LIMIT);
        Self {
            primary: vec![EMPTY_SLOT; cap],
            sparse: HashMap::new(),
            overflow: HashMap::new(),
        }
    }

    pub fn insert(&mut self, record_index: u32, entry_id: u32) {
        let idx = record_index as usize;
        if idx < DENSE_FRN_LIMIT && idx <= self.primary.len().saturating_add(65_536) {
            if idx >= self.primary.len() {
                let old_len = self.primary.len();
                let new_cap = (idx + 1).min(DENSE_FRN_LIMIT);
                self.primary.resize(new_cap, EMPTY_SLOT);
                // Migrate any previously sparse keys that now fall within the expanded dense table.
                if !self.sparse.is_empty() {
                    let mut to_migrate: Vec<(u32, u32)> = Vec::new();
                    for (&k, &v) in &self.sparse {
                        let ku = k as usize;
                        if ku >= old_len && ku < new_cap {
                            to_migrate.push((k, v));
                        }
                    }
                    for (k, v) in to_migrate {
                        self.sparse.remove(&k);
                        self.primary[k as usize] = v;
                    }
                }
            }
            if self.primary[idx] == EMPTY_SLOT {
                self.primary[idx] = entry_id;
            } else if self.primary[idx] != entry_id {
                let extra = self.overflow.entry(record_index).or_default();
                if !extra.contains(&entry_id) {
                    extra.push(entry_id);
                }
            }
        } else {
            match self.sparse.entry(record_index) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert(entry_id);
                }
                std::collections::hash_map::Entry::Occupied(o) => {
                    if *o.get() != entry_id {
                        let extra = self.overflow.entry(record_index).or_default();
                        if !extra.contains(&entry_id) {
                            extra.push(entry_id);
                        }
                    }
                }
            }
        }
    }

    pub fn remove(&mut self, record_index: u32, entry_id: u32) {
        let idx = record_index as usize;
        if idx < self.primary.len() {
            if self.primary[idx] == entry_id {
                if let Some(extra) = self.overflow.get_mut(&record_index) {
                    if let Some(promoted) = extra.pop() {
                        self.primary[idx] = promoted;
                        if extra.is_empty() {
                            self.overflow.remove(&record_index);
                        }
                    } else {
                        self.primary[idx] = EMPTY_SLOT;
                        self.overflow.remove(&record_index);
                    }
                } else {
                    self.primary[idx] = EMPTY_SLOT;
                }
                return;
            }
        } else if self.sparse.get(&record_index) == Some(&entry_id) {
            if let Some(extra) = self.overflow.get_mut(&record_index) {
                if let Some(promoted) = extra.pop() {
                    self.sparse.insert(record_index, promoted);
                    if extra.is_empty() {
                        self.overflow.remove(&record_index);
                    }
                } else {
                    self.sparse.remove(&record_index);
                    self.overflow.remove(&record_index);
                }
            } else {
                self.sparse.remove(&record_index);
            }
            return;
        }

        if let Some(extra) = self.overflow.get_mut(&record_index) {
            extra.retain(|&id| id != entry_id);
            if extra.is_empty() {
                self.overflow.remove(&record_index);
            }
        }
    }

    pub fn get_all(&self, record_index: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let idx = record_index as usize;
        if idx < self.primary.len() {
            let p = self.primary[idx];
            if p != EMPTY_SLOT {
                out.push(p);
            }
        } else if let Some(&p) = self.sparse.get(&record_index) {
            out.push(p);
        }
        if let Some(extra) = self.overflow.get(&record_index) {
            out.extend_from_slice(extra);
        }
        out
    }

    #[inline]
    pub fn get_primary(&self, record_index: u32) -> Option<u32> {
        let idx = record_index as usize;
        if idx < self.primary.len() {
            let p = self.primary[idx];
            (p != EMPTY_SLOT).then_some(p)
        } else {
            self.sparse.get(&record_index).copied()
        }
    }

    pub fn memory_bytes(&self) -> usize {
        self.primary.capacity() * size_of::<u32>()
            + self.sparse.capacity() * (size_of::<u32>() * 2 + 8)
            + self.overflow.capacity() * (size_of::<u32>() + size_of::<Vec<u32>>() + 8)
    }
}

/// Diagnostic breakdown of in-memory footprint.
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexMemoryStats {
    pub live_entries: usize,
    pub total_slots: usize,
    pub deleted_slots: usize,
    pub arena_used_bytes: usize,
    pub arena_alloc_bytes: usize,
    pub hot_bytes: usize,
    pub cold_bytes: usize,
    pub frn_lookup_bytes: usize,
}

impl IndexMemoryStats {
    pub fn total_bytes(&self) -> usize {
        self.arena_alloc_bytes + self.hot_bytes + self.cold_bytes + self.frn_lookup_bytes
    }

    pub fn bytes_per_live_entry(&self) -> f64 {
        if self.live_entries == 0 {
            0.0
        } else {
            self.total_bytes() as f64 / self.live_entries as f64
        }
    }
}

/// Summary of applying a batch of USN changes.
#[derive(Debug, Clone, Copy, Default)]
pub struct ApplyUsnStats {
    pub created: usize,
    pub deleted: usize,
    pub renamed: usize,
    pub metadata_updated: usize,
    pub hardlink_sync_requested: usize,
    pub compacted: bool,
}

/// Immutable bitset marking excluded entry slots for a single `VolumeIndex`.
#[derive(Debug, Clone)]
pub(crate) struct ExclusionBitmap {
    pub(crate) rules_gen: u64,
    pub(crate) evaluated_len: usize,
    pub(crate) bits: Vec<u64>,
}

impl ExclusionBitmap {
    #[inline]
    pub(crate) fn is_excluded(&self, entry_id: u32) -> bool {
        let idx = entry_id as usize;
        if idx >= self.evaluated_len {
            return false;
        }
        let word = idx >> 6;
        let bit = 1u64 << (idx & 63);
        (self.bits[word] & bit) != 0
    }
}

/// Per-volume memoized exclusion bitmap cache slot; resets to empty on `Clone`.
#[derive(Debug, Default)]
pub(crate) struct ExclusionCacheSlot(pub(crate) Mutex<Option<Arc<ExclusionBitmap>>>);

impl Clone for ExclusionCacheSlot {
    fn clone(&self) -> Self {
        Self(Mutex::new(None))
    }
}

impl ExclusionCacheSlot {
    #[inline]
    pub(crate) fn clear(&self) {
        *self.0.lock() = None;
    }
}

/// Rank-Select sparse storage for 64-bit Pinyin bloom masks.
///
/// Pure ASCII entries consume only 1 bit (`0.125 B/entry` vs `8 B/entry`), while dynamic mutations
/// between compactions land in a tiny `overrides` map.
#[derive(Debug, Clone, Default)]
pub struct SparsePinyinMasks {
    bit_len: usize,
    present_bits: Vec<u64>,
    rank_prefix: Vec<u32>,
    masks: Vec<u64>,
    overrides: HashMap<u32, u64>,
}

impl SparsePinyinMasks {
    pub fn from_dense_masks(iter: impl ExactSizeIterator<Item = u64>) -> Self {
        let bit_len = iter.len();
        let word_count = bit_len.div_ceil(64);
        let mut present_bits = vec![0u64; word_count];
        let mut rank_prefix = Vec::with_capacity(word_count + 1);
        let mut masks = Vec::new();
        let mut running: u32 = 0;

        for (i, m) in iter.enumerate() {
            if (i & 63) == 0 {
                rank_prefix.push(running);
            }
            if m != 0 {
                present_bits[i >> 6] |= 1u64 << (i & 63);
                masks.push(m);
                running += 1;
            }
        }
        if rank_prefix.len() <= word_count {
            rank_prefix.push(running);
        }
        Self {
            bit_len,
            present_bits,
            rank_prefix,
            masks,
            overrides: HashMap::new(),
        }
    }

    pub fn from_sparse_sorted(bit_len: usize, non_zero_pairs: Vec<(u32, u64)>) -> Self {
        let word_count = bit_len.div_ceil(64);
        let mut present_bits = vec![0u64; word_count];
        let mut masks = Vec::with_capacity(non_zero_pairs.len());
        for (idx, mask) in non_zero_pairs {
            if mask != 0 && (idx as usize) < bit_len {
                let i = idx as usize;
                present_bits[i >> 6] |= 1u64 << (i & 63);
                masks.push(mask);
            }
        }
        let mut rank_prefix = Vec::with_capacity(word_count + 1);
        let mut running: u32 = 0;
        for &w in &present_bits {
            rank_prefix.push(running);
            running += w.count_ones();
        }
        rank_prefix.push(running);
        Self {
            bit_len,
            present_bits,
            rank_prefix,
            masks,
            overrides: HashMap::new(),
        }
    }

    #[inline]
    pub fn get(&self, entry_id: u32) -> u64 {
        if !self.overrides.is_empty()
            && let Some(&m) = self.overrides.get(&entry_id)
        {
            return m;
        }
        let idx = entry_id as usize;
        if idx >= self.bit_len {
            return 0;
        }
        let word_idx = idx >> 6;
        let bit = idx & 63;
        let word = self.present_bits[word_idx];
        if (word & (1u64 << bit)) == 0 {
            return 0;
        }
        let before_mask = if bit == 0 { 0 } else { (1u64 << bit) - 1 };
        let rank = self.rank_prefix[word_idx] + (word & before_mask).count_ones();
        self.masks[rank as usize]
    }

    #[inline]
    pub fn set(&mut self, entry_id: u32, mask: u64) {
        if self.get(entry_id) == mask {
            return;
        }
        self.overrides.insert(entry_id, mask);
    }

    #[inline]
    pub fn clear_entry(&mut self, entry_id: u32) {
        if self.get(entry_id) != 0 {
            self.overrides.insert(entry_id, 0);
        }
    }

    pub fn heap_bytes(&self) -> usize {
        self.present_bits.capacity() * size_of::<u64>()
            + self.rank_prefix.capacity() * size_of::<u32>()
            + self.masks.capacity() * size_of::<u64>()
            + self.overrides.capacity() * (size_of::<u32>() + size_of::<u64>() + 8)
    }

    #[inline]
    pub fn is_built_for(&self, len: usize) -> bool {
        self.bit_len <= len && (self.bit_len > 0 || len == 0)
    }
}

/// Compact SoA in-memory index for a single NTFS volume (with O(N) recursive folder sizes, ctimes, and depths).
#[derive(Debug, Clone)]
pub struct VolumeIndex {
    pub(crate) identity: VolumeIdentity,
    pub(crate) volume_id: u8,
    pub(crate) usn_journal_id: Option<u64>,
    pub(crate) last_usn: Option<i64>,

    pub(crate) arena: NameArena,
    /// Hot search array (8 bytes/entry).
    pub(crate) hot: Vec<HotEntry>,
    /// Cold parent entry ID (`NO_PARENT` for volume root or detached orphan).
    pub(crate) parents: Vec<u32>,
    /// Cold 32-bit MFT record index.
    pub(crate) frn_records: Vec<u32>,
    /// Cold 16-bit MFT sequence number.
    pub(crate) frn_seqs: Vec<u16>,
    /// Logical file size for files, or recursive folder total size for directories!
    pub(crate) sizes: Vec<u64>,
    /// Last-modified timestamp (Windows FILETIME).
    pub(crate) mtimes: Vec<i64>,
    /// Creation timestamp (Windows FILETIME).
    pub(crate) ctimes: Vec<i64>,
    /// Full Win32 `FILE_ATTRIBUTE_*` bitmask.
    pub(crate) file_attrs: Vec<u32>,
    /// Direct child count for directories (0 for files and empty folders).
    pub(crate) child_counts: Vec<u32>,
    /// Nesting depth from drive root (`root` = 0, direct child of `C:\` = 1).
    pub(crate) depths: Vec<u16>,
    /// Sparse Rank-Select 64-bit Pinyin bloom masks (1 bit/entry for pure ASCII filenames).
    pub(crate) pinyin_masks: SparsePinyinMasks,

    pub(crate) root_entry_id: u32,
    pub(crate) sorted_prefix_len: usize,
    pub(crate) dirty_sorted_ids: HashSet<u32>,
    pub(crate) deleted_count: usize,
    pub(crate) frn_lookup: FrnLookup,
    /// Monotonic epoch bumped on every `compact_and_resort()` so external `entry_id` caches detect reordering.
    pub(crate) compaction_epoch: u64,
    /// Memoized exclusion bitmap (derived in-memory state, excluded from snapshots).
    pub(crate) exclusion_cache: ExclusionCacheSlot,
}

impl VolumeIndex {
    /// Builds a compacted, pre-sorted `VolumeIndex` in a single pass (no post-build duplicate resort).
    pub fn from_mft_entries(
        identity: VolumeIdentity,
        usn_anchor: Option<UsnJournalInfo>,
        mut entries: Vec<MftEntry>,
        volume_id: u8,
    ) -> Result<Self> {
        let mut has_root = false;
        for e in &entries {
            if e.file_ref.record_index() == MFT_RECORD_ROOT {
                has_root = true;
                break;
            }
        }
        if !has_root {
            entries.push(MftEntry {
                file_ref: FileRef::new(MFT_RECORD_ROOT, MFT_RECORD_ROOT as u16),
                parent_ref: FileRef::new(MFT_RECORD_ROOT, MFT_RECORD_ROOT as u16),
                name: identity.mount_point.clone(),
                is_dir: true,
                file_attributes: FILE_ATTR_DIRECTORY,
                size: 0,
                mtime: 0,
                ctime: 0,
            });
        }

        let n = entries.len();
        // Precompute sort metadata once and sort a compact permutation BEFORE allocating Arena/SoA!
        let mut sort_keys: Vec<(bool, bool, u32)> = entries
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let is_root = e.file_ref.record_index() == MFT_RECORD_ROOT;
                let name = if is_root {
                    identity.mount_point.as_str()
                } else {
                    e.name.as_str()
                };
                let is_dir = e.is_dir || is_root;
                let cu = has_cased_unicode(name);
                (is_dir, cu, i as u32)
            })
            .collect();

        let mount_ref = identity.mount_point.as_str();
        sort_keys.par_sort_unstable_by(|&(da, cua, ia), &(db, cub, ib)| {
            match db.cmp(&da) {
                Ordering::Equal => {
                    let ea = &entries[ia as usize];
                    let eb = &entries[ib as usize];
                    let na = if ea.file_ref.record_index() == MFT_RECORD_ROOT {
                        mount_ref
                    } else {
                        ea.name.as_str()
                    };
                    let nb = if eb.file_ref.record_index() == MFT_RECORD_ROOT {
                        mount_ref
                    } else {
                        eb.name.as_str()
                    };
                    cmp_name_ci(na, cua, nb, cub).then_with(|| ia.cmp(&ib))
                }
                other => other,
            }
        });

        let estimated_arena = n.saturating_mul(24);
        let mut arena = NameArena::with_capacity_bytes(estimated_arena);
        let mut hot = Vec::with_capacity(n);
        let mut parents_frn: Vec<u64> = Vec::with_capacity(n);
        let mut frn_records = Vec::with_capacity(n);
        let mut frn_seqs = Vec::with_capacity(n);
        let mut sizes = Vec::with_capacity(n);
        let mut mtimes = Vec::with_capacity(n);
        let mut ctimes = Vec::with_capacity(n);
        let mut file_attrs = Vec::with_capacity(n);
        let mut pinyin_non_zero: Vec<(u32, u64)> = Vec::new();
        let mut max_record_idx: u32 = MFT_RECORD_ROOT as u32;

        for (new_idx, &(is_dir, _, orig_idx)) in sort_keys.iter().enumerate() {
            let e = &entries[orig_idx as usize];
            let rec_idx = e.file_ref.record_index();
            let rec_u32 = rec_idx as u32;
            if rec_u32 > max_record_idx && (rec_u32 as usize) < DENSE_FRN_LIMIT {
                max_record_idx = rec_u32;
            }
            let is_root = rec_idx == MFT_RECORD_ROOT;
            let name_ref = if is_root {
                identity.mount_point.as_str()
            } else {
                e.name.as_str()
            };
            let (loc, len) = arena.push(name_ref)?;
            let attrs = e.file_attributes | if is_dir { FILE_ATTR_DIRECTORY } else { 0 };
            let h = HotEntry::new(loc, len, name_ref, is_dir, attrs, volume_id);
            if !h.is_ascii() {
                let pm = compute_pinyin_mask(name_ref);
                if pm != 0 {
                    pinyin_non_zero.push((new_idx as u32, pm));
                }
            }
            hot.push(h);
            parents_frn.push(if is_root {
                u64::MAX
            } else {
                e.parent_ref.record_index()
            });
            frn_records.push(rec_u32);
            frn_seqs.push(e.file_ref.sequence_number());
            sizes.push(if is_dir { 0 } else { e.size });
            mtimes.push(e.mtime);
            ctimes.push(e.ctime);
            file_attrs.push(attrs);
        }
        drop(sort_keys);
        drop(entries);
        arena.shrink_to_fit();

        let mut frn_lookup = FrnLookup::with_max_record(max_record_idx);
        let mut root_entry_id = NO_PARENT;
        for (idx, (&rec, &h)) in frn_records.iter().zip(hot.iter()).enumerate() {
            let id = idx as u32;
            frn_lookup.insert(rec, id);
            if rec as u64 == MFT_RECORD_ROOT && h.is_dir() {
                root_entry_id = id;
            }
        }

        let mut parents = Vec::with_capacity(n);
        for (idx, &p_frn) in parents_frn.iter().enumerate() {
            if p_frn == u64::MAX || idx as u32 == root_entry_id {
                parents.push(NO_PARENT);
            } else {
                let resolved = frn_lookup
                    .get_all(p_frn as u32)
                    .into_iter()
                    .find(|&cand| hot[cand as usize].is_dir())
                    .unwrap_or(NO_PARENT);
                parents.push(resolved);
            }
        }

        let mut index = Self {
            identity,
            volume_id,
            usn_journal_id: usn_anchor.map(|j| j.usn_journal_id),
            last_usn: usn_anchor.map(|j| j.next_usn),
            arena,
            hot,
            parents,
            frn_records,
            frn_seqs,
            sizes,
            mtimes,
            ctimes,
            file_attrs,
            child_counts: vec![0; n],
            depths: vec![0; n],
            pinyin_masks: SparsePinyinMasks::from_sparse_sorted(n, pinyin_non_zero),
            root_entry_id,
            sorted_prefix_len: n,
            dirty_sorted_ids: HashSet::new(),
            deleted_count: 0,
            frn_lookup,
            compaction_epoch: 1,
            exclusion_cache: ExclusionCacheSlot::default(),
        };

        index.recompute_dir_aggregates();
        Ok(index)
    }

    #[inline]
    pub fn needs_compaction(&self) -> bool {
        self.deleted_count > 0
            || !self.dirty_sorted_ids.is_empty()
            || self.sorted_prefix_len != self.hot.len()
    }

    pub fn identity(&self) -> &VolumeIdentity {
        &self.identity
    }

    #[inline]
    pub fn volume_id(&self) -> u8 {
        self.volume_id
    }

    pub fn set_volume_id(&mut self, id: u8) {
        if self.volume_id == id {
            return;
        }
        self.volume_id = id;
        let packed = (id as u32) << VOLUME_ID_SHIFT;
        for h in &mut self.hot {
            h.meta_pack = (h.meta_pack & 0x00FF_FFFF) | packed;
        }
    }

    #[inline]
    pub fn compaction_epoch(&self) -> u64 {
        self.compaction_epoch
    }

    /// Ensures `compaction_epoch` is strictly greater than `prev_epoch` when replacing a volume slot.
    #[inline]
    pub fn advance_compaction_epoch_past(&mut self, prev_epoch: u64) {
        if self.compaction_epoch <= prev_epoch {
            self.compaction_epoch = prev_epoch.wrapping_add(1).max(1);
        }
    }

    #[inline]
    pub(crate) fn pinyin_mask_of(&self, entry_id: u32) -> u64 {
        self.pinyin_masks.get(entry_id)
    }

    pub(crate) fn rebuild_pinyin_masks(&mut self) {
        let hot = &self.hot;
        let arena = &self.arena;
        let pairs: Vec<(u32, u64)> = if hot.len() >= 65_536 {
            hot.par_iter()
                .enumerate()
                .filter_map(|(i, h)| {
                    if h.is_deleted() || h.is_ascii() {
                        None
                    } else {
                        let m = compute_pinyin_mask(arena.get_str(h.name_loc, h.name_len()));
                        (m != 0).then_some((i as u32, m))
                    }
                })
                .collect()
        } else {
            hot.iter()
                .enumerate()
                .filter_map(|(i, h)| {
                    if h.is_deleted() || h.is_ascii() {
                        None
                    } else {
                        let m = compute_pinyin_mask(arena.get_str(h.name_loc, h.name_len()));
                        (m != 0).then_some((i as u32, m))
                    }
                })
                .collect()
        };
        self.pinyin_masks = SparsePinyinMasks::from_sparse_sorted(hot.len(), pairs);
    }

    pub fn usn_journal_id(&self) -> Option<u64> {
        self.usn_journal_id
    }

    pub fn last_usn(&self) -> Option<i64> {
        self.last_usn
    }

    pub fn set_usn_cursor(&mut self, journal_id: Option<u64>, last_usn: Option<i64>) {
        self.usn_journal_id = journal_id;
        self.last_usn = last_usn;
    }

    #[inline]
    pub fn len_slots(&self) -> usize {
        self.hot.len()
    }

    #[inline]
    pub fn live_len(&self) -> usize {
        self.hot.len().saturating_sub(self.deleted_count)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.live_len() == 0
    }

    #[inline]
    pub fn root_entry_id(&self) -> u32 {
        self.root_entry_id
    }

    /// Returns `true` for the synthetic multi-root container root (e.g. multi-drive/UNC EFU
    /// with `mount_point == ""`), which exists for tree invariants but must not appear as a search hit.
    #[inline]
    pub(crate) fn is_virtual_container_root(&self, entry_id: u32) -> bool {
        entry_id == self.root_entry_id && self.identity.mount_point.is_empty()
    }

    #[inline]
    pub fn hot_entry(&self, entry_id: u32) -> HotEntry {
        self.hot[entry_id as usize]
    }

    #[inline]
    pub fn name_of(&self, entry_id: u32) -> &str {
        let h = self.hot[entry_id as usize];
        self.arena.get_str(h.name_loc, h.name_len())
    }

    #[inline]
    pub fn name_bytes_of(&self, entry_id: u32) -> &[u8] {
        let h = self.hot[entry_id as usize];
        self.arena.get_bytes(h.name_loc, h.name_len())
    }

    #[inline]
    pub fn extension_of(&self, entry_id: u32) -> &str {
        let h = self.hot[entry_id as usize];
        if h.is_dir() {
            return "";
        }
        let name = self.arena.get_str(h.name_loc, h.name_len());
        match name.rfind('.') {
            Some(dot) if dot > 0 && dot + 1 < name.len() => &name[dot + 1..],
            _ => "",
        }
    }

    #[inline]
    pub fn parent_of(&self, entry_id: u32) -> u32 {
        self.parents[entry_id as usize]
    }

    /// Returns file byte size for files, and recursive folder total size for directories!
    #[inline]
    pub fn size_of(&self, entry_id: u32) -> u64 {
        self.sizes[entry_id as usize]
    }

    #[inline]
    pub fn mtime_of(&self, entry_id: u32) -> i64 {
        self.mtimes[entry_id as usize]
    }

    #[inline]
    pub fn ctime_of(&self, entry_id: u32) -> i64 {
        self.ctimes[entry_id as usize]
    }

    #[inline]
    pub fn file_attrs_of(&self, entry_id: u32) -> u32 {
        self.file_attrs[entry_id as usize]
    }

    #[inline]
    pub fn child_count_of(&self, entry_id: u32) -> u32 {
        self.child_counts[entry_id as usize]
    }

    #[inline]
    pub fn depth_of(&self, entry_id: u32) -> u16 {
        self.depths[entry_id as usize]
    }

    #[inline]
    pub fn file_ref_of(&self, entry_id: u32) -> FileRef {
        FileRef::new(
            self.frn_records[entry_id as usize] as u64,
            self.frn_seqs[entry_id as usize],
        )
    }

    pub fn full_path(&self, entry_id: u32) -> String {
        let mut out = String::new();
        self.write_full_path(entry_id, &mut out);
        out
    }

    pub fn write_full_path(&self, entry_id: u32, out: &mut String) {
        out.clear();
        if entry_id == self.root_entry_id {
            out.push_str(&self.identity.mount_point);
            return;
        }

        let mut stack_parts = [""; 32];
        let mut stack_len = 0usize;
        let mut heap_parts: Vec<&str> = Vec::new();
        let mut cur = entry_id;
        let mut reached_root = false;

        for _ in 0..MAX_PATH_DEPTH {
            if cur == NO_PARENT || (cur as usize) >= self.hot.len() {
                break;
            }
            if cur == self.root_entry_id {
                reached_root = true;
                break;
            }
            let seg = self.name_of(cur);
            if heap_parts.is_empty() {
                if stack_len < stack_parts.len() {
                    stack_parts[stack_len] = seg;
                    stack_len += 1;
                } else {
                    heap_parts.reserve(48);
                    heap_parts.extend_from_slice(&stack_parts[..stack_len]);
                    heap_parts.push(seg);
                }
            } else {
                heap_parts.push(seg);
            }
            let next = self.parents[cur as usize];
            if next == cur {
                break;
            }
            cur = next;
        }

        let parts: &[&str] = if heap_parts.is_empty() {
            &stack_parts[..stack_len]
        } else {
            heap_parts.as_slice()
        };

        if !self.identity.mount_point.is_empty() {
            out.push_str(&self.identity.mount_point);
            if !reached_root {
                out.push_str(r"\<orphan>");
            }
            for part in parts.iter().rev() {
                out.push('\\');
                out.push_str(part);
            }
        } else {
            // Multi-root container (e.g. multi-drive / mixed-UNC EFU): top-level segment carries its own root prefix.
            let mut first = true;
            if !reached_root {
                out.push_str("<orphan>");
                first = false;
            }
            for part in parts.iter().rev() {
                if !first {
                    out.push('\\');
                }
                out.push_str(part);
                first = false;
            }
        }
    }

    pub fn write_parent_path(&self, entry_id: u32, out: &mut String) {
        out.clear();
        let p = self.parents[entry_id as usize];
        if p == NO_PARENT {
            if entry_id == self.root_entry_id {
            } else if self.identity.mount_point.is_empty() {
                out.push_str("<orphan>");
            } else {
                out.push_str(&self.identity.mount_point);
                out.push_str(r"\<orphan>");
            }
        } else {
            self.write_full_path(p, out);
        }
    }

    pub fn parent_path(&self, entry_id: u32) -> String {
        let mut out = String::new();
        self.write_parent_path(entry_id, &mut out);
        out
    }

    #[inline]
    pub fn cmp_entries(&self, a: u32, b: u32) -> Ordering {
        let ha = self.hot[a as usize];
        let hb = self.hot[b as usize];
        match hb.is_dir().cmp(&ha.is_dir()) {
            Ordering::Equal => {
                let na = self.arena.get_str(ha.name_loc, ha.name_len());
                let nb = self.arena.get_str(hb.name_loc, hb.name_len());
                cmp_name_ci(na, ha.has_cased_unicode(), nb, hb.has_cased_unicode())
                    .then_with(|| a.cmp(&b))
            }
            other => other,
        }
    }

    /// Recomputes `child_counts`, recursive `folder_sizes` (stored in `sizes[dir_id]`), and `depths` in O(N).
    pub fn recompute_dir_aggregates(&mut self) {
        let n = self.hot.len();
        self.child_counts.clear();
        self.child_counts.resize(n, 0);
        self.depths.clear();
        self.depths.resize(n, 0);

        // Zero folder sizes while preserving file sizes, and count direct children + pending subdirs.
        let mut pending_subdirs = vec![0u32; n];
        for i in 0..n {
            if self.hot[i].is_dir() {
                self.sizes[i] = 0;
            }
        }

        for i in 0..n {
            if self.hot[i].is_deleted() {
                continue;
            }
            let p = self.parents[i];
            if p != NO_PARENT
                && (p as usize) < n
                && p != i as u32
                && !self.hot[p as usize].is_deleted()
            {
                self.child_counts[p as usize] = self.child_counts[p as usize].saturating_add(1);
                if self.hot[i].is_dir() {
                    pending_subdirs[p as usize] = pending_subdirs[p as usize].saturating_add(1);
                } else {
                    self.sizes[p as usize] = self.sizes[p as usize].saturating_add(self.sizes[i]);
                }
            }
        }

        // Bottom-up Kahn topological fold from leaf directories to root.
        let mut queue: VecDeque<u32> = VecDeque::new();
        for i in 0..n {
            if !self.hot[i].is_deleted() && self.hot[i].is_dir() && pending_subdirs[i] == 0 {
                queue.push_back(i as u32);
            }
        }
        while let Some(dir_id) = queue.pop_front() {
            let p = self.parents[dir_id as usize];
            if p != NO_PARENT
                && (p as usize) < n
                && p != dir_id
                && !self.hot[p as usize].is_deleted()
            {
                self.sizes[p as usize] =
                    self.sizes[p as usize].saturating_add(self.sizes[dir_id as usize]);
                let rem = &mut pending_subdirs[p as usize];
                if *rem > 0 {
                    *rem -= 1;
                    if *rem == 0 {
                        queue.push_back(p);
                    }
                }
            }
        }

        self.recompute_depths();
    }

    /// Recomputes `depths` for all live entries in O(N) via memoized parent-chain walk.
    pub(crate) fn recompute_depths(&mut self) {
        let n = self.hot.len();
        const UNSET_DEPTH: u16 = u16::MAX;
        self.depths.clear();
        self.depths.resize(n, UNSET_DEPTH);
        if self.root_entry_id != NO_PARENT && (self.root_entry_id as usize) < n {
            self.depths[self.root_entry_id as usize] = 0;
        }
        let mut chain: Vec<u32> = Vec::with_capacity(32);
        for i in 0..n {
            if self.hot[i].is_deleted() || self.depths[i] != UNSET_DEPTH {
                continue;
            }
            chain.clear();
            let mut cur = i as u32;
            let base_depth = loop {
                if cur == NO_PARENT || (cur as usize) >= n || self.hot[cur as usize].is_deleted() {
                    break 0u16;
                }
                let d = self.depths[cur as usize];
                if d != UNSET_DEPTH {
                    break d;
                }
                if chain.len() >= MAX_PATH_DEPTH || chain.contains(&cur) {
                    break 0u16;
                }
                chain.push(cur);
                cur = self.parents[cur as usize];
            };
            let mut d = base_depth;
            for &node in chain.iter().rev() {
                d = d.saturating_add(1);
                self.depths[node as usize] = d;
            }
        }
        for d in &mut self.depths {
            if *d == UNSET_DEPTH {
                *d = 0;
            }
        }
    }

    fn propagate_size_add(&mut self, start_parent: u32, delta: u64, skip_node: Option<u32>) {
        if delta == 0 {
            return;
        }
        self.propagate_size_inner(start_parent, delta, true, skip_node);
    }

    fn propagate_size_sub(&mut self, start_parent: u32, delta: u64, skip_node: Option<u32>) {
        if delta == 0 {
            return;
        }
        self.propagate_size_inner(start_parent, delta, false, skip_node);
    }

    fn propagate_size_inner(
        &mut self,
        start_parent: u32,
        delta: u64,
        is_add: bool,
        skip_node: Option<u32>,
    ) {
        let mut cur = start_parent;
        let mut visited: Vec<u32> = Vec::with_capacity(16);
        if let Some(skip) = skip_node {
            visited.push(skip);
        }
        for _ in 0..MAX_PATH_DEPTH {
            if cur == NO_PARENT || (cur as usize) >= self.hot.len() {
                break;
            }
            if self.hot[cur as usize].is_deleted() || visited.contains(&cur) {
                break;
            }
            visited.push(cur);
            let sz = &mut self.sizes[cur as usize];
            if is_add {
                *sz = sz.saturating_add(delta);
            } else {
                *sz = sz.saturating_sub(delta);
            }
            cur = self.parents[cur as usize];
        }
    }

    pub fn compact_and_resort(&mut self) -> Result<()> {
        let old_len = self.hot.len();
        let mut live_ids: Vec<u32> = (0..old_len as u32)
            .filter(|&id| !self.hot[id as usize].is_deleted())
            .collect();

        live_ids.par_sort_unstable_by(|&a, &b| self.cmp_entries(a, b));

        let mut old_to_new = vec![NO_PARENT; old_len];
        for (new_idx, &old_id) in live_ids.iter().enumerate() {
            old_to_new[old_id as usize] = new_idx as u32;
        }

        let live_count = live_ids.len();
        let est_bytes = self
            .arena
            .used_bytes()
            .saturating_sub(self.arena.dead_bytes());
        let mut new_arena = NameArena::with_capacity_bytes(est_bytes);
        let mut new_hot = Vec::with_capacity(live_count);
        let mut new_parents = Vec::with_capacity(live_count);
        let mut new_frn_records = Vec::with_capacity(live_count);
        let mut new_frn_seqs = Vec::with_capacity(live_count);
        let mut new_sizes = Vec::with_capacity(live_count);
        let mut new_mtimes = Vec::with_capacity(live_count);
        let mut new_ctimes = Vec::with_capacity(live_count);
        let mut new_file_attrs = Vec::with_capacity(live_count);
        let has_masks = self.pinyin_masks.is_built_for(old_len);
        let mut new_pinyin_non_zero: Vec<(u32, u64)> = Vec::new();

        let mut max_rec: u32 = MFT_RECORD_ROOT as u32;
        for &old_id in &live_ids {
            let rec = self.frn_records[old_id as usize];
            if rec > max_rec && (rec as usize) < DENSE_FRN_LIMIT {
                max_rec = rec;
            }
        }
        let mut new_frn_lookup = FrnLookup::with_max_record(max_rec);

        for (new_idx, &old_id) in live_ids.iter().enumerate() {
            let old_u = old_id as usize;
            let old_h = self.hot[old_u];
            let name = self.arena.get_str(old_h.name_loc, old_h.name_len());
            let (new_loc, new_len) = new_arena.push(name)?;

            let mut new_h = old_h;
            new_h.name_loc = new_loc;
            new_h.meta_pack =
                (old_h.meta_pack & !META_LEN_MASK) | ((new_len as u32) & META_LEN_MASK);
            new_hot.push(new_h);

            let old_parent = self.parents[old_u];
            let new_parent = if old_parent == NO_PARENT || (old_parent as usize) >= old_len {
                NO_PARENT
            } else {
                old_to_new[old_parent as usize]
            };
            new_parents.push(new_parent);

            let rec = self.frn_records[old_u];
            new_frn_records.push(rec);
            new_frn_seqs.push(self.frn_seqs[old_u]);
            // Preserve raw file sizes; `recompute_dir_aggregates` immediately refreshes folder sizes!
            new_sizes.push(if old_h.is_dir() { 0 } else { self.sizes[old_u] });
            new_mtimes.push(self.mtimes[old_u]);
            new_ctimes.push(self.ctimes[old_u]);
            new_file_attrs.push(self.file_attrs[old_u]);
            if has_masks && !old_h.is_ascii() {
                let pm = self.pinyin_masks.get(old_id);
                if pm != 0 {
                    new_pinyin_non_zero.push((new_idx as u32, pm));
                }
            }
            new_frn_lookup.insert(rec, new_idx as u32);
        }

        let new_root = if self.root_entry_id != NO_PARENT && (self.root_entry_id as usize) < old_len
        {
            old_to_new[self.root_entry_id as usize]
        } else {
            NO_PARENT
        };

        new_arena.shrink_to_fit();
        self.arena = new_arena;
        self.hot = new_hot;
        self.parents = new_parents;
        self.frn_records = new_frn_records;
        self.frn_seqs = new_frn_seqs;
        self.sizes = new_sizes;
        self.mtimes = new_mtimes;
        self.ctimes = new_ctimes;
        self.file_attrs = new_file_attrs;
        self.pinyin_masks = SparsePinyinMasks::from_sparse_sorted(live_count, new_pinyin_non_zero);
        self.root_entry_id = new_root;
        self.sorted_prefix_len = live_count;
        self.dirty_sorted_ids.clear();
        self.deleted_count = 0;
        self.frn_lookup = new_frn_lookup;
        if !has_masks {
            self.rebuild_pinyin_masks();
        }
        self.compaction_epoch = self.compaction_epoch.wrapping_add(1).max(1);
        self.exclusion_cache.clear();
        self.recompute_dir_aggregates();

        Ok(())
    }

    fn resolve_dir_frn(&self, parent_ref: FileRef) -> u32 {
        let rec_u64 = parent_ref.record_index();
        if rec_u64 == MFT_RECORD_ROOT
            && self.root_entry_id != NO_PARENT
            && (self.root_entry_id as usize) < self.hot.len()
            && !self.hot[self.root_entry_id as usize].is_deleted()
        {
            return self.root_entry_id;
        }
        let rec = rec_u64 as u32;
        let seq = parent_ref.sequence_number();
        let candidates = self.frn_lookup.get_all(rec);
        if seq != 0
            && let Some(exact) = candidates.iter().copied().find(|&id| {
                let idx = id as usize;
                !self.hot[idx].is_deleted() && self.hot[idx].is_dir() && self.frn_seqs[idx] == seq
            })
        {
            return exact;
        }
        candidates
            .into_iter()
            .find(|&id| {
                let idx = id as usize;
                !self.hot[idx].is_deleted()
                    && self.hot[idx].is_dir()
                    && (seq == 0 || self.frn_seqs[idx] == 0)
            })
            .unwrap_or(NO_PARENT)
    }

    #[allow(clippy::too_many_arguments)]
    fn append_entry(
        &mut self,
        file_ref: FileRef,
        parent_id: u32,
        name: &str,
        is_dir: bool,
        file_attributes: u32,
        size: u64,
        mtime: i64,
        ctime: i64,
    ) -> Result<u32> {
        let (loc, len) = self.arena.push(name)?;
        let entry_id = self.hot.len() as u32;
        let attrs = file_attributes | if is_dir { FILE_ATTR_DIRECTORY } else { 0 };
        self.hot
            .push(HotEntry::new(loc, len, name, is_dir, attrs, self.volume_id));
        self.parents.push(parent_id);
        let rec_idx = file_ref.record_index() as u32;
        self.frn_records.push(rec_idx);
        self.frn_seqs.push(file_ref.sequence_number());
        let stored_size = if is_dir { 0 } else { size };
        self.sizes.push(stored_size);
        self.mtimes.push(mtime);
        self.ctimes.push(ctime);
        self.file_attrs.push(attrs);
        self.child_counts.push(0);
        let parent_live = parent_id != NO_PARENT
            && (parent_id as usize) < self.depths.len()
            && !self.hot[parent_id as usize].is_deleted();
        let depth = if parent_live {
            self.depths[parent_id as usize].saturating_add(1)
        } else {
            1
        };
        self.depths.push(depth);
        if self.pinyin_masks.is_built_for(entry_id as usize) {
            let pm = compute_pinyin_mask(name);
            if pm != 0 {
                self.pinyin_masks.set(entry_id, pm);
            }
        }
        self.frn_lookup.insert(rec_idx, entry_id);

        if parent_live {
            self.child_counts[parent_id as usize] =
                self.child_counts[parent_id as usize].saturating_add(1);
            if stored_size > 0 {
                self.propagate_size_add(parent_id, stored_size, Some(entry_id));
            }
        }
        Ok(entry_id)
    }

    fn mark_entry_deleted(&mut self, entry_id: u32) {
        let idx = entry_id as usize;
        if idx >= self.hot.len() || self.hot[idx].is_deleted() {
            return;
        }
        let len = self.hot[idx].name_len();
        let old_parent = self.parents[idx];
        let old_size = self.sizes[idx];
        self.hot[idx].set_deleted();
        self.pinyin_masks.clear_entry(entry_id);
        self.arena.mark_dead(len);
        self.deleted_count += 1;
        self.dirty_sorted_ids.remove(&entry_id);
        let rec = self.frn_records[idx];
        self.frn_lookup.remove(rec, entry_id);

        if old_parent != NO_PARENT
            && (old_parent as usize) < self.child_counts.len()
            && !self.hot[old_parent as usize].is_deleted()
        {
            self.child_counts[old_parent as usize] =
                self.child_counts[old_parent as usize].saturating_sub(1);
            if old_size > 0 {
                self.propagate_size_sub(old_parent, old_size, Some(entry_id));
            }
        }
    }

    #[inline]
    fn name_eq_ci(&self, id: u32, target_name: &str, target_cu: bool) -> bool {
        cmp_name_ci(
            self.name_of(id),
            self.hot[id as usize].has_cased_unicode(),
            target_name,
            target_cu,
        ) == Ordering::Equal
    }

    fn retire_stale_seq_entries(&mut self, file_ref: FileRef) -> usize {
        let seq = file_ref.sequence_number();
        if seq == 0 || file_ref.record_index() == MFT_RECORD_ROOT {
            return 0;
        }
        let stale_ids: Vec<u32> = self
            .frn_lookup
            .get_all(file_ref.record_index() as u32)
            .into_iter()
            .filter(|&id| {
                let idx = id as usize;
                !self.hot[idx].is_deleted() && self.frn_seqs[idx] != 0 && self.frn_seqs[idx] != seq
            })
            .collect();
        let count = stale_ids.len();
        for stale in stale_ids {
            self.mark_entry_deleted(stale);
        }
        count
    }

    fn find_matching_entry_exact(
        &self,
        file_ref: FileRef,
        parent_id: u32,
        name: &str,
    ) -> Option<u32> {
        let seq = file_ref.sequence_number();
        let target_cu = has_cased_unicode(name);
        self.frn_lookup
            .get_all(file_ref.record_index() as u32)
            .into_iter()
            .find(|&id| {
                let idx = id as usize;
                !self.hot[idx].is_deleted()
                    && (seq == 0 || self.frn_seqs[idx] == 0 || self.frn_seqs[idx] == seq)
                    && self.parents[idx] == parent_id
                    && self.name_eq_ci(id, name, target_cu)
            })
    }

    fn find_matching_entry(
        &self,
        file_ref: FileRef,
        parent_id: Option<u32>,
        name: Option<&str>,
        allow_single_fallback: bool,
    ) -> Option<u32> {
        let seq = file_ref.sequence_number();
        let target_cu = name.is_some_and(has_cased_unicode);
        let candidates = self.frn_lookup.get_all(file_ref.record_index() as u32);
        let live: Vec<u32> = candidates
            .into_iter()
            .filter(|&id| {
                let idx = id as usize;
                !self.hot[idx].is_deleted()
                    && (seq == 0 || self.frn_seqs[idx] == 0 || self.frn_seqs[idx] == seq)
            })
            .collect();
        if live.is_empty() {
            return None;
        }
        if let (Some(pid), Some(target_name)) = (parent_id, name)
            && let Some(&exact) = live.iter().find(|&&id| {
                self.parents[id as usize] == pid && self.name_eq_ci(id, target_name, target_cu)
            })
        {
            return Some(exact);
        }
        // Only fall back to name-only matching when parent could not be resolved (or caller permits rename fallback).
        let parent_unresolved = matches!(parent_id, None | Some(NO_PARENT));
        if (parent_unresolved || allow_single_fallback)
            && let Some(target_name) = name
            && let Some(&by_name) = live
                .iter()
                .find(|&&id| self.name_eq_ci(id, target_name, target_cu))
        {
            return Some(by_name);
        }
        if allow_single_fallback && live.len() == 1 {
            Some(live[0])
        } else {
            None
        }
    }

    /// Updates the logical byte size of all live non-directory hard links matching `file_ref`
    /// and propagates the size delta up to live ancestor directories.
    ///
    /// Returns `true` if at least one live file entry matched.
    pub fn update_file_size(&mut self, file_ref: FileRef, new_size: u64) -> bool {
        let seq = file_ref.sequence_number();
        let ids = self.frn_lookup.get_all(file_ref.record_index() as u32);
        let mut updated = false;
        for id in ids {
            let idx = id as usize;
            if self.hot[idx].is_deleted() || self.hot[idx].is_dir() {
                continue;
            }
            if seq != 0 && self.frn_seqs[idx] != 0 && self.frn_seqs[idx] != seq {
                continue;
            }
            let old_sz = self.sizes[idx];
            if old_sz != new_size {
                self.sizes[idx] = new_size;
                let parent_id = self.parents[idx];
                if new_size > old_sz {
                    self.propagate_size_add(parent_id, new_size - old_sz, Some(id));
                } else {
                    self.propagate_size_sub(parent_id, old_sz - new_size, Some(id));
                }
            }
            updated = true;
        }
        updated
    }

    pub fn apply_usn_changes(
        &mut self,
        changes: &[UsnChange],
        new_usn: Option<i64>,
    ) -> Result<(ApplyUsnStats, Vec<FileRef>)> {
        self.apply_usn_changes_with_size_lookup(changes, new_usn, |_, _| None)
    }

    /// Applies normalized USN changes while optionally refreshing modified file sizes via `size_lookup`
    /// (invoked with `(file_ref, full_path)` on `MetadataChanged` for non-directory files).
    pub fn apply_usn_changes_with_size_lookup<F>(
        &mut self,
        changes: &[UsnChange],
        new_usn: Option<i64>,
        mut size_lookup: F,
    ) -> Result<(ApplyUsnStats, Vec<FileRef>)>
    where
        F: FnMut(FileRef, &str) -> Option<u64>,
    {
        let mut stats = ApplyUsnStats::default();
        let mut hardlinks_to_sync = Vec::new();
        let mut need_recompute_depths = false;

        for change in changes {
            match change {
                UsnChange::Create {
                    file_ref,
                    parent_ref,
                    name,
                    is_dir,
                    file_attributes,
                    timestamp,
                } => {
                    if file_ref.record_index() == MFT_RECORD_ROOT {
                        continue;
                    }
                    // If the MFT record slot was reused with a new sequence number, retire stale zombies first.
                    stats.deleted += self.retire_stale_seq_entries(*file_ref);

                    let parent_id = self.resolve_dir_frn(*parent_ref);
                    if let Some(existing) =
                        self.find_matching_entry_exact(*file_ref, parent_id, name)
                    {
                        let idx = existing as usize;
                        let attrs = *file_attributes
                            | if self.hot[idx].is_dir() || *is_dir {
                                FILE_ATTR_DIRECTORY
                            } else {
                                0
                            };
                        self.hot[idx].update_file_attributes(attrs);
                        self.file_attrs[idx] = attrs;
                        self.mtimes[idx] = *timestamp;
                        if !*is_dir && !self.hot[idx].is_dir() {
                            let path = self.full_path(existing);
                            if let Some(new_sz) = size_lookup(*file_ref, &path) {
                                let old_sz = self.sizes[idx];
                                if old_sz != new_sz {
                                    self.sizes[idx] = new_sz;
                                    if new_sz > old_sz {
                                        self.propagate_size_add(
                                            parent_id,
                                            new_sz - old_sz,
                                            Some(existing),
                                        );
                                    } else {
                                        self.propagate_size_sub(
                                            parent_id,
                                            old_sz - new_sz,
                                            Some(existing),
                                        );
                                    }
                                }
                            }
                        }
                    } else {
                        let new_id = self.append_entry(
                            *file_ref,
                            parent_id,
                            name,
                            *is_dir,
                            *file_attributes,
                            0,
                            *timestamp,
                            *timestamp,
                        )?;
                        if !*is_dir {
                            let path = self.full_path(new_id);
                            if let Some(new_sz) = size_lookup(*file_ref, &path)
                                && new_sz > 0
                            {
                                self.sizes[new_id as usize] = new_sz;
                                self.propagate_size_add(parent_id, new_sz, Some(new_id));
                            }
                        }
                        stats.created += 1;
                    }
                }
                UsnChange::Delete {
                    file_ref,
                    parent_ref,
                    name,
                } => {
                    let parent_id = self.resolve_dir_frn(*parent_ref);
                    if let Some(existing) =
                        self.find_matching_entry(*file_ref, Some(parent_id), Some(name), false)
                    {
                        self.mark_entry_deleted(existing);
                        stats.deleted += 1;
                    }
                }
                UsnChange::Rename {
                    file_ref,
                    old_parent_ref,
                    old_name,
                    new_parent_ref,
                    new_name,
                    is_dir,
                    file_attributes,
                    timestamp,
                } => {
                    // Retire any stale-sequence zombie on slot reuse (e.g. CREATE|RENAME_OLD -> RENAME_NEW).
                    stats.deleted += self.retire_stale_seq_entries(*file_ref);

                    let old_parent_id = old_parent_ref.map(|p| self.resolve_dir_frn(p));
                    let new_parent_id = self.resolve_dir_frn(*new_parent_ref);

                    if let Some(existing) = self.find_matching_entry(
                        *file_ref,
                        old_parent_id,
                        old_name.as_deref(),
                        true,
                    ) {
                        let idx = existing as usize;
                        let prev_parent = self.parents[idx];
                        let item_size = self.sizes[idx];
                        let old_len = self.hot[idx].name_len();
                        let (new_loc, new_len) = self.arena.push(new_name)?;
                        self.arena.mark_dead(old_len);
                        let now_dir = *is_dir || self.hot[idx].is_dir();
                        let attrs =
                            *file_attributes | if now_dir { FILE_ATTR_DIRECTORY } else { 0 };
                        self.hot[idx] = HotEntry::new(
                            new_loc,
                            new_len,
                            new_name,
                            now_dir,
                            attrs,
                            self.volume_id,
                        );
                        self.pinyin_masks.set(existing, compute_pinyin_mask(new_name));
                        self.exclusion_cache.clear();
                        self.file_attrs[idx] = attrs;
                        self.mtimes[idx] = *timestamp;

                        if prev_parent != new_parent_id {
                            if prev_parent != NO_PARENT
                                && (prev_parent as usize) < self.child_counts.len()
                                && !self.hot[prev_parent as usize].is_deleted()
                            {
                                self.child_counts[prev_parent as usize] =
                                    self.child_counts[prev_parent as usize].saturating_sub(1);
                                if item_size > 0 {
                                    self.propagate_size_sub(prev_parent, item_size, Some(existing));
                                }
                            }
                            self.parents[idx] = new_parent_id;
                            if new_parent_id != NO_PARENT
                                && (new_parent_id as usize) < self.child_counts.len()
                                && !self.hot[new_parent_id as usize].is_deleted()
                            {
                                self.child_counts[new_parent_id as usize] =
                                    self.child_counts[new_parent_id as usize].saturating_add(1);
                                if item_size > 0 {
                                    self.propagate_size_add(
                                        new_parent_id,
                                        item_size,
                                        Some(existing),
                                    );
                                }
                                self.depths[idx] =
                                    self.depths[new_parent_id as usize].saturating_add(1);
                            } else {
                                self.depths[idx] = 1;
                            }
                            if now_dir && self.child_counts[idx] > 0 {
                                need_recompute_depths = true;
                            }
                        } else {
                            self.parents[idx] = new_parent_id;
                        }

                        if idx < self.sorted_prefix_len {
                            self.dirty_sorted_ids.insert(existing);
                        }
                        stats.renamed += 1;
                    } else {
                        let new_id = self.append_entry(
                            *file_ref,
                            new_parent_id,
                            new_name,
                            *is_dir,
                            *file_attributes,
                            0,
                            *timestamp,
                            *timestamp,
                        )?;
                        if !*is_dir {
                            let path = self.full_path(new_id);
                            if let Some(new_sz) = size_lookup(*file_ref, &path)
                                && new_sz > 0
                            {
                                self.sizes[new_id as usize] = new_sz;
                                self.propagate_size_add(new_parent_id, new_sz, Some(new_id));
                            }
                        }
                        stats.created += 1;
                    }
                }
                UsnChange::MetadataChanged {
                    file_ref,
                    file_attributes,
                    timestamp,
                    ..
                } => {
                    let seq = file_ref.sequence_number();
                    let ids = self.frn_lookup.get_all(file_ref.record_index() as u32);
                    let mut looked_up_size: Option<Option<u64>> = None;
                    for id in ids {
                        let idx = id as usize;
                        if self.hot[idx].is_deleted() {
                            continue;
                        }
                        if seq != 0 && self.frn_seqs[idx] != 0 && self.frn_seqs[idx] != seq {
                            continue;
                        }
                        let is_dir = self.hot[idx].is_dir();
                        let attrs = *file_attributes | if is_dir { FILE_ATTR_DIRECTORY } else { 0 };
                        self.hot[idx].update_file_attributes(attrs);
                        self.file_attrs[idx] = attrs;
                        self.mtimes[idx] = *timestamp;
                        if !is_dir {
                            let fresh_sz = *looked_up_size.get_or_insert_with(|| {
                                let path = self.full_path(id);
                                size_lookup(*file_ref, &path)
                            });
                            if let Some(new_sz) = fresh_sz {
                                let old_sz = self.sizes[idx];
                                if old_sz != new_sz {
                                    self.sizes[idx] = new_sz;
                                    let p = self.parents[idx];
                                    if new_sz > old_sz {
                                        self.propagate_size_add(p, new_sz - old_sz, Some(id));
                                    } else {
                                        self.propagate_size_sub(p, old_sz - new_sz, Some(id));
                                    }
                                }
                            }
                        }
                        stats.metadata_updated += 1;
                    }
                }
                UsnChange::HardLinkChanged { file_ref } => {
                    hardlinks_to_sync.push(*file_ref);
                    stats.hardlink_sync_requested += 1;
                }
            }
        }

        if let Some(usn) = new_usn {
            self.last_usn = Some(usn);
        }

        let tail_len = self.hot.len().saturating_sub(self.sorted_prefix_len);
        let dirty_total = tail_len + self.dirty_sorted_ids.len();
        let delete_threshold = (self.hot.len() / 16).max(4096);
        if dirty_total > 4096 || self.deleted_count > delete_threshold {
            self.compact_and_resort()?;
            stats.compacted = true;
        } else if need_recompute_depths {
            self.recompute_depths();
        }

        Ok((stats, hardlinks_to_sync))
    }

    pub fn sync_frn_entries(
        &mut self,
        file_ref: FileRef,
        fresh_entries: &[MftEntry],
    ) -> Result<()> {
        let rec_idx = file_ref.record_index() as u32;
        let existing: Vec<u32> = self
            .frn_lookup
            .get_all(rec_idx)
            .into_iter()
            .filter(|&id| !self.hot[id as usize].is_deleted())
            .collect();

        let mut matched_existing: HashSet<u32> = HashSet::new();

        for fresh in fresh_entries {
            let parent_id = self.resolve_dir_frn(fresh.parent_ref);
            if let Some(&keep_id) = existing.iter().find(|&&id| {
                !matched_existing.contains(&id)
                    && self.parents[id as usize] == parent_id
                    && self.name_of(id) == fresh.name
            }) {
                matched_existing.insert(keep_id);
                let idx = keep_id as usize;
                let is_dir = fresh.is_dir || self.hot[idx].is_dir();
                let attrs = fresh.file_attributes | if is_dir { FILE_ATTR_DIRECTORY } else { 0 };
                self.hot[idx].update_file_attributes(attrs);
                self.file_attrs[idx] = attrs;
                self.frn_seqs[idx] = fresh.file_ref.sequence_number();
                if !is_dir {
                    let old_sz = self.sizes[idx];
                    self.sizes[idx] = fresh.size;
                    if fresh.size > old_sz {
                        self.propagate_size_add(parent_id, fresh.size - old_sz, Some(keep_id));
                    } else if old_sz > fresh.size {
                        self.propagate_size_sub(parent_id, old_sz - fresh.size, Some(keep_id));
                    }
                }
                self.mtimes[idx] = fresh.mtime;
                self.ctimes[idx] = fresh.ctime;
            } else {
                self.append_entry(
                    fresh.file_ref,
                    parent_id,
                    &fresh.name,
                    fresh.is_dir,
                    fresh.file_attributes,
                    fresh.size,
                    fresh.mtime,
                    fresh.ctime,
                )?;
            }
        }

        for id in existing {
            if !matched_existing.contains(&id) {
                self.mark_entry_deleted(id);
            }
        }

        Ok(())
    }

    /// Incrementally applies `ReadDirectoryChangesW` folder changes without rescanning the whole tree.
    ///
    /// Returns `Ok(true)` if all events were applied incrementally, or `Ok(false)` when a full
    /// rescan is required (e.g., `FolderChange::Overflow` or structural directory delete/rename with children).
    pub fn apply_folder_changes(&mut self, root_path: &Path, changes: &[FolderChange]) -> Result<bool> {
        if changes.is_empty() {
            return Ok(true);
        }
        let mut next_synthetic_frn = self
            .frn_records
            .iter()
            .copied()
            .max()
            .unwrap_or(100)
            .max(100) as u64
            + 1;
        let root_canon = root_path
            .canonicalize()
            .unwrap_or_else(|_| root_path.to_path_buf());
        let root_norm = crate::util::strip_verbatim_prefix(&root_canon.to_string_lossy())
            .trim_end_matches(['\\', '/'])
            .to_lowercase();

        let extract_rel_segs = |abs: &Path| -> Option<Vec<String>> {
            let abs_str = abs.to_string_lossy();
            let cleaned = crate::util::strip_verbatim_prefix(&abs_str);
            let cleaned_trim = cleaned.trim_end_matches(['\\', '/']);
            let low = cleaned_trim.to_lowercase();
            let rel = if low == root_norm {
                ""
            } else if let Some(rest) = low.strip_prefix(&root_norm) {
                if rest.starts_with('\\') || rest.starts_with('/') {
                    &cleaned_trim[root_norm.len() + 1..]
                } else {
                    return None;
                }
            } else if let Ok(r) = abs.strip_prefix(root_path) {
                let s = r.to_str()?;
                return Some(
                    s.split(['\\', '/'])
                        .filter(|p| !p.is_empty())
                        .map(str::to_string)
                        .collect(),
                );
            } else {
                return None;
            };
            Some(
                rel.split(['\\', '/'])
                    .filter(|p| !p.is_empty())
                    .map(str::to_string)
                    .collect(),
            )
        };

        let mut modified_any = false;
        let mut need_depths = false;

        for ch in changes {
            match ch {
                FolderChange::Overflow => return Ok(false),
                FolderChange::Added(abs) | FolderChange::Modified(abs) => {
                    let Some(segs) = extract_rel_segs(abs) else {
                        return Ok(false);
                    };
                    if segs.is_empty() {
                        continue;
                    }
                    let Ok(meta) = std::fs::symlink_metadata(abs) else {
                        // File disappeared between notification and stat; ignore transient temp files.
                        if let Some(id) = self.find_entry_by_rel_segs(&segs) {
                            if self.hot[id as usize].is_dir() && self.child_counts[id as usize] > 0 {
                                return Ok(false);
                            }
                            self.mark_entry_deleted(id);
                            modified_any = true;
                        }
                        continue;
                    };
                    let is_dir = meta.is_dir();
                    let is_symlink = meta.file_type().is_symlink();
                    let sz = if is_dir { 0 } else { meta.len() };
                    let mt = meta.modified().map(system_time_to_filetime).unwrap_or(0);
                    let ct = meta.created().map(system_time_to_filetime).unwrap_or(mt);
                    let attrs = folder_meta_attrs(&meta, is_dir, is_symlink);

                    if let Some(existing) = self.find_entry_by_rel_segs(&segs) {
                        let idx = existing as usize;
                        if self.hot[idx].is_dir() != is_dir {
                            return Ok(false);
                        }
                        self.hot[idx].update_file_attributes(attrs);
                        self.file_attrs[idx] = attrs;
                        self.mtimes[idx] = mt;
                        self.ctimes[idx] = ct;
                        if !is_dir {
                            let old_sz = self.sizes[idx];
                            if old_sz != sz {
                                self.sizes[idx] = sz;
                                let p = self.parents[idx];
                                if sz > old_sz {
                                    self.propagate_size_add(p, sz - old_sz, Some(existing));
                                } else {
                                    self.propagate_size_sub(p, old_sz - sz, Some(existing));
                                }
                            }
                        }
                        modified_any = true;
                    } else {
                        // Ensure ancestor directories exist (fallback to full scan if missing deep subtree or new non-empty dir).
                        if is_dir && !is_symlink && std::fs::read_dir(abs).is_ok_and(|mut d| d.next().is_some()) {
                            return Ok(false);
                        }
                        let parent_id = self.ensure_folder_ancestors(&segs[..segs.len() - 1], &mut next_synthetic_frn)?;
                        let leaf = &segs[segs.len() - 1];
                        let frn = FileRef::new(next_synthetic_frn, 1);
                        next_synthetic_frn += 1;
                        self.append_entry(frn, parent_id, leaf, is_dir, attrs, sz, mt, ct)?;
                        modified_any = true;
                    }
                }
                FolderChange::Removed(abs) => {
                    let Some(segs) = extract_rel_segs(abs) else {
                        return Ok(false);
                    };
                    if segs.is_empty() {
                        return Ok(false);
                    }
                    if let Some(existing) = self.find_entry_by_rel_segs(&segs) {
                        if self.hot[existing as usize].is_dir()
                            && self.child_counts[existing as usize] > 0
                        {
                            return Ok(false);
                        }
                        self.mark_entry_deleted(existing);
                        modified_any = true;
                    }
                }
                FolderChange::Renamed { old, new } => {
                    let (Some(old_segs), Some(new_segs)) =
                        (extract_rel_segs(old), extract_rel_segs(new))
                    else {
                        return Ok(false);
                    };
                    if old_segs.is_empty() || new_segs.is_empty() {
                        return Ok(false);
                    }
                    let Some(existing) = self.find_entry_by_rel_segs(&old_segs) else {
                        // Renamed in from outside or missed old name: fall back to rescan if directory.
                        if new.is_dir() {
                            return Ok(false);
                        }
                        if let Ok(meta) = std::fs::symlink_metadata(new) {
                            let is_dir = meta.is_dir();
                            let is_symlink = meta.file_type().is_symlink();
                            let sz = if is_dir { 0 } else { meta.len() };
                            let mt = meta.modified().map(system_time_to_filetime).unwrap_or(0);
                            let ct = meta.created().map(system_time_to_filetime).unwrap_or(mt);
                            let attrs = folder_meta_attrs(&meta, is_dir, is_symlink);
                            let parent_id = self.ensure_folder_ancestors(
                                &new_segs[..new_segs.len() - 1],
                                &mut next_synthetic_frn,
                            )?;
                            let frn = FileRef::new(next_synthetic_frn, 1);
                            next_synthetic_frn += 1;
                            self.append_entry(
                                frn,
                                parent_id,
                                &new_segs[new_segs.len() - 1],
                                is_dir,
                                attrs,
                                sz,
                                mt,
                                ct,
                            )?;
                            modified_any = true;
                        }
                        continue;
                    };
                    let idx = existing as usize;
                    let is_dir = self.hot[idx].is_dir();
                    let new_parent_id = self.ensure_folder_ancestors(
                        &new_segs[..new_segs.len() - 1],
                        &mut next_synthetic_frn,
                    )?;
                    let new_name = &new_segs[new_segs.len() - 1];
                    let prev_parent = self.parents[idx];
                    let item_size = self.sizes[idx];
                    let old_len = self.hot[idx].name_len();
                    let (new_loc, new_len) = self.arena.push(new_name)?;
                    self.arena.mark_dead(old_len);
                    let attrs = self.file_attrs[idx];
                    self.hot[idx] = HotEntry::new(
                        new_loc,
                        new_len,
                        new_name,
                        is_dir,
                        attrs,
                        self.volume_id,
                    );
                    self.pinyin_masks.set(existing, compute_pinyin_mask(new_name));
                    self.exclusion_cache.clear();
                    if prev_parent != new_parent_id {
                        if prev_parent != NO_PARENT
                            && (prev_parent as usize) < self.child_counts.len()
                            && !self.hot[prev_parent as usize].is_deleted()
                        {
                            self.child_counts[prev_parent as usize] =
                                self.child_counts[prev_parent as usize].saturating_sub(1);
                            if item_size > 0 {
                                self.propagate_size_sub(prev_parent, item_size, Some(existing));
                            }
                        }
                        self.parents[idx] = new_parent_id;
                        if new_parent_id != NO_PARENT
                            && (new_parent_id as usize) < self.child_counts.len()
                            && !self.hot[new_parent_id as usize].is_deleted()
                        {
                            self.child_counts[new_parent_id as usize] =
                                self.child_counts[new_parent_id as usize].saturating_add(1);
                            if item_size > 0 {
                                self.propagate_size_add(new_parent_id, item_size, Some(existing));
                            }
                            self.depths[idx] =
                                self.depths[new_parent_id as usize].saturating_add(1);
                        }
                        if is_dir && self.child_counts[idx] > 0 {
                            need_depths = true;
                        }
                    }
                    if idx < self.sorted_prefix_len {
                        self.dirty_sorted_ids.insert(existing);
                    }
                    if let Ok(meta) = std::fs::symlink_metadata(new) {
                        self.mtimes[idx] =
                            meta.modified().map(system_time_to_filetime).unwrap_or(self.mtimes[idx]);
                    }
                    modified_any = true;
                }
            }
        }

        if modified_any {
            let tail_len = self.hot.len().saturating_sub(self.sorted_prefix_len);
            let dirty_total = tail_len + self.dirty_sorted_ids.len();
            let delete_threshold = (self.hot.len() / 16).max(4096);
            if dirty_total > 4096 || self.deleted_count > delete_threshold {
                self.compact_and_resort()?;
            } else if need_depths {
                self.recompute_depths();
            }
        }
        Ok(true)
    }

    fn find_entry_by_rel_segs(&self, segs: &[String]) -> Option<u32> {
        if segs.is_empty() {
            return (self.root_entry_id != NO_PARENT).then_some(self.root_entry_id);
        }
        let target_leaf = segs.last()?;
        let target_cu = has_cased_unicode(target_leaf);
        for id in 0..self.hot.len() as u32 {
            let idx = id as usize;
            if self.hot[idx].is_deleted() || id == self.root_entry_id {
                continue;
            }
            if self.depths[idx] as usize != segs.len() {
                continue;
            }
            if !self.name_eq_ci(id, target_leaf, target_cu) {
                continue;
            }
            let mut cur = self.parents[idx];
            let mut matched = true;
            for seg in segs[..segs.len() - 1].iter().rev() {
                if cur == NO_PARENT || cur == self.root_entry_id || self.hot[cur as usize].is_deleted()
                {
                    matched = false;
                    break;
                }
                if !self.name_eq_ci(cur, seg, has_cased_unicode(seg)) {
                    matched = false;
                    break;
                }
                cur = self.parents[cur as usize];
            }
            if matched && cur == self.root_entry_id {
                return Some(id);
            }
        }
        None
    }

    fn ensure_folder_ancestors(
        &mut self,
        segs: &[String],
        next_frn: &mut u64,
    ) -> Result<u32> {
        let mut parent_id = self.root_entry_id;
        for depth_idx in 0..segs.len() {
            let prefix = &segs[..=depth_idx];
            if let Some(found) = self.find_entry_by_rel_segs(prefix)
                && self.hot[found as usize].is_dir()
            {
                parent_id = found;
                continue;
            }
            let frn = FileRef::new(*next_frn, 1);
            *next_frn += 1;
            parent_id = self.append_entry(
                frn,
                parent_id,
                &segs[depth_idx],
                true,
                FILE_ATTR_DIRECTORY,
                0,
                0,
                0,
            )?;
        }
        Ok(parent_id)
    }

    pub fn memory_stats(&self) -> IndexMemoryStats {
        let hot_bytes = self.hot.capacity() * size_of::<HotEntry>();
        let cold_bytes = self.parents.capacity() * size_of::<u32>()
            + self.frn_records.capacity() * size_of::<u32>()
            + self.frn_seqs.capacity() * size_of::<u16>()
            + self.sizes.capacity() * size_of::<u64>()
            + self.mtimes.capacity() * size_of::<i64>()
            + self.ctimes.capacity() * size_of::<i64>()
            + self.file_attrs.capacity() * size_of::<u32>()
            + self.child_counts.capacity() * size_of::<u32>()
            + self.depths.capacity() * size_of::<u16>()
            + self.pinyin_masks.heap_bytes();
        IndexMemoryStats {
            live_entries: self.live_len(),
            total_slots: self.hot.len(),
            deleted_slots: self.deleted_count,
            arena_used_bytes: self.arena.used_bytes(),
            arena_alloc_bytes: self.arena.allocated_bytes(),
            hot_bytes,
            cold_bytes,
            frn_lookup_bytes: self.frn_lookup.memory_bytes(),
        }
    }
}

#[cfg(windows)]
fn folder_meta_attrs(meta: &std::fs::Metadata, is_dir: bool, is_symlink: bool) -> u32 {
    use std::os::windows::fs::MetadataExt;
    let mut attrs = meta.file_attributes();
    if is_dir {
        attrs |= FILE_ATTR_DIRECTORY;
    }
    if is_symlink {
        attrs |= FILE_ATTR_REPARSE_POINT;
    }
    attrs
}

#[cfg(not(windows))]
fn folder_meta_attrs(_meta: &std::fs::Metadata, is_dir: bool, is_symlink: bool) -> u32 {
    let mut attrs = if is_dir {
        FILE_ATTR_DIRECTORY
    } else {
        FILE_ATTR_ARCHIVE
    };
    if is_symlink {
        attrs |= FILE_ATTR_REPARSE_POINT;
    }
    attrs
}

#[cfg(test)]
mod tests {
    use super::*;
    use ntfs_core::{FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY};

    fn test_identity() -> VolumeIdentity {
        VolumeIdentity {
            mount_point: "C:".into(),
            device_path: r"\\.\C:".into(),
            volume_guid: r"\\?\Volume{00000000-0000-0000-0000-000000000001}\".into(),
            label: "System".into(),
            serial_number: 0x1234_5678,
        }
    }

    fn make_entry(
        rec: u64,
        parent: u64,
        name: &str,
        is_dir: bool,
        size: u64,
        mtime: i64,
    ) -> MftEntry {
        MftEntry {
            file_ref: FileRef::new(rec, 1),
            parent_ref: FileRef::new(parent, 1),
            name: name.into(),
            is_dir,
            file_attributes: if is_dir {
                FILE_ATTR_DIRECTORY
            } else {
                FILE_ATTR_ARCHIVE
            },
            size,
            mtime,
            ctime: mtime,
        }
    }

    #[test]
    fn test_build_presorted_paths_folder_sizes_and_usn_dir_rename() {
        let entries = vec![
            make_entry(5, 5, ".", true, 0, 100),
            make_entry(100, 5, "Projects", true, 0, 100),
            make_entry(101, 100, "rust-everything", true, 0, 100),
            make_entry(102, 100, "EmptyFolder", true, 0, 100),
            make_entry(200, 101, "Cargo.toml", false, 512, 200),
            make_entry(201, 101, "README.md", false, 1024, 300),
            make_entry(202, 5, "alpha.txt", false, 10, 50),
        ];

        let mut index = VolumeIndex::from_mft_entries(test_identity(), None, entries, 0).unwrap();
        assert_eq!(index.live_len(), 7);

        let proj_id = (0..index.len_slots() as u32)
            .find(|&id| index.name_of(id) == "Projects")
            .unwrap();
        let sub_id = (0..index.len_slots() as u32)
            .find(|&id| index.name_of(id) == "rust-everything")
            .unwrap();
        let empty_id = (0..index.len_slots() as u32)
            .find(|&id| index.name_of(id) == "EmptyFolder")
            .unwrap();
        let cargo_id = (0..index.len_slots() as u32)
            .find(|&id| index.name_of(id) == "Cargo.toml")
            .unwrap();

        // Verify O(N) recursive folder sizes, child counts, and depths!
        assert_eq!(index.size_of(sub_id), 1536);
        assert_eq!(index.size_of(proj_id), 1536);
        assert_eq!(index.size_of(index.root_entry_id()), 1546);
        assert_eq!(index.child_count_of(empty_id), 0);
        assert_eq!(index.child_count_of(sub_id), 2);
        assert_eq!(index.depth_of(proj_id), 1);
        assert_eq!(index.depth_of(sub_id), 2);
        assert_eq!(index.depth_of(cargo_id), 3);

        // Rename parent folder `Projects` -> `Workspace` via USN.
        let (stats, _) = index
            .apply_usn_changes(
                &[UsnChange::Rename {
                    file_ref: FileRef::new(100, 1),
                    old_parent_ref: Some(FileRef::new(5, 1)),
                    old_name: Some("Projects".into()),
                    new_parent_ref: FileRef::new(5, 1),
                    new_name: "Workspace".into(),
                    is_dir: true,
                    file_attributes: FILE_ATTR_DIRECTORY,
                    timestamp: 999,
                }],
                Some(500),
            )
            .unwrap();
        assert_eq!(stats.renamed, 1);
        assert_eq!(
            index.full_path(cargo_id),
            r"C:\Workspace\rust-everything\Cargo.toml"
        );

        // Deleting README.md (1024B) decrements folder sizes up the parent chain immediately!
        index
            .apply_usn_changes(
                &[UsnChange::Delete {
                    file_ref: FileRef::new(201, 1),
                    parent_ref: FileRef::new(101, 1),
                    name: "README.md".into(),
                }],
                Some(600),
            )
            .unwrap();
        assert_eq!(index.size_of(sub_id), 512);
        assert_eq!(index.size_of(proj_id), 512);
    }

    #[test]
    fn test_usn_create_size_lookup_and_incremental_folder_changes() {
        let mut index = VolumeIndex::from_mft_entries(
            test_identity(),
            None,
            vec![
                make_entry(5, 5, ".", true, 0, 100),
                make_entry(10, 5, "Docs", true, 0, 100),
            ],
            0,
        )
        .unwrap();

        let (stats, _) = index
            .apply_usn_changes_with_size_lookup(
                &[UsnChange::Create {
                    file_ref: FileRef::new(50, 1),
                    parent_ref: FileRef::new(10, 1),
                    name: "fresh.bin".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    timestamp: 200,
                }],
                Some(10),
                |_fr, path| path.ends_with("fresh.bin").then_some(4096),
            )
            .unwrap();
        assert_eq!(stats.created, 1);
        let docs_id = (0..index.len_slots() as u32)
            .find(|&i| index.name_of(i) == "Docs")
            .unwrap();
        assert_eq!(index.size_of(docs_id), 4096);

        // Incremental folder change lifecycle on a real temp directory.
        let dir = std::env::temp_dir().join(format!("re-inc-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut fidx = crate::folder_watch::scan_directory_tree(&dir, 1, None).unwrap();
        let f1 = dir.join("note.txt");
        std::fs::write(&f1, vec![b'a'; 128]).unwrap();
        assert!(fidx.apply_folder_changes(&dir, &[FolderChange::Added(f1.clone())]).unwrap());
        assert_eq!(fidx.size_of(fidx.root_entry_id()), 128);

        let f2 = dir.join("renamed.txt");
        std::fs::rename(&f1, &f2).unwrap();
        assert!(
            fidx.apply_folder_changes(&dir, &[FolderChange::Renamed { old: f1, new: f2.clone() }])
                .unwrap()
        );
        assert_eq!(fidx.size_of(fidx.root_entry_id()), 128);
        assert!(
            (0..fidx.len_slots() as u32)
                .any(|i| !fidx.hot_entry(i).is_deleted() && fidx.name_of(i) == "renamed.txt")
        );

        std::fs::remove_file(&f2).unwrap();
        assert!(fidx.apply_folder_changes(&dir, &[FolderChange::Removed(f2)]).unwrap());
        assert_eq!(fidx.size_of(fidx.root_entry_id()), 0);
        assert!(!fidx.apply_folder_changes(&dir, &[FolderChange::Overflow]).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_hardlink_sync_reconciles_added_and_removed_links() {
        let entries = vec![
            make_entry(5, 5, ".", true, 0, 100),
            make_entry(10, 5, "DirA", true, 0, 100),
            make_entry(11, 5, "DirB", true, 0, 100),
            make_entry(50, 10, "link1.dll", false, 4096, 100),
        ];
        let mut index = VolumeIndex::from_mft_entries(test_identity(), None, entries, 0).unwrap();

        index
            .sync_frn_entries(
                FileRef::new(50, 1),
                &[make_entry(50, 11, "link2.dll", false, 8192, 500)],
            )
            .unwrap();

        let live_names: Vec<String> = (0..index.len_slots() as u32)
            .filter(|&id| !index.hot_entry(id).is_deleted())
            .map(|id| index.full_path(id))
            .collect();
        assert!(live_names.contains(&r"C:\DirB\link2.dll".to_string()));
        assert!(!live_names.contains(&r"C:\DirA\link1.dll".to_string()));
    }

    #[test]
    fn test_frn_lookup_migrates_sparse_entries_on_primary_resize() {
        let mut lookup = FrnLookup::with_max_record(100);
        // Far above primary.len() + 65_536 => stored in `sparse`.
        lookup.insert(100_000, 42);
        assert_eq!(lookup.get_primary(100_000), Some(42));
        // Grow `primary` in steps past 100_000.
        lookup.insert(50_000, 10);
        lookup.insert(110_000, 99);
        assert_eq!(lookup.get_primary(100_000), Some(42));
        assert_eq!(lookup.get_all(100_000), vec![42]);
        // Adding a hardlink on 100_000 must preserve 42 and push 43 into overflow.
        lookup.insert(100_000, 43);
        let all = lookup.get_all(100_000);
        assert_eq!(all.len(), 2);
        assert!(all.contains(&42) && all.contains(&43));
        lookup.remove(100_000, 42);
        assert_eq!(lookup.get_primary(100_000), Some(43));
    }

    #[test]
    fn test_has_cased_unicode_titlecase_strict_weak_ordering() {
        // U+1FCC (ῌ) is Titlecase -> lowercase U+1FC3 (ῃ).
        assert!(has_cased_unicode("ῌ"));
        let mut names = vec!["ῌa", "ῃb", "ῌb", "ῃa", "Za", "zb", "Üb", "üa"];
        names
            .sort_unstable_by(|a, b| cmp_name_ci(a, has_cased_unicode(a), b, has_cased_unicode(b)));
        // Verify antisymmetry & transitivity over all triples.
        for &a in &names {
            for &b in &names {
                let ab = cmp_name_ci(a, has_cased_unicode(a), b, has_cased_unicode(b));
                let ba = cmp_name_ci(b, has_cased_unicode(b), a, has_cased_unicode(a));
                assert_eq!(ab, ba.reverse(), "antisymmetry failed for {a} vs {b}");
            }
        }
        for win in names.windows(2) {
            assert!(
                cmp_name_ci(
                    win[0],
                    has_cased_unicode(win[0]),
                    win[1],
                    has_cased_unicode(win[1])
                )
                .is_le()
            );
        }
    }

    #[test]
    fn test_dir_aggregates_deleted_parent_large_sizes_cycles_and_move_depths() {
        let entries = vec![
            make_entry(5, 5, ".", true, 0, 100),
            make_entry(10, 5, "Grand", true, 0, 100),
            make_entry(20, 10, "Parent", true, 0, 100),
            make_entry(30, 20, "ChildDir", true, 0, 100),
            make_entry(40, 30, "leaf.bin", false, 500, 100),
            make_entry(50, 10, "OtherDir", true, 0, 100),
            make_entry(60, 50, "sibling.bin", false, 300, 100),
        ];
        let mut index = VolumeIndex::from_mft_entries(test_identity(), None, entries, 0).unwrap();

        let grand = (0..index.len_slots() as u32)
            .find(|&i| index.name_of(i) == "Grand")
            .unwrap();
        let parent = (0..index.len_slots() as u32)
            .find(|&i| index.name_of(i) == "Parent")
            .unwrap();
        let child_dir = (0..index.len_slots() as u32)
            .find(|&i| index.name_of(i) == "ChildDir")
            .unwrap();
        let leaf = (0..index.len_slots() as u32)
            .find(|&i| index.name_of(i) == "leaf.bin")
            .unwrap();
        assert_eq!(index.size_of(grand), 800);
        assert_eq!(index.depth_of(leaf), 4);

        // Move non-empty Parent directly under root -> Parent depth 1, ChildDir 2, leaf 3!
        index
            .apply_usn_changes(
                &[UsnChange::Rename {
                    file_ref: FileRef::new(20, 1),
                    old_parent_ref: Some(FileRef::new(10, 1)),
                    old_name: Some("Parent".into()),
                    new_parent_ref: FileRef::new(5, 1),
                    new_name: "Parent".into(),
                    is_dir: true,
                    file_attributes: FILE_ATTR_DIRECTORY,
                    timestamp: 200,
                }],
                None,
            )
            .unwrap();
        assert_eq!(index.size_of(grand), 300);
        assert_eq!(index.depth_of(parent), 1);
        assert_eq!(index.depth_of(child_dir), 2);
        assert_eq!(index.depth_of(leaf), 3);

        // Delete Parent first, then ChildDir/leaf -> root size must NOT double-subtract!
        let root = index.root_entry_id();
        assert_eq!(index.size_of(root), 800);
        index
            .apply_usn_changes(
                &[
                    UsnChange::Delete {
                        file_ref: FileRef::new(20, 1),
                        parent_ref: FileRef::new(5, 1),
                        name: "Parent".into(),
                    },
                    UsnChange::Delete {
                        file_ref: FileRef::new(30, 1),
                        parent_ref: FileRef::new(20, 1),
                        name: "ChildDir".into(),
                    },
                    UsnChange::Delete {
                        file_ref: FileRef::new(40, 1),
                        parent_ref: FileRef::new(30, 1),
                        name: "leaf.bin".into(),
                    },
                ],
                None,
            )
            .unwrap();
        assert_eq!(index.size_of(root), 300);

        // Large u64 size >= i64::MAX does not overflow or invert sign.
        let huge = (i64::MAX as u64) + 1234;
        assert!(index.update_file_size(FileRef::new(60, 1), huge));
        assert_eq!(index.size_of(grand), huge);
        assert!(index.update_file_size(FileRef::new(60, 1), 100));
        assert_eq!(index.size_of(grand), 100);

        // 2-node parent cycle terminates immediately without looping 512x.
        let other = (0..index.len_slots() as u32)
            .find(|&i| index.name_of(i) == "OtherDir")
            .unwrap();
        index.parents[grand as usize] = other;
        index.parents[other as usize] = grand;
        let before_grand = index.size_of(grand);
        let before_other = index.size_of(other);
        index.propagate_size_add(grand, 50, None);
        assert_eq!(index.size_of(grand), before_grand + 50);
        assert_eq!(index.size_of(other), before_other + 50);
    }

    #[test]
    fn test_usn_sequence_reuse_hardlink_isolation_dir_attr_and_size_refresh() {
        let entries = vec![
            make_entry(5, 5, ".", true, 0, 100),
            make_entry(10, 5, "DirA", true, 0, 100),
            make_entry(11, 5, "DirB", true, 0, 100),
            make_entry(50, 10, "orig.txt", false, 100, 100),
        ];
        let mut index = VolumeIndex::from_mft_entries(test_identity(), None, entries, 0).unwrap();

        // 1. MFT slot reuse: Create rec=50 with seq=2 retires stale seq=1 and creates new entry.
        index
            .apply_usn_changes(
                &[UsnChange::Create {
                    file_ref: FileRef::new(50, 2),
                    parent_ref: FileRef::new(11, 1),
                    name: "reused.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    timestamp: 200,
                }],
                None,
            )
            .unwrap();

        // Stale Delete with old seq=1 must NOT delete the live seq=2 file!
        index
            .apply_usn_changes(
                &[UsnChange::Delete {
                    file_ref: FileRef::new(50, 1),
                    parent_ref: FileRef::new(11, 1),
                    name: "reused.txt".into(),
                }],
                None,
            )
            .unwrap();

        // Delete with wrong name on seq=2 must NOT delete via wildcard fallback!
        index
            .apply_usn_changes(
                &[UsnChange::Delete {
                    file_ref: FileRef::new(50, 2),
                    parent_ref: FileRef::new(10, 1),
                    name: "other_link.txt".into(),
                }],
                None,
            )
            .unwrap();

        let reused_id = (0..index.len_slots() as u32)
            .find(|&i| !index.hot_entry(i).is_deleted() && index.name_of(i) == "reused.txt")
            .unwrap();

        // 2. MetadataChanged on a directory preserves FILE_ATTR_DIRECTORY even if attrs omits it;
        //    and MetadataChanged on a file refreshes size via callback!
        index
            .apply_usn_changes_with_size_lookup(
                &[
                    UsnChange::MetadataChanged {
                        file_ref: FileRef::new(11, 1),
                        parent_ref: FileRef::new(5, 1),
                        name: "DirB".into(),
                        is_dir: true,
                        file_attributes: FILE_ATTR_HIDDEN,
                        timestamp: 300,
                    },
                    UsnChange::MetadataChanged {
                        file_ref: FileRef::new(50, 2),
                        parent_ref: FileRef::new(11, 1),
                        name: "reused.txt".into(),
                        is_dir: false,
                        file_attributes: FILE_ATTR_ARCHIVE,
                        timestamp: 300,
                    },
                ],
                None,
                |frn, _| (frn == FileRef::new(50, 2)).then_some(4096),
            )
            .unwrap();

        let dir_b = (0..index.len_slots() as u32)
            .find(|&i| index.name_of(i) == "DirB")
            .unwrap();
        assert_ne!(index.file_attrs_of(dir_b) & FILE_ATTR_DIRECTORY, 0);
        assert_eq!(index.size_of(reused_id), 4096);
        assert_eq!(index.size_of(dir_b), 4096);
    }

    #[test]
    fn test_usn_unicode_case_matching_and_rename_retires_stale_seq_zombie() {
        let entries = vec![
            make_entry(5, 5, ".", true, 0, 100),
            make_entry(10, 5, "DirA", true, 0, 100),
            make_entry(11, 5, "DirB", true, 0, 100),
            make_entry(60, 10, "ÜBER.txt", false, 200, 100),
            make_entry(70, 10, "stale_zombie.txt", false, 500, 100),
        ];
        let mut index = VolumeIndex::from_mft_entries(test_identity(), None, entries, 0).unwrap();

        let dir_a = (0..index.len_slots() as u32)
            .find(|&i| index.name_of(i) == "DirA")
            .unwrap();
        assert_eq!(index.size_of(dir_a), 700);
        assert_eq!(index.child_count_of(dir_a), 2);

        // 1. USN Create with lowercase Unicode `über.txt` matches existing `ÜBER.txt` (no duplicate).
        let (st_create, _) = index
            .apply_usn_changes(
                &[UsnChange::Create {
                    file_ref: FileRef::new(60, 1),
                    parent_ref: FileRef::new(10, 1),
                    name: "über.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE | FILE_ATTR_HIDDEN,
                    timestamp: 200,
                }],
                None,
            )
            .unwrap();
        assert_eq!(st_create.created, 0);

        // USN Delete with lowercase Unicode `über.txt` removes `ÜBER.txt` cleanly.
        let (st_del, _) = index
            .apply_usn_changes(
                &[UsnChange::Delete {
                    file_ref: FileRef::new(60, 1),
                    parent_ref: FileRef::new(10, 1),
                    name: "über.txt".into(),
                }],
                None,
            )
            .unwrap();
        assert_eq!(st_del.deleted, 1);
        assert_eq!(index.size_of(dir_a), 500);
        assert_eq!(index.child_count_of(dir_a), 1);

        // 2. Slot reuse arriving directly as `UsnChange::Rename` (seq=2) must retire stale seq=1 zombie.
        let (st_ren, _) = index
            .apply_usn_changes(
                &[UsnChange::Rename {
                    file_ref: FileRef::new(70, 2),
                    old_parent_ref: Some(FileRef::new(10, 1)),
                    old_name: Some("temp_new.tmp".into()),
                    new_parent_ref: FileRef::new(11, 1),
                    new_name: "born_renamed.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    timestamp: 300,
                }],
                None,
            )
            .unwrap();
        assert_eq!(st_ren.deleted, 1);
        assert_eq!(st_ren.created, 1);
        assert_eq!(index.size_of(dir_a), 0);
        assert_eq!(index.child_count_of(dir_a), 0);
        let live_paths: Vec<String> = (0..index.len_slots() as u32)
            .filter(|&i| !index.hot_entry(i).is_deleted())
            .map(|i| index.full_path(i))
            .collect();
        assert!(!live_paths.iter().any(|p| p.contains("stale_zombie.txt")));
        assert!(live_paths.iter().any(|p| p == r"C:\DirB\born_renamed.txt"));
    }
}
