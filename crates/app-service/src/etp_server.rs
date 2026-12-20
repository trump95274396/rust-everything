use crate::security::{
    BoundedLine, WorkerPool, poll_listener_readable, read_bounded_line,
    resolve_and_open_indexed_file, unix_secs_to_mdtm_utc, verify_credentials,
    write_sanitized_single_line,
};
use index_engine::{MultiVolumeEngine, SearchOptions, SortColumn, SortOrder};
use std::io::{BufReader, BufWriter, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, UNIX_EPOCH};

const MAX_ETP_CONNECTIONS: usize = 64;
const MAX_ETP_LINE_BYTES: usize = 8 * 1024;
const MAX_FAILED_AUTH_ATTEMPTS: u32 = 5;
const MAX_PRE_AUTH_COMMANDS: u32 = 16;
const PRE_AUTH_TIMEOUT: Duration = Duration::from_secs(15);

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
    if config.auth.is_none()
        && let Ok(local) = listener.local_addr()
        && !local.ip().is_loopback()
    {
        tracing::warn!(
            addr = %local,
            "ETP server bound to non-loopback address without authentication"
        );
    }
    tracing::info!(
        addr = %config.bind_addr,
        auth = config.auth.is_some(),
        "ETP/FTP server listening"
    );

    let cfg = Arc::new(config);
    let pool = WorkerPool::new("etp-worker", MAX_ETP_CONNECTIONS);
    let handle = std::thread::Builder::new()
        .name("etp-server".into())
        .spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                if !poll_listener_readable(&listener, 100) {
                    continue;
                }
                loop {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let eng = engine.clone();
                            let c = Arc::clone(&cfg);
                            if let Err(stream) = pool.try_execute_with(stream, move |stream| {
                                let _ = handle_etp_session(stream, &eng, &c);
                            }) {
                                let _ = stream.set_nonblocking(false);
                                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                                let mut w = BufWriter::new(&stream);
                                let _ = send_line(&mut w, "421 Too many concurrent connections");
                                let _ = stream.shutdown(Shutdown::Both);
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            if stop_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            tracing::warn!(error = %e, "transient ETP accept error; continuing");
                            std::thread::sleep(Duration::from_millis(50));
                            break;
                        }
                    }
                }
            }
            pool.shutdown();
        })?;

    Ok(handle)
}

#[derive(Default)]
struct EtpSession {
    authed: bool,
    pending_user: Option<String>,
    failed_auth_attempts: u32,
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

    /// Compiles ETP boolean modifiers (`CASE`, `PATH`, `WHOLE_WORD`, `REGEX`) into the exact
    /// prefix syntax understood by `index_engine::CompiledQuery::parse` (no trailing spaces!).
    fn effective_query(&self) -> String {
        let raw = self.query.trim();
        if raw.is_empty() {
            return String::new();
        }

        let mut mod_prefix = String::new();
        if self.match_case {
            mod_prefix.push_str("case:");
        }
        if self.match_path {
            mod_prefix.push_str("path:");
        }
        if self.match_whole_word {
            mod_prefix.push_str("ww:");
        }

        if self.match_regex {
            let pattern = strip_ascii_ci_prefix(raw, "regex:").unwrap_or(raw);
            // Quote pattern so spaces, `|`, `(`, and `)` stay inside a single regex word token.
            let safe_pat = pattern.replace('"', "");
            return format!("{mod_prefix}regex:\"{safe_pat}\"");
        }

        if mod_prefix.is_empty() {
            return raw.to_string();
        }

        attach_modifiers_to_terms(raw, &mod_prefix)
    }
}

fn strip_ascii_ci_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// Attaches `mod_prefix` (e.g. `case:path:ww:`) directly onto every search term in `raw`
/// while preserving boolean operators `|`, `(`, `)`, `!`, and quoted phrase terms.
fn attach_modifiers_to_terms(raw: &str, mod_prefix: &str) -> String {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len() + 32);
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            i += 1;
            continue;
        }
        match ch {
            '|' | '(' | ')' | '!' => {
                out.push(ch);
                i += 1;
            }
            _ => {
                // Capture one term (respecting double-quoted segments).
                let start = i;
                let mut in_quotes = false;
                while i < chars.len() {
                    let c = chars[i];
                    if c == '"' {
                        in_quotes = !in_quotes;
                        i += 1;
                        continue;
                    }
                    if !in_quotes && (c.is_whitespace() || matches!(c, '|' | '(' | ')')) {
                        break;
                    }
                    i += 1;
                }
                let term: String = chars[start..i].iter().collect();
                if !term.is_empty() {
                    out.push_str(mod_prefix);
                    out.push_str(&term);
                }
            }
        }
    }

    out.trim().to_string()
}

fn handle_etp_session(
    stream: TcpStream,
    engine: &MultiVolumeEngine,
    cfg: &EtpServerConfig,
) -> std::io::Result<()> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut reader = BufReader::new(&stream);
    let mut writer = BufWriter::with_capacity(64 * 1024, &stream);
    let auth = cfg.auth.as_ref();
    let mut session = EtpSession::new(auth.is_some());
    let pre_auth_deadline = Instant::now() + PRE_AUTH_TIMEOUT;
    let mut pre_auth_cmds = 0u32;

    send_line(&mut writer, "220 Welcome to Rust Everything ETP/FTP Server")?;

    loop {
        if !session.authed {
            let now = Instant::now();
            if now >= pre_auth_deadline {
                let _ = send_line(&mut writer, "421 Login timeout");
                break;
            }
            let _ = stream.set_read_timeout(Some(
                pre_auth_deadline
                    .duration_since(now)
                    .max(Duration::from_millis(1)),
            ));
        } else {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(60)));
        }

        let raw_line = match read_bounded_line(&mut reader, MAX_ETP_LINE_BYTES)? {
            BoundedLine::Eof => break,
            BoundedLine::TooLong => {
                let _ = send_line(&mut writer, "500 Line too long");
                break;
            }
            BoundedLine::Line(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        };

        let trimmed_eol = raw_line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed_eol.trim().is_empty() {
            continue;
        }

        if !session.authed {
            pre_auth_cmds = pre_auth_cmds.saturating_add(1);
            if pre_auth_cmds > MAX_PRE_AUTH_COMMANDS {
                let _ = send_line(&mut writer, "421 Too many pre-auth commands");
                break;
            }
        }

        // Preserve exact argument whitespace for PASS, SIZE, and MDTM (strip only the single command separator).
        let (cmd_raw, raw_arg) = trimmed_eol.split_once(' ').unwrap_or((trimmed_eol, ""));
        let cmd = cmd_raw.trim().to_ascii_uppercase();

        match cmd.as_str() {
            "QUIT" => {
                send_line(&mut writer, "221 Goodbye")?;
                break;
            }
            "NOOP" => send_line(&mut writer, "200 OK")?,
            "SYST" => send_line(&mut writer, "215 UNIX Type: L8")?,
            "TYPE" => {
                writer.write_all(b"200 Type set to ")?;
                write_sanitized_single_line(&mut writer, raw_arg.trim())?;
                writer.write_all(b"\r\n")?;
                writer.flush()?;
            }
            "OPTS" => send_line(&mut writer, "200 UTF8 mode enabled")?,
            "PWD" | "XPWD" => send_line(&mut writer, "257 \"/\" is current directory")?,
            "FEAT" => {
                writer.write_all(
                    b"211-Features:\r\n UTF8\r\n SIZE\r\n MDTM\r\n EVERYTHING\r\n211 End\r\n",
                )?;
                writer.flush()?;
            }
            "USER" => {
                let user_arg = raw_arg.trim();
                session.pending_user = Some(user_arg.to_string());
                if auth.is_none() {
                    session.authed = true;
                    send_line(&mut writer, "230 Logged on")?;
                } else {
                    // Always reset authentication state on re-login attempt!
                    session.authed = false;
                    send_line(&mut writer, "331 Password required")?;
                }
            }
            "PASS" => {
                if let Some((expected_u, expected_p)) = auth {
                    // Consume pending_user on every PASS attempt so failed login does not retain it.
                    let pending = session.pending_user.take();
                    let ok = match pending {
                        Some(ref u) => verify_credentials(u, raw_arg, expected_u, expected_p),
                        None => false,
                    };
                    if ok {
                        session.authed = true;
                        session.failed_auth_attempts = 0;
                        send_line(&mut writer, "230 Logged on")?;
                    } else {
                        session.authed = false;
                        session.failed_auth_attempts =
                            session.failed_auth_attempts.saturating_add(1);
                        if session.failed_auth_attempts >= MAX_FAILED_AUTH_ATTEMPTS {
                            send_line(&mut writer, "421 Too many failed login attempts")?;
                            break;
                        }
                        send_line(&mut writer, "530 Login or password incorrect")?;
                    }
                } else {
                    session.authed = true;
                    send_line(&mut writer, "230 Logged on")?;
                }
            }
            "SIZE" => {
                if !session.authed {
                    send_line(&mut writer, "530 Please login with USER and PASS")?;
                    continue;
                }
                match resolve_and_open_indexed_file(raw_arg, engine) {
                    Ok((_file, meta, _canon)) => {
                        writeln!(writer, "213 {}\r", meta.len())?;
                        writer.flush()?;
                    }
                    Err(_) => send_line(&mut writer, "550 File not found")?,
                }
            }
            "MDTM" => {
                if !session.authed {
                    send_line(&mut writer, "530 Please login with USER and PASS")?;
                    continue;
                }
                match resolve_and_open_indexed_file(raw_arg, engine)
                    .ok()
                    .and_then(|(_, meta, _)| meta.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                {
                    Some(dur) => {
                        let mdtm = unix_secs_to_mdtm_utc(dur.as_secs() as i64);
                        writeln!(writer, "213 {mdtm}\r")?;
                        writer.flush()?;
                    }
                    None => send_line(&mut writer, "550 File not found")?,
                }
            }
            "EVERYTHING" => {
                if !session.authed {
                    send_line(&mut writer, "530 Please login with USER and PASS")?;
                    continue;
                }
                handle_everything_cmd(&mut writer, engine, &mut session, raw_arg)?;
            }
            _ => send_line(&mut writer, "502 Command not implemented")?,
        }
    }

    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

fn handle_everything_cmd<W: Write>(
    writer: &mut W,
    engine: &MultiVolumeEngine,
    session: &mut EtpSession,
    arg: &str,
) -> std::io::Result<()> {
    let trimmed_arg = arg.trim_start();
    let (sub_raw, rest_raw) = trimmed_arg.split_once(' ').unwrap_or((trimmed_arg, ""));
    let sub = sub_raw.to_ascii_uppercase();
    let rest = rest_raw.trim();

    match sub.as_str() {
        "SEARCH" => {
            session.query = rest_raw.to_string();
            send_line(writer, "200 OK")
        }
        "OFFSET" => {
            session.offset = rest.parse().unwrap_or(0);
            send_line(writer, "200 OK")
        }
        "COUNT" => {
            session.count = rest.parse::<usize>().unwrap_or(100).min(10_000);
            send_line(writer, "200 OK")
        }
        "CASE" => {
            session.match_case = rest == "1";
            send_line(writer, "200 OK")
        }
        "PATH" => {
            session.match_path = rest == "1";
            send_line(writer, "200 OK")
        }
        "WHOLE_WORD" => {
            session.match_whole_word = rest == "1";
            send_line(writer, "200 OK")
        }
        "REGEX" => {
            session.match_regex = rest == "1";
            send_line(writer, "200 OK")
        }
        "PATH_COLUMN" => {
            session.col_path = rest != "0";
            send_line(writer, "200 OK")
        }
        "SIZE_COLUMN" => {
            session.col_size = rest != "0";
            send_line(writer, "200 OK")
        }
        "DATE_MODIFIED_COLUMN" => {
            session.col_dm = rest != "0";
            send_line(writer, "200 OK")
        }
        "DATE_CREATED_COLUMN" => {
            session.col_dc = rest != "0";
            send_line(writer, "200 OK")
        }
        "ATTRIBUTES_COLUMN" => {
            session.col_attr = rest != "0";
            send_line(writer, "200 OK")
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
            send_line(writer, "200 OK")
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
            writer.write_all(b"200-Query results\r\n")?;
            write!(
                writer,
                " TOTALRESULTS {}\r\n ITEMCOUNT {}\r\n",
                res.total_matches,
                res.rows.len()
            )?;
            for r in &res.rows {
                if r.is_dir {
                    writer.write_all(b" FOLDER ")?;
                } else {
                    writer.write_all(b" FILE ")?;
                }
                write_sanitized_single_line(writer, &r.name)?;
                writer.write_all(b"\r\n")?;
                if session.col_path {
                    writer.write_all(b" PATH ")?;
                    write_sanitized_single_line(writer, &r.parent_path)?;
                    writer.write_all(b"\r\n")?;
                }
                if session.col_size {
                    write!(writer, " SIZE {}\r\n", r.size)?;
                }
                if session.col_dm {
                    write!(writer, " DATE_MODIFIED {}\r\n", r.mtime)?;
                }
                if session.col_dc {
                    write!(writer, " DATE_CREATED {}\r\n", r.ctime)?;
                }
                if session.col_attr {
                    write!(writer, " ATTRIBUTES {}\r\n", r.file_attributes)?;
                }
            }
            writer.write_all(b"200 End\r\n")?;
            writer.flush()
        }
        _ => send_line(writer, "502 Unknown EVERYTHING subcommand"),
    }
}

fn send_line<W: Write>(writer: &mut W, msg: &str) -> std::io::Result<()> {
    write_sanitized_single_line(writer, msg)?;
    writer.write_all(b"\r\n")?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use index_engine::{VolumeIndex, scan_directory_tree};
    use ntfs_core::{FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MftEntry, VolumeIdentity};
    use std::io::BufRead;

    #[test]
    fn test_etp_modifiers_effective_query_and_matching() {
        let engine = MultiVolumeEngine::new();
        let vol = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "C:".into(),
                device_path: r"\\.\C:".into(),
                volume_guid: "etp-mod-test".into(),
                label: "OS".into(),
                serial_number: 7,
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
                    file_ref: FileRef::new(10, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: "AlphaDir".into(),
                    is_dir: true,
                    file_attributes: FILE_ATTR_DIRECTORY,
                    size: 0,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(11, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: "OtherDir".into(),
                    is_dir: true,
                    file_attributes: FILE_ATTR_DIRECTORY,
                    size: 0,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(20, 1),
                    parent_ref: FileRef::new(10, 1),
                    name: "Report Final.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 100,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(21, 1),
                    parent_ref: FileRef::new(10, 1),
                    name: "report_final.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 100,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(22, 1),
                    parent_ref: FileRef::new(10, 1),
                    name: "subreport.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 100,
                    mtime: 100,
                    ctime: 100,
                },
                MftEntry {
                    file_ref: FileRef::new(23, 1),
                    parent_ref: FileRef::new(11, 1),
                    name: "other_final.txt".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 100,
                    mtime: 100,
                    ctime: 100,
                },
            ],
            0,
        )
        .unwrap();
        engine.upsert_volume(vol);

        // CASE 1: must match "Report Final.txt" and NOT "report_final.txt"
        let mut s = EtpSession::new(false);
        s.match_case = true;
        s.query = "Report".into();
        let res = engine.search_rows(&s.effective_query(), SearchOptions::default());
        assert_eq!(res.total_matches, 1);
        assert_eq!(res.rows[0].name, "Report Final.txt");

        // PATH 1: matches parent folder name "AlphaDir" + "final", excluding "OtherDir\other_final.txt"
        let mut s = EtpSession::new(false);
        s.match_path = true;
        s.query = "AlphaDir final".into();
        let res = engine.search_rows(&s.effective_query(), SearchOptions::default());
        assert_eq!(res.total_matches, 2);
        assert!(res.rows.iter().all(|r| r.parent_path.contains("AlphaDir")));

        // WHOLE_WORD 1: matches "Report Final.txt" and "report_final.txt" (or word boundary) but NOT "subreport.txt"
        let mut s = EtpSession::new(false);
        s.match_whole_word = true;
        s.query = "report".into();
        let res = engine.search_rows(&s.effective_query(), SearchOptions::default());
        assert!(res.rows.iter().all(|r| r.name != "subreport.txt"));
        assert!(res.rows.iter().any(|r| r.name == "Report Final.txt"));

        // REGEX 1 + CASE 1 with space inside regex
        let mut s = EtpSession::new(false);
        s.match_regex = true;
        s.match_case = true;
        s.query = "^Report Final\\.txt$".into();
        let res = engine.search_rows(&s.effective_query(), SearchOptions::default());
        assert_eq!(res.total_matches, 1);
        assert_eq!(res.rows[0].name, "Report Final.txt");
    }

    #[test]
    fn test_etp_server_auth_relogin_mdtm_crlf_and_bounds() {
        let base_dir = std::env::temp_dir().join(format!("re-etp-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        let indexed_dir = base_dir.join("idx");
        let secret_dir = indexed_dir.join("secret");
        std::fs::create_dir_all(&secret_dir).unwrap();

        let pub_file = indexed_dir.join("ok.txt");
        let sec_file = secret_dir.join("hidden.txt");
        std::fs::write(&pub_file, b"123456789").unwrap();
        std::fs::write(&sec_file, b"secret").unwrap();

        let engine = MultiVolumeEngine::new();
        engine.upsert_volume(scan_directory_tree(&indexed_dir, 0, None).unwrap());
        // Add a synthetic entry with embedded CRLF in name to verify protocol injection sanitization.
        let crlf_vol = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "Y:".into(),
                device_path: r"\\.\Y:".into(),
                volume_guid: "etp-crlf-test".into(),
                label: "Y".into(),
                serial_number: 3,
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
                    name: "evil\r\n200 End\r\nfake.pdf".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 42,
                    mtime: 133_800_000_000_000_000,
                    ctime: 133_700_000_000_000_000,
                },
            ],
            1,
        )
        .unwrap();
        engine.upsert_volume(crlf_vol);

        let excl = index_engine::ExclusionRules {
            excluded_path_fragments: vec![r"\secret\".into()],
        };
        engine.set_exclusions(excl);

        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let stop = Arc::new(AtomicBool::new(false));
        // Password deliberately has leading & trailing spaces to verify whitespace preservation!
        let srv = spawn_etp_server(
            EtpServerConfig {
                bind_addr: addr.to_string(),
                auth: Some(("admin".into(), " sec ret ".into())),
            },
            engine,
            Arc::clone(&stop),
        )
        .unwrap();

        let mut conn = TcpStream::connect(addr).unwrap();
        conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut reader = BufReader::new(conn.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("220 "));

        // Login with whitespace-padded password succeeds.
        conn.write_all(b"USER admin\r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("331 "));

        conn.write_all(b"PASS  sec ret \r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("230 "), "password whitespace lost: {line}");

        // Re-issuing USER MUST reset authed=false!
        conn.write_all(b"USER bogus\r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("331 "));

        conn.write_all(b"EVERYTHING QUERY\r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(
            line.starts_with("530 "),
            "USER did not reset authed: {line}"
        );

        // Re-login properly.
        conn.write_all(b"USER admin\r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        conn.write_all(b"PASS  sec ret \r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("230 "));

        // SIZE & MDTM on indexed public file succeed with 14-digit YYYYMMDDHHMMSS.
        conn.write_all(format!("SIZE {}\r\n", pub_file.display()).as_bytes())
            .unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "213 9");

        conn.write_all(format!("MDTM {}\r\n", pub_file.display()).as_bytes())
            .unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        let mdtm_val = line.trim().strip_prefix("213 ").expect("213 prefix");
        assert_eq!(mdtm_val.len(), 14);
        assert!(mdtm_val.chars().all(|c| c.is_ascii_digit()));

        // SIZE on excluded file and UNC path must fail with 550.
        conn.write_all(format!("SIZE {}\r\n", sec_file.display()).as_bytes())
            .unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("550 "), "excluded file exposed: {line}");

        conn.write_all(b"SIZE \\\\attacker\\share\\x\r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("550 "), "UNC path allowed: {line}");

        // Query returning CRLF-containing filename must NOT emit a premature "200 End" line.
        conn.write_all(b"EVERYTHING SEARCH evil\r\n").unwrap();
        line.clear();
        reader.read_line(&mut line).unwrap();
        assert!(line.starts_with("200 "));

        conn.write_all(b"EVERYTHING QUERY\r\n").unwrap();
        let mut lines = Vec::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line).unwrap();
            assert!(n > 0);
            let t = line.trim_end_matches(&['\r', '\n'][..]).to_string();
            let done = t == "200 End";
            lines.push(t);
            if done {
                break;
            }
        }
        assert!(lines.iter().any(|l| l.starts_with(" FILE evil")));
        assert!(
            lines.iter().any(|l| l == " SIZE 42"),
            "premature 200 End injection occurred: {lines:?}"
        );

        conn.write_all(b"QUIT\r\n").unwrap();

        // Separate connection: oversized pre-auth line must be rejected with 500 without OOM.
        let mut conn2 = TcpStream::connect(addr).unwrap();
        conn2
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut r2 = BufReader::new(conn2.try_clone().unwrap());
        line.clear();
        r2.read_line(&mut line).unwrap();
        let huge = format!("USER {}\r\n", "A".repeat(MAX_ETP_LINE_BYTES + 256));
        conn2.write_all(huge.as_bytes()).unwrap();
        line.clear();
        r2.read_line(&mut line).unwrap();
        assert!(
            line.starts_with("500 "),
            "expected 500 Line too long, got: {line}"
        );

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
