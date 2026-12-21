use crate::arena::{MAX_CHUNKS, NameArena, NameLoc};
use crate::error::{EngineError, Result};
use crate::store::{
    ExclusionCacheSlot, FLAG_HAS_CASED_UNICODE, FLAG_IS_ASCII, FrnLookup, HotEntry, NO_PARENT,
    SparsePinyinMasks, VolumeIndex, has_cased_unicode,
};
use crate::util::atomic_replace_file;
use ntfs_core::{MFT_RECORD_ROOT, VolumeIdentity};
use std::collections::HashSet;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

const SNAPSHOT_MAGIC: [u8; 4] = *b"REVT";
const SNAPSHOT_VERSION: u32 = 2; // v2 includes ctimes, file_attrs, and recomputed folder sizes/depths
const HEADER_SIZE: usize = 36;
/// Safety upper bound on decompressed snapshot payload (2 GiB) to prevent OOM from crafted headers/LZ4 bombs.
const MAX_SNAPSHOT_UNCOMPRESSED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Initial preallocation cap before decompression completes and verifies CRC.
const MAX_INITIAL_DECOMPRESS_PREALLOC: usize = 64 * 1024 * 1024;
/// Fixed per-entry payload byte count: hot(8) + parent(4) + frn_rec(4) + frn_seq(2) + size(8) + mtime(8) + ctime(8) + attrs(4).
const BYTES_PER_ENTRY_RECORD: usize = 46;

#[derive(Debug, Clone, Copy)]
pub struct SnapshotIoStats {
    pub entries: usize,
    pub uncompressed_bytes: u64,
    pub compressed_bytes: u64,
    pub elapsed_ms: f64,
}

impl SnapshotIoStats {
    pub fn compression_ratio(&self) -> f64 {
        if self.compressed_bytes == 0 {
            1.0
        } else {
            self.uncompressed_bytes as f64 / self.compressed_bytes as f64
        }
    }
}

/// Serialized snapshot payload prepared under lock so compression and disk fsync run lock-free.
pub struct PreparedSnapshot {
    payload: Vec<u8>,
    entries: usize,
    uncompressed_bytes: u64,
    payload_crc: u32,
}

struct CrcCountingWriter<W: Write> {
    inner: W,
    hasher: crc32fast::Hasher,
    count: u64,
}

impl<W: Write> CrcCountingWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: crc32fast::Hasher::new(),
            count: 0,
        }
    }

    fn finish(self) -> (W, u64, u32) {
        (self.inner, self.count, self.hasher.finalize())
    }
}

impl<W: Write> Write for CrcCountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        self.count += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn build_header(
    uncompressed_bytes: u64,
    compressed_bytes: u64,
    payload_crc: u32,
) -> [u8; HEADER_SIZE] {
    let mut header = [0u8; HEADER_SIZE];
    header[0..4].copy_from_slice(&SNAPSHOT_MAGIC);
    header[4..8].copy_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    header[8..12].copy_from_slice(&0u32.to_le_bytes());
    header[12..20].copy_from_slice(&uncompressed_bytes.to_le_bytes());
    header[20..28].copy_from_slice(&compressed_bytes.to_le_bytes());
    header[28..32].copy_from_slice(&payload_crc.to_le_bytes());
    let header_crc = crc32fast::hash(&header[0..32]);
    header[32..36].copy_from_slice(&header_crc.to_le_bytes());
    header
}

fn make_tmp_path(path: &Path) -> PathBuf {
    let mut tmp_os = path.as_os_str().to_os_string();
    tmp_os.push(".tmp");
    PathBuf::from(tmp_os)
}

/// Phase 1 (under shared read lock when already compacted): capture serialized payload bytes.
pub fn prepare_snapshot_clean(index: &VolumeIndex) -> Result<PreparedSnapshot> {
    if index.needs_compaction() {
        return Err(EngineError::InvalidSnapshot(
            "cannot prepare snapshot from uncompacted index under read lock",
        ));
    }

    let est = index.arena.used_bytes() + index.hot.len() * BYTES_PER_ENTRY_RECORD + 256;
    let payload = Vec::with_capacity(est);
    let mut bw = BufWriter::with_capacity(64 * 1024, CrcCountingWriter::new(payload));
    encode_payload(index, &mut bw)?;
    let crc_writer = bw.into_inner().map_err(|e| e.into_error())?;
    let (payload, uncompressed_bytes, payload_crc) = crc_writer.finish();
    Ok(PreparedSnapshot {
        payload,
        entries: index.live_len(),
        uncompressed_bytes,
        payload_crc,
    })
}

/// Phase 1 (under index write lock): compact if needed and capture serialized payload bytes.
pub fn prepare_snapshot(index: &mut VolumeIndex) -> Result<PreparedSnapshot> {
    if index.needs_compaction() {
        index.compact_and_resort()?;
    }
    prepare_snapshot_clean(index)
}

/// Phase 2 (lock-free): LZ4-compress a prepared payload directly to `.tmp`, rewrite header, fsync, and atomically replace.
pub fn write_prepared_snapshot(snap: PreparedSnapshot, path: &Path) -> Result<SnapshotIoStats> {
    let started = Instant::now();
    let tmp_path = make_tmp_path(path);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let write_res: Result<u64> = (|| {
        let mut file = File::create(&tmp_path)?;
        file.write_all(&[0u8; HEADER_SIZE])?;
        let compressed_bytes = {
            let bw = BufWriter::with_capacity(1024 * 1024, &mut file);
            let mut encoder = lz4_flex::frame::FrameEncoder::new(bw);
            encoder.write_all(&snap.payload)?;
            let mut bw = encoder.finish().map_err(std::io::Error::other)?;
            bw.flush()?;
            let _ = bw.into_inner().map_err(|e| e.into_error())?;
            let end_pos = file.stream_position()?;
            end_pos.saturating_sub(HEADER_SIZE as u64)
        };
        let header = build_header(snap.uncompressed_bytes, compressed_bytes, snap.payload_crc);
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header)?;
        file.sync_all()?;
        drop(file);
        atomic_replace_file(&tmp_path, path)?;
        Ok(compressed_bytes)
    })();
    let compressed_bytes = match write_res {
        Ok(c) => c,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    Ok(SnapshotIoStats {
        entries: snap.entries,
        uncompressed_bytes: snap.uncompressed_bytes,
        compressed_bytes: compressed_bytes + HEADER_SIZE as u64,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Streams a `VolumeIndex` directly through CRC32 + LZ4 frame encoder into `.tmp`,
/// then rewrites the 36-byte header, fsyncs, and atomically replaces `path`.
pub fn save_snapshot(index: &mut VolumeIndex, path: &Path) -> Result<SnapshotIoStats> {
    let started = Instant::now();

    if index.deleted_count > 0
        || !index.dirty_sorted_ids.is_empty()
        || index.sorted_prefix_len != index.hot.len()
    {
        index.compact_and_resort()?;
    }

    let tmp_path = make_tmp_path(path);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let write_res: Result<(u64, u64)> = (|| {
        let mut file = File::create(&tmp_path)?;
        file.write_all(&[0u8; HEADER_SIZE])?;
        let (uncompressed_bytes, payload_crc) = {
            let bw = BufWriter::with_capacity(1024 * 1024, &mut file);
            let encoder = lz4_flex::frame::FrameEncoder::new(bw);
            let mut crc_writer = CrcCountingWriter::new(encoder);
            encode_payload(index, &mut crc_writer)?;
            let (encoder, uncompressed_bytes, payload_crc) = crc_writer.finish();
            let mut bw = encoder.finish().map_err(std::io::Error::other)?;
            bw.flush()?;
            let _ = bw.into_inner().map_err(|e| e.into_error())?;
            (uncompressed_bytes, payload_crc)
        };
        let end_pos = file.stream_position()?;
        let compressed_bytes = end_pos.saturating_sub(HEADER_SIZE as u64);
        let header = build_header(uncompressed_bytes, compressed_bytes, payload_crc);
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&header)?;
        file.sync_all()?;
        drop(file);
        atomic_replace_file(&tmp_path, path)?;
        Ok((uncompressed_bytes, compressed_bytes))
    })();

    let (uncompressed_bytes, compressed_bytes) = match write_res {
        Ok(pair) => pair,
        Err(err) => {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    Ok(SnapshotIoStats {
        entries: index.live_len(),
        uncompressed_bytes,
        compressed_bytes: compressed_bytes + HEADER_SIZE as u64,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    })
}

pub fn load_snapshot(path: &Path) -> Result<(VolumeIndex, SnapshotIoStats)> {
    let started = Instant::now();
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut reader = BufReader::with_capacity(1024 * 1024, file);

    let mut header = [0u8; HEADER_SIZE];
    reader
        .read_exact(&mut header)
        .map_err(|_| EngineError::InvalidSnapshot("file smaller than 36-byte snapshot header"))?;

    if header[0..4] != SNAPSHOT_MAGIC {
        return Err(EngineError::InvalidSnapshot(
            "bad magic bytes (expected REVT)",
        ));
    }
    let version = u32::from_le_bytes(header[4..8].try_into().unwrap());
    if version != SNAPSHOT_VERSION {
        return Err(EngineError::UnsupportedVersion {
            found: version,
            expected: SNAPSHOT_VERSION,
        });
    }
    let expected_hdr_crc = u32::from_le_bytes(header[32..36].try_into().unwrap());
    let actual_hdr_crc = crc32fast::hash(&header[0..32]);
    if expected_hdr_crc != actual_hdr_crc {
        return Err(EngineError::ChecksumMismatch {
            expected: expected_hdr_crc,
            actual: actual_hdr_crc,
        });
    }

    let uncompressed_bytes = u64::from_le_bytes(header[12..20].try_into().unwrap());
    let compressed_bytes = u64::from_le_bytes(header[20..28].try_into().unwrap());
    let expected_payload_crc = u32::from_le_bytes(header[28..32].try_into().unwrap());

    if uncompressed_bytes > MAX_SNAPSHOT_UNCOMPRESSED_BYTES {
        return Err(EngineError::InvalidSnapshot(
            "uncompressed snapshot size exceeds safety limit",
        ));
    }
    if compressed_bytes > MAX_SNAPSHOT_UNCOMPRESSED_BYTES {
        return Err(EngineError::InvalidSnapshot(
            "compressed snapshot size exceeds safety limit",
        ));
    }
    let expected_end = (HEADER_SIZE as u64)
        .checked_add(compressed_bytes)
        .ok_or(EngineError::InvalidSnapshot("compressed size overflow"))?;
    if file_len < expected_end {
        return Err(EngineError::InvalidSnapshot("truncated compressed payload"));
    }

    let comp_len = usize::try_from(compressed_bytes)
        .map_err(|_| EngineError::InvalidSnapshot("compressed size overflows usize"))?;
    let mut compressed = vec![0u8; comp_len];
    reader.read_exact(&mut compressed)?;

    let initial_cap = usize::try_from(uncompressed_bytes)
        .unwrap_or(MAX_INITIAL_DECOMPRESS_PREALLOC)
        .min(MAX_INITIAL_DECOMPRESS_PREALLOC);
    let mut payload = Vec::with_capacity(initial_cap);
    {
        let decoder = lz4_flex::frame::FrameDecoder::new(compressed.as_slice());
        // Read at most `uncompressed_bytes + 1` bytes so LZ4 bombs fail fast without OOM.
        let mut bounded = decoder.take(uncompressed_bytes.saturating_add(1));
        bounded.read_to_end(&mut payload)?;
    }

    if payload.len() as u64 != uncompressed_bytes {
        return Err(EngineError::InvalidSnapshot(
            "decompressed length does not match header",
        ));
    }

    let actual_payload_crc = crc32fast::hash(&payload);
    if expected_payload_crc != actual_payload_crc {
        return Err(EngineError::ChecksumMismatch {
            expected: expected_payload_crc,
            actual: actual_payload_crc,
        });
    }

    let index = decode_payload(&payload)?;
    let stats = SnapshotIoStats {
        entries: index.live_len(),
        uncompressed_bytes,
        compressed_bytes: compressed_bytes + HEADER_SIZE as u64,
        elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
    };
    Ok((index, stats))
}

fn encode_payload<W: Write>(index: &VolumeIndex, out: &mut W) -> Result<()> {
    write_str(out, &index.identity.mount_point)?;
    write_str(out, &index.identity.device_path)?;
    write_str(out, &index.identity.volume_guid)?;
    write_str(out, &index.identity.label)?;
    out.write_all(&index.identity.serial_number.to_le_bytes())?;
    out.write_all(&[index.volume_id])?;

    match index.usn_journal_id {
        Some(id) => {
            out.write_all(&[1])?;
            out.write_all(&id.to_le_bytes())?;
        }
        None => out.write_all(&[0])?,
    }
    match index.last_usn {
        Some(usn) => {
            out.write_all(&[1])?;
            out.write_all(&usn.to_le_bytes())?;
        }
        None => out.write_all(&[0])?,
    }

    let n = index.hot.len() as u32;
    out.write_all(&n.to_le_bytes())?;
    out.write_all(&(index.sorted_prefix_len as u32).to_le_bytes())?;
    out.write_all(&index.root_entry_id.to_le_bytes())?;

    let chunks = index.arena.chunks();
    out.write_all(&(chunks.len() as u32).to_le_bytes())?;
    for chunk in chunks {
        out.write_all(&(chunk.len() as u32).to_le_bytes())?;
        out.write_all(chunk)?;
    }

    for h in &index.hot {
        out.write_all(&h.name_loc.0.to_le_bytes())?;
        out.write_all(&h.meta_pack.to_le_bytes())?;
    }
    write_u32_slice_le(out, &index.parents)?;
    write_u32_slice_le(out, &index.frn_records)?;
    write_u16_slice_le(out, &index.frn_seqs)?;
    let mut sz_buf = [0u8; 4096];
    let mut sz_pos = 0usize;
    for (i, &sz) in index.sizes.iter().enumerate() {
        let raw_sz = if index.hot[i].is_dir() { 0 } else { sz };
        sz_buf[sz_pos..sz_pos + 8].copy_from_slice(&raw_sz.to_le_bytes());
        sz_pos += 8;
        if sz_pos == sz_buf.len() {
            out.write_all(&sz_buf)?;
            sz_pos = 0;
        }
    }
    if sz_pos > 0 {
        out.write_all(&sz_buf[..sz_pos])?;
    }
    write_i64_slice_le(out, &index.mtimes)?;
    write_i64_slice_le(out, &index.ctimes)?;
    write_u32_slice_le(out, &index.file_attrs)?;
    Ok(())
}

fn write_u32_slice_le<W: Write>(out: &mut W, vals: &[u32]) -> std::io::Result<()> {
    let mut buf = [0u8; 4096];
    for chunk in vals.chunks(buf.len() / 4) {
        let mut off = 0usize;
        for &v in chunk {
            buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
            off += 4;
        }
        out.write_all(&buf[..off])?;
    }
    Ok(())
}

fn write_u16_slice_le<W: Write>(out: &mut W, vals: &[u16]) -> std::io::Result<()> {
    let mut buf = [0u8; 4096];
    for chunk in vals.chunks(buf.len() / 2) {
        let mut off = 0usize;
        for &v in chunk {
            buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
            off += 2;
        }
        out.write_all(&buf[..off])?;
    }
    Ok(())
}

fn write_i64_slice_le<W: Write>(out: &mut W, vals: &[i64]) -> std::io::Result<()> {
    let mut buf = [0u8; 4096];
    for chunk in vals.chunks(buf.len() / 8) {
        let mut off = 0usize;
        for &v in chunk {
            buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
            off += 8;
        }
        out.write_all(&buf[..off])?;
    }
    Ok(())
}

fn decode_payload(buf: &[u8]) -> Result<VolumeIndex> {
    let mut c = CursorSlice::new(buf);
    let mount_point = c.read_str()?;
    let device_path = c.read_str()?;
    let volume_guid = c.read_str()?;
    let label = c.read_str()?;
    let serial_number = c.read_u32()?;
    let volume_id = c.read_u8()?;

    let usn_journal_id = if c.read_u8()? != 0 {
        Some(c.read_u64()?)
    } else {
        None
    };
    let last_usn = if c.read_u8()? != 0 {
        Some(c.read_i64()?)
    } else {
        None
    };

    let n = c.read_u32()? as usize;
    let sorted_prefix_len = c.read_u32()? as usize;
    let root_entry_id = c.read_u32()?;
    if sorted_prefix_len > n {
        return Err(EngineError::InvalidSnapshot(
            "sorted_prefix_len exceeds entry count",
        ));
    }
    if root_entry_id != NO_PARENT && (root_entry_id as usize) >= n {
        return Err(EngineError::InvalidSnapshot("root_entry_id out of bounds"));
    }

    let chunk_count = c.read_u32()? as usize;
    if chunk_count > MAX_CHUNKS || chunk_count > c.remaining() / 4 {
        return Err(EngineError::InvalidSnapshot(
            "chunk_count exceeds payload bounds or MAX_CHUNKS",
        ));
    }
    let mut chunks = Vec::with_capacity(chunk_count);
    for _ in 0..chunk_count {
        let len = c.read_u32()? as usize;
        let bytes = c.read_bytes(len)?;
        chunks.push(bytes.to_vec());
    }
    let arena = NameArena::from_raw_chunks(chunks)?;

    let required_entry_bytes =
        n.checked_mul(BYTES_PER_ENTRY_RECORD)
            .ok_or(EngineError::InvalidSnapshot(
                "entry count byte size overflow",
            ))?;
    if required_entry_bytes > c.remaining() {
        return Err(EngineError::InvalidSnapshot(
            "entry count exceeds remaining payload bytes",
        ));
    }

    // `NameArena::from_raw_chunks` already validated every chunk as valid UTF-8.
    let chunk_strs: Vec<&str> = arena
        .chunks()
        .iter()
        .map(|ch| {
            std::str::from_utf8(ch)
                .map_err(|_| EngineError::InvalidSnapshot("arena chunk invalid UTF-8"))
        })
        .collect::<Result<Vec<_>>>()?;

    let mut hot = Vec::with_capacity(n);
    for _ in 0..n {
        let loc = NameLoc(c.read_u32()?);
        let meta = c.read_u32()?;
        let mut entry = HotEntry {
            name_loc: loc,
            meta_pack: meta,
        };
        if entry.is_deleted() {
            return Err(EngineError::InvalidSnapshot(
                "snapshot contains deleted HotEntry",
            ));
        }
        let chunk_idx = entry.name_loc.chunk_idx();
        let off = entry.name_loc.offset();
        let len = entry.name_len();
        let chunk_str = *chunk_strs
            .get(chunk_idx)
            .ok_or(EngineError::InvalidSnapshot(
                "HotEntry chunk index out of bounds",
            ))?;
        let end = off
            .checked_add(len)
            .ok_or(EngineError::InvalidSnapshot("HotEntry offset overflow"))?;
        if end > chunk_str.len() {
            return Err(EngineError::InvalidSnapshot("HotEntry slice out of bounds"));
        }
        if !chunk_str.is_char_boundary(off) || !chunk_str.is_char_boundary(end) {
            return Err(EngineError::InvalidSnapshot(
                "HotEntry slice is not on UTF-8 char boundaries",
            ));
        }
        // Recompute ASCII / cased-Unicode sort flags so crafted/legacy snapshots cannot break strict weak ordering.
        let name_str = &chunk_str[off..end];
        entry.meta_pack &= !(FLAG_IS_ASCII | FLAG_HAS_CASED_UNICODE);
        if name_str.is_ascii() {
            entry.meta_pack |= FLAG_IS_ASCII;
        } else if has_cased_unicode(name_str) {
            entry.meta_pack |= FLAG_HAS_CASED_UNICODE;
        }
        hot.push(entry);
    }

    let mut parents = Vec::with_capacity(n);
    for _ in 0..n {
        let p = c.read_u32()?;
        if p != NO_PARENT && (p as usize) >= n {
            return Err(EngineError::InvalidSnapshot(
                "parent entry_id out of bounds",
            ));
        }
        parents.push(p);
    }

    let mut frn_records = Vec::with_capacity(n);
    let mut max_rec: u32 = MFT_RECORD_ROOT as u32;
    for _ in 0..n {
        let r = c.read_u32()?;
        if r > max_rec && (r as usize) < 16 * 1024 * 1024 {
            max_rec = r;
        }
        frn_records.push(r);
    }

    let mut frn_seqs = Vec::with_capacity(n);
    for _ in 0..n {
        frn_seqs.push(c.read_u16()?);
    }

    let mut sizes = Vec::with_capacity(n);
    for _ in 0..n {
        sizes.push(c.read_u64()?);
    }

    let mut mtimes = Vec::with_capacity(n);
    for _ in 0..n {
        mtimes.push(c.read_i64()?);
    }

    let mut ctimes = Vec::with_capacity(n);
    for _ in 0..n {
        ctimes.push(c.read_i64()?);
    }

    let mut file_attrs = Vec::with_capacity(n);
    for _ in 0..n {
        file_attrs.push(c.read_u32()?);
    }

    if c.remaining() != 0 {
        return Err(EngineError::InvalidSnapshot(
            "unexpected trailing bytes in snapshot payload",
        ));
    }

    let mut frn_lookup = FrnLookup::with_max_record(max_rec);
    for (idx, &rec) in frn_records.iter().enumerate() {
        if !hot[idx].is_deleted() {
            frn_lookup.insert(rec, idx as u32);
        }
    }

    let mut index = VolumeIndex {
        identity: VolumeIdentity {
            mount_point,
            device_path,
            volume_guid,
            label,
            serial_number,
        },
        volume_id,
        usn_journal_id,
        last_usn,
        arena,
        hot,
        parents,
        frn_records,
        frn_seqs,
        sizes,
        mtimes,
        ctimes,
        file_attrs,
        child_counts: Vec::new(),
        depths: Vec::new(),
        pinyin_masks: SparsePinyinMasks::default(),
        root_entry_id,
        sorted_prefix_len,
        dirty_sorted_ids: HashSet::new(),
        deleted_count: 0,
        frn_lookup,
        compaction_epoch: 1,
        exclusion_cache: ExclusionCacheSlot::default(),
    };
    index.rebuild_pinyin_masks();
    index.recompute_dir_aggregates();
    Ok(index)
}

fn write_str<W: Write>(out: &mut W, s: &str) -> std::io::Result<()> {
    let bytes = s.as_bytes();
    out.write_all(&(bytes.len() as u32).to_le_bytes())?;
    out.write_all(bytes)
}

struct CursorSlice<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> CursorSlice<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(EngineError::InvalidSnapshot("cursor overflow"))?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or(EngineError::InvalidSnapshot(
                "unexpected EOF in snapshot payload",
            ))?;
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.read_bytes(2)?.try_into().unwrap()))
    }

    fn read_u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.read_bytes(4)?.try_into().unwrap()))
    }

    fn read_u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.read_bytes(8)?.try_into().unwrap()))
    }

    fn read_i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.read_bytes(8)?.try_into().unwrap()))
    }

    fn read_str(&mut self) -> Result<String> {
        let len = self.read_u32()? as usize;
        let bytes = self.read_bytes(len)?;
        std::str::from_utf8(bytes)
            .map(|s| s.to_string())
            .map_err(|_| EngineError::InvalidSnapshot("invalid UTF-8 string in snapshot"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::query::{CompiledQuery, QueryCancelToken, search_volume};
    use ntfs_core::{FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MftEntry, UsnJournalInfo};

    #[test]
    fn test_snapshot_roundtrip_and_corruption_detection() {
        let id = VolumeIdentity {
            mount_point: "D:".into(),
            device_path: r"\\.\D:".into(),
            volume_guid: r"\\?\Volume{TEST}\".into(),
            label: "Data".into(),
            serial_number: 42,
        };
        let anchor = Some(UsnJournalInfo {
            usn_journal_id: 987654321,
            first_usn: 0,
            next_usn: 123456,
            lowest_valid_usn: 0,
            max_usn: i64::MAX,
        });
        let entries = vec![
            MftEntry {
                file_ref: FileRef::new(5, 5),
                parent_ref: FileRef::new(5, 5),
                name: ".".into(),
                is_dir: true,
                file_attributes: FILE_ATTR_DIRECTORY,
                size: 0,
                mtime: 100,
                ctime: 90,
            },
            MftEntry {
                file_ref: FileRef::new(100, 1),
                parent_ref: FileRef::new(5, 5),
                name: "RustProject".into(),
                is_dir: true,
                file_attributes: FILE_ATTR_DIRECTORY,
                size: 0,
                mtime: 200,
                ctime: 150,
            },
            MftEntry {
                file_ref: FileRef::new(101, 2),
                parent_ref: FileRef::new(100, 1),
                name: "设计方案.md".into(),
                is_dir: false,
                file_attributes: FILE_ATTR_ARCHIVE,
                size: 65_536,
                mtime: 300,
                ctime: 250,
            },
        ];

        let mut index = VolumeIndex::from_mft_entries(id, anchor, entries, 0).unwrap();
        let dir = std::env::temp_dir().join("rust-everything-snap-test");
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("test_vol.db");

        let save_stats = save_snapshot(&mut index, &db_path).unwrap();
        assert_eq!(save_stats.entries, 3);

        let (loaded, load_stats) = load_snapshot(&db_path).unwrap();
        assert_eq!(load_stats.entries, 3);
        assert_eq!(loaded.usn_journal_id(), Some(987654321));
        assert_eq!(loaded.last_usn(), Some(123456));

        let res = search_volume(
            &loaded,
            &CompiledQuery::parse("设计方案"),
            None,
            &QueryCancelToken::never(),
        );
        assert_eq!(res.total_matches, 1);
        assert_eq!(loaded.full_path(res.hits[0]), r"D:\RustProject\设计方案.md");
        assert_eq!(loaded.size_of(res.hits[0]), 65_536);
        assert_eq!(loaded.ctime_of(res.hits[0]), 250);
        // Folder size recomputed automatically on load!
        let dir_id = (0..loaded.len_slots() as u32)
            .find(|&i| loaded.name_of(i) == "RustProject")
            .unwrap();
        assert_eq!(loaded.size_of(dir_id), 65_536);

        let mut raw = std::fs::read(&db_path).unwrap();
        let last = raw.len() - 1;
        raw[last] ^= 0xFF;
        std::fs::write(&db_path, raw).unwrap();
        assert!(load_snapshot(&db_path).is_err());

        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn test_snapshot_rejects_utf8_mid_char_boundary_lz4_bomb_and_malformed_payloads() {
        let id = VolumeIdentity {
            mount_point: "C:".into(),
            device_path: r"\\.\C:".into(),
            volume_guid: "snap-sec-guid".into(),
            label: "Sec".into(),
            serial_number: 7,
        };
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
                file_ref: FileRef::new(100, 1),
                parent_ref: FileRef::new(5, 5),
                name: "中文文件.txt".into(),
                is_dir: false,
                file_attributes: FILE_ATTR_ARCHIVE,
                size: 123,
                mtime: 100,
                ctime: 100,
            },
        ];
        let mut index = VolumeIndex::from_mft_entries(id, None, entries, 0).unwrap();

        // 1. Corrupt a HotEntry offset so it slices into the middle of a 3-byte UTF-8 CJK char.
        let cjk_id = (0..index.len_slots() as u32)
            .find(|&i| index.name_of(i) == "中文文件.txt")
            .unwrap();
        let orig_hot = index.hot[cjk_id as usize];
        index.hot[cjk_id as usize].name_loc = NameLoc::new(
            orig_hot.name_loc.chunk_idx(),
            orig_hot.name_loc.offset() + 1,
        );
        let mut bad_payload = Vec::new();
        encode_payload(&index, &mut bad_payload).unwrap();
        assert!(decode_payload(&bad_payload).is_err());

        // Restore valid HotEntry; verify trailing garbage bytes are rejected.
        index.hot[cjk_id as usize] = orig_hot;
        let mut trailing_payload = Vec::new();
        encode_payload(&index, &mut trailing_payload).unwrap();
        trailing_payload.push(0xAA);
        assert!(decode_payload(&trailing_payload).is_err());

        // 2. Verify HotEntry with FLAG_DELETED is rejected.
        index.hot[cjk_id as usize].set_deleted();
        let mut deleted_payload = Vec::new();
        encode_payload(&index, &mut deleted_payload).unwrap();
        assert!(decode_payload(&deleted_payload).is_err());
        index.hot[cjk_id as usize] = orig_hot;

        // 3. Verify LZ4 bomb (decompressed stream larger than declared header length) is rejected safely.
        let dir = std::env::temp_dir().join(format!("re-snap-bomb-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let bomb_path = dir.join("bomb.db");
        let big_zeros = vec![0u8; 256 * 1024];
        let mut compressed = Vec::new();
        {
            let mut enc = lz4_flex::frame::FrameEncoder::new(&mut compressed);
            enc.write_all(&big_zeros).unwrap();
            enc.finish().unwrap();
        }
        let fake_uncompressed: u64 = 64;
        let mut header = [0u8; HEADER_SIZE];
        header[0..4].copy_from_slice(&SNAPSHOT_MAGIC);
        header[4..8].copy_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
        header[12..20].copy_from_slice(&fake_uncompressed.to_le_bytes());
        header[20..28].copy_from_slice(&(compressed.len() as u64).to_le_bytes());
        header[28..32].copy_from_slice(&crc32fast::hash(&big_zeros[..64]).to_le_bytes());
        let hcrc = crc32fast::hash(&header[0..32]);
        header[32..36].copy_from_slice(&hcrc.to_le_bytes());
        let mut file_bytes = Vec::new();
        file_bytes.extend_from_slice(&header);
        file_bytes.extend_from_slice(&compressed);
        std::fs::write(&bomb_path, &file_bytes).unwrap();
        assert!(load_snapshot(&bomb_path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
