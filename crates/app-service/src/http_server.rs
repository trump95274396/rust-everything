use index_engine::{MultiVolumeEngine, SearchOptions, SortColumn, SortOrder, format_filetime};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const INDEX_HTML: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>rust-everything Web Search</title>
<style>
:root{color-scheme:light dark;--bg:#ffffff;--fg:#1a1a1a;--muted:#666;--border:#e2e4e8;--row:#f7f8fa;--accent:#0067c0}
@media(prefers-color-scheme:dark){:root{--bg:#191a1d;--fg:#eaecef;--muted:#9aa0a6;--border:#2d3036;--row:#222429;--accent:#4da3ff}}
*{box-sizing:border-box}
body{margin:0;font:14px/1.5 "Segoe UI","Microsoft YaHei UI",system-ui,sans-serif;background:var(--bg);color:var(--fg)}
header{position:sticky;top:0;background:var(--bg);border-bottom:1px solid var(--border);padding:12px 16px;display:flex;gap:10px;align-items:center;flex-wrap:wrap}
input[type=search]{flex:1;min-width:260px;padding:8px 12px;font-size:15px;border:1px solid var(--border);border-radius:6px;background:var(--bg);color:var(--fg);outline:none}
input[type=search]:focus{border-color:var(--accent)}
label{display:flex;align-items:center;gap:4px;font-size:13px;color:var(--muted);cursor:pointer}
#status{font-size:12px;color:var(--muted);margin-left:auto}
table{width:100%;border-collapse:collapse;table-layout:fixed}
th,td{padding:6px 12px;text-align:left;border-bottom:1px solid var(--border);overflow:hidden;text-overflow:ellipsis;white-space:nowrap}
th{position:sticky;top:59px;background:var(--row);font-weight:600;cursor:pointer;user-select:none}
tr:hover td{background:var(--row)}
.col-name{width:30%}.col-path{width:46%}.col-size{width:10%;text-align:right}.col-dm{width:14%}
.dir{font-weight:600;color:var(--accent)}
.muted{color:var(--muted)}
</style>
</head>
<body>
<header>
  <input id="q" type="search" placeholder="搜索文件名、路径、ext:rs、size:>10mb、dm:today、regex:... 或拼音首字母..." autofocus/>
  <label><input id="py" type="checkbox" checked/> 拼音搜索</label>
  <span id="status">就绪</span>
</header>
<table>
  <thead>
    <tr>
      <th class="col-name" data-col="name">名称</th>
      <th class="col-path" data-col="path">路径</th>
      <th class="col-size" data-col="size">大小</th>
      <th class="col-dm" data-col="dm">修改时间</th>
    </tr>
  </thead>
  <tbody id="rows"></tbody>
</table>
<script>
let sortCol='name', sortDesc=false, seq=0;
const qEl=document.getElementById('q'), pyEl=document.getElementById('py'), tbody=document.getElementById('rows'), st=document.getElementById('status');
function fmtSize(n,isDir){if(isDir)return'';if(n>=1073741824)return(n/1073741824).toFixed(2)+' GB';if(n>=1048576)return(n/1048576).toFixed(2)+' MB';if(n>=1024)return(n/1024).toFixed(1)+' KB';return n+' B';}
function esc(s){return s.replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));}
async function run(){
  const id=++seq;
  const params=new URLSearchParams({q:qEl.value,sort:sortCol,desc:sortDesc?'1':'0',limit:'200',pinyin:pyEl.checked?'1':'0'});
  const res=await fetch('/api/search?'+params);
  if(id!==seq)return;
  const data=await res.json();
  st.textContent=`${data.total.toLocaleString()} 个对象 (${(data.elapsed_us/1000).toFixed(2)} ms)`;
  tbody.innerHTML=data.rows.map(r=>`<tr><td class="${r.is_dir?'dir':''}" title="${esc(r.name)}">${esc(r.name)}</td><td class="muted" title="${esc(r.parent_path)}">${esc(r.parent_path)}</td><td class="col-size muted">${fmtSize(r.size,r.is_dir)}</td><td class="muted">${esc(r.mtime_str)}</td></tr>`).join('');
}
qEl.addEventListener('input',run);
pyEl.addEventListener('change',run);
document.querySelectorAll('th[data-col]').forEach(th=>th.addEventListener('click',()=>{
  const col=th.dataset.col;
  if(sortCol===col)sortDesc=!sortDesc;else{sortCol=col;sortDesc=false;}
  run();
}));
run();
</script>
</body>
</html>"#;

/// Starts a lightweight multi-threaded HTTP/1.1 web & JSON search server bound to `bind_addr`.
pub fn spawn_http_server(
    bind_addr: String,
    engine: MultiVolumeEngine,
    stop_flag: Arc<AtomicBool>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    let listener = TcpListener::bind(&bind_addr)?;
    listener.set_nonblocking(true)?;
    tracing::info!(addr = %bind_addr, "HTTP web search server listening");

    let handle = std::thread::Builder::new()
        .name("http-server".into())
        .spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let eng = engine.clone();
                        std::thread::spawn(move || {
                            let _ = handle_connection(stream, &eng);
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

fn handle_connection(mut stream: TcpStream, engine: &MultiVolumeEngine) -> std::io::Result<()> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(());
    }
    // Drain remaining HTTP request headers so Windows Winsock closes with FIN instead of TCP RST.
    let mut hdr_line = String::new();
    for _ in 0..64 {
        hdr_line.clear();
        if reader.read_line(&mut hdr_line)? == 0 || hdr_line == "\r\n" || hdr_line == "\n" {
            break;
        }
    }

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    if method != "GET" {
        return write_response(&mut stream, "405 Method Not Allowed", "text/plain", b"Method Not Allowed");
    }

    let (path, query_str) = target.split_once('?').unwrap_or((target, ""));
    match path {
        "/" | "/index.html" => {
            write_response(&mut stream, "200 OK", "text/html; charset=utf-8", INDEX_HTML.as_bytes())
        }
        "/api/search" => {
            let params = parse_query_params(query_str);
            let q = params.get("q").map(|s| s.as_str()).unwrap_or("");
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
                q,
                SearchOptions {
                    offset,
                    limit: Some(limit),
                    sort_col,
                    sort_order,
                    pinyin_enabled,
                },
            );

            let mut json = String::with_capacity(res.rows.len() * 128 + 128);
            json.push_str(&format!(
                r#"{{"total":{},"elapsed_us":{},"rows":["#,
                res.total_matches, res.elapsed_us
            ));
            for (i, r) in res.rows.iter().enumerate() {
                if i > 0 {
                    json.push(',');
                }
                let mtime_str = format_filetime(r.mtime, 8 * 3600);
                json.push_str(&format!(
                    r#"{{"name":"{}","parent_path":"{}","full_path":"{}","size":{},"mtime":{},"mtime_str":"{}","is_dir":{}}}"#,
                    json_escape(&r.name),
                    json_escape(&r.parent_path),
                    json_escape(&r.full_path),
                    r.size,
                    r.mtime,
                    json_escape(&mtime_str),
                    r.is_dir
                ));
            }
            json.push_str("]}");
            write_response(&mut stream, "200 OK", "application/json; charset=utf-8", json.as_bytes())
        }
        "/api/stats" => {
            let statuses = engine.statuses();
            let mut json = String::from(r#"{"volumes":["#);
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
                    v.last_usn.map(|u| u.to_string()).unwrap_or_else(|| "null".into())
                ));
            }
            json.push_str("]}");
            write_response(&mut stream, "200 OK", "application/json; charset=utf-8", json.as_bytes())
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
    let _ = stream.shutdown(std::net::Shutdown::Write);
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
    use std::io::Read;

    #[test]
    fn test_percent_decode_and_json_escape() {
        assert_eq!(percent_decode("ext%3Ars+%E4%B8%AD%E6%96%87"), "ext:rs 中文");
        assert_eq!(json_escape(r#"C:\Users\"a""#), r#"C:\\Users\\\"a\""#);
    }

    #[test]
    fn test_http_search_and_stats_loopback() {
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
                    ctime: 100,
                },
            ],
            0,
        )
        .unwrap();
        engine.upsert_volume(vol);

        // Bind to ephemeral port 0 first to find a guaranteed-free port.
        let probe = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = probe.local_addr().unwrap();
        drop(probe);

        let stop = Arc::new(AtomicBool::new(false));
        let srv = spawn_http_server(addr.to_string(), engine, Arc::clone(&stop)).unwrap();

        // Query via Pinyin (`xmgh`) over HTTP!
        let mut conn = TcpStream::connect(addr).unwrap();
        conn.write_all(b"GET /api/search?q=xmgh&pinyin=1 HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut resp = String::new();
        conn.read_to_string(&mut resp).unwrap();
        assert!(resp.starts_with("HTTP/1.1 200 OK"));
        assert!(resp.contains(r#""total":1"#));
        assert!(resp.contains("项目规划.md"));

        stop.store(true, Ordering::SeqCst);
        srv.join().unwrap();
    }
}
