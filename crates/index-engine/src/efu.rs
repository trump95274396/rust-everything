use crate::error::Result;
use crate::store::VolumeIndex;
use crate::time_util::format_filetime;
use ntfs_core::{
    FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MFT_RECORD_ROOT, MftEntry, VolumeIdentity,
};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};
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

/// Exports search results in Voidtools Everything `.efu` format
/// (`Filename,Size,Date Modified,Date Created,Attributes`).
pub fn export_efu(rows: &[ExportRow], path: &Path) -> Result<usize> {
    let file = File::create(path)?;
    let mut w = BufWriter::new(file);
    writeln!(w, "Filename,Size,Date Modified,Date Created,Attributes")?;
    for r in rows {
        let size_str = if r.is_dir {
            String::new()
        } else {
            r.size.to_string()
        };
        let dm = if r.mtime > 0 {
            r.mtime.to_string()
        } else {
            String::new()
        };
        let dc = if r.ctime > 0 {
            r.ctime.to_string()
        } else {
            String::new()
        };
        writeln!(
            w,
            "{},{size_str},{dm},{dc},{}",
            csv_quote(&r.full_path),
            r.file_attributes
        )?;
    }
    w.flush()?;
    Ok(rows.len())
}

/// Exports search results as human-readable UTF-8 BOM CSV for Excel/WPS.
pub fn export_csv(rows: &[ExportRow], path: &Path) -> Result<usize> {
    let file = File::create(path)?;
    let mut w = BufWriter::new(file);
    w.write_all(&[0xEF, 0xBB, 0xBF])?; // UTF-8 BOM for Excel Chinese support
    writeln!(w, "Path,Size,Date Modified,Date Created,Type")?;
    for r in rows {
        writeln!(
            w,
            "{},{},{},{},{}",
            csv_quote(&r.full_path),
            r.size,
            format_filetime(r.mtime, 8 * 3600),
            format_filetime(r.ctime, 8 * 3600),
            if r.is_dir { "Folder" } else { "File" }
        )?;
    }
    w.flush()?;
    Ok(rows.len())
}

/// Exports full paths one per line (`.txt`).
pub fn export_txt(rows: &[ExportRow], path: &Path) -> Result<usize> {
    let file = File::create(path)?;
    let mut w = BufWriter::new(file);
    for r in rows {
        writeln!(w, "{}", r.full_path)?;
    }
    w.flush()?;
    Ok(rows.len())
}

/// Imports a Voidtools Everything `.efu` CSV file list into a searchable in-memory [`VolumeIndex`].
pub fn import_efu(path: &Path, volume_id: u8) -> Result<VolumeIndex> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);

    let mut entries: Vec<MftEntry> = Vec::new();
    let mut dir_frns: HashMap<String, u64> = HashMap::new();
    let mut next_frn: u64 = 100;
    let mut root_mount: Option<String> = None;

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

    for (line_idx, line_res) in reader.lines().enumerate() {
        let Ok(line) = line_res else {
            continue;
        };
        let line = line.trim_start_matches('\u{FEFF}').trim();
        if line.is_empty() {
            continue;
        }
        if line_idx == 0 && line.to_ascii_lowercase().starts_with("filename,") {
            continue;
        }

        let cols = parse_csv_line(line);
        let Some(raw_path) = cols.first() else {
            continue;
        };
        let norm = raw_path.replace('/', "\\");
        let trimmed = norm.trim_end_matches('\\');
        if trimmed.is_empty() {
            continue;
        }

        let size: u64 = cols.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        let mtime: i64 = cols.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
        let ctime: i64 = cols.get(3).and_then(|s| s.parse().ok()).unwrap_or(mtime);
        let attrs: u32 = cols.get(4).and_then(|s| s.parse().ok()).unwrap_or(0);
        let is_dir = (attrs & FILE_ATTR_DIRECTORY) != 0
            || (cols.get(1).map(|s| s.is_empty()).unwrap_or(false) && attrs == FILE_ATTR_DIRECTORY);

        // Split drive/prefix root (e.g. "C:") and relative segments.
        let mut segs: Vec<&str> = trimmed.split('\\').filter(|s| !s.is_empty()).collect();
        if segs.is_empty() {
            continue;
        }
        let drive = segs.remove(0);
        if root_mount.is_none() {
            root_mount = Some(drive.to_string());
        }
        if segs.is_empty() {
            continue;
        }

        let mut parent_frn = MFT_RECORD_ROOT;
        let mut accum_key = drive.to_ascii_lowercase();

        // Ensure intermediate ancestor directories exist cleanly.
        for &anc in &segs[..segs.len() - 1] {
            accum_key.push('\\');
            accum_key.push_str(&anc.to_ascii_lowercase());
            if let Some(&existing) = dir_frns.get(&accum_key) {
                parent_frn = existing;
            } else {
                let frn = next_frn;
                next_frn += 1;
                dir_frns.insert(accum_key.clone(), frn);
                entries.push(MftEntry {
                    file_ref: FileRef::new(frn, 1),
                    parent_ref: FileRef::new(parent_frn, 1),
                    name: anc.to_string(),
                    is_dir: true,
                    file_attributes: FILE_ATTR_DIRECTORY,
                    size: 0,
                    mtime: 0,
                    ctime: 0,
                });
                parent_frn = frn;
            }
        }

        let leaf = segs[segs.len() - 1];
        accum_key.push('\\');
        accum_key.push_str(&leaf.to_ascii_lowercase());

        if is_dir && dir_frns.contains_key(&accum_key) {
            continue;
        }
        let frn = next_frn;
        next_frn += 1;
        if is_dir {
            dir_frns.insert(accum_key, frn);
        }
        entries.push(MftEntry {
            file_ref: FileRef::new(frn, 1),
            parent_ref: FileRef::new(parent_frn, 1),
            name: leaf.to_string(),
            is_dir,
            file_attributes: if attrs != 0 {
                attrs
            } else if is_dir {
                FILE_ATTR_DIRECTORY
            } else {
                FILE_ATTR_ARCHIVE
            },
            size: if is_dir { 0 } else { size },
            mtime,
            ctime,
        });
    }

    let mount = root_mount.unwrap_or_else(|| {
        path.file_stem()
            .map(|s| format!("EFU:{}", s.to_string_lossy()))
            .unwrap_or_else(|| "EFU:".into())
    });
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

fn csv_quote(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        format!("\"{s}\"")
    }
}

fn parse_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut chars = line.chars().peekable();
    let mut in_quotes = false;

    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                if in_quotes && chars.peek() == Some(&'"') {
                    cur.push('"');
                    chars.next();
                } else {
                    in_quotes = !in_quotes;
                }
            }
            ',' if !in_quotes => {
                fields.push(std::mem::take(&mut cur));
            }
            c => cur.push(c),
        }
    }
    fields.push(cur);
    fields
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
}
