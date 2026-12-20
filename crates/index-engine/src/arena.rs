use crate::error::{EngineError, Result};

/// Each arena slab is 4 MiB (`1 << 22` bytes), giving 22 offset bits + 10 chunk bits = 4 GiB max arena.
pub const CHUNK_SHIFT: u32 = 22;
pub const CHUNK_SIZE: usize = 1 << CHUNK_SHIFT;
pub const CHUNK_OFFSET_MASK: u32 = (CHUNK_SIZE as u32) - 1;
pub const MAX_CHUNKS: usize = 1 << (32 - CHUNK_SHIFT);

/// Maximum UTF-8 byte length stored in `HotEntry`'s 10-bit length field.
/// NTFS filenames are at most 255 UTF-16 code units (<= 765 UTF-8 bytes), well below 1023.
pub const MAX_NAME_BYTES: usize = 1023;

/// Compact 4-byte handle into [`NameArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(transparent)]
pub struct NameLoc(pub u32);

impl NameLoc {
    #[inline]
    pub const fn new(chunk_idx: usize, offset: usize) -> Self {
        Self(((chunk_idx as u32) << CHUNK_SHIFT) | (offset as u32 & CHUNK_OFFSET_MASK))
    }

    #[inline]
    pub const fn chunk_idx(self) -> usize {
        (self.0 >> CHUNK_SHIFT) as usize
    }

    #[inline]
    pub const fn offset(self) -> usize {
        (self.0 & CHUNK_OFFSET_MASK) as usize
    }
}

/// Contiguous chunked UTF-8 string pool.
///
/// Invariant: Every byte slice written into `chunks` is valid UTF-8, allowing zero-cost `&str` slicing
/// without re-running UTF-8 validation on hot paths.
#[derive(Debug, Clone, Default)]
pub struct NameArena {
    chunks: Vec<Vec<u8>>,
    dead_bytes: usize,
}

impl NameArena {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity_bytes(estimated_bytes: usize) -> Self {
        let initial_cap = estimated_bytes.clamp(64 * 1024, CHUNK_SIZE);
        Self {
            chunks: vec![Vec::with_capacity(initial_cap)],
            dead_bytes: 0,
        }
    }

    /// Reconstructs an arena from raw validated UTF-8 chunks (used by snapshot loader).
    pub(crate) fn from_raw_chunks(chunks: Vec<Vec<u8>>) -> Result<Self> {
        if chunks.len() > MAX_CHUNKS {
            return Err(EngineError::ArenaFull);
        }
        for chunk in &chunks {
            if chunk.len() > CHUNK_SIZE {
                return Err(EngineError::InvalidSnapshot("arena chunk exceeds 4 MiB"));
            }
            if std::str::from_utf8(chunk).is_err() {
                return Err(EngineError::InvalidSnapshot(
                    "arena chunk contains invalid UTF-8",
                ));
            }
        }
        Ok(Self {
            chunks,
            dead_bytes: 0,
        })
    }

    /// Appends a UTF-8 filename (truncating safely at a char boundary if > 1023 bytes)
    /// and returns `(NameLoc, stored_byte_len)`.
    pub fn push(&mut self, name: &str) -> Result<(NameLoc, u16)> {
        let trimmed = truncate_utf8(name, MAX_NAME_BYTES);
        let bytes = trimmed.as_bytes();
        let len = bytes.len();

        let need_new = match self.chunks.last() {
            None => true,
            Some(c) => c.len() + len > CHUNK_SIZE,
        };
        if need_new {
            if self.chunks.len() >= MAX_CHUNKS {
                return Err(EngineError::ArenaFull);
            }
            self.chunks.push(Vec::with_capacity(CHUNK_SIZE));
        }

        let chunk_idx = self.chunks.len() - 1;
        let chunk = &mut self.chunks[chunk_idx];
        let offset = chunk.len();
        chunk.extend_from_slice(bytes);

        Ok((NameLoc::new(chunk_idx, offset), len as u16))
    }

    #[inline]
    pub fn get_bytes(&self, loc: NameLoc, len: usize) -> &[u8] {
        let chunk = &self.chunks[loc.chunk_idx()];
        let off = loc.offset();
        &chunk[off..off + len]
    }

    #[inline]
    pub fn get_str(&self, loc: NameLoc, len: usize) -> &str {
        let bytes = self.get_bytes(loc, len);
        // SAFETY: `NameArena` only ever writes valid `&str` bytes (`push`) or validated UTF-8 chunks (`from_raw_chunks`),
        // and snapshot loading validates `off`/`off + len` are UTF-8 char boundaries before constructing `HotEntry`.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    }

    /// Safely validates bounds and UTF-8 char boundaries for `(loc, len)`, returning `None`
    /// if the chunk index, byte range, or UTF-8 boundaries are invalid.
    pub fn get_str_checked(&self, loc: NameLoc, len: usize) -> Option<&str> {
        let chunk = self.chunks.get(loc.chunk_idx())?;
        let off = loc.offset();
        let end = off.checked_add(len)?;
        if end > chunk.len() {
            return None;
        }
        let chunk_str = std::str::from_utf8(chunk).ok()?;
        if !chunk_str.is_char_boundary(off) || !chunk_str.is_char_boundary(end) {
            return None;
        }
        Some(&chunk_str[off..end])
    }

    #[inline]
    pub fn mark_dead(&mut self, len: usize) {
        self.dead_bytes += len;
    }

    #[inline]
    pub fn dead_bytes(&self) -> usize {
        self.dead_bytes
    }

    pub fn used_bytes(&self) -> usize {
        self.chunks.iter().map(|c| c.len()).sum()
    }

    pub fn allocated_bytes(&self) -> usize {
        self.chunks.iter().map(|c| c.capacity()).sum()
    }

    pub fn chunks(&self) -> &[Vec<u8>] {
        &self.chunks
    }

    pub fn shrink_to_fit(&mut self) {
        for chunk in &mut self.chunks {
            chunk.shrink_to_fit();
        }
        self.chunks.shrink_to_fit();
    }
}

#[inline]
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_arena_push_and_get() {
        let mut arena = NameArena::new();
        let (l1, n1) = arena.push("notepad.exe").unwrap();
        let (l2, n2) = arena.push("中文测试文档.docx").unwrap();
        assert_eq!(arena.get_str(l1, n1 as usize), "notepad.exe");
        assert_eq!(arena.get_str(l2, n2 as usize), "中文测试文档.docx");
        assert_eq!(
            arena.used_bytes(),
            "notepad.exe".len() + "中文测试文档.docx".len()
        );
    }

    #[test]
    fn test_arena_truncates_safely_on_char_boundary() {
        let mut arena = NameArena::new();
        let huge = "汉".repeat(500); // 1500 UTF-8 bytes
        let (loc, len) = arena.push(&huge).unwrap();
        assert!(len as usize <= MAX_NAME_BYTES);
        assert_eq!(len as usize % 3, 0);
        let s = arena.get_str(loc, len as usize);
        assert!(s.chars().all(|c| c == '汉'));
    }
}
