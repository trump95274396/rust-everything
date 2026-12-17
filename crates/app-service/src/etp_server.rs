use index_engine::{MultiVolumeEngine, SearchOptions, SortColumn, SortOrder};
use std::io::{BufRead, BufReader, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct EtpServerConfig {
    pub bind_addr: String,
    pub auth: Option<(String, String)>,
}

/// Starts a Voidtools Everything-compatible ETP/FTP remote query server.
pub fn spawn_etp_server(
    config: EtpServerConfig,
    engine: MultiVolumeEngine,
    stop_flag: Arc<AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let listener = TcpListener::bind(&config.bind_addr)?;
    listener.set_nonblocking(true)?;
    tracing::info!(addr = %config.bind_addr, auth = config.auth.is_some(), "ETP/FTP server listening");

    let handle = std::thread::Builder::new()
        .name("etp-server".into())
        .spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let eng = engine.clone();
                        let auth = config.auth.clone();
                        std::thread::spawn(move || {
                            let _ = handle_etp_session(stream, &eng, auth.as_ref());
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    Err(_) => break,
                }
            }
        })?;

    Ok(handle)
}

#[derive(Default)]
struct EtpSession {
    authed: bool,
    pending_user: Option<String>,
    query: String,
    sort_col: SortColumn,
    sort_order: SortOrder,
    offset: usize,
    count: usize,
    match_case: bool,
    match_path: bool,
    match_whole_word: bool,
    match_regex: bool,
    col_path: bool,
    col_size: bool,
    col_dm: bool,
    col_dc: bool,
    col_attr: bool,
}

impl EtpSession {
    fn new(requires_auth: bool) -> Self {
        Self {
            authed: !requires_auth,
            count: 100,
            col_path: true,
            col_size: true,
            col_dm: true,
            ..Default::default()
        }
    }

    fn effective_query(&self) -> String {
        let mut q = String::new();
        if self.match_case {
            q.push_str("case: ");
        }
        if self.match_path {
            q.push_str("path: ");
        }
        if self.match_whole_word {
            q.push_str("ww: ");
        }
        if self.match_regex && !self.query.is_empty() && !self.query.starts_with("regex:") {
            q.push_str("regex:");
        }
        q.push_str(&self.query);
        q.trim().to_string()
    }
}

fn handle_etp_session(
    mut stream: TcpStream,
    engine: &MultiVolumeEngine,
    auth: Option<&(String, String)>,
) -> std::io::Result<()> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut session = EtpSession::new(auth.is_some());

    send_line(&mut stream, "220 Welcome to Rust Everything ETP/FTP Server")?;

    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            continue;
        }

        let (cmd_raw, arg) = trimmed
            .split_once(' ')
            .map(|(c, a)| (c, a.trim()))
            .unwrap_or((trimmed, ""));
        let cmd = cmd_raw.to_ascii_uppercase();

        match cmd.as_str() {
            "QUIT" => {
                send_line(&mut stream, "221 Goodbye")?;
                break;
            }
            "NOOP" => send_line(&mut stream, "200 OK")?,
            "SYST" => send_line(&mut stream, "215 UNIX Type: L8")?,
            "TYPE" => send_line(&mut stream, &format!("200 Type set to {arg}"))?,
            "OPTS" => send_line(&mut stream, "200 UTF8 mode enabled")?,
            "PWD" | "XPWD" => send_line(&mut stream, "257 \"/\" is current directory")?,
            "FEAT" => {
                stream.write_all(b"211-Features:\r\n UTF8\r\n SIZE\r\n MDTM\r\n EVERYTHING\r\n211 End\r\n")?;
                stream.flush()?;
            }
            "USER" => {
                session.pending_user = Some(arg.to_string());
                if auth.is_none() {
                    session.authed = true;
                    send_line(&mut stream, "230 Logged on")?;
                } else {
                    send_line(&mut stream, "331 Password required")?;
                }
            }
            "PASS" => {
                if let Some((u, p)) = auth {
                    if session.pending_user.as_deref() == Some(u.as_str()) && arg == p.as_str() {
                        session.authed = true;
                        send_line(&mut stream, "230 Logged on")?;
                    } else {
                        send_line(&mut stream, "530 Login or password incorrect")?;
                    }
                } else {
                    session.authed = true;
                    send_line(&mut stream, "230 Logged on")?;
                }
            }
            "SIZE" => {
                if !session.authed {
                    send_line(&mut stream, "530 Please login with USER and PASS")?;
                    continue;
                }
                match std::fs::metadata(arg) {
                    Ok(meta) if meta.is_file() => {
                        send_line(&mut stream, &format!("213 {}", meta.len()))?;
                    }
                    _ => send_line(&mut stream, "550 File not found")?,
                }
            }
            "MDTM" => {
                if !session.authed {
                    send_line(&mut stream, "530 Please login with USER and PASS")?;
                    continue;
                }
                match std::fs::metadata(arg)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                {
                    Some(dur) => {
                        let secs = dur.as_secs() as i64;
                        let ft = (secs + 11_644_473_600) * 10_000_000;
                        let s = index_engine::format_filetime(ft, 0)
                            .replace(['-', ' ', ':'], "");
                        send_line(&mut stream, &format!("213 {s}00"))?;
                    }
                    None => send_line(&mut stream, "550 File not found")?,
                }
            }
            "EVERYTHING" => {
                if !session.authed {
                    send_line(&mut stream, "530 Please login with USER and PASS")?;
                    continue;
                }
                handle_everything_cmd(&mut stream, engine, &mut session, arg)?;
            }
            _ => send_line(&mut stream, "502 Command not implemented")?,
        }
    }

    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

fn handle_everything_cmd(
    stream: &mut TcpStream,
    engine: &MultiVolumeEngine,
    session: &mut EtpSession,
    arg: &str,
) -> std::io::Result<()> {
    let (sub_raw, rest) = arg
        .split_once(' ')
        .map(|(s, r)| (s, r.trim()))
        .unwrap_or((arg, ""));
    let sub = sub_raw.to_ascii_uppercase();

    match sub.as_str() {
        "SEARCH" => {
            session.query = rest.to_string();
            send_line(stream, "200 OK")
        }
        "OFFSET" => {
            session.offset = rest.parse().unwrap_or(0);
            send_line(stream, "200 OK")
        }
        "COUNT" => {
            session.count = rest.parse::<usize>().unwrap_or(100).min(10_000);
            send_line(stream, "200 OK")
        }
        "CASE" => {
            session.match_case = rest == "1";
            send_line(stream, "200 OK")
        }
        "PATH" => {
            session.match_path = rest == "1";
            send_line(stream, "200 OK")
        }
        "WHOLE_WORD" => {
            session.match_whole_word = rest == "1";
            send_line(stream, "200 OK")
        }
        "REGEX" => {
            session.match_regex = rest == "1";
            send_line(stream, "200 OK")
        }
        "PATH_COLUMN" => {
            session.col_path = rest != "0";
            send_line(stream, "200 OK")
        }
        "SIZE_COLUMN" => {
            session.col_size = rest != "0";
            send_line(stream, "200 OK")
        }
        "DATE_MODIFIED_COLUMN" => {
            session.col_dm = rest != "0";
            send_line(stream, "200 OK")
        }
        "DATE_CREATED_COLUMN" => {
            session.col_dc = rest != "0";
            send_line(stream, "200 OK")
        }
        "ATTRIBUTES_COLUMN" => {
            session.col_attr = rest != "0";
            send_line(stream, "200 OK")
        }
        "SORT" => {
            let up = rest.to_ascii_uppercase();
            let (col, ord) = match up.as_str() {
                "NAME_DESCENDING" => (SortColumn::Name, SortOrder::Desc),
                "PATH_ASCENDING" => (SortColumn::Path, SortOrder::Asc),
                "PATH_DESCENDING" => (SortColumn::Path, SortOrder::Desc),
                "SIZE_ASCENDING" => (SortColumn::Size, SortOrder::Asc),
                "SIZE_DESCENDING" => (SortColumn::Size, SortOrder::Desc),
                "DATE_MODIFIED_ASCENDING" => (SortColumn::DateModified, SortOrder::Asc),
                "DATE_MODIFIED_DESCENDING" => (SortColumn::DateModified, SortOrder::Desc),
                "DATE_CREATED_ASCENDING" => (SortColumn::DateCreated, SortOrder::Asc),
                "DATE_CREATED_DESCENDING" => (SortColumn::DateCreated, SortOrder::Desc),
                "EXTENSION_ASCENDING" => (SortColumn::Extension, SortOrder::Asc),
                "EXTENSION_DESCENDING" => (SortColumn::Extension, SortOrder::Desc),
                "ATTRIBUTES_ASCENDING" => (SortColumn::Attributes, SortOrder::Asc),
                "ATTRIBUTES_DESCENDING" => (SortColumn::Attributes, SortOrder::Desc),
                _ => (SortColumn::Name, SortOrder::Asc),
            };
            session.sort_col = col;
            session.sort_order = ord;
            send_line(stream, "200 OK")
        }
        "QUERY" => {
            let eff_q = session.effective_query();
            let res = engine.search_rows(
                &eff_q,
                SearchOptions {
                    offset: session.offset,
                    limit: Some(session.count),
                    sort_col: session.sort_col,
                    sort_order: session.sort_order,
                    pinyin_enabled: true,
                },
            );
            let mut out = String::with_capacity(res.rows.len() * 128 + 128);
            out.push_str("200-Query results\r\n");
            out.push_str(&format!(" TOTALRESULTS {}\r\n", res.total_matches));
            out.push_str(&format!(" ITEMCOUNT {}\r\n", res.rows.len()));
            for r in &res.rows {
                if r.is_dir {
                    out.push_str(&format!(" FOLDER {}\r\n", r.name));
                } else {
                    out.push_str(&format!(" FILE {}\r\n", r.name));
                }
                if session.col_path {
                    out.push_str(&format!(" PATH {}\r\n", r.parent_path));
                }
                if session.col_size {
                    out.push_str(&format!(" SIZE {}\r\n", r.size));
                }
                if session.col_dm {
                    out.push_str(&format!(" DATE_MODIFIED {}\r\n", r.mtime));
                }
                if session.col_dc {
                    out.push_str(&format!(" DATE_CREATED {}\r\n", r.ctime));
                }
                if session.col_attr {
                    out.push_str(&format!(" ATTRIBUTES {}\r\n", r.file_attributes));
                }
            }
            out.push_str("200 End\r\n");
            stream.write_all(out.as_bytes())?;
            stream.flush()
        }
        _ => send_line(stream, "502 Unknown EVERYTHING subcommand"),
    }
}

fn send_line(stream: &mut TcpStream, msg: &str) -> std::io::Result<()> {
    stream.write_all(msg.as_bytes())?;
    stream.write_all(b"\r\n")?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use index_engine::VolumeIndex;
    use ntfs_core::{FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MftEntry, VolumeIdentity};

    #[test]
    fn test_etp_server_auth_and_query_loopback() {
        let engine = MultiVolumeEngine::new();
        let vol = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "C:".into(),
                device_path: r"\\.\C:".into(),
                volume_guid: "etp-test".into(),
                label: "OS".into(),
                serial_number: 2,
            },
            None,
            vec![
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
                    file_ref: FileRef::new(20, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: "report.pdf".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 9876,
                    mtime: 133_800_000_000_000_000,
                    ctime: 133_700_000_000_000_000,
                },
            ],
            0,
        )
        .unwrap();
        engine.upsert_volume(vol);

        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let stop = Arc::new(AtomicBool::new(false));
        let srv = spawn_etp_server(
            EtpServerConfig {
                bind_addr: addr.to_string(),
                auth: Some(("admin".into(), "secret".into())),
            },
            engine,
            Arc::clone(&stop),
        )
        .unwrap();

        let mut conn = TcpStream::connect(addr).unwrap();
        let mut reader = BufReader::new(conn.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("220 "));

        // Unauthenticated query must be rejected.
        conn.write_all(b"EVERYTHING QUERY\r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("530 "));

        // Authenticate and run ETP query.
        conn.write_all(b"USER admin\r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("331 "));

        conn.write_all(b"PASS secret\r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("230 "));

        conn.write_all(b"EVERYTHING SEARCH report\r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("200 "));

        conn.write_all(b"EVERYTHING QUERY\r\n").unwrap();
        let mut body = String::new();
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            body.push_str(&line);
            if line.starts_with("200 End") {
                break;
            }
        }
        assert!(body.contains("TOTALRESULTS 1"));
        assert!(body.contains("FILE report.pdf"));
        assert!(body.contains("SIZE 9876"));

        conn.write_all(b"QUIT\r\n").unwrap();
        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
    }
}
