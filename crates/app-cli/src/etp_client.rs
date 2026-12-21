use crate::render::DisplayRow;
use index_engine::{ExportFormat, SortColumn, StreamExporter};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::time::Duration;

const EXPORT_ETP_PAGE_SIZE: u32 = 5_000;

fn validate_etp_no_crlf(label: &str, value: &str) -> Result<(), String> {
    if value.contains(['\r', '\n', '\0']) {
        return Err(format!(
            "ETP {label} must not contain CR, LF, or NUL characters"
        ));
    }
    Ok(())
}

/// Reads a single-line (`XYZ text`) or multi-line (`XYZ-...\nXYZ text`) FTP/ETP reply.
fn read_ftp_reply<R: BufRead>(reader: &mut R) -> Result<(u16, String), String> {
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("ETP read failed: {e}"))?;
    if n == 0 {
        return Err("ETP server closed connection unexpectedly".into());
    }
    let first = line.trim_end_matches(&['\r', '\n'][..]).to_string();
    let bytes = first.as_bytes();
    if bytes.len() < 3 || !bytes[..3].iter().all(u8::is_ascii_digit) {
        return Err(format!("malformed ETP reply: '{first}'"));
    }
    let code: u16 = first[..3]
        .parse()
        .map_err(|_| format!("invalid ETP reply code in '{first}'"))?;

    // Multi-line FTP reply: `XYZ-...` continues until a line starts with `XYZ ` (or equals `XYZ`).
    if bytes.get(3) == Some(&b'-') {
        let end_prefix = format!("{code:03} ");
        let end_exact = format!("{code:03}");
        for _ in 0..1024 {
            line.clear();
            let got = reader
                .read_line(&mut line)
                .map_err(|e| format!("ETP read failed: {e}"))?;
            if got == 0 {
                return Err("ETP server closed connection mid-reply".into());
            }
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            if trimmed.starts_with(&end_prefix) || trimmed == end_exact {
                return Ok((code, trimmed.to_string()));
            }
        }
        return Err("ETP multi-line reply exceeded line limit".into());
    }

    Ok((code, first))
}

fn connect_tcp_with_timeout(addr: &str, timeout: Duration) -> Result<TcpStream, String> {
    let addrs: Vec<_> = addr
        .to_socket_addrs()
        .map_err(|e| format!("ETP resolve {addr}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("ETP resolve {addr}: no addresses found"));
    }
    let mut last_err = None;
    for sock in addrs {
        match TcpStream::connect_timeout(&sock, timeout) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = Some(e),
        }
    }
    Err(format!(
        "ETP connect {addr}: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "unreachable".into())
    ))
}

fn join_etp_path(cur_path: Option<&str>, name: &str) -> String {
    match cur_path {
        Some(p) if !p.is_empty() => format!("{}\\{}", p.trim_end_matches('\\'), name),
        _ => name.to_string(),
    }
}

fn sort_col_to_etp_token(sort_col: SortColumn, sort_desc: bool) -> &'static str {
    match (sort_col, sort_desc) {
        (SortColumn::Name, false) => "NAME_ASCENDING",
        (SortColumn::Name, true) => "NAME_DESCENDING",
        (SortColumn::Path, false) => "PATH_ASCENDING",
        (SortColumn::Path, true) => "PATH_DESCENDING",
        (SortColumn::Size, false) => "SIZE_ASCENDING",
        (SortColumn::Size, true) => "SIZE_DESCENDING",
        (SortColumn::DateModified, false) => "DATE_MODIFIED_ASCENDING",
        (SortColumn::DateModified, true) => "DATE_MODIFIED_DESCENDING",
        (SortColumn::DateCreated, false) => "DATE_CREATED_ASCENDING",
        (SortColumn::DateCreated, true) => "DATE_CREATED_DESCENDING",
        (SortColumn::Extension, false) => "EXTENSION_ASCENDING",
        (SortColumn::Extension, true) => "EXTENSION_DESCENDING",
        (SortColumn::Attributes, false) => "ATTRIBUTES_ASCENDING",
        (SortColumn::Attributes, true) => "ATTRIBUTES_DESCENDING",
    }
}

fn open_etp_session(
    addr: &str,
    auth: Option<&(String, String)>,
) -> Result<BufReader<TcpStream>, String> {
    if let Some((u, p)) = auth {
        validate_etp_no_crlf("username", u)?;
        validate_etp_no_crlf("password", p)?;
    }

    let stream = connect_tcp_with_timeout(addr, Duration::from_secs(10))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(stream);
    let (greet_code, greet_msg) = read_ftp_reply(&mut reader)?;
    if !(200..300).contains(&greet_code) {
        return Err(format!("ETP server rejected connection: {greet_msg}"));
    }

    if let Some((u, p)) = auth {
        let mut user_cmd = format!("USER {u}\r\n");
        reader
            .get_mut()
            .write_all(user_cmd.as_bytes())
            .and_then(|()| reader.get_mut().flush())
            .map_err(|e| format!("ETP write failed: {e}"))?;
        user_cmd.clear();
        let (code, msg) = read_ftp_reply(&mut reader)?;
        if code == 331 {
            let pass_cmd = format!("PASS {p}\r\n");
            reader
                .get_mut()
                .write_all(pass_cmd.as_bytes())
                .and_then(|()| reader.get_mut().flush())
                .map_err(|e| format!("ETP write failed: {e}"))?;
            let (pcode, pmsg) = read_ftp_reply(&mut reader)?;
            if !(200..300).contains(&pcode) {
                return Err(format!("ETP login failed: {pmsg}"));
            }
        } else if !(200..300).contains(&code) {
            return Err(format!("ETP USER rejected: {msg}"));
        }
    }

    Ok(reader)
}

fn run_etp_pipelined_query(
    reader: &mut BufReader<TcpStream>,
    cmds: &[String],
) -> Result<(u64, Vec<DisplayRow>), String> {
    let mut batch = String::with_capacity(cmds.len() * 40 + 24);
    for cmd in cmds {
        batch.push_str(cmd);
        batch.push_str("\r\n");
    }
    batch.push_str("EVERYTHING QUERY\r\n");
    reader
        .get_mut()
        .write_all(batch.as_bytes())
        .and_then(|()| reader.get_mut().flush())
        .map_err(|e| format!("ETP pipelined write failed: {e}"))?;

    for cmd in cmds {
        let (code, msg) = read_ftp_reply(reader)?;
        if !(200..300).contains(&code) {
            return Err(format!("ETP command '{cmd}' failed: {msg}"));
        }
    }

    // Check initial status line before entering result parsing loop (prevents hanging on 530/502/500).
    let mut line = String::new();
    let first_n = reader
        .read_line(&mut line)
        .map_err(|e| format!("ETP read QUERY status failed: {e}"))?;
    if first_n == 0 {
        return Err("ETP server disconnected after EVERYTHING QUERY".into());
    }
    let first_trimmed = line.trim_end_matches(&['\r', '\n'][..]);
    if first_trimmed.starts_with("200 ") {
        return Ok((0, Vec::new()));
    }
    if !first_trimmed.starts_with("200-") {
        return Err(format!("ETP QUERY failed: {first_trimmed}"));
    }

    let mut total_results: Option<u64> = None;
    let mut rows: Vec<DisplayRow> = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_path: Option<String> = None;
    let mut cur_is_dir = false;
    let mut cur_size: u64 = 0;
    let mut cur_mtime: i64 = 0;
    let mut cur_ctime: i64 = 0;
    let mut cur_attrs: u32 = 0;

    let flush_current = |rows: &mut Vec<DisplayRow>,
                         cur_name: &mut Option<String>,
                         cur_path: &mut Option<String>,
                         cur_is_dir: &mut bool,
                         cur_size: &mut u64,
                         cur_mtime: &mut i64,
                         cur_ctime: &mut i64,
                         cur_attrs: &mut u32| {
        if let Some(name) = cur_name.take() {
            let p = cur_path.take();
            rows.push(DisplayRow {
                full_path: join_etp_path(p.as_deref(), &name),
                size: *cur_size,
                mtime: *cur_mtime,
                ctime: *cur_ctime,
                file_attributes: *cur_attrs,
                is_dir: *cur_is_dir,
            });
            *cur_is_dir = false;
            *cur_size = 0;
            *cur_mtime = 0;
            *cur_ctime = 0;
            *cur_attrs = 0;
        }
    };

    let mut saw_end = false;
    loop {
        line.clear();
        if reader
            .read_line(&mut line)
            .map_err(|e| format!("ETP read query body failed: {e}"))?
            == 0
        {
            break;
        }
        let raw_trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if raw_trimmed.starts_with("200 ") {
            flush_current(
                &mut rows,
                &mut cur_name,
                &mut cur_path,
                &mut cur_is_dir,
                &mut cur_size,
                &mut cur_mtime,
                &mut cur_ctime,
                &mut cur_attrs,
            );
            saw_end = true;
            break;
        }
        let trimmed = raw_trimmed.trim_start();
        if let Some(rest) = trimmed.strip_prefix("TOTALRESULTS ") {
            total_results = rest.trim().parse().ok();
        } else if let Some(rest) = trimmed.strip_prefix("FILE ") {
            flush_current(
                &mut rows,
                &mut cur_name,
                &mut cur_path,
                &mut cur_is_dir,
                &mut cur_size,
                &mut cur_mtime,
                &mut cur_ctime,
                &mut cur_attrs,
            );
            cur_name = Some(rest.to_string());
            cur_is_dir = false;
        } else if let Some(rest) = trimmed.strip_prefix("FOLDER ") {
            flush_current(
                &mut rows,
                &mut cur_name,
                &mut cur_path,
                &mut cur_is_dir,
                &mut cur_size,
                &mut cur_mtime,
                &mut cur_ctime,
                &mut cur_attrs,
            );
            cur_name = Some(rest.to_string());
            cur_is_dir = true;
        } else if let Some(rest) = trimmed.strip_prefix("PATH ") {
            cur_path = Some(rest.to_string());
        } else if let Some(rest) = trimmed.strip_prefix("SIZE ") {
            cur_size = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = trimmed.strip_prefix("DATE_MODIFIED ") {
            cur_mtime = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = trimmed.strip_prefix("DATE_CREATED ") {
            cur_ctime = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = trimmed.strip_prefix("ATTRIBUTES ") {
            cur_attrs = rest.trim().parse().unwrap_or(0);
        }
    }

    if !saw_end {
        return Err("ETP server disconnected before sending '200 End'".into());
    }
    let total = total_results.unwrap_or(rows.len() as u64);
    Ok((total, rows))
}

#[allow(clippy::too_many_arguments)]
pub fn query_etp_remote(
    addr: &str,
    auth: Option<&(String, String)>,
    query: &str,
    sort_col: SortColumn,
    sort_desc: bool,
    offset: u32,
    limit: u32,
    need_metadata: bool,
) -> Result<(u64, Vec<DisplayRow>), String> {
    validate_etp_no_crlf("query", query)?;
    let mut reader = open_etp_session(addr, auth)?;
    let sort_token = sort_col_to_etp_token(sort_col, sort_desc);

    // Always request PATH_COLUMN 1 (official Voidtools ETP servers default it to 0!).
    let mut cmds = vec![
        "EVERYTHING PATH_COLUMN 1".to_string(),
        format!("EVERYTHING SORT {sort_token}"),
        format!("EVERYTHING OFFSET {offset}"),
        format!("EVERYTHING COUNT {limit}"),
    ];
    if need_metadata {
        cmds.push("EVERYTHING SIZE_COLUMN 1".to_string());
        cmds.push("EVERYTHING DATE_MODIFIED_COLUMN 1".to_string());
        cmds.push("EVERYTHING DATE_CREATED_COLUMN 1".to_string());
        cmds.push("EVERYTHING ATTRIBUTES_COLUMN 1".to_string());
    }
    cmds.push(format!("EVERYTHING SEARCH {query}"));

    let res = run_etp_pipelined_query(&mut reader, &cmds);
    let _ = reader.get_mut().write_all(b"QUIT\r\n");
    let _ = reader.get_mut().flush();
    res
}

#[allow(clippy::too_many_arguments)]
pub fn export_etp_remote_paged(
    addr: &str,
    auth: Option<&(String, String)>,
    query: &str,
    sort_col: SortColumn,
    sort_desc: bool,
    offset: u32,
    limit: Option<u32>,
    out_path: &Path,
) -> Result<(usize, u64), String> {
    validate_etp_no_crlf("query", query)?;
    let mut reader = open_etp_session(addr, auth)?;
    let sort_token = sort_col_to_etp_token(sort_col, sort_desc);
    let mut exp = StreamExporter::create(out_path, ExportFormat::from_path(out_path))
        .map_err(|e| e.to_string())?;

    let mut cur_offset = offset;
    let mut remaining = limit.map(u64::from);
    let mut total_matches: u64 = 0;
    let mut first_page = true;

    loop {
        let page_limit = match remaining {
            Some(0) => break,
            Some(rem) => rem.min(EXPORT_ETP_PAGE_SIZE as u64) as u32,
            None => EXPORT_ETP_PAGE_SIZE,
        };
        let cmds = if first_page {
            first_page = false;
            vec![
                "EVERYTHING PATH_COLUMN 1".to_string(),
                "EVERYTHING SIZE_COLUMN 1".to_string(),
                "EVERYTHING DATE_MODIFIED_COLUMN 1".to_string(),
                "EVERYTHING DATE_CREATED_COLUMN 1".to_string(),
                "EVERYTHING ATTRIBUTES_COLUMN 1".to_string(),
                format!("EVERYTHING SORT {sort_token}"),
                format!("EVERYTHING OFFSET {cur_offset}"),
                format!("EVERYTHING COUNT {page_limit}"),
                format!("EVERYTHING SEARCH {query}"),
            ]
        } else {
            vec![
                format!("EVERYTHING OFFSET {cur_offset}"),
                format!("EVERYTHING COUNT {page_limit}"),
            ]
        };
        let (total, rows) = match run_etp_pipelined_query(&mut reader, &cmds) {
            Ok(v) => v,
            Err(e) => {
                let _ = reader.get_mut().write_all(b"QUIT\r\n");
                let _ = reader.get_mut().flush();
                return Err(e);
            }
        };
        total_matches = total;
        let got = rows.len() as u64;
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
        if got == 0 {
            break;
        }
        cur_offset = cur_offset.saturating_add(got as u32);
        if let Some(ref mut rem) = remaining {
            *rem = rem.saturating_sub(got);
        }
        if cur_offset as u64 >= total_matches {
            break;
        }
    }

    let _ = reader.get_mut().write_all(b"QUIT\r\n");
    let _ = reader.get_mut().flush();
    let written = exp.finish().map_err(|e| e.to_string())?;
    Ok((written, total_matches))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn test_etp_remote_multiline_greeting_path_column_empty_path_and_errors() {
        // Reject CRLF injection before connecting.
        assert!(
            query_etp_remote(
                "127.0.0.1:1",
                None,
                "foo\r\nQUIT",
                SortColumn::Name,
                false,
                0,
                10,
                false
            )
            .is_err()
        );
        assert!(
            query_etp_remote(
                "127.0.0.1:1",
                Some(&("user\r\n".into(), "pass".into())),
                "foo",
                SortColumn::Name,
                false,
                0,
                10,
                false
            )
            .is_err()
        );

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.write_all(b"220-Welcome line 1\r\n220-Welcome line 2\r\n220 Ready\r\n")
                .unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut saw_path_col = false;
            let mut saw_size_col = false;
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let cmd = line.trim();
                if cmd == "EVERYTHING PATH_COLUMN 1" {
                    saw_path_col = true;
                    s.write_all(b"200 OK\r\n").unwrap();
                } else if cmd == "EVERYTHING SIZE_COLUMN 1" {
                    saw_size_col = true;
                    s.write_all(b"200 OK\r\n").unwrap();
                } else if cmd == "EVERYTHING QUERY" {
                    assert!(saw_path_col, "client MUST send EVERYTHING PATH_COLUMN 1");
                    assert!(
                        saw_size_col,
                        "client MUST send EVERYTHING SIZE_COLUMN 1 for details/export"
                    );
                    s.write_all(
                        b"200-Query results\r\n TOTALRESULTS 2\r\n ITEMCOUNT 2\r\n FILE bare.txt\r\n SIZE 11\r\n FILE doc.md\r\n PATH C:\\Work\r\n SIZE 222\r\n DATE_MODIFIED 133800000000000000\r\n DATE_CREATED 133700000000000000\r\n ATTRIBUTES 32\r\n200 End\r\n",
                    )
                    .unwrap();
                } else if cmd == "QUIT" {
                    s.write_all(b"221 Bye\r\n").unwrap();
                    break;
                } else {
                    s.write_all(b"200 OK\r\n").unwrap();
                }
                s.flush().unwrap();
            }
        });

        let (total, rows) = query_etp_remote(
            &addr.to_string(),
            None,
            "doc",
            SortColumn::Name,
            false,
            0,
            10,
            true,
        )
        .expect("etp query ok");
        assert_eq!(total, 2);
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0].full_path, "bare.txt",
            "empty PATH must not emit leading backslash"
        );
        assert_eq!(rows[0].size, 11);
        assert_eq!(rows[1].full_path, r"C:\Work\doc.md");
        assert_eq!(rows[1].size, 222);
        assert_eq!(rows[1].file_attributes, 32);
        srv.join().unwrap();

        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = std::thread::spawn(move || {
            let (mut s, _) = listener2.accept().unwrap();
            s.write_all(b"220 Auth required\r\n").unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            let _ = r.read_line(&mut line);
            s.write_all(b"530 Please login with USER and PASS\r\n")
                .unwrap();
            s.flush().unwrap();
        });

        let err = query_etp_remote(
            &addr2.to_string(),
            None,
            "test",
            SortColumn::Name,
            false,
            0,
            10,
            false,
        )
        .err()
        .expect("must return Err on 530");
        assert!(err.contains("530"), "unexpected error: {err}");
        srv2.join().unwrap();
    }

    #[test]
    fn test_etp_export_streams_multiple_pages_without_truncation() {
        let total_items: usize = (EXPORT_ETP_PAGE_SIZE as usize) + 37;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.write_all(b"220 Ready\r\n").unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut offset = 0usize;
            let mut count = 0usize;
            let mut query_calls = 0usize;
            let mut line = String::new();
            loop {
                line.clear();
                if r.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                let cmd = line.trim();
                if let Some(v) = cmd.strip_prefix("EVERYTHING OFFSET ") {
                    offset = v.parse().unwrap();
                    s.write_all(b"200 OK\r\n").unwrap();
                } else if let Some(v) = cmd.strip_prefix("EVERYTHING COUNT ") {
                    count = v.parse().unwrap();
                    s.write_all(b"200 OK\r\n").unwrap();
                } else if cmd == "EVERYTHING QUERY" {
                    query_calls += 1;
                    let end = (offset + count).min(total_items);
                    let mut body = format!(
                        "200-Query results\r\n TOTALRESULTS {total_items}\r\n ITEMCOUNT {}\r\n",
                        end.saturating_sub(offset)
                    );
                    for i in offset..end {
                        body.push_str(&format!(
                            " FILE item_{i}.txt\r\n PATH C:\\Data\r\n SIZE {i}\r\n"
                        ));
                    }
                    body.push_str("200 End\r\n");
                    s.write_all(body.as_bytes()).unwrap();
                } else if cmd == "QUIT" {
                    s.write_all(b"221 Bye\r\n").unwrap();
                    break;
                } else {
                    s.write_all(b"200 OK\r\n").unwrap();
                }
                s.flush().unwrap();
            }
            assert!(
                query_calls >= 2,
                "expected multi-page ETP export, got {query_calls}"
            );
        });

        let out_path = std::env::temp_dir().join(format!(
            "rust-everything-etp-export-{}.txt",
            std::process::id()
        ));
        let (written, total) = export_etp_remote_paged(
            &addr.to_string(),
            None,
            "item",
            SortColumn::Name,
            false,
            0,
            None,
            &out_path,
        )
        .expect("paged export ok");
        srv.join().unwrap();

        let text = std::fs::read_to_string(&out_path).unwrap();
        let _ = std::fs::remove_file(&out_path);
        assert_eq!(total, total_items as u64);
        assert_eq!(written, total_items);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), total_items);
        assert_eq!(lines.first().copied(), Some(r"C:\Data\item_0.txt"));
        assert_eq!(
            lines.last().copied(),
            Some(format!(r"C:\Data\item_{}.txt", total_items - 1).as_str())
        );
    }
}
