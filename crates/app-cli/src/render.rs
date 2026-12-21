use index_engine::{
    ExportFormat, StreamExporter, format_filetime, format_size, local_utc_offset_secs,
};
use std::io::{self, BufWriter, Write};
use std::path::Path;

pub const STDOUT_BUF_BYTES: usize = 64 * 1024;

/// Writes one line to `out`, returning `Ok(false)` on `BrokenPipe` so piped commands
/// (`es -n 5000 | Select-Object -First 5`) exit cleanly with status 0 instead of aborting.
pub fn writeln_stdout(out: &mut impl Write, line: &str) -> Result<bool, String> {
    match writeln!(out, "{line}") {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

pub struct DisplayRow {
    pub full_path: String,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
    pub file_attributes: u32,
    pub is_dir: bool,
}

pub fn emit_query_results(
    rows: &[DisplayRow],
    total_matches: u64,
    elapsed_us: Option<u64>,
    count_only: bool,
    details: bool,
    export_path: Option<&Path>,
) -> Result<(), String> {
    if let Some(out_path) = export_path {
        let mut exp = StreamExporter::create(out_path, ExportFormat::from_path(out_path))
            .map_err(|e| e.to_string())?;
        for r in rows {
            exp.write_fields(
                &r.full_path,
                r.size,
                r.mtime,
                r.ctime,
                r.file_attributes,
                r.is_dir,
            )
            .map_err(|e| e.to_string())?;
        }
        let written = exp.finish().map_err(|e| e.to_string())?;
        let msg = format!(
            "Exported {written} rows (of {total_matches} total matches) to {}",
            out_path.display()
        );
        let mut out = BufWriter::with_capacity(STDOUT_BUF_BYTES, io::stdout().lock());
        let _ = writeln_stdout(&mut out, &msg)?;
        let _ = out.flush();
        return Ok(());
    }

    let mut out = BufWriter::with_capacity(STDOUT_BUF_BYTES, io::stdout().lock());
    if count_only {
        let _ = writeln_stdout(&mut out, &total_matches.to_string())?;
        let _ = out.flush();
        return Ok(());
    }

    if details {
        let mut err = io::stderr().lock();
        let _ = match elapsed_us {
            Some(us) => writeln!(
                err,
                "Matched {} items (showing {}) in {:.2} ms",
                total_matches,
                rows.len(),
                us as f64 / 1000.0
            ),
            None => writeln!(
                err,
                "Matched {} items (showing {})",
                total_matches,
                rows.len()
            ),
        };
        let tz_offset = local_utc_offset_secs();
        for r in rows {
            let kind = if r.is_dir { "<DIR>" } else { "     " };
            let sz = if r.size == 0 && r.is_dir {
                String::new()
            } else {
                format_size(r.size)
            };
            let dm = format_filetime(r.mtime, tz_offset);
            let line = format!("{kind} {sz:>10}  {dm:<16}  {}", r.full_path);
            if !writeln_stdout(&mut out, &line)? {
                return Ok(());
            }
        }
    } else {
        for r in rows {
            if !writeln_stdout(&mut out, &r.full_path)? {
                return Ok(());
            }
        }
    }
    let _ = out.flush();
    Ok(())
}

pub fn bytes_to_mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_writeln_stdout_handles_broken_pipe_cleanly() {
        struct BrokenPipeWriter;
        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut w = BrokenPipeWriter;
        assert!(!writeln_stdout(&mut w, "hello").unwrap());
    }
}
