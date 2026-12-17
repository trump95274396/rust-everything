use crate::transport::{IpcError, Result};

const TAG_REQ_PING: u8 = 1;
const TAG_REQ_STATS: u8 = 2;
const TAG_REQ_SEARCH: u8 = 3;
const TAG_REQ_RESCAN: u8 = 4;
const TAG_REQ_ADD_FOLDER: u8 = 5;

const TAG_RESP_PONG: u8 = 101;
const TAG_RESP_STATS: u8 = 102;
const TAG_RESP_SEARCH: u8 = 103;
const TAG_RESP_ACK: u8 = 104;
const TAG_RESP_ERROR: u8 = 255;

/// Maximum single IPC frame size (64 MiB safety cap).
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcRequest {
    Ping,
    GetStats,
    Search {
        query: String,
        sort_col: u8,
        sort_desc: bool,
        offset: u32,
        limit: u32,
        pinyin_enabled: bool,
    },
    RescanAll,
    AddFolder {
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcRow {
    pub name: String,
    pub parent_path: String,
    pub full_path: String,
    pub size: u64,
    pub mtime: i64,
    pub is_dir: bool,
    pub file_attributes: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcVolumeStat {
    pub mount_point: String,
    pub volume_guid: String,
    pub label: String,
    pub live_entries: u64,
    pub memory_bytes: u64,
    pub last_usn: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcResponse {
    Pong {
        version: String,
        service_pid: u32,
        total_entries: u64,
        volume_count: u32,
    },
    Stats {
        service_pid: u32,
        volumes: Vec<IpcVolumeStat>,
    },
    SearchResult {
        total_matches: u64,
        elapsed_us: u64,
        rows: Vec<IpcRow>,
    },
    Ack {
        message: String,
    },
    Error {
        message: String,
    },
}

pub fn encode_request(req: &IpcRequest) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    match req {
        IpcRequest::Ping => out.push(TAG_REQ_PING),
        IpcRequest::GetStats => out.push(TAG_REQ_STATS),
        IpcRequest::Search {
            query,
            sort_col,
            sort_desc,
            offset,
            limit,
            pinyin_enabled,
        } => {
            out.push(TAG_REQ_SEARCH);
            put_str(&mut out, query);
            out.push(*sort_col);
            out.push(u8::from(*sort_desc));
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(&limit.to_le_bytes());
            out.push(u8::from(*pinyin_enabled));
        }
        IpcRequest::RescanAll => out.push(TAG_REQ_RESCAN),
        IpcRequest::AddFolder { path } => {
            out.push(TAG_REQ_ADD_FOLDER);
            put_str(&mut out, path);
        }
    }
    out
}

pub fn decode_request(buf: &[u8]) -> Result<IpcRequest> {
    let mut r = Reader::new(buf);
    match r.u8()? {
        TAG_REQ_PING => Ok(IpcRequest::Ping),
        TAG_REQ_STATS => Ok(IpcRequest::GetStats),
        TAG_REQ_SEARCH => Ok(IpcRequest::Search {
            query: r.str()?,
            sort_col: r.u8()?,
            sort_desc: r.u8()? != 0,
            offset: r.u32()?,
            limit: r.u32()?,
            pinyin_enabled: r.u8()? != 0,
        }),
        TAG_REQ_RESCAN => Ok(IpcRequest::RescanAll),
        TAG_REQ_ADD_FOLDER => Ok(IpcRequest::AddFolder { path: r.str()? }),
        _ => Err(IpcError::Protocol("unknown IPC request tag")),
    }
}

pub fn encode_response(resp: &IpcResponse) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    match resp {
        IpcResponse::Pong {
            version,
            service_pid,
            total_entries,
            volume_count,
        } => {
            out.push(TAG_RESP_PONG);
            put_str(&mut out, version);
            out.extend_from_slice(&service_pid.to_le_bytes());
            out.extend_from_slice(&total_entries.to_le_bytes());
            out.extend_from_slice(&volume_count.to_le_bytes());
        }
        IpcResponse::Stats {
            service_pid,
            volumes,
        } => {
            out.push(TAG_RESP_STATS);
            out.extend_from_slice(&service_pid.to_le_bytes());
            out.extend_from_slice(&(volumes.len() as u32).to_le_bytes());
            for v in volumes {
                put_str(&mut out, &v.mount_point);
                put_str(&mut out, &v.volume_guid);
                put_str(&mut out, &v.label);
                out.extend_from_slice(&v.live_entries.to_le_bytes());
                out.extend_from_slice(&v.memory_bytes.to_le_bytes());
                match v.last_usn {
                    Some(usn) => {
                        out.push(1);
                        out.extend_from_slice(&usn.to_le_bytes());
                    }
                    None => out.push(0),
                }
            }
        }
        IpcResponse::SearchResult {
            total_matches,
            elapsed_us,
            rows,
        } => {
            out.push(TAG_RESP_SEARCH);
            out.extend_from_slice(&total_matches.to_le_bytes());
            out.extend_from_slice(&elapsed_us.to_le_bytes());
            out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
            for row in rows {
                put_str(&mut out, &row.name);
                put_str(&mut out, &row.parent_path);
                put_str(&mut out, &row.full_path);
                out.extend_from_slice(&row.size.to_le_bytes());
                out.extend_from_slice(&row.mtime.to_le_bytes());
                out.push(u8::from(row.is_dir));
                out.extend_from_slice(&row.file_attributes.to_le_bytes());
            }
        }
        IpcResponse::Ack { message } => {
            out.push(TAG_RESP_ACK);
            put_str(&mut out, message);
        }
        IpcResponse::Error { message } => {
            out.push(TAG_RESP_ERROR);
            put_str(&mut out, message);
        }
    }
    out
}

pub fn decode_response(buf: &[u8]) -> Result<IpcResponse> {
    let mut r = Reader::new(buf);
    match r.u8()? {
        TAG_RESP_PONG => Ok(IpcResponse::Pong {
            version: r.str()?,
            service_pid: r.u32()?,
            total_entries: r.u64()?,
            volume_count: r.u32()?,
        }),
        TAG_RESP_STATS => {
            let service_pid = r.u32()?;
            let count = r.u32()? as usize;
            let mut volumes = Vec::with_capacity(count.min(256));
            for _ in 0..count {
                let mount_point = r.str()?;
                let volume_guid = r.str()?;
                let label = r.str()?;
                let live_entries = r.u64()?;
                let memory_bytes = r.u64()?;
                let last_usn = if r.u8()? != 0 { Some(r.i64()?) } else { None };
                volumes.push(IpcVolumeStat {
                    mount_point,
                    volume_guid,
                    label,
                    live_entries,
                    memory_bytes,
                    last_usn,
                });
            }
            Ok(IpcResponse::Stats {
                service_pid,
                volumes,
            })
        }
        TAG_RESP_SEARCH => {
            let total_matches = r.u64()?;
            let elapsed_us = r.u64()?;
            let count = r.u32()? as usize;
            let mut rows = Vec::with_capacity(count.min(4096));
            for _ in 0..count {
                rows.push(IpcRow {
                    name: r.str()?,
                    parent_path: r.str()?,
                    full_path: r.str()?,
                    size: r.u64()?,
                    mtime: r.i64()?,
                    is_dir: r.u8()? != 0,
                    file_attributes: r.u32()?,
                });
            }
            Ok(IpcResponse::SearchResult {
                total_matches,
                elapsed_us,
                rows,
            })
        }
        TAG_RESP_ACK => Ok(IpcResponse::Ack { message: r.str()? }),
        TAG_RESP_ERROR => Ok(IpcResponse::Error { message: r.str()? }),
        _ => Err(IpcError::Protocol("unknown IPC response tag")),
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(IpcError::Protocol("overflow"))?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or(IpcError::Protocol("truncated IPC payload"))?;
        self.pos = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn str(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes)
            .map(|s| s.to_string())
            .map_err(|_| IpcError::Protocol("invalid UTF-8 string"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wire_roundtrip_request_and_response() {
        let req = IpcRequest::Search {
            query: "ext:rs !target 重要".into(),
            sort_col: 2,
            sort_desc: true,
            offset: 50,
            limit: 100,
            pinyin_enabled: true,
        };
        assert_eq!(decode_request(&encode_request(&req)).unwrap(), req);

        let resp = IpcResponse::SearchResult {
            total_matches: 42,
            elapsed_us: 1234,
            rows: vec![IpcRow {
                name: "main.rs".into(),
                parent_path: r"C:\proj\src".into(),
                full_path: r"C:\proj\src\main.rs".into(),
                size: 4096,
                mtime: 133_800_000_000_000_000,
                is_dir: false,
                file_attributes: 0x20,
            }],
        };
        assert_eq!(decode_response(&encode_response(&resp)).unwrap(), resp);
    }
}
