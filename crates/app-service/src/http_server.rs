use index_engine::{
    BuiltInFilter, MultiVolumeEngine, SearchOptions, SortColumn, SortOrder, format_attributes,
    format_filetime,
};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct HttpServerConfig {
    pub bind_addr: String,
    pub basic_auth: Option<(String, String)>,
    pub allow_download: bool,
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
let sortCol='name', sortDesc=false, filterKey='all', seq=0;
const qEl=document.getElementById('q'), pyEl=document.getElementById('py'), tbody=document.getElementById('rows'), st=document.getElementById('status');
function fmtSize(n){if(n===0)return'';if(n>=1073741824)return(n/1073741824).toFixed(2)+' GB';if(n>=1048576)return(n/1048576).toFixed(2)+' MB';if(n>=1024)return(n/1024).toFixed(1)+' KB';return n+' B';}
function esc(s){return s.replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));}
async function run(){
  const id=++seq;
  const params=new URLSearchParams({q:qEl.value,filter:filterKey,sort:sortCol,desc:sortDesc?'1':'0',limit:'200',pinyin:pyEl.checked?'1':'0'});
  const res=await fetch('/api/search?'+params);
  if(id!==seq)return;
  const data=await res.json();
  st.textContent=`${data.total.toLocaleString()} 个对象 (${(data.elapsed_us/1000).toFixed(2)} ms)`;
  tbody.innerHTML=data.rows.map(r=>{
    const nameHtml=(!r.is_dir&&data.allow_download)?`<a class="dl" href="/download?path=${encodeURIComponent(r.full_path)}">${esc(r.name)}</a>`:esc(r.name);
    return `<tr><td class="${r.is_dir?'dir':''}" title="${esc(r.name)}">${nameHtml}</td><td class="muted" title="${esc(r.parent_path)}">${esc(r.parent_path)}</td><td class="col-size muted">${fmtSize(r.size)}</td><td class="muted">${esc(r.mtime_str)}</td><td class="muted">${esc(r.ctime_str)}</td></tr>`;
  }).join('');
}
qEl.addEventListener('input',run);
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
    tracing::info!(
        addr = %config.bind_addr,
        auth = config.basic_auth.is_some(),
        download = config.allow_download,
        "HTTP web search server listening"
    );

    let cfg = Arc::new(config);
    let handle = std::thread::Builder::new()
        .name("http-server".into())
        .spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let eng = engine.clone();
                        let c = Arc::clone(&cfg);
                        std::thread::spawn(move || {
                            let _ = handle_connection(stream, &eng, &c);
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

fn handle_connection(
    mut stream: TcpStream,
    engine: &MultiVolumeEngine,
    cfg: &HttpServerConfig,
) -> std::io::Result<()> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }

    // Drain remaining HTTP request headers (required on Windows Winsock to avoid TCP RST)
    // and capture Authorization header when Basic Auth is configured.
    let mut auth_header: Option<String> = None;
    let mut hdr_line = String::new();
    for _ in 0..64 {
        hdr_line.clear();
        if reader.read_line(&mut hdr_line)? == 0 || hdr_line == "\r\n" || hdr_line == "\n" {
            break;
        }
        if let Some((k, v)) = hdr_line.split_once(':')
            && k.trim().eq_ignore_ascii_case("authorization")
        {
            auth_header = Some(v.trim().to_string());
        }
    }

    if let Some((expected_user, expected_pass)) = &cfg.basic_auth {
        let ok = auth_header
            .as_deref()
            .and_then(|h| h.strip_prefix("Basic "))
            .and_then(decode_base64)
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|cred| {
                let (u, p) = cred.split_once(':')?;
                Some(u == expected_user && p == expected_pass)
            })
            .unwrap_or(false);
        if !ok {
            let resp = "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"rust-everything\"\r\nContent-Type: text/plain\r\nContent-Length: 12\r\nConnection: close\r\n\r\nUnauthorized";
            stream.write_all(resp.as_bytes())?;
            stream.flush()?;
            let _ = stream.shutdown(Shutdown::Write);
            return Ok(());
        }
    }

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    if method != "GET" {
        return write_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain",
            b"Method Not Allowed",
        );
    }

    let (path, query_str) = target.split_once('?').unwrap_or((target, ""));
    match path {
        "/" | "/index.html" => write_response(
            &mut stream,
            "200 OK",
            "text/html; charset=utf-8",
            INDEX_HTML.as_bytes(),
        ),
        "/api/search" => {
            let params = parse_query_params(query_str);
            let raw_q = params.get("q").map(|s| s.as_str()).unwrap_or("");
            let filter = params
                .get("filter")
                .and_then(|f| BuiltInFilter::from_key(f))
                .unwrap_or(BuiltInFilter::All);
            let effective_q = if filter.query_prefix().is_empty() {
                raw_q.to_string()
            } else if raw_q.trim().is_empty() {
                filter.query_prefix().to_string()
            } else {
                format!("{} {raw_q}", filter.query_prefix())
            };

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

            let res = engine.search_rows(
                &effective_q,
                SearchOptions {
                    offset,
                    limit: Some(limit),
                    sort_col,
                    sort_order,
                    pinyin_enabled,
                },
            );

            let mut json = String::with_capacity(res.rows.len() * 192 + 128);
            json.push_str(&format!(
                r#"{{"total":{},"elapsed_us":{},"index_version":{},"allow_download":{},"rows":["#,
                res.total_matches, res.elapsed_us, res.index_version, cfg.allow_download
            ));
            for (i, r) in res.rows.iter().enumerate() {
                if i > 0 {
                    json.push(',');
                }
                let mtime_str = format_filetime(r.mtime, 8 * 3600);
                let ctime_str = format_filetime(r.ctime, 8 * 3600);
                let attrs = format_attributes(r.file_attributes);
                json.push_str(&format!(
                    r#"{{"name":"{}","parent_path":"{}","full_path":"{}","extension":"{}","size":{},"mtime":{},"mtime_str":"{}","ctime":{},"ctime_str":"{}","attributes":"{}","is_dir":{}}}"#,
                    json_escape(&r.name),
                    json_escape(&r.parent_path),
                    json_escape(&r.full_path),
                    json_escape(&r.extension),
                    r.size,
                    r.mtime,
                    json_escape(&mtime_str),
                    r.ctime,
                    json_escape(&ctime_str),
                    json_escape(&attrs),
                    r.is_dir
                ));
            }
            json.push_str("]}");
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                json.as_bytes(),
            )
        }
        "/api/stats" => {
            let statuses = engine.statuses();
            let mut json = format!(
                r#"{{"index_version":{},"allow_download":{},"volumes":["#,
                engine.index_version(),
                cfg.allow_download
            );
            for (i, v) in statuses.iter().enumerate() {
                if i > 0 {
                    json.push(',');
                }
                json.push_str(&format!(
                    r#"{{"mount_point":"{}","volume_guid":"{}","live_entries":{},"memory_bytes":{},"last_usn":{}}}"#,
                    json_escape(&v.mount_point),
                    json_escape(&v.volume_guid),
                    v.live_entries,
                    v.memory_bytes,
                    v.last_usn
                        .map(|u| u.to_string())
                        .unwrap_or_else(|| "null".into())
                ));
            }
            json.push_str("]}");
            write_response(
                &mut stream,
                "200 OK",
                "application/json; charset=utf-8",
                json.as_bytes(),
            )
        }
        "/download" => {
            if !cfg.allow_download {
                return write_response(
                    &mut stream,
                    "403 Forbidden",
                    "text/plain",
                    b"File download is disabled (start service with --http-download)",
                );
            }
            let params = parse_query_params(query_str);
            let Some(file_path) = params.get("path") else {
                return write_response(&mut stream, "400 Bad Request", "text/plain", b"Missing path");
            };
            let p = Path::new(file_path);
            let Ok(meta) = std::fs::metadata(p) else {
                return write_response(&mut stream, "404 Not Found", "text/plain", b"File not found");
            };
            if !meta.is_file() {
                return write_response(&mut stream, "400 Bad Request", "text/plain", b"Not a file");
            }
            let Ok(mut f) = std::fs::File::open(p) else {
                return write_response(&mut stream, "403 Forbidden", "text/plain", b"Cannot open file");
            };
            let fname = p
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("download.bin")
                .replace(['"', '\r', '\n'], "_");
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nContent-Disposition: attachment; filename=\"{fname}\"\r\nConnection: close\r\n\r\n",
                meta.len()
            );
            stream.write_all(header.as_bytes())?;
            let mut buf = [0u8; 64 * 1024];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                stream.write_all(&buf[..n])?;
            }
            stream.flush()?;
            let _ = stream.shutdown(Shutdown::Write);
            Ok(())
        }
        _ => write_response(&mut stream, "404 Not Found", "text/plain", b"Not Found"),
    }
}

fn write_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;
    let _ = stream.shutdown(Shutdown::Write);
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

/// Zero-dependency RFC 4648 Base64 decoder used for HTTP Basic Authentication.
pub fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if !clean.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.as_chunks::<4>().0 {
        let mut vals = [0u8; 4];
        let mut pad = 0usize;
        for (idx, &c) in chunk.iter().enumerate() {
            if c == b'=' {
                pad += 1;
                vals[idx] = 0;
            } else {
                vals[idx] = match c {
                    b'A'..=b'Z' => c - b'A',
                    b'a'..=b'z' => c - b'a' + 26,
                    b'0'..=b'9' => c - b'0' + 52,
                    b'+' => 62,
                    b'/' => 63,
                    _ => return None,
                };
            }
        }
        out.push((vals[0] << 2) | (vals[1] >> 4));
        if pad < 2 {
            out.push((vals[1] << 4) | (vals[2] >> 2));
        }
        if pad < 1 {
            out.push((vals[2] << 6) | vals[3]);
        }
    }
    Some(out)
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for ch in s.chars() {
        match ch {
            '"' => out.push_str(r#"\""#),
            '\\' => out.push_str(r"\\"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!(r"\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use index_engine::VolumeIndex;
    use ntfs_core::{FILE_ATTR_ARCHIVE, FILE_ATTR_DIRECTORY, FileRef, MftEntry, VolumeIdentity};

    #[test]
    fn test_percent_decode_base64_and_json_escape() {
        assert_eq!(percent_decode("ext%3Ars+%E4%B8%AD%E6%96%87"), "ext:rs 中文");
        assert_eq!(json_escape(r#"C:\Users\"a""#), r#"C:\\Users\\\"a\""#);
        assert_eq!(
            String::from_utf8(decode_base64("dXNlcjpwYXNz").unwrap()).unwrap(),
            "user:pass"
        );
    }

    #[test]
    fn test_http_search_auth_and_download_loopback() {
        let tmp_file = std::env::temp_dir().join(format!("re-http-dl-{}.txt", std::process::id()));
        std::fs::write(&tmp_file, b"hello from rust-everything download").unwrap();

        let engine = MultiVolumeEngine::new();
        let vol = VolumeIndex::from_mft_entries(
            VolumeIdentity {
                mount_point: "C:".into(),
                device_path: r"\\.\C:".into(),
                volume_guid: "http-test".into(),
                label: "OS".into(),
                serial_number: 1,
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
                    name: "项目规划.md".into(),
                    is_dir: false,
                    file_attributes: FILE_ATTR_ARCHIVE,
                    size: 2048,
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
        let srv = spawn_http_server(
            HttpServerConfig {
                bind_addr: addr.to_string(),
                basic_auth: Some(("user".into(), "pass".into())),
                allow_download: true,
            },
            engine,
            Arc::clone(&stop),
        )
        .unwrap();

        // 1. No auth -> 401
        let mut conn = TcpStream::connect(addr).unwrap();
        conn.write_all(b"GET /api/search?q=xmgh HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        conn.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 401 Unauthorized"));

        // 2. With Basic Auth ("user:pass" -> "dXNlcjpwYXNz") -> 200
        let mut conn = TcpStream::connect(addr).unwrap();
        conn.write_all(
            b"GET /api/search?q=xmgh&filter=doc&pinyin=1 HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n",
        )
        .unwrap();
        resp.clear();
        conn.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains(r#""total":1"#));
        assert!(resp.contains("项目规划.md"));

        // 3. Download real file -> 200
        let mut conn = TcpStream::connect(addr).unwrap();
        let encoded_path = tmp_file.to_string_lossy().replace('\\', "%5C");
        let req = format!(
            "GET /download?path={encoded_path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic dXNlcjpwYXNz\r\n\r\n"
        );
        conn.write_all(req.as_bytes()).unwrap();
        resp.clear();
        conn.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains("hello from rust-everything download"));

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
        let _ = std::fs::remove_file(&tmp_file);
    }
}
