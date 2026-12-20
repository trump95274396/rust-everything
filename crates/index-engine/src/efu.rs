use crate::error::Result;
use crate::store::VolumeIndex;
use crate::time_util::{format_filetime, local_utc_offset_secs};
use ntfs_core::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MFT_RECORD_ROOT, MftEntry, VolumeIdentity,
};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::Path;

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

struct ParsedEfuRow {
    root_prefix: String,
    rel_segs: Vec<String>,
    size: u64,
    mtime: i64,
    ctime: i64,
    attrs: u32,
    is_dir: bool,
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

/// Imports a Voidtools Everything `.efu` CSV file list into a searchable in-memory [`VolumeIndex`].
pub fn import_efu(path: &Path, volume_id: u8) -> Result<VolumeIndex> {
    let mut raw_bytes = Vec::new();
    File::open(path)?.read_to_end(&mut raw_bytes)?;
    let text = String::from_utf8_lossy(&raw_bytes);
    let content = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
    let records = parse_csv_records(content);

    let mut parsed_rows: Vec<ParsedEfuRow> = Vec::with_capacity(records.len());
    let mut distinct_roots: Vec<String> = Vec::new();
    let mut saw_first_non_empty = false;

    for cols in records {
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

        if !distinct_roots
            .iter()
            .any(|r| r.eq_ignore_ascii_case(&root_prefix))
        {
            distinct_roots.push(root_prefix.clone());
        }

        parsed_rows.push(ParsedEfuRow {
            root_prefix,
            rel_segs,
            size,
            mtime,
            ctime,
            attrs,
            is_dir,
        });
    }

    let multi_root = distinct_roots.len() > 1;
    let mount = if multi_root {
        String::new()
    } else if let Some(single) = distinct_roots.into_iter().next() {
        single
    } else {
        path.file_stem()
            .map(|s| format!("EFU:{}", s.to_string_lossy()))
            .unwrap_or_else(|| "EFU:".into())
    };

    let mut entries: Vec<MftEntry> = Vec::with_capacity(parsed_rows.len() + 1);
    // Maps lowercase full path key -> (frn, index in `entries`).
    let mut dir_map: HashMap<String, (u64, usize)> = HashMap::new();
    let mut next_frn: u64 = 100;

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

    for row in parsed_rows {
        let mut full_segs: Vec<String> = Vec::with_capacity(row.rel_segs.len() + 1);
        if multi_root {
            full_segs.push(row.root_prefix.clone());
        }
        full_segs.extend(row.rel_segs);

        if full_segs.is_empty() {
            // Explicit row for the single root itself: refresh root metadata.
            entries[0].mtime = row.mtime;
            entries[0].ctime = row.ctime;
            if row.attrs != 0 {
                entries[0].file_attributes = row.attrs | FILE_ATTR_DIRECTORY;
            }
            continue;
        }

        let mut parent_frn = MFT_RECORD_ROOT;
        let mut accum_key = if multi_root {
            String::new()
        } else {
            row.root_prefix.to_lowercase()
        };

        // Ensure intermediate ancestor directories exist cleanly.
        for anc in &full_segs[..full_segs.len() - 1] {
            if !accum_key.is_empty() {
                accum_key.push('\\');
            }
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

        let leaf = &full_segs[full_segs.len() - 1];
        if !accum_key.is_empty() {
            accum_key.push('\\');
        }
        accum_key.push_str(&leaf.to_lowercase());

        let effective_attrs = if row.attrs != 0 {
            row.attrs | if row.is_dir { FILE_ATTR_DIRECTORY } else { 0 }
        } else if row.is_dir {
            FILE_ATTR_DIRECTORY
        } else {
            FILE_ATTR_ARCHIVE
        };

        if row.is_dir
            && let Some(&(_, existing_idx)) = dir_map.get(&accum_key)
        {
            // Explicit directory row arrived after one of its children synthesized it:
            // preserve real mtime, ctime, and attributes!
            entries[existing_idx].mtime = row.mtime;
            entries[existing_idx].ctime = row.ctime;
            entries[existing_idx].file_attributes = effective_attrs;
            continue;
        }

        let frn = next_frn;
        next_frn += 1;
        let entry_idx = entries.len();
        if row.is_dir {
            dir_map.insert(accum_key, (frn, entry_idx));
        }
        entries.push(MftEntry {
            file_ref: FileRef::new(frn, 1),
            parent_ref: FileRef::new(parent_frn, 1),
            name: leaf.clone(),
            is_dir: row.is_dir,
            file_attributes: effective_attrs,
            size: if row.is_dir { 0 } else { row.size },
            mtime: row.mtime,
            ctime: row.ctime,
        });
    }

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

/// RFC 4180 CSV record parser supporting quoted fields containing commas, escaped `""`, and embedded newlines.
fn parse_csv_records(content: &str) -> Vec<Vec<String>> {
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut chars = content.chars().peekable();
    let mut in_quotes = false;
    let mut field_started = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            match ch {
                '"' => {
                    if chars.peek() == Some(&'"') {
                        field.push('"');
                        chars.next();
                    } else {
                        in_quotes = false;
                    }
                }
                c => field.push(c),
            }
        } else {
            match ch {
                '"' if !field_started => {
                    in_quotes = true;
                    field_started = true;
                }
                ',' => {
                    row.push(std::mem::take(&mut field));
                    field_started = false;
                }
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    row.push(std::mem::take(&mut field));
                    records.push(std::mem::take(&mut row));
                    field_started = false;
                }
                '\n' => {
                    row.push(std::mem::take(&mut field));
                    records.push(std::mem::take(&mut row));
                    field_started = false;
                }
                c => {
                    field.push(c);
                    field_started = true;
                }
            }
        }
    }

    if field_started || !field.is_empty() || !row.is_empty() {
        row.push(field);
        records.push(row);
    }

    records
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
        let recs = parse_csv_records("\"a\nb\",123\n\"c\"\"d\",456\n");
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0], vec!["a\nb", "123"]);
        assert_eq!(recs[1], vec!["c\"d", "456"]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
