use crate::engine::SearchRow;
use crate::error::Result;
use crate::store::VolumeIndex;
use crate::time_util::{format_filetime, local_utc_offset_secs};
use ntfs_core::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MFT_RECORD_ROOT, MftEntry, VolumeIdentity,
};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::Path;

/// Maximum `.efu` file size accepted by [`import_efu`] (512 MiB).
const MAX_EFU_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Row data used when exporting search results to `.efu`, `.csv`, or `.txt`.
#[derive(Debug, Clone)]
pub struct ExportRow {
    pub full_path: String,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub file_attributes: u32,
    pub is_dir: bool,
}

impl From<&SearchRow> for ExportRow {
    fn from(r: &SearchRow) -> Self {
        Self {
            full_path: r.full_path.clone(),
            size: r.size,
            mtime: r.mtime,
            ctime: r.ctime,
            file_attributes: r.file_attributes,
            is_dir: r.is_dir,
        }
    }
}

/// Supported streaming export file formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Efu,
    Csv,
    Txt,
}

impl ExportFormat {
    pub fn from_path(path: &Path) -> Self {
        match path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref()
        {
            Some("csv") => Self::Csv,
            Some("txt") => Self::Txt,
            _ => Self::Efu,
        }
    }
}

/// Streaming exporter writing `.efu`, `.csv` (UTF-8 BOM), or `.txt` rows directly to disk.
pub struct StreamExporter {
    writer: BufWriter<File>,
    format: ExportFormat,
    tz_offset: i64,
    count: usize,
    finished: bool,
}

impl StreamExporter {
    pub fn create(path: &Path, format: ExportFormat) -> Result<Self> {
        let file = File::create(path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        let tz_offset = if format == ExportFormat::Csv {
            local_utc_offset_secs()
        } else {
            0
        };
        match format {
            ExportFormat::Efu => {
                writeln!(
                    writer,
                    "Filename,Size,Date Modified,Date Created,Attributes"
                )?;
            }
            ExportFormat::Csv => {
                writer.write_all(&[0xEF, 0xBB, 0xBF])?;
                writeln!(writer, "Path,Size,Date Modified,Date Created,Type")?;
            }
            ExportFormat::Txt => {}
        }
        Ok(Self {
            writer,
            format,
            tz_offset,
            count: 0,
            finished: false,
        })
    }

    pub fn write_fields(
        &mut self,
        full_path: &str,
        size: u64,
        mtime: i64,
        ctime: i64,
        file_attributes: u32,
        is_dir: bool,
    ) -> Result<()> {
        match self.format {
            ExportFormat::Efu => {
                write_csv_quoted(&mut self.writer, full_path)?;
                self.writer.write_all(b",")?;
                if !is_dir {
                    write!(self.writer, "{size}")?;
                }
                self.writer.write_all(b",")?;
                if mtime > 0 {
                    write!(self.writer, "{mtime}")?;
                }
                self.writer.write_all(b",")?;
                if ctime > 0 {
                    write!(self.writer, "{ctime}")?;
                }
                writeln!(self.writer, ",{file_attributes}")?;
            }
            ExportFormat::Csv => {
                write_csv_quoted(&mut self.writer, full_path)?;
                writeln!(
                    self.writer,
                    ",{size},{},{},{}",
                    format_filetime(mtime, self.tz_offset),
                    format_filetime(ctime, self.tz_offset),
                    if is_dir { "Folder" } else { "File" }
                )?;
            }
            ExportFormat::Txt => {
                writeln!(self.writer, "{full_path}")?;
            }
        }
        self.count += 1;
        Ok(())
    }

    #[inline]
    pub fn write_row(&mut self, r: &ExportRow) -> Result<()> {
        self.write_fields(
            &r.full_path,
            r.size,
            r.mtime,
            r.ctime,
            r.file_attributes,
            r.is_dir,
        )
    }

    pub fn write_rows(&mut self, rows: &[ExportRow]) -> Result<()> {
        for r in rows {
            self.write_row(r)?;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<usize> {
        self.writer.flush()?;
        self.finished = true;
        Ok(self.count)
    }
}

impl Drop for StreamExporter {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.writer.flush();
        }
    }
}

fn write_csv_quoted<W: Write>(w: &mut W, s: &str) -> std::io::Result<()> {
    w.write_all(b"\"")?;
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'"' {
            if idx > start {
                w.write_all(&bytes[start..idx])?;
            }
            w.write_all(b"\"\"")?;
            start = idx + 1;
        }
    }
    if start < bytes.len() {
        w.write_all(&bytes[start..])?;
    }
    w.write_all(b"\"")
}

/// Exports search results in Voidtools Everything `.efu` format
/// (`Filename,Size,Date Modified,Date Created,Attributes`).
pub fn export_efu(rows: &[ExportRow], path: &Path) -> Result<usize> {
    let mut exp = StreamExporter::create(path, ExportFormat::Efu)?;
    exp.write_rows(rows)?;
    exp.finish()
}

/// Exports search results as human-readable UTF-8 BOM CSV for Excel/WPS.
pub fn export_csv(rows: &[ExportRow], path: &Path) -> Result<usize> {
    let mut exp = StreamExporter::create(path, ExportFormat::Csv)?;
    exp.write_rows(rows)?;
    exp.finish()
}

/// Exports full paths one per line (`.txt`).
pub fn export_txt(rows: &[ExportRow], path: &Path) -> Result<usize> {
    let mut exp = StreamExporter::create(path, ExportFormat::Txt)?;
    exp.write_rows(rows)?;
    exp.finish()
}

/// Splits a normalized Windows or UNC path into `(root_prefix, relative_segments)`.
/// - `C:\Dir\file.txt` -> `("C:", ["Dir", "file.txt"])`
/// - `\\server\share\Dir\a.txt` -> `("\\\\server\\share", ["Dir", "a.txt"])`
fn split_efu_root_and_segs(raw_path: &str) -> Option<(String, Vec<String>)> {
    let norm = raw_path.replace('/', "\\");
    let is_unc = norm.starts_with(r"\\");
    let trimmed = norm.trim_end_matches('\\');
    if trimmed.is_empty() {
        return None;
    }

    if is_unc {
        let rest = trimmed.trim_start_matches('\\');
        let mut parts: Vec<&str> = rest.split('\\').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            return None;
        }
        let root_prefix = if parts.len() >= 2 {
            let server = parts.remove(0);
            let share = parts.remove(0);
            format!(r"\\{server}\{share}")
        } else {
            let server = parts.remove(0);
            format!(r"\\{server}")
        };
        let rel_segs = parts.into_iter().map(str::to_string).collect();
        Some((root_prefix, rel_segs))
    } else {
        let mut parts: Vec<&str> = trimmed.split('\\').filter(|s| !s.is_empty()).collect();
        if parts.is_empty() {
            return None;
        }
        let root_prefix = parts.remove(0).to_string();
        let rel_segs = parts.into_iter().map(str::to_string).collect();
        Some((root_prefix, rel_segs))
    }
}

/// Imports a Voidtools Everything `.efu` CSV file list into a searchable in-memory [`VolumeIndex`]
/// using a streaming 64 KiB `BufReader` (single-pass tree construction, capped at 512 MiB).
pub fn import_efu(path: &Path, volume_id: u8) -> Result<VolumeIndex> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    if meta.len() > MAX_EFU_FILE_BYTES {
        return Err(crate::error::EngineError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "EFU file exceeds {} MiB safety limit",
                MAX_EFU_FILE_BYTES / (1024 * 1024)
            ),
        )));
    }
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut entries: Vec<MftEntry> = Vec::with_capacity(1024);
    let mut dir_map: HashMap<String, (u64, usize)> = HashMap::new();
    let mut distinct_roots: Vec<String> = Vec::new();
    let mut root_entry_frns: HashMap<String, u64> = HashMap::new();
    let mut next_frn: u64 = 100;
    let mut saw_first_non_empty = false;
    let mut strip_bom = true;

    entries.push(MftEntry {
        file_ref: FileRef::new(MFT_RECORD_ROOT, 1),
        parent_ref: FileRef::new(MFT_RECORD_ROOT, 1),
        name: ".".to_string(),
        is_dir: true,
        file_attributes: FILE_ATTR_DIRECTORY,
        size: 0,
        mtime: 0,
        ctime: 0,
    });

    let mut cols: Vec<String> = Vec::with_capacity(6);
    while read_csv_record_streaming(&mut reader, &mut cols, &mut strip_bom)? {
        if cols.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let first_col = cols[0].trim_start_matches('\u{FEFF}').trim();
        if !saw_first_non_empty {
            saw_first_non_empty = true;
            if first_col.eq_ignore_ascii_case("filename") {
                continue;
            }
        }
        let raw_path = cols[0].trim();
        if raw_path.is_empty() {
            continue;
        }

        let ends_with_sep = raw_path.ends_with('\\') || raw_path.ends_with('/');
        let Some((root_prefix, rel_segs)) = split_efu_root_and_segs(raw_path) else {
            continue;
        };

        let size_str = cols.get(1).map(|s| s.trim()).unwrap_or("");
        let mtime_str = cols.get(2).map(|s| s.trim()).unwrap_or("");
        let ctime_str = cols.get(3).map(|s| s.trim()).unwrap_or("");
        let attrs_str = cols.get(4).map(|s| s.trim()).unwrap_or("");

        let size: u64 = size_str.parse().unwrap_or(0);
        let mtime: i64 = mtime_str.parse().unwrap_or(0);
        let ctime: i64 = ctime_str.parse().unwrap_or(mtime);
        let attrs: u32 = attrs_str.parse().unwrap_or(0);
        let has_attrs_col = !attrs_str.is_empty();
        let is_dir = (attrs & FILE_ATTR_DIRECTORY) != 0
            || (!has_attrs_col && size_str.is_empty() && (cols.len() >= 2 || ends_with_sep))
            || (has_attrs_col && attrs == 0 && size_str.is_empty());

        let effective_attrs = if attrs != 0 {
            attrs | if is_dir { FILE_ATTR_DIRECTORY } else { 0 }
        } else if is_dir {
            FILE_ATTR_DIRECTORY
        } else {
            FILE_ATTR_ARCHIVE
        };

        let root_lower = root_prefix.to_lowercase();
        let root_frn = if let Some(&frn) = root_entry_frns.get(&root_lower) {
            frn
        } else {
            distinct_roots.push(root_prefix.clone());
            let frn = next_frn;
            next_frn += 1;
            let entry_idx = entries.len();
            dir_map.insert(root_lower.clone(), (frn, entry_idx));
            root_entry_frns.insert(root_lower.clone(), frn);
            entries.push(MftEntry {
                file_ref: FileRef::new(frn, 1),
                parent_ref: FileRef::new(MFT_RECORD_ROOT, 1),
                name: root_prefix.clone(),
                is_dir: true,
                file_attributes: FILE_ATTR_DIRECTORY,
                size: 0,
                mtime: 0,
                ctime: 0,
            });
            frn
        };

        if rel_segs.is_empty() {
            if let Some(&(_, idx)) = dir_map.get(&root_lower) {
                entries[idx].mtime = mtime;
                entries[idx].ctime = ctime;
                if attrs != 0 {
                    entries[idx].file_attributes = attrs | FILE_ATTR_DIRECTORY;
                }
            }
            continue;
        }

        let mut parent_frn = root_frn;
        let mut accum_key = root_lower;

        for anc in &rel_segs[..rel_segs.len() - 1] {
            accum_key.push('\\');
            accum_key.push_str(&anc.to_lowercase());
            if let Some(&(existing_frn, _)) = dir_map.get(&accum_key) {
                parent_frn = existing_frn;
            } else {
                let frn = next_frn;
                next_frn += 1;
                let entry_idx = entries.len();
                dir_map.insert(accum_key.clone(), (frn, entry_idx));
                entries.push(MftEntry {
                    file_ref: FileRef::new(frn, 1),
                    parent_ref: FileRef::new(parent_frn, 1),
                    name: anc.clone(),
                    is_dir: true,
                    file_attributes: FILE_ATTR_DIRECTORY,
                    size: 0,
                    mtime: 0,
                    ctime: 0,
                });
                parent_frn = frn;
            }
        }

        let leaf = &rel_segs[rel_segs.len() - 1];
        accum_key.push('\\');
        accum_key.push_str(&leaf.to_lowercase());

        if is_dir
            && let Some(&(_, existing_idx)) = dir_map.get(&accum_key)
        {
            entries[existing_idx].mtime = mtime;
            entries[existing_idx].ctime = ctime;
            entries[existing_idx].file_attributes = effective_attrs;
            continue;
        }

        let frn = next_frn;
        next_frn += 1;
        let entry_idx = entries.len();
        if is_dir {
            dir_map.insert(accum_key, (frn, entry_idx));
        }
        entries.push(MftEntry {
            file_ref: FileRef::new(frn, 1),
            parent_ref: FileRef::new(parent_frn, 1),
            name: leaf.clone(),
            is_dir,
            file_attributes: effective_attrs,
            size: if is_dir { 0 } else { size },
            mtime,
            ctime,
        });
    }

    let mount = if distinct_roots.len() == 1 {
        // Single-root EFU: promote the single synthetic drive/UNC node directly into root slot 0
        // so `full_path` omits an extra synthetic container layer and `mount_point` holds the drive.
        let single_root = distinct_roots.pop().unwrap();
        let single_lower = single_root.to_lowercase();
        let promoted_frn = root_entry_frns[&single_lower];
        let promoted_idx = dir_map[&single_lower].1;
        entries[0].mtime = entries[promoted_idx].mtime;
        entries[0].ctime = entries[promoted_idx].ctime;
        entries[0].file_attributes = entries[promoted_idx].file_attributes;
        for e in entries.iter_mut().skip(1) {
            if e.parent_ref.record_index() == promoted_frn {
                e.parent_ref = FileRef::new(MFT_RECORD_ROOT, 1);
            }
        }
        entries.remove(promoted_idx);
        single_root
    } else if distinct_roots.len() > 1 {
        String::new()
    } else {
        path.file_stem()
            .map(|s| format!("EFU:{}", s.to_string_lossy()))
            .unwrap_or_else(|| "EFU:".into())
    };

    let guid = format!("efu:{}", path.display());
    let identity = VolumeIdentity {
        mount_point: mount,
        device_path: path.display().to_string(),
        volume_guid: guid.clone(),
        label: path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "EFU".into()),
        serial_number: crc32fast::hash(guid.as_bytes()),
    };

    VolumeIndex::from_mft_entries(identity, None, entries, volume_id)
}

/// Streaming RFC 4180 CSV record reader over a buffered reader (supports quotes, `""`, and multiline fields).
fn read_csv_record_streaming<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<String>,
    strip_bom: &mut bool,
) -> std::io::Result<bool> {
    out.clear();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut field_started = false;
    let mut saw_any_byte = false;
    let mut pending_quote = false;
    let mut pending_cr = false;
    let mut line_buf = Vec::with_capacity(256);

    loop {
        line_buf.clear();
        let n = reader.read_until(b'\n', &mut line_buf)?;
        if n == 0 {
            if saw_any_byte && (field_started || !field.is_empty() || !out.is_empty() || pending_cr)
            {
                out.push(field);
                return Ok(true);
            }
            return Ok(false);
        }
        saw_any_byte = true;
        let mut slice = line_buf.as_slice();
        if *strip_bom {
            *strip_bom = false;
            if slice.starts_with(&[0xEF, 0xBB, 0xBF]) {
                slice = &slice[3..];
            }
        }
        let line_str = String::from_utf8_lossy(slice);
        let mut chars = line_str.chars().peekable();
        if pending_cr {
            pending_cr = false;
            if chars.peek() == Some(&'\n') {
                chars.next();
                out.push(std::mem::take(&mut field));
                return Ok(true);
            }
        }
        while let Some(ch) = chars.next() {
            if in_quotes {
                if pending_quote {
                    pending_quote = false;
                    if ch == '"' {
                        field.push('"');
                        continue;
                    }
                    in_quotes = false;
                    // Fall through to unquoted handling for `ch`!
                } else if ch == '"' {
                    if chars.peek() == Some(&'"') {
                        field.push('"');
                        chars.next();
                    } else if chars.peek().is_none() {
                        pending_quote = true;
                    } else {
                        in_quotes = false;
                    }
                    continue;
                } else {
                    field.push(ch);
                    continue;
                }
            }

            match ch {
                '"' if !field_started => {
                    in_quotes = true;
                    field_started = true;
                }
                ',' => {
                    out.push(std::mem::take(&mut field));
                    field_started = false;
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                        out.push(std::mem::take(&mut field));
                        return Ok(true);
                    }
                    if chars.peek().is_none() {
                        pending_cr = true;
                    } else {
                        out.push(std::mem::take(&mut field));
                        return Ok(true);
                    }
                }
                '\n' => {
                    out.push(std::mem::take(&mut field));
                    return Ok(true);
                }
                c => {
                    field.push(c);
                    field_started = true;
                }
            }
        }
        if !in_quotes {
            if pending_cr {
                continue;
            }
            out.push(std::mem::take(&mut field));
            return Ok(true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_efu_export_and_import_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rust-everything-efu-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let efu_path = dir.join("archive.efu");

        let rows = vec![
            ExportRow {
                full_path: r"Z:\Media\Photos\holiday, 2026.jpg".into(),
                size: 512_000,
                mtime: 133_800_000_000_000_000,
                ctime: 133_700_000_000_000_000,
                file_attributes: FILE_ATTR_ARCHIVE,
                is_dir: false,
            },
            ExportRow {
                full_path: r"Z:\Media\Videos".into(),
                size: 0,
                mtime: 133_800_000_000_000_000,
                ctime: 133_700_000_000_000_000,
                file_attributes: FILE_ATTR_DIRECTORY,
                is_dir: true,
            },
        ];

        assert_eq!(export_efu(&rows, &efu_path).unwrap(), 2);
        let idx = import_efu(&efu_path, 0).unwrap();
        assert!(idx.live_len() >= 5); // Z:, Media, Photos, Videos, holiday, 2026.jpg
        let found = (0..idx.len_slots() as u32)
            .find(|&id| idx.name_of(id) == "holiday, 2026.jpg")
            .unwrap();
        assert_eq!(idx.full_path(found), r"Z:\Media\Photos\holiday, 2026.jpg");
        assert_eq!(idx.size_of(found), 512_000);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_efu_multi_drive_unc_dir_metadata_and_multiline_csv() {
        let dir = std::env::temp_dir().join(format!("re-efu-multi-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        // 1. Multi-drive + UNC + blank leading line + child-before-parent dir metadata + no-Attributes dir detection.
        let multi_path = dir.join("multi.efu");
        let content = "\n\nFilename,Size,Date Modified,Date Created,Attributes\r\n\
\"C:\\Work\\Sub\\child.txt\", 1024 , 5000 , 4000 , 32\r\n\
\"C:\\Work\\Sub\",, 9999 , 8888 , 18\r\n\
\"D:\\Archive\\data.bin\",2048,6000,5000,32\r\n\
\"\\\\server\\share\\Docs\\note.md\",512,7000,6000,32\r\n\
\"D:\\NoAttrFolder\",,1234,1234,\r\n";
        std::fs::write(&multi_path, content).unwrap();

        let idx = import_efu(&multi_path, 0).unwrap();
        let find_path = |want: &str| {
            (0..idx.len_slots() as u32)
                .find(|&id| idx.full_path(id) == want)
                .unwrap_or_else(|| panic!("missing expected path {want}"))
        };

        let c_child = find_path(r"C:\Work\Sub\child.txt");
        assert_eq!(idx.size_of(c_child), 1024);

        let c_sub = find_path(r"C:\Work\Sub");
        assert!(idx.hot_entry(c_sub).is_dir());
        assert_eq!(idx.mtime_of(c_sub), 9999);
        assert_eq!(idx.ctime_of(c_sub), 8888);
        assert_eq!(idx.file_attrs_of(c_sub), 18);

        let d_file = find_path(r"D:\Archive\data.bin");
        assert_eq!(idx.size_of(d_file), 2048);

        let unc_file = find_path(r"\\server\share\Docs\note.md");
        assert_eq!(idx.size_of(unc_file), 512);

        let no_attr_dir = find_path(r"D:\NoAttrFolder");
        assert!(idx.hot_entry(no_attr_dir).is_dir());

        // Multi-root synthetic container root must NOT surface as a blank row in empty or `folder:` searches.
        let tok = crate::query::QueryCancelToken::never();
        let all_res =
            crate::query::search_volume(&idx, &crate::query::CompiledQuery::parse(""), None, &tok);
        assert!(all_res.total_matches > 0);
        assert!(
            all_res
                .hits
                .iter()
                .all(|&id| !idx.full_path(id).is_empty() && !idx.name_of(id).is_empty())
        );
        let dir_res = crate::query::search_volume(
            &idx,
            &crate::query::CompiledQuery::parse("folder:"),
            None,
            &tok,
        );
        assert!(dir_res.total_matches > 0);
        assert!(
            dir_res
                .hits
                .iter()
                .all(|&id| !idx.full_path(id).is_empty() && !idx.name_of(id).is_empty())
        );

        // 2. Single-root UNC EFU preserves leading `\\server\share`.
        let unc_path = dir.join("unc_only.efu");
        std::fs::write(
            &unc_path,
            "Filename,Size,Date Modified,Date Created,Attributes\n\"\\\\nas\\media\\clip.mp4\",4096,100,100,32\n",
        )
        .unwrap();
        let unc_idx = import_efu(&unc_path, 0).unwrap();
        let clip = (0..unc_idx.len_slots() as u32)
            .find(|&id| unc_idx.name_of(id) == "clip.mp4")
            .unwrap();
        assert_eq!(unc_idx.full_path(clip), r"\\nas\media\clip.mp4");

        // 3. RFC 4180 multiline quoted CSV parsing.
        let mut cursor = std::io::Cursor::new("\"a\nb\",123\n\"c\"\"d\",456\n");
        let mut recs = Vec::new();
        let mut row = Vec::new();
        let mut strip_bom = true;
        while read_csv_record_streaming(&mut cursor, &mut row, &mut strip_bom).unwrap() {
            recs.push(row.clone());
        }
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0], vec!["a\nb", "123"]);
        assert_eq!(recs[1], vec!["c\"d", "456"]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
