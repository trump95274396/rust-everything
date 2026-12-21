use crate::security::{
    BoundedLine, FileAccessError, WorkerPool, format_content_disposition, poll_listener_readable,
    poll_stream_readable, read_bounded_line, resolve_and_open_indexed_file, sanitize_single_line,
    verify_credentials,
};
use index_engine::{
    BuiltInFilter, CompiledQuery, ContentIoPolicy, DupeMode, MatchFlags, MultiVolumeEngine,
    QuerySpec, SearchOptions, SortColumn, SortOrder, format_attributes, format_filetime,
    local_utc_offset_secs,
};
use std::io::{BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_HTTP_CONNECTIONS: usize = 64;
const MAX_HTTP_LINE_BYTES: usize = 8 * 1024;
const MAX_HTTP_HEADERS: usize = 64;
const MAX_KEEP_ALIVE_REQS: usize = 64;
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
const KEEP_ALIVE_IDLE_TIMEOUT: Duration = Duration::from_secs(15);
const INDEX_ETAG: &str = concat!("\"revt-", env!("CARGO_PKG_VERSION"), "\"");

#[derive(Debug, Clone)]
pub struct HttpServerConfig {
    pub bind_addr: String,
    pub basic_auth: Option<(String, String)>,
    pub allow_download: bool,
    /// Optional opt-in `Access-Control-Allow-Origin` value (omitted by default to prevent cross-origin exfiltration).
    pub cors_origin: Option<String>,
}

const INDEX_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>rust-everything Web Search</title>
<style>
:root{color-scheme:light dark;--bg:#ffffff;--fg:#1a1a1a;--muted:#666;--border:#e2e4e8;--row:#f7f8fa;--accent:#0067c0;--chip:#eef1f6}
@media(prefers-color-scheme:dark){:root{--bg:#181a1f;--fg:#eaecef;--muted:#9aa0a6;--border:#2d3036;--row:#21242b;--accent:#4da3ff;--chip:#262a33}}
*{box-sizing:border-box}
body{margin:0;font:14px/1.5 "Segoe UI","Microsoft YaHei UI",system-ui,sans-serif;background:var(--bg);color:var(--fg)}
header{position:sticky;top:0;background:var(--bg);border-bottom:1px solid var(--border);padding:10px 16px;display:flex;flex-direction:column;gap:8px;z-index:5}
.top{display:flex;gap:10px;align-items:center;flex-wrap:wrap}
.chips{display:flex;gap:6px;flex-wrap:wrap;align-items:center}
.chip{padding:3px 10px;border-radius:14px;background:var(--chip);border:1px solid var(--border);color:var(--fg);font-size:12px;cursor:pointer;user-select:none}
.chip.active{background:var(--accent);border-color:var(--accent);color:#fff;font-weight:600}
input[type=search]{flex:1;min-width:260px;padding:8px 12px;font-size:15px;border:1px solid var(--border);border-radius:8px;background:var(--bg);color:var(--fg);outline:none}
input[type=search]:focus{border-color:var(--accent)}
label{display:flex;align-items:center;gap:4px;font-size:13px;color:var(--muted);cursor:pointer}
#status{font-size:12px;color:var(--muted);margin-left:auto}
table{width:100%;border-collapse:collapse;table-layout:fixed}
th,td{padding:6px 12px;text-align:left;border-bottom:1px solid var(--border);overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
th{position:sticky;top:92px;background:var(--row);font-weight:600;cursor:pointer;user-select:none}
tr:hover td{background:var(--row)}
.col-name{width:28%}.col-path{width:38%}.col-size{width:10%;text-align:right}.col-dm{width:12%}.col-dc{width:12%}
.dir{font-weight:600;color:var(--accent)}
.muted{color:var(--muted)}
a.dl{color:var(--accent);text-decoration:none}
a.dl:hover{text-decoration:underline}
</style>
</head>
<body>
<header>
  <div class="top">
    <input id="q" type="search" placeholder="搜索文件名、ext:rs、size:>10mb、dm:today、content:todo、sizedupe:、regex:... 或拼音首字母..." autofocus/>
    <label><input id="py" type="checkbox" checked/> 拼音</label>
    <span id="status">就绪</span>
  </div>
  <div class="chips" id="chips">
    <span class="chip active" data-f="all">全部</span>
    <span class="chip" data-f="folder">文件夹</span>
    <span class="chip" data-f="doc">文档</span>
    <span class="chip" data-f="pic">图片</span>
    <span class="chip" data-f="video">视频</span>
    <span class="chip" data-f="audio">音频</span>
    <span class="chip" data-f="zip">压缩包</span>
    <span class="chip" data-f="exe">可执行</span>
  </div>
</header>
<table>
  <thead>
    <tr>
      <th class="col-name" data-col="name">名称</th>
      <th class="col-path" data-col="path">路径</th>
      <th class="col-size" data-col="size">大小</th>
      <th class="col-dm" data-col="dm">修改时间</th>
      <th class="col-dc" data-col="dc">创建时间</th>
    </tr>
  </thead>
  <tbody id="rows"></tbody>
</table>
<script>
let sortCol='name', sortDesc=false, filterKey='all', seq=0, timer=null, ctrl=null;
const qEl=document.getElementById('q'), pyEl=document.getElementById('py'), tbody=document.getElementById('rows'), st=document.getElementById('status');
function fmtSize(n){if(n===0)return'';if(n>=1073741824)return(n/1073741824).toFixed(2)+' GB';if(n>=1048576)return(n/1048576).toFixed(2)+' MB';if(n>=1024)return(n/1024).toFixed(1)+' KB';return n+' B';}
function esc(s){return s.replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));}
async function run(){
  if(ctrl)ctrl.abort();
  ctrl=new AbortController();
  const id=++seq;
  const params=new URLSearchParams({q:qEl.value,filter:filterKey,sort:sortCol,desc:sortDesc?'1':'0',limit:'200',pinyin:pyEl.checked?'1':'0'});
  let res;
  try{res=await fetch('/api/search?'+params,{signal:ctrl.signal});}catch(e){if(e.name==='AbortError')return;throw e;}
  if(id!==seq)return;
  const data=await res.json();
  st.textContent=`${data.total.toLocaleString()} 个对象 (${(data.elapsed_us/1000).toFixed(2)} ms)`;
  tbody.innerHTML=data.rows.map(r=>{
    const nameHtml=(!r.is_dir&&data.allow_download)?`<a class="dl" href="/download?path=${encodeURIComponent(r.full_path)}">${esc(r.name)}</a>`:esc(r.name);
    return `<tr><td class="${r.is_dir?'dir':''}" title="${esc(r.name)}">${nameHtml}</td><td class="muted" title="${esc(r.parent_path)}">${esc(r.parent_path)}</td><td class="col-size muted">${fmtSize(r.size)}</td><td class="muted">${esc(r.mtime_str)}</td><td class="muted">${esc(r.ctime_str)}</td></tr>`;
  }).join('');
}
function scheduleRun(){clearTimeout(timer);timer=setTimeout(run,60);}
qEl.addEventListener('input',scheduleRun);
pyEl.addEventListener('change',run);
document.querySelectorAll('#chips .chip').forEach(c=>c.addEventListener('click',()=>{
  document.querySelectorAll('#chips .chip').forEach(x=>x.classList.remove('active'));
  c.classList.add('active');
  filterKey=c.dataset.f;
  run();
}));
document.querySelectorAll('th[data-col]').forEach(th=>th.addEventListener('click',()=>{
  const col=th.dataset.col;
  if(sortCol===col)sortDesc=!sortDesc;else{sortCol=col;sortDesc=false;}
  run();
}));
run();
</script>
</body>
</html>"#;

/// Starts a lightweight multi-threaded HTTP/1.1 web, JSON API, and optional file download server.
pub fn spawn_http_server(
    config: HttpServerConfig,
    engine: MultiVolumeEngine,
    stop_flag: Arc<AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let listener = TcpListener::bind(&config.bind_addr)?;
    listener.set_nonblocking(true)?;
    if config.basic_auth.is_none()
        && let Ok(local) = listener.local_addr()
        && !local.ip().is_loopback()
    {
        tracing::warn!(
            addr = %local,
            "HTTP server bound to non-loopback address without Basic Auth"
        );
    }
    tracing::info!(
        addr = %config.bind_addr,
        auth = config.basic_auth.is_some(),
        download = config.allow_download,
        cors = ?config.cors_origin,
        "HTTP web search server listening"
    );

    let cfg = Arc::new(config);
    let pool = WorkerPool::new("http-worker", MAX_HTTP_CONNECTIONS);
    let handle = std::thread::Builder::new()
        .name("http-server".into())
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
                            let sf = Arc::clone(&stop_flag);
                            if let Err(stream) = pool.try_execute_with(stream, move |stream| {
                                let _ = handle_connection(stream, &eng, &c, &sf);
                            }) {
                                let _ = stream.set_nonblocking(false);
                                let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                                let _ = write_response_ext(
                                    &stream,
                                    "503 Service Unavailable",
                                    "text/plain",
                                    b"Too many concurrent connections",
                                    None,
                                    false,
                                    false,
                                    &[],
                                );
                                let _ = stream.shutdown(Shutdown::Write);
                            }
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            if stop_flag.load(Ordering::Relaxed) {
                                break;
                            }
                            tracing::warn!(error = %e, "transient HTTP accept error; continuing");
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

fn handle_connection(
    stream: TcpStream,
    engine: &MultiVolumeEngine,
    cfg: &HttpServerConfig,
    stop_flag: &AtomicBool,
) -> std::io::Result<()> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut reader = BufReader::new(&stream);
    let mut reqs_served = 0usize;
    loop {
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        if reqs_served > 0 && reader.buffer().is_empty() {
            let idle_deadline = Instant::now() + KEEP_ALIVE_IDLE_TIMEOUT;
            let mut ready = false;
            while !stop_flag.load(Ordering::Relaxed) {
                if poll_stream_readable(&stream, 100) {
                    ready = true;
                    break;
                }
                if Instant::now() >= idle_deadline {
                    break;
                }
            }
            if !ready {
                break;
            }
        }

        let keep_alive = handle_single_request(&mut reader, &stream, engine, cfg)?;
        reqs_served += 1;
        if !keep_alive || reqs_served >= MAX_KEEP_ALIVE_REQS {
            break;
        }
    }
    let _ = stream.shutdown(Shutdown::Write);
    Ok(())
}

/// Processes a single HTTP/1.1 request on `stream`. Returns `true` if connection should stay alive.
fn handle_single_request(
    reader: &mut BufReader<&TcpStream>,
    mut stream: &TcpStream,
    engine: &MultiVolumeEngine,
    cfg: &HttpServerConfig,
) -> std::io::Result<bool> {
    let header_deadline = Instant::now() + HEADER_TIMEOUT;
    let set_remaining_read_timeout = |s: &TcpStream| -> std::io::Result<()> {
        let now = Instant::now();
        if now >= header_deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "HTTP header timeout",
            ));
        }
        let rem = header_deadline
            .duration_since(now)
            .max(Duration::from_millis(1));
        s.set_read_timeout(Some(rem))
    };

    set_remaining_read_timeout(stream)?;
    let request_line_bytes = match read_bounded_line(reader, MAX_HTTP_LINE_BYTES)? {
        BoundedLine::Eof => return Ok(false),
        BoundedLine::TooLong => {
            write_response_ext(
                stream,
                "414 URI Too Long",
                "text/plain",
                b"Request line too long",
                cfg.cors_origin.as_deref(),
                false,
                false,
                &[],
            )?;
            return Ok(false);
        }
        BoundedLine::Line(bytes) => bytes,
    };
    let request_line = String::from_utf8_lossy(&request_line_bytes).into_owned();

    // Drain remaining HTTP request headers with strict line-length, count, and total deadline bounds.
    let mut auth_header: Option<String> = None;
    let mut if_none_match: Option<String> = None;
    let mut want_keep_alive = false;
    let mut saw_close = false;
    let mut has_body_framing = false;
    let mut header_count = 0usize;
    loop {
        set_remaining_read_timeout(stream)?;
        match read_bounded_line(reader, MAX_HTTP_LINE_BYTES)? {
            BoundedLine::Eof => return Ok(false),
            BoundedLine::TooLong => {
                write_response_ext(
                    stream,
                    "431 Request Header Fields Too Large",
                    "text/plain",
                    b"Header line too large",
                    cfg.cors_origin.as_deref(),
                    false,
                    false,
                    &[],
                )?;
                return Ok(false);
            }
            BoundedLine::Line(hdr_bytes) => {
                if hdr_bytes == b"\r\n" || hdr_bytes == b"\n" {
                    break;
                }
                header_count += 1;
                if header_count > MAX_HTTP_HEADERS {
                    write_response_ext(
                        stream,
                        "431 Request Header Fields Too Large",
                        "text/plain",
                        b"Too many request headers",
                        cfg.cors_origin.as_deref(),
                        false,
                        false,
                        &[],
                    )?;
                    return Ok(false);
                }
                if let Some(colon) = hdr_bytes.iter().position(|&b| b == b':') {
                    let key = String::from_utf8_lossy(&hdr_bytes[..colon]);
                    let val = String::from_utf8_lossy(&hdr_bytes[colon + 1..]);
                    let k = key.trim();
                    let v = val.trim();
                    if k.eq_ignore_ascii_case("authorization") {
                        auth_header = Some(v.to_string());
                    } else if k.eq_ignore_ascii_case("if-none-match") {
                        if_none_match = Some(v.to_string());
                    } else if k.eq_ignore_ascii_case("content-length")
                        || k.eq_ignore_ascii_case("transfer-encoding")
                    {
                        has_body_framing = true;
                    } else if k.eq_ignore_ascii_case("connection") {
                        for tok in v.split(',') {
                            let t = tok.trim();
                            if t.eq_ignore_ascii_case("keep-alive") {
                                want_keep_alive = true;
                            } else if t.eq_ignore_ascii_case("close") {
                                saw_close = true;
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some((expected_user, expected_pass)) = &cfg.basic_auth {
        let ok = check_basic_auth(auth_header.as_deref(), expected_user, expected_pass);
        if !ok {
            let resp = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"rust-everything\"\r\nX-Content-Type-Options: nosniff\r\nContent-Type: text/plain\r\nContent-Length: 12\r\nConnection: close\r\n\r\nUnauthorized";
            stream.write_all(resp.as_bytes())?;
            stream.flush()?;
            return Ok(false);
        }
    }

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let version_ok = parts.next().is_some_and(|v| v.starts_with("HTTP/")) && parts.next().is_none();
    let keep_alive = want_keep_alive && !saw_close && !has_body_framing && version_ok;
    let is_head = method == "HEAD";
    if method != "GET" && !is_head {
        write_response_ext(
            stream,
            "405 Method Not Allowed",
            "text/plain",
            b"Method Not Allowed",
            cfg.cors_origin.as_deref(),
            false,
            false,
            &[],
        )?;
        return Ok(false);
    }

    let (path, query_str) = target.split_once('?').unwrap_or((target, ""));
    match path {
        "/" | "/index.html" => {
            if let Some(ref inm) = if_none_match
                && inm
                    .split(',')
                    .any(|t| t.trim() == INDEX_ETAG || t.trim() == "*")
            {
                write_response_ext(
                    stream,
                    "304 Not Modified",
                    "text/html; charset=utf-8",
                    b"",
                    cfg.cors_origin.as_deref(),
                    keep_alive,
                    true,
                    &[("ETag", INDEX_ETAG), ("Cache-Control", "no-cache")],
                )?;
                return Ok(keep_alive);
            }
            write_response_ext(
                stream,
                "200 OK",
                "text/html; charset=utf-8",
                INDEX_HTML.as_bytes(),
                cfg.cors_origin.as_deref(),
                keep_alive,
                is_head,
                &[("ETag", INDEX_ETAG), ("Cache-Control", "no-cache")],
            )?;
            Ok(keep_alive)
        }
        "/api/search" => {
            let params = parse_query_params(query_str);
            let raw_q = params.get("q").map(|s| s.as_str()).unwrap_or("");
            let filter = params
                .get("filter")
                .and_then(|f| BuiltInFilter::from_key(f))
                .unwrap_or(BuiltInFilter::All);
            let spec = QuerySpec {
                text: raw_q.to_string(),
                filter,
                dupe_mode: DupeMode::None,
                flags: MatchFlags::default(),
            };
            let compiled = CompiledQuery::compile(&spec);
            if compiled.has_content() && !cfg.allow_download {
                let msg = br#"{"error":"content: search requires --http-download"}"#;
                write_response_ext(
                    stream,
                    "403 Forbidden",
                    "application/json; charset=utf-8",
                    msg,
                    cfg.cors_origin.as_deref(),
                    keep_alive,
                    is_head,
                    &[("Cache-Control", "no-store")],
                )?;
                return Ok(keep_alive);
            }

            let sort_col = params
                .get("sort")
                .and_then(|s| SortColumn::parse_str(s))
                .unwrap_or(SortColumn::Name);
            let sort_order = if params.get("desc").map(|s| s.as_str()) == Some("1") {
                SortOrder::Desc
            } else {
                SortOrder::Asc
            };
            let offset = params
                .get("offset")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let limit = params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(200)
                .min(2000);
            let pinyin_enabled = params.get("pinyin").map(|s| s.as_str()) != Some("0");

            let res = engine.search_rows_compiled(
                compiled,
                SearchOptions {
                    offset,
                    limit: Some(limit),
                    sort_col,
                    sort_order,
                    pinyin_enabled,
                    content_io: if cfg.allow_download {
                        ContentIoPolicy::AllowDirect
                    } else {
                        ContentIoPolicy::Deny
                    },
                },
            );

            let tz_offset = local_utc_offset_secs();
            let mut json = Vec::with_capacity(res.rows.len() * 192 + 128);
            let _ = write!(
                json,
                r#"{{"total":{},"elapsed_us":{},"index_version":{},"allow_download":{},"rows":["#,
                res.total_matches, res.elapsed_us, res.index_version, cfg.allow_download
            );
            for (i, r) in res.rows.iter().enumerate() {
                if i > 0 {
                    json.push(b',');
                }
                let mtime_str = format_filetime(r.mtime, tz_offset);
                let ctime_str = format_filetime(r.ctime, tz_offset);
                let attrs = format_attributes(r.file_attributes);
                json.extend_from_slice(br#"{"name":""#);
                write_json_escaped(&mut json, &r.name);
                json.extend_from_slice(br#"","parent_path":""#);
                write_json_escaped(&mut json, &r.parent_path);
                json.extend_from_slice(br#"","full_path":""#);
                write_json_escaped(&mut json, &r.full_path);
                json.extend_from_slice(br#"","extension":""#);
                write_json_escaped(&mut json, &r.extension);
                let _ = write!(
                    json,
                    r#"","size":{},"mtime":{},"mtime_str":""#,
                    r.size, r.mtime
                );
                write_json_escaped(&mut json, &mtime_str);
                let _ = write!(json, r#"","ctime":{},"ctime_str":""#, r.ctime);
                write_json_escaped(&mut json, &ctime_str);
                json.extend_from_slice(br#"","attributes":""#);
                write_json_escaped(&mut json, &attrs);
                let _ = write!(json, r#"","is_dir":{}}}"#, r.is_dir);
            }
            json.extend_from_slice(b"]}");
            write_response_ext(
                stream,
                "200 OK",
                "application/json; charset=utf-8",
                &json,
                cfg.cors_origin.as_deref(),
                keep_alive,
                is_head,
                &[("Cache-Control", "no-store")],
            )?;
            Ok(keep_alive)
        }
        "/api/stats" => {
            let statuses = engine.statuses();
            let mut json = Vec::with_capacity(statuses.len() * 128 + 96);
            let _ = write!(
                json,
                r#"{{"index_version":{},"allow_download":{},"volumes":["#,
                engine.index_version(),
                cfg.allow_download
            );
            for (i, v) in statuses.iter().enumerate() {
                if i > 0 {
                    json.push(b',');
                }
                json.extend_from_slice(br#"{"mount_point":""#);
                write_json_escaped(&mut json, &v.mount_point);
                json.extend_from_slice(br#"","volume_guid":""#);
                write_json_escaped(&mut json, &v.volume_guid);
                let _ = write!(
                    json,
                    r#"","live_entries":{},"memory_bytes":{},"last_usn":"#,
                    v.live_entries, v.memory_bytes
                );
                match v.last_usn {
                    Some(u) => {
                        let _ = write!(json, "{u}");
                    }
                    None => json.extend_from_slice(b"null"),
                }
                json.push(b'}');
            }
            json.extend_from_slice(b"]}");
            write_response_ext(
                stream,
                "200 OK",
                "application/json; charset=utf-8",
                &json,
                cfg.cors_origin.as_deref(),
                keep_alive,
                is_head,
                &[("Cache-Control", "no-store")],
            )?;
            Ok(keep_alive)
        }
        "/download" => {
            if !cfg.allow_download {
                write_response_ext(
                    stream,
                    "403 Forbidden",
                    "text/plain",
                    b"File download is disabled (start service with --http-download)",
                    cfg.cors_origin.as_deref(),
                    keep_alive,
                    is_head,
                    &[],
                )?;
                return Ok(keep_alive);
            }
            let params = parse_query_params(query_str);
            let Some(file_path) = params.get("path") else {
                write_response_ext(
                    stream,
                    "400 Bad Request",
                    "text/plain",
                    b"Missing path",
                    cfg.cors_origin.as_deref(),
                    keep_alive,
                    is_head,
                    &[],
                )?;
                return Ok(keep_alive);
            };
            let (file, meta, canon_path) = match resolve_and_open_indexed_file(file_path, engine) {
                Ok(ok) => ok,
                Err(FileAccessError::InvalidPath(msg)) => {
                    write_response_ext(
                        stream,
                        "400 Bad Request",
                        "text/plain",
                        msg.as_bytes(),
                        cfg.cors_origin.as_deref(),
                        keep_alive,
                        is_head,
                        &[],
                    )?;
                    return Ok(keep_alive);
                }
                Err(FileAccessError::Forbidden(msg)) => {
                    write_response_ext(
                        stream,
                        "403 Forbidden",
                        "text/plain",
                        msg.as_bytes(),
                        cfg.cors_origin.as_deref(),
                        keep_alive,
                        is_head,
                        &[],
                    )?;
                    return Ok(keep_alive);
                }
                Err(FileAccessError::NotFound) => {
                    write_response_ext(
                        stream,
                        "404 Not Found",
                        "text/plain",
                        b"File not found",
                        cfg.cors_origin.as_deref(),
                        keep_alive,
                        is_head,
                        &[],
                    )?;
                    return Ok(keep_alive);
                }
                Err(FileAccessError::NotAFile) => {
                    write_response_ext(
                        stream,
                        "400 Bad Request",
                        "text/plain",
                        b"Not a file",
                        cfg.cors_origin.as_deref(),
                        keep_alive,
                        is_head,
                        &[],
                    )?;
                    return Ok(keep_alive);
                }
            };

            let len = meta.len();
            let disposition = format_content_disposition(&canon_path);
            let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
            let mut header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {len}\r\nContent-Disposition: {disposition}\r\nX-Content-Type-Options: nosniff\r\nConnection: {conn_hdr}\r\n"
            );
            if let Some(origin) = cfg.cors_origin.as_deref() {
                let clean = sanitize_single_line(origin);
                header.push_str(&format!("Access-Control-Allow-Origin: {clean}\r\n"));
            }
            header.push_str("\r\n");

            let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
            stream.write_all(header.as_bytes())?;
            let mut sent: u64 = 0;
            if !is_head {
                let mut limited = file.take(len);
                let mut buf = [0u8; 64 * 1024];
                loop {
                    let n = limited.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    stream.write_all(&buf[..n])?;
                    sent += n as u64;
                }
            }
            stream.flush()?;
            if !is_head && sent != len {
                return Ok(false);
            }
            Ok(keep_alive)
        }
        _ => {
            write_response_ext(
                stream,
                "404 Not Found",
                "text/plain",
                b"Not Found",
                cfg.cors_origin.as_deref(),
                keep_alive,
                is_head,
                &[],
            )?;
            Ok(keep_alive)
        }
    }
}

fn check_basic_auth(auth_header: Option<&str>, expected_user: &str, expected_pass: &str) -> bool {
    let Some(header) = auth_header else {
        return false;
    };
    let Some((scheme, rest)) = header.trim().split_once(|c: char| c.is_ascii_whitespace()) else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("basic") {
        return false;
    }
    let token = rest.trim();
    let Some(bytes) = decode_base64(token) else {
        return false;
    };
    let Ok(cred) = String::from_utf8(bytes) else {
        return false;
    };
    let Some((u, p)) = cred.split_once(':') else {
        return false;
    };
    verify_credentials(u, p, expected_user, expected_pass)
}

#[allow(clippy::too_many_arguments)]
fn write_response_ext(
    mut stream: &TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    cors_origin: Option<&str>,
    keep_alive: bool,
    omit_body: bool,
    extra_headers: &[(&str, &str)],
) -> std::io::Result<()> {
    let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
    let mut header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nConnection: {conn_hdr}\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        header.push_str(k);
        header.push_str(": ");
        header.push_str(v);
        header.push_str("\r\n");
    }
    if let Some(origin) = cors_origin {
        let clean = sanitize_single_line(origin);
        header.push_str(&format!("Access-Control-Allow-Origin: {clean}\r\n"));
    }
    header.push_str("\r\n");
    stream.write_all(header.as_bytes())?;
    if !omit_body && !body.is_empty() {
        stream.write_all(body)?;
    }
    stream.flush()?;
    Ok(())
}

fn parse_query_params(qs: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for pair in qs.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'%');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strict RFC 4648 Base64 decoder used for HTTP Basic Authentication.
/// Rejects invalid alphabets, misplaced/mid-string `=` padding, `====`, and non-zero canonical padding bits.
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Some(Vec::new());
    }
    let bytes = trimmed.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }

    let chunks = bytes.as_chunks::<4>().0;
    let total_chunks = chunks.len();
    let mut out = Vec::with_capacity(total_chunks * 3);

    for (chunk_idx, chunk) in chunks.iter().enumerate() {
        let is_last = chunk_idx + 1 == total_chunks;
        let decode_char = |c: u8| -> Option<u8> {
            match c {
                b'A'..=b'Z' => Some(c - b'A'),
                b'a'..=b'z' => Some(c - b'a' + 26),
                b'0'..=b'9' => Some(c - b'0' + 52),
                b'+' => Some(62),
                b'/' => Some(63),
                _ => None,
            }
        };

        // First two positions in any 4-char quantum may never be '='.
        let v0 = decode_char(chunk[0])?;
        let v1 = decode_char(chunk[1])?;

        let pad = match (chunk[2], chunk[3]) {
            (b'=', b'=') => {
                if !is_last || (v1 & 0x0F) != 0 {
                    return None;
                }
                2usize
            }
            (b'=', _) => {
                // Reject `XX=Y` misplaced padding.
                return None;
            }
            (c2, b'=') => {
                if !is_last {
                    return None;
                }
                let v2 = decode_char(c2)?;
                if (v2 & 0x03) != 0 {
                    return None;
                }
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
                continue;
            }
            (c2, c3) => {
                let v2 = decode_char(c2)?;
                let v3 = decode_char(c3)?;
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
                continue;
            }
        };

        debug_assert_eq!(pad, 2);
        out.push((v0 << 2) | (v1 >> 4));
    }
    Some(out)
}

fn write_json_escaped(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: &[u8] = match b {
            b'"' => br#"\""#,
            b'\\' => br"\\",
            b'\n' => br"\n",
            b'\r' => br"\r",
            b'\t' => br"\t",
            0..=0x1F => {
                if i > start {
                    out.extend_from_slice(&bytes[start..i]);
                }
                let _ = write!(out, r"\u{:04x}", b);
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        if i > start {
            out.extend_from_slice(&bytes[start..i]);
        }
        out.extend_from_slice(esc);
        start = i + 1;
    }
    if start < bytes.len() {
        out.extend_from_slice(&bytes[start..]);
    }
}

#[cfg(test)]
pub fn json_escape(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len() + 8);
    write_json_escaped(&mut out, s);
    String::from_utf8(out).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use index_engine::{VolumeIndex, scan_directory_tree};
    use ntfs_core::{FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MftEntry, VolumeIdentity};

    #[test]
    fn test_percent_decode_strict_base64_and_json_escape() {
        assert_eq!(percent_decode("ext%3Ars+%E4%B8%AD%E6%96%87"), "ext:rs 中文");
        assert_eq!(json_escape(r#"C:\Users\"a""#), r#"C:\\Users\\\"a\""#);
        assert_eq!(
            String::from_utf8(decode_base64("dXNlcjpwYXNz").unwrap()).unwrap(),
            "user:pass"
        );
        assert_eq!(decode_base64("Zg==").unwrap(), b"f");
        assert_eq!(decode_base64("Zm8=").unwrap(), b"fo");
        assert_eq!(decode_base64("Zm9v").unwrap(), b"foo");

        // Strict RFC 4648 rejection cases.
        assert!(decode_base64("====").is_none());
        assert!(decode_base64("=AAA").is_none());
        assert!(decode_base64("A==A").is_none());
        assert!(decode_base64("AA=A").is_none());
        assert!(decode_base64("Zg==Zg==").is_none());
        assert!(decode_base64("Zg=").is_none());
        assert!(decode_base64("Zh==").is_none()); // non-zero padding bits

        // Case-insensitive Basic scheme (RFC 7617).
        assert!(check_basic_auth(Some("basic dXNlcjpwYXNz"), "user", "pass"));
        assert!(check_basic_auth(Some("BASIC dXNlcjpwYXNz"), "user", "pass"));
        assert!(!check_basic_auth(
            Some("Bearer dXNlcjpwYXNz"),
            "user",
            "pass"
        ));
    }

    #[test]
    fn test_http_search_auth_download_security_and_limits() {
        let base_dir = std::env::temp_dir().join(format!("re-http-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base_dir);
        let allowed_dir = base_dir.join("indexed");
        let secret_dir = allowed_dir.join("secret");
        let outside_dir = base_dir.join("outside");
        std::fs::create_dir_all(&secret_dir).unwrap();
        std::fs::create_dir_all(&outside_dir).unwrap();

        let ok_file = allowed_dir.join("项目规划.md");
        let excl_file = secret_dir.join("keys.txt");
        let outside_file = outside_dir.join("escape.txt");
        std::fs::write(&ok_file, b"hello from rust-everything download").unwrap();
        std::fs::write(&excl_file, b"TOP SECRET").unwrap();
        std::fs::write(&outside_file, b"OUTSIDE VOLUME").unwrap();

        let engine = MultiVolumeEngine::new();
        let folder_idx = scan_directory_tree(&allowed_dir, 0, None).unwrap();
        engine.upsert_volume(folder_idx);

        // Also add an in-memory volume with an exe and a doc to test filter=doc & OR precedence.
        let mem_vol = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "Z:".into(),
                device_path: r"\\.\Z:".into(),
                volume_guid: "http-filter-test".into(),
                label: "Test".into(),
                serial_number: 99,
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
                    name: "alpha.md".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 10,
                    mtime: 133_800_000_000_000_000,
                    ctime: 133_700_000_000_000_000,
                },
                MftEntry {
                    file_ref: FileRef::new(21, 1),
                    parent_ref: FileRef::new(5, 5),
                    name: "beta.exe".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 10,
                    mtime: 133_800_000_000_000_000,
                    ctime: 133_700_000_000_000_000,
                },
            ],
            1,
        )
        .unwrap();
        engine.upsert_volume(mem_vol);

        let rules = index_engine::ExclusionRules {
            excluded_path_fragments: vec![r"\secret\".into()],
        };
        engine.set_exclusions(rules);

        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let stop = Arc::new(AtomicBool::new(false));
        let srv = spawn_http_server(
            HttpServerConfig {
                bind_addr: addr.to_string(),
                basic_auth: Some(("user".into(), "pass".into())),
                allow_download: true,
                cors_origin: None,
            },
            engine,
            Arc::clone(&stop),
        )
        .unwrap();

        let send_raw = |raw: &[u8]| -> String {
            let mut conn = TcpStream::connect(addr).unwrap();
            conn.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            conn.write_all(raw).unwrap();
            let mut resp = Vec::new();
            let _ = conn.read_to_end(&mut resp);
            String::from_utf8_lossy(&resp).into_owned()
        };

        // 1. No auth -> 401
        let resp = send_raw(b"GET /api/search?q=xmgh HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 401 Unauthorized"));

        // 2. Lowercase "basic" scheme + filter=doc with OR query must NOT return beta.exe, and must NOT send wildcard CORS.
        let resp = send_raw(
            b"GET /api/search?q=alpha+%7C+beta&filter=doc HTTP/1.1\r\nHost: localhost\r\nX-Binary: \xff\xfe\r\nAuthorization: basic dXNlcjpwYXNz\r\n\r\n",
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "resp={resp}");
        assert!(
            !resp.contains("Access-Control-Allow-Origin"),
            "CORS must be omitted by default"
        );
        assert!(resp.contains("alpha.md"));
        assert!(
            !resp.contains("beta.exe"),
            "OR query bypassed filter=doc: {resp}"
        );

        // 3. Download real indexed non-excluded file -> 200 + RFC 5987 Content-Disposition
        let enc_ok = ok_file
            .to_string_lossy()
            .replace('\\', "%5C")
            .replace('项', "%E9%A1%B9")
            .replace('目', "%E7%9B%AE")
            .replace('规', "%E8%A7%84")
            .replace('划', "%E5%88%92");
        let resp = send_raw(
            format!(
                "GET /download?path={enc_ok} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n"
            )
            .as_bytes(),
        );
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "resp={resp}");
        assert!(resp.contains("filename*=UTF-8''%E9%A1%B9%E7%9B%AE%E8%A7%84%E5%88%92.md"));
        assert!(resp.contains("hello from rust-everything download"));

        // 4. Download excluded file -> 403 Forbidden
        let enc_excl = excl_file.to_string_lossy().replace('\\', "%5C");
        let resp = send_raw(
            format!(
                "GET /download?path={enc_excl} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n"
            )
            .as_bytes(),
        );
        assert!(
            resp.starts_with("HTTP/1.1 403 Forbidden"),
            "excluded file must be 403: {resp}"
        );

        // 5a. Path traversal with `..` is rejected pre-FS as 400 Bad Request (no existence oracle).
        let traversal =
            format!(r"{}\..\outside\escape.txt", allowed_dir.display()).replace('\\', "%5C");
        let resp = send_raw(
            format!(
                "GET /download?path={traversal} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n"
            )
            .as_bytes(),
        );
        assert!(
            resp.starts_with("HTTP/1.1 400 Bad Request"),
            "traversal must be 400 pre-FS: {resp}"
        );

        // 5b. Direct absolute path outside indexed folder (no `..`) -> 403 Forbidden.
        let enc_outside = outside_file.to_string_lossy().replace('\\', "%5C");
        let resp = send_raw(
            format!(
                "GET /download?path={enc_outside} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n"
            )
            .as_bytes(),
        );
        assert!(
            resp.starts_with("HTTP/1.1 403 Forbidden"),
            "outside file must be 403: {resp}"
        );

        // 6. UNC & device & relative paths -> 400 Bad Request (rejected before any FS/SMB access)
        for bad in [
            "%5C%5Cattacker%5Cshare%5Ca.txt",
            "%5C%5C.%5CPhysicalDrive0",
            "relative%5Cfile.txt",
        ] {
            let resp = send_raw(
                format!(
                    "GET /download?path={bad} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n"
                )
                .as_bytes(),
            );
            assert!(
                resp.starts_with("HTTP/1.1 400 Bad Request"),
                "bad path {bad} -> {resp}"
            );
        }

        // 7. >64 headers must return 431 (never silently drop Authorization).
        let mut many = String::from("GET /api/stats HTTP/1.1\r\nHost: localhost\r\n");
        for i in 0..70 {
            many.push_str(&format!("X-Pad-{i}: v\r\n"));
        }
        many.push_str("Authorization: Basic dXNlcjpwYXNz\r\n\r\n");
        let resp = send_raw(many.as_bytes());
        assert!(
            resp.starts_with("HTTP/1.1 431 "),
            "expected 431, got: {resp}"
        );

        // 8. Oversized request line must return 414 without OOM.
        let huge_req = format!(
            "GET /{} HTTP/1.1\r\n\r\n",
            "a".repeat(MAX_HTTP_LINE_BYTES + 256)
        );
        let resp = send_raw(huge_req.as_bytes());
        assert!(
            resp.starts_with("HTTP/1.1 414 "),
            "expected 414, got: {resp}"
        );

        // 9. Keep-Alive reuse + ETag 304 + HEAD /api/stats.
        let mut ka_conn = TcpStream::connect(addr).unwrap();
        ka_conn
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        ka_conn
            .write_all(
                format!(
                    "GET / HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\nIf-None-Match: {INDEX_ETAG}\r\nConnection: keep-alive\r\n\r\n\
                     HEAD /api/stats HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\nConnection: close\r\n\r\n"
                )
                .as_bytes(),
            )
            .unwrap();
        let mut ka_resp = Vec::new();
        let _ = ka_conn.read_to_end(&mut ka_resp);
        let ka_text = String::from_utf8_lossy(&ka_resp);
        assert!(
            ka_text.starts_with("HTTP/1.1 304 Not Modified"),
            "expected 304: {ka_text}"
        );
        assert!(
            ka_text.contains("HTTP/1.1 200 OK"),
            "expected second pipelined/keep-alive HEAD response: {ka_text}"
        );
        assert!(
            ka_text.contains("X-Content-Type-Options: nosniff"),
            "missing nosniff: {ka_text}"
        );
        assert!(
            ka_text.ends_with("\r\n\r\n"),
            "HEAD must omit body: {ka_text}"
        );

        // 10. Body-framing headers (Content-Length / Transfer-Encoding), 405, and mid-header EOF
        // must force `Connection: close` and never desync into a pipelined second request.
        let smuggled = "GET /api/stats HTTP/1.1\r\nHost: localhost\r\n\r\n";
        let cl_req = format!(
            "GET /api/stats HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\nConnection: keep-alive\r\nContent-Length: {}\r\n\r\n{smuggled}",
            smuggled.len()
        );
        let cl_resp = send_raw(cl_req.as_bytes());
        assert!(
            cl_resp.starts_with("HTTP/1.1 200 OK"),
            "unexpected cl_resp: {cl_resp}"
        );
        assert!(
            cl_resp.contains("Connection: close"),
            "Content-Length request must force Connection: close: {cl_resp}"
        );
        assert_eq!(
            cl_resp.matches("HTTP/1.1 ").count(),
            1,
            "smuggled second request must not be executed: {cl_resp}"
        );

        let post_resp = send_raw(
            b"POST /api/stats HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\nConnection: keep-alive\r\n\r\nGET /api/stats HTTP/1.1\r\nHost: localhost\r\n\r\n",
        );
        assert!(
            post_resp.starts_with("HTTP/1.1 405 "),
            "expected 405: {post_resp}"
        );
        assert!(
            post_resp.contains("Connection: close"),
            "405 response must force Connection: close: {post_resp}"
        );
        assert_eq!(
            post_resp.matches("HTTP/1.1 ").count(),
            1,
            "405 must close without serving pipelined request: {post_resp}"
        );

        let mut eof_conn = TcpStream::connect(addr).unwrap();
        eof_conn
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        eof_conn
            .write_all(b"GET /api/stats HTTP/1.1\r\nHost: localhost\r\n")
            .unwrap();
        eof_conn.shutdown(Shutdown::Write).unwrap();
        let mut eof_resp = Vec::new();
        let _ = eof_conn.read_to_end(&mut eof_resp);
        assert!(
            eof_resp.is_empty(),
            "EOF mid-headers must not return a response: {eof_resp:?}"
        );

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_dir_all(&base_dir);
    }
}
