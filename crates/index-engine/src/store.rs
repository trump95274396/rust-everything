use crate::arena::{NameArena, NameLoc};
use crate::error::Result;
use ntfs_core::{
    FILE_ATTR_HIDDEN, FILE_ATTR_READONLY, FILE_ATTR_REPARSE_POINT, FILE_ATTR_SYSTEM, FileRef,
    MFT_RECORD_ROOT, MftEntry, UsnChange, UsnJournalInfo, VolumeIdentity,
};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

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
///
/// The primary search loop touches ONLY `hot: Vec<HotEntry>` and `arena: NameArena`.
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

/// Returns true only when `s` contains non-ASCII characters that participate in Unicode casing
/// (e.g. Cyrillic, Greek, accented Latin). Pure CJK + ASCII returns `false`, enabling the SIMD fast path.
#[inline]
pub fn has_cased_unicode(s: &str) -> bool {
    s.chars()
        .any(|c| !c.is_ascii() && (c.is_uppercase() || c.is_lowercase()))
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
    /// Dense array indexed by `record_index` for 98%+ single-link files.
    primary: Vec<u32>,
    /// Fallback map when `record_index >= DENSE_FRN_LIMIT`.
    sparse: HashMap<u32, u32>,
    /// Extra entry IDs for FRNs that have multiple hard links.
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
                let new_cap = (idx + 1).min(DENSE_FRN_LIMIT);
                self.primary.resize(new_cap, EMPTY_SLOT);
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

/// Compact SoA in-memory index for a single NTFS volume.
#[derive(Debug, Clone)]
pub struct VolumeIndex {
    pub(crate) identity: VolumeIdentity,
    pub(crate) volume_id: u8,
    pub(crate) usn_journal_id: Option<u64>,
    pub(crate) last_usn: Option<i64>,

    pub(crate) arena: NameArena,
    /// Hot search array (8 bytes/entry).
    pub(crate) hot: Vec<HotEntry>,
    /// Cold parent entry ID (`NO_PARENT` for volume root or transient orphan).
    pub(crate) parents: Vec<u32>,
    /// Cold 32-bit MFT record index (lower 32 bits of 48-bit record number).
    pub(crate) frn_records: Vec<u32>,
    /// Cold 16-bit MFT sequence number.
    pub(crate) frn_seqs: Vec<u16>,
    /// Cold logical file size (bytes, 0 for directories).
    pub(crate) sizes: Vec<u64>,
    /// Cold last-modified timestamp (Windows FILETIME, 100ns since 1601-01-01 UTC).
    pub(crate) mtimes: Vec<i64>,

    /// Entry ID of the volume root (`MFT_RECORD_ROOT`, record index 5).
    pub(crate) root_entry_id: u32,
    /// Entries `0..sorted_prefix_len` (excluding `dirty_sorted_ids` and tombstones) are strictly pre-sorted.
    pub(crate) sorted_prefix_len: usize,
    /// Entries inside `0..sorted_prefix_len` that were renamed in-place and await next compaction.
    pub(crate) dirty_sorted_ids: HashSet<u32>,
    /// Total tombstoned entries currently in `hot`.
    pub(crate) deleted_count: usize,
    /// Dense-first FRN -> entry_id(s) lookup table.
    pub(crate) frn_lookup: FrnLookup,
}

impl VolumeIndex {
    /// Builds a compacted, pre-sorted `VolumeIndex` from raw `$MFT` entries.
    pub fn from_mft_entries(
        identity: VolumeIdentity,
        usn_anchor: Option<UsnJournalInfo>,
        entries: Vec<MftEntry>,
        volume_id: u8,
    ) -> Result<Self> {
        let estimated_arena = entries.len().saturating_mul(24);
        let mut arena = NameArena::with_capacity_bytes(estimated_arena);
        let cap = entries.len() + 1;

        let mut hot = Vec::with_capacity(cap);
        let mut parents_frn: Vec<u64> = Vec::with_capacity(cap);
        let mut frn_records = Vec::with_capacity(cap);
        let mut frn_seqs = Vec::with_capacity(cap);
        let mut sizes = Vec::with_capacity(cap);
        let mut mtimes = Vec::with_capacity(cap);

        let mut max_record_idx: u32 = MFT_RECORD_ROOT as u32;
        let mut has_root = false;

        for e in entries {
            let rec_idx = e.file_ref.record_index();
            let rec_u32 = rec_idx as u32;
            if rec_u32 > max_record_idx && (rec_u32 as usize) < DENSE_FRN_LIMIT {
                max_record_idx = rec_u32;
            }

            let (name_ref, is_root) = if rec_idx == MFT_RECORD_ROOT {
                has_root = true;
                (identity.mount_point.as_str(), true)
            } else {
                (e.name.as_str(), false)
            };

            let (loc, len) = arena.push(name_ref)?;
            let is_dir = e.is_dir || is_root;
            hot.push(HotEntry::new(
                loc,
                len,
                name_ref,
                is_dir,
                e.file_attributes,
                volume_id,
            ));
            parents_frn.push(if is_root { u64::MAX } else { e.parent_ref.record_index() });
            frn_records.push(rec_u32);
            frn_seqs.push(e.file_ref.sequence_number());
            sizes.push(if is_dir { 0 } else { e.size });
            mtimes.push(e.mtime);
        }

        if !has_root {
            let (loc, len) = arena.push(&identity.mount_point)?;
            hot.push(HotEntry::new(
                loc,
                len,
                &identity.mount_point,
                true,
                0,
                volume_id,
            ));
            parents_frn.push(u64::MAX);
            frn_records.push(MFT_RECORD_ROOT as u32);
            frn_seqs.push(MFT_RECORD_ROOT as u16);
            sizes.push(0);
            mtimes.push(0);
        }

        // First pass: map every directory FRN -> temporary entry_id so we can resolve parent pointers in O(1).
        let mut frn_lookup = FrnLookup::with_max_record(max_record_idx);
        let mut root_entry_id = NO_PARENT;
        for (idx, (&rec, &h)) in frn_records.iter().zip(hot.iter()).enumerate() {
            let id = idx as u32;
            frn_lookup.insert(rec, id);
            if rec as u64 == MFT_RECORD_ROOT && h.is_dir() {
                root_entry_id = id;
            }
        }

        let mut parents = Vec::with_capacity(hot.len());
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
            root_entry_id,
            sorted_prefix_len: 0,
            dirty_sorted_ids: HashSet::new(),
            deleted_count: 0,
            frn_lookup,
        };

        index.compact_and_resort()?;
        Ok(index)
    }

    pub fn identity(&self) -> &VolumeIdentity {
        &self.identity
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
    pub fn parent_of(&self, entry_id: u32) -> u32 {
        self.parents[entry_id as usize]
    }

    #[inline]
    pub fn size_of(&self, entry_id: u32) -> u64 {
        self.sizes[entry_id as usize]
    }

    #[inline]
    pub fn mtime_of(&self, entry_id: u32) -> i64 {
        self.mtimes[entry_id as usize]
    }

    #[inline]
    pub fn file_ref_of(&self, entry_id: u32) -> FileRef {
        FileRef::new(
            self.frn_records[entry_id as usize] as u64,
            self.frn_seqs[entry_id as usize],
        )
    }

    /// Reconstructs the full Windows path (e.g. `C:\Windows\System32\notepad.exe`) on demand.
    pub fn full_path(&self, entry_id: u32) -> String {
        let mut out = String::new();
        self.write_full_path(entry_id, &mut out);
        out
    }

    /// Writes the full Windows path into a caller-provided reusable buffer (zero extra allocations in hot loops).
    pub fn write_full_path(&self, entry_id: u32, out: &mut String) {
        out.clear();
        if entry_id == self.root_entry_id {
            out.push_str(&self.identity.mount_point);
            return;
        }

        let mut parts: Vec<&str> = Vec::with_capacity(12);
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
            parts.push(self.name_of(cur));
            let next = self.parents[cur as usize];
            if next == cur {
                break;
            }
            cur = next;
        }

        out.push_str(&self.identity.mount_point);
        if !reached_root {
            out.push_str(r"\<orphan>");
        }
        for part in parts.iter().rev() {
            out.push('\\');
            out.push_str(part);
        }
    }

    /// Reconstructs only the parent directory path (e.g. `C:\Windows\System32`), matching Everything's "Path" column.
    pub fn parent_path(&self, entry_id: u32) -> String {
        let p = self.parents[entry_id as usize];
        if p == NO_PARENT {
            if entry_id == self.root_entry_id {
                String::new()
            } else {
                format!(r"{}\<orphan>", self.identity.mount_point)
            }
        } else {
            self.full_path(p)
        }
    }

    /// Compares two entries by Everything's primary index order: `(is_dir DESC, case_insensitive_name ASC)`.
    #[inline]
    pub fn cmp_entries(&self, a: u32, b: u32) -> Ordering {
        let ha = self.hot[a as usize];
        let hb = self.hot[b as usize];
        // Directories precede files (`true > false`, so compare `hb.is_dir().cmp(&ha.is_dir())`).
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

    /// Removes tombstones, sorts all live entries by `(is_dir DESC, name_ci ASC)`,
    /// and repacks `NameArena` sequentially for optimal linear prefetching.
    pub fn compact_and_resort(&mut self) -> Result<()> {
        let old_len = self.hot.len();
        let mut live_ids: Vec<u32> = (0..old_len as u32)
            .filter(|&id| !self.hot[id as usize].is_deleted())
            .collect();

        live_ids.sort_unstable_by(|&a, &b| self.cmp_entries(a, b));

        let mut old_to_new = vec![NO_PARENT; old_len];
        for (new_idx, &old_id) in live_ids.iter().enumerate() {
            old_to_new[old_id as usize] = new_idx as u32;
        }

        let live_count = live_ids.len();
        let est_bytes = self.arena.used_bytes().saturating_sub(self.arena.dead_bytes());
        let mut new_arena = NameArena::with_capacity_bytes(est_bytes);
        let mut new_hot = Vec::with_capacity(live_count);
        let mut new_parents = Vec::with_capacity(live_count);
        let mut new_frn_records = Vec::with_capacity(live_count);
        let mut new_frn_seqs = Vec::with_capacity(live_count);
        let mut new_sizes = Vec::with_capacity(live_count);
        let mut new_mtimes = Vec::with_capacity(live_count);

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
            new_h.meta_pack = (old_h.meta_pack & !META_LEN_MASK) | ((new_len as u32) & META_LEN_MASK);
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
            new_sizes.push(self.sizes[old_u]);
            new_mtimes.push(self.mtimes[old_u]);
            new_frn_lookup.insert(rec, new_idx as u32);
        }

        let new_root = if self.root_entry_id != NO_PARENT
            && (self.root_entry_id as usize) < old_len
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
        self.root_entry_id = new_root;
        self.sorted_prefix_len = live_count;
        self.dirty_sorted_ids.clear();
        self.deleted_count = 0;
        self.frn_lookup = new_frn_lookup;

        Ok(())
    }

    /// Resolves a parent FRN to its live directory `entry_id` (or `NO_PARENT` if unknown).
    fn resolve_dir_frn(&self, parent_ref: FileRef) -> u32 {
        let rec = parent_ref.record_index() as u32;
        self.frn_lookup
            .get_all(rec)
            .into_iter()
            .find(|&id| !self.hot[id as usize].is_deleted() && self.hot[id as usize].is_dir())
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
    ) -> Result<u32> {
        let (loc, len) = self.arena.push(name)?;
        let entry_id = self.hot.len() as u32;
        self.hot.push(HotEntry::new(
            loc,
            len,
            name,
            is_dir,
            file_attributes,
            self.volume_id,
        ));
        self.parents.push(parent_id);
        let rec_idx = file_ref.record_index() as u32;
        self.frn_records.push(rec_idx);
        self.frn_seqs.push(file_ref.sequence_number());
        self.sizes.push(if is_dir { 0 } else { size });
        self.mtimes.push(mtime);
        self.frn_lookup.insert(rec_idx, entry_id);
        Ok(entry_id)
    }

    fn mark_entry_deleted(&mut self, entry_id: u32) {
        let idx = entry_id as usize;
        if idx >= self.hot.len() || self.hot[idx].is_deleted() {
            return;
        }
        let len = self.hot[idx].name_len();
        self.hot[idx].set_deleted();
        self.arena.mark_dead(len);
        self.deleted_count += 1;
        self.dirty_sorted_ids.remove(&entry_id);
        let rec = self.frn_records[idx];
        self.frn_lookup.remove(rec, entry_id);
    }

    /// Finds an existing live entry for `file_ref` matching `(parent_id, name)` if provided.
    fn find_matching_entry(
        &self,
        file_ref: FileRef,
        parent_id: Option<u32>,
        name: Option<&str>,
    ) -> Option<u32> {
        let candidates = self.frn_lookup.get_all(file_ref.record_index() as u32);
        let live: Vec<u32> = candidates
            .into_iter()
            .filter(|&id| !self.hot[id as usize].is_deleted())
            .collect();
        if live.is_empty() {
            return None;
        }
        if let (Some(pid), Some(target_name)) = (parent_id, name)
            && let Some(&exact) = live.iter().find(|&&id| {
                self.parents[id as usize] == pid
                    && self.name_of(id).eq_ignore_ascii_case(target_name)
            })
        {
            return Some(exact);
        }
        if let Some(target_name) = name
            && let Some(&by_name) = live
                .iter()
                .find(|&&id| self.name_of(id).eq_ignore_ascii_case(target_name))
        {
            return Some(by_name);
        }
        if live.len() == 1 {
            Some(live[0])
        } else {
            None
        }
    }

    /// Applies normalized USN incremental change events to the index.
    ///
    /// Returns `(ApplyUsnStats, hardlink_frns_to_sync)` where `hardlink_frns_to_sync` lists
    /// any FRNs that received `USN_REASON_HARD_LINK_CHANGE` and should be synced via `sync_frn_entries`.
    pub fn apply_usn_changes(
        &mut self,
        changes: &[UsnChange],
        new_usn: Option<i64>,
    ) -> Result<(ApplyUsnStats, Vec<FileRef>)> {
        let mut stats = ApplyUsnStats::default();
        let mut hardlinks_to_sync = Vec::new();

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
                    let parent_id = self.resolve_dir_frn(*parent_ref);
                    if let Some(existing) =
                        self.find_matching_entry(*file_ref, Some(parent_id), Some(name))
                    {
                        self.hot[existing as usize].update_file_attributes(*file_attributes);
                        self.mtimes[existing as usize] = *timestamp;
                    } else {
                        self.append_entry(
                            *file_ref,
                            parent_id,
                            name,
                            *is_dir,
                            *file_attributes,
                            0,
                            *timestamp,
                        )?;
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
                        self.find_matching_entry(*file_ref, Some(parent_id), Some(name))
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
                    let old_parent_id = old_parent_ref.map(|p| self.resolve_dir_frn(p));
                    let new_parent_id = self.resolve_dir_frn(*new_parent_ref);

                    if let Some(existing) =
                        self.find_matching_entry(*file_ref, old_parent_id, old_name.as_deref())
                    {
                        // Update IN-PLACE so directory renames/moves preserve all children's `parent_id` in O(1)!
                        let idx = existing as usize;
                        let old_len = self.hot[idx].name_len();
                        let (new_loc, new_len) = self.arena.push(new_name)?;
                        self.arena.mark_dead(old_len);
                        self.hot[idx] = HotEntry::new(
                            new_loc,
                            new_len,
                            new_name,
                            *is_dir || self.hot[idx].is_dir(),
                            *file_attributes,
                            self.volume_id,
                        );
                        self.parents[idx] = new_parent_id;
                        self.mtimes[idx] = *timestamp;
                        if idx < self.sorted_prefix_len {
                            self.dirty_sorted_ids.insert(existing);
                        }
                        stats.renamed += 1;
                    } else {
                        self.append_entry(
                            *file_ref,
                            new_parent_id,
                            new_name,
                            *is_dir,
                            *file_attributes,
                            0,
                            *timestamp,
                        )?;
                        stats.created += 1;
                    }
                }
                UsnChange::MetadataChanged {
                    file_ref,
                    file_attributes,
                    timestamp,
                    ..
                } => {
                    for id in self.frn_lookup.get_all(file_ref.record_index() as u32) {
                        let idx = id as usize;
                        if !self.hot[idx].is_deleted() {
                            self.hot[idx].update_file_attributes(*file_attributes);
                            self.mtimes[idx] = *timestamp;
                            stats.metadata_updated += 1;
                        }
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

        // Trigger automatic compaction if incremental tail or tombstones exceed thresholds.
        let tail_len = self.hot.len().saturating_sub(self.sorted_prefix_len);
        let dirty_total = tail_len + self.dirty_sorted_ids.len();
        let delete_threshold = (self.hot.len() / 16).max(4096);
        if dirty_total > 4096 || self.deleted_count > delete_threshold {
            self.compact_and_resort()?;
            stats.compacted = true;
        }

        Ok((stats, hardlinks_to_sync))
    }

    /// Reconciles all hard links & authoritative metadata for a single FRN against fresh MFT entries.
    pub fn sync_frn_entries(&mut self, file_ref: FileRef, fresh_entries: &[MftEntry]) -> Result<()> {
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
                self.hot[idx].update_file_attributes(fresh.file_attributes);
                self.sizes[idx] = if fresh.is_dir { 0 } else { fresh.size };
                self.mtimes[idx] = fresh.mtime;
            } else {
                self.append_entry(
                    fresh.file_ref,
                    parent_id,
                    &fresh.name,
                    fresh.is_dir,
                    fresh.file_attributes,
                    fresh.size,
                    fresh.mtime,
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

    /// Computes exact in-memory footprint across every SoA column.
    pub fn memory_stats(&self) -> IndexMemoryStats {
        let hot_bytes = self.hot.capacity() * size_of::<HotEntry>();
        let cold_bytes = self.parents.capacity() * size_of::<u32>()
            + self.frn_records.capacity() * size_of::<u32>()
            + self.frn_seqs.capacity() * size_of::<u16>()
            + self.sizes.capacity() * size_of::<u64>()
            + self.mtimes.capacity() * size_of::<i64>();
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
    fn test_build_presorted_paths_and_usn_dir_rename_is_o1() {
        let entries = vec![
            make_entry(5, 5, ".", true, 0, 100),
            make_entry(100, 5, "Projects", true, 0, 100),
            make_entry(101, 100, "rust-everything", true, 0, 100),
            make_entry(200, 101, "Cargo.toml", false, 512, 200),
            make_entry(201, 101, "README.md", false, 1024, 300),
            make_entry(202, 5, "alpha.txt", false, 10, 50),
        ];

        let mut index = VolumeIndex::from_mft_entries(test_identity(), None, entries, 0).unwrap();
        assert_eq!(index.live_len(), 6);

        // Verify sorted order: directories first (C:, Projects, rust-everything), then files (alpha.txt, Cargo.toml, README.md).
        let names: Vec<&str> = (0..index.len_slots() as u32)
            .map(|id| index.name_of(id))
            .collect();
        assert_eq!(
            names,
            vec!["C:", "Projects", "rust-everything", "alpha.txt", "Cargo.toml", "README.md"]
        );

        let cargo_id = (0..index.len_slots() as u32)
            .find(|&id| index.name_of(id) == "Cargo.toml")
            .unwrap();
        assert_eq!(
            index.full_path(cargo_id),
            r"C:\Projects\rust-everything\Cargo.toml"
        );

        // Rename parent folder `Projects` -> `Workspace` via USN: child path must update immediately!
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

        // Create and delete a file via USN.
        index
            .apply_usn_changes(
                &[UsnChange::Create {
                    file_ref: FileRef::new(300, 1),
                    parent_ref: FileRef::new(101, 1),
                    name: "新建文档.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    timestamp: 1000,
                }],
                Some(600),
            )
            .unwrap();
        assert_eq!(index.live_len(), 7);
        let new_id = (0..index.len_slots() as u32)
            .find(|&id| !index.hot_entry(id).is_deleted() && index.name_of(id) == "新建文档.txt")
            .unwrap();
        assert_eq!(
            index.full_path(new_id),
            r"C:\Workspace\rust-everything\新建文档.txt"
        );

        index
            .apply_usn_changes(
                &[UsnChange::Delete {
                    file_ref: FileRef::new(300, 1),
                    parent_ref: FileRef::new(101, 1),
                    name: "新建文档.txt".into(),
                }],
                Some(700),
            )
            .unwrap();
        assert_eq!(index.live_len(), 6);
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

        // Sync FRN 50: link1.dll removed, link2.dll in DirB added with updated size.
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
}
