use crate::transport::{IpcError, Result};
use std::collections::HashMap;

const TAG_REQ_PING: u8 = 1;
const TAG_REQ_STATS: u8 = 2;
const TAG_REQ_SEARCH: u8 = 3;
const TAG_REQ_RESCAN: u8 = 4;
const TAG_REQ_ADD_FOLDER: u8 = 5;
const TAG_REQ_GET_VERSION: u8 = 6;
const TAG_REQ_SET_EXCLUSIONS: u8 = 7;
const TAG_REQ_LOAD_EFU: u8 = 8;
const TAG_REQ_SEARCH_V2: u8 = 9;
const TAG_REQ_GET_SOURCES: u8 = 10;
const TAG_REQ_REMOVE_FOLDER: u8 = 11;
const TAG_REQ_UNLOAD_EFU: u8 = 12;

const TAG_RESP_PONG: u8 = 101;
const TAG_RESP_STATS: u8 = 102;
const TAG_RESP_SEARCH: u8 = 103;
const TAG_RESP_ACK: u8 = 104;
const TAG_RESP_VERSION: u8 = 105;
const TAG_RESP_SEARCH_V2: u8 = 106;
const TAG_RESP_SOURCES: u8 = 107;
const TAG_RESP_ERROR: u8 = 255;

/// Bitflags for `IpcRequest::Search::match_flags`.
pub const IPC_MATCH_CASE: u8 = 0x01;
pub const IPC_MATCH_WHOLE_WORD: u8 = 0x02;
pub const IPC_MATCH_PATH: u8 = 0x04;
pub const IPC_MATCH_REGEX: u8 = 0x08;

const ROW_FLAG_IS_DIR: u8 = 0x01;
const ROW_FLAG_EXPLICIT_FULL_PATH: u8 = 0x02;
const ROW_FLAG_EXPLICIT_EXT: u8 = 0x04;

/// Maximum single IPC response frame size (64 MiB safety cap).
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// Maximum single IPC request frame size enforced server-side (4 MiB safety cap).
pub const MAX_REQUEST_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Hard cap on exclusion rules accepted in a single `SetExclusions` request.
pub const MAX_EXCLUSION_RULES: usize = 4096;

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
        filter_id: u8,
        dupe_mode: u8,
        match_flags: u8,
    },
    RescanAll,
    AddFolder {
        path: String,
    },
    RemoveFolder {
        path: String,
    },
    GetIndexVersion,
    SetExclusions {
        fragments: Vec<String>,
    },
    LoadEfu {
        path: String,
    },
    UnloadEfu {
        path: String,
    },
    GetSources,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcRow {
    pub name: String,
    pub parent_path: String,
    pub full_path: String,
    pub extension: String,
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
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
        index_version: u64,
    },
    Stats {
        service_pid: u32,
        volumes: Vec<IpcVolumeStat>,
    },
    SearchResult {
        total_matches: u64,
        elapsed_us: u64,
        index_version: u64,
        rows: Vec<IpcRow>,
    },
    Ack {
        message: String,
    },
    IndexVersion {
        version: u64,
        total_entries: u64,
    },
    Sources {
        exclusions: Vec<String>,
        folders: Vec<String>,
        efu_files: Vec<String>,
    },
    Error {
        message: String,
    },
}

pub fn encode_request(req: &IpcRequest) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    encode_request_into(req, &mut out);
    out
}

pub fn encode_request_framed(req: &IpcRequest) -> Vec<u8> {
    let mut out = Vec::with_capacity(68);
    out.extend_from_slice(&0u32.to_le_bytes());
    encode_request_into(req, &mut out);
    let len = (out.len() - 4) as u32;
    out[0..4].copy_from_slice(&len.to_le_bytes());
    out
}

fn encode_request_into(req: &IpcRequest, out: &mut Vec<u8>) {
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
            filter_id,
            dupe_mode,
            match_flags,
        } => {
            out.push(TAG_REQ_SEARCH_V2);
            put_str(out, query);
            out.push(*sort_col);
            out.push(u8::from(*sort_desc));
            out.extend_from_slice(&offset.to_le_bytes());
            out.extend_from_slice(&limit.to_le_bytes());
            out.push(u8::from(*pinyin_enabled));
            out.push(*filter_id);
            out.push(*dupe_mode);
            out.push(*match_flags);
        }
        IpcRequest::RescanAll => out.push(TAG_REQ_RESCAN),
        IpcRequest::AddFolder { path } => {
            out.push(TAG_REQ_ADD_FOLDER);
            put_str(out, path);
        }
        IpcRequest::RemoveFolder { path } => {
            out.push(TAG_REQ_REMOVE_FOLDER);
            put_str(out, path);
        }
        IpcRequest::GetIndexVersion => out.push(TAG_REQ_GET_VERSION),
        IpcRequest::SetExclusions { fragments } => {
            out.push(TAG_REQ_SET_EXCLUSIONS);
            out.extend_from_slice(&(fragments.len() as u32).to_le_bytes());
            for f in fragments {
                put_str(out, f);
            }
        }
        IpcRequest::LoadEfu { path } => {
            out.push(TAG_REQ_LOAD_EFU);
            put_str(out, path);
        }
        IpcRequest::UnloadEfu { path } => {
            out.push(TAG_REQ_UNLOAD_EFU);
            put_str(out, path);
        }
        IpcRequest::GetSources => out.push(TAG_REQ_GET_SOURCES),
    }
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
            filter_id: 0,
            dupe_mode: 0,
            match_flags: 0,
        }),
        TAG_REQ_SEARCH_V2 => Ok(IpcRequest::Search {
            query: r.str()?,
            sort_col: r.u8()?,
            sort_desc: r.u8()? != 0,
            offset: r.u32()?,
            limit: r.u32()?,
            pinyin_enabled: r.u8()? != 0,
            filter_id: r.u8()?,
            dupe_mode: r.u8()?,
            match_flags: r.u8()?,
        }),
        TAG_REQ_RESCAN => Ok(IpcRequest::RescanAll),
        TAG_REQ_ADD_FOLDER => Ok(IpcRequest::AddFolder { path: r.str()? }),
        TAG_REQ_REMOVE_FOLDER => Ok(IpcRequest::RemoveFolder { path: r.str()? }),
        TAG_REQ_GET_VERSION => Ok(IpcRequest::GetIndexVersion),
        TAG_REQ_SET_EXCLUSIONS => {
            let count = r.u32()? as usize;
            if count > MAX_EXCLUSION_RULES {
                return Err(IpcError::Protocol(
                    "SetExclusions exceeds maximum rule count",
                ));
            }
            let mut fragments = Vec::with_capacity(count.min(256));
            for _ in 0..count {
                fragments.push(r.str()?);
            }
            Ok(IpcRequest::SetExclusions { fragments })
        }
        TAG_REQ_LOAD_EFU => Ok(IpcRequest::LoadEfu { path: r.str()? }),
        TAG_REQ_UNLOAD_EFU => Ok(IpcRequest::UnloadEfu { path: r.str()? }),
        TAG_REQ_GET_SOURCES => Ok(IpcRequest::GetSources),
        _ => Err(IpcError::Protocol("unknown IPC request tag")),
    }
}

#[inline]
fn derive_extension(name: &str, is_dir: bool) -> &str {
    if is_dir {
        return "";
    }
    match name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => &name[dot + 1..],
        _ => "",
    }
}

#[inline]
fn full_path_matches_derived(parent: &str, name: &str, full_path: &str) -> bool {
    if parent.is_empty() {
        full_path == name
    } else {
        full_path.len() == parent.len() + 1 + name.len()
            && full_path.starts_with(parent)
            && full_path.as_bytes()[parent.len()] == b'\\'
            && full_path.ends_with(name)
    }
}

pub fn encode_response(resp: &IpcResponse) -> Vec<u8> {
    let est = match resp {
        IpcResponse::SearchResult { rows, .. } => 48 + rows.len().saturating_mul(64),
        _ => 128,
    };
    let mut out = Vec::with_capacity(est);
    encode_response_into(resp, &mut out);
    out
}

pub fn encode_response_framed(resp: &IpcResponse) -> Vec<u8> {
    let est = match resp {
        IpcResponse::SearchResult { rows, .. } => 52 + rows.len().saturating_mul(64),
        _ => 132,
    };
    let mut out = Vec::with_capacity(est);
    out.extend_from_slice(&0u32.to_le_bytes());
    encode_response_into(resp, &mut out);
    let len = (out.len() - 4) as u32;
    out[0..4].copy_from_slice(&len.to_le_bytes());
    out
}

fn encode_response_into(resp: &IpcResponse, out: &mut Vec<u8>) {
    match resp {
        IpcResponse::Pong {
            version,
            service_pid,
            total_entries,
            volume_count,
            index_version,
        } => {
            out.push(TAG_RESP_PONG);
            put_str(out, version);
            out.extend_from_slice(&service_pid.to_le_bytes());
            out.extend_from_slice(&total_entries.to_le_bytes());
            out.extend_from_slice(&volume_count.to_le_bytes());
            out.extend_from_slice(&index_version.to_le_bytes());
        }
        IpcResponse::Stats {
            service_pid,
            volumes,
        } => {
            out.push(TAG_RESP_STATS);
            out.extend_from_slice(&service_pid.to_le_bytes());
            out.extend_from_slice(&(volumes.len() as u32).to_le_bytes());
            for v in volumes {
                put_str(out, &v.mount_point);
                put_str(out, &v.volume_guid);
                put_str(out, &v.label);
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
            index_version,
            rows,
        } => {
            out.push(TAG_RESP_SEARCH_V2);
            out.extend_from_slice(&total_matches.to_le_bytes());
            out.extend_from_slice(&elapsed_us.to_le_bytes());
            out.extend_from_slice(&index_version.to_le_bytes());

            let mut parent_map: HashMap<&str, u32> = HashMap::new();
            let mut parents: Vec<&str> = Vec::new();
            let mut row_parent_ids: Vec<u32> = Vec::with_capacity(rows.len());
            for row in rows {
                let p = row.parent_path.as_str();
                let pid = if let Some(&id) = parent_map.get(p) {
                    id
                } else {
                    let id = parents.len() as u32;
                    parents.push(p);
                    parent_map.insert(p, id);
                    id
                };
                row_parent_ids.push(pid);
            }

            out.extend_from_slice(&(parents.len() as u32).to_le_bytes());
            for p in &parents {
                put_str(out, p);
            }
            out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
            for (row, pid) in rows.iter().zip(row_parent_ids.iter().copied()) {
                let mut flags = if row.is_dir { ROW_FLAG_IS_DIR } else { 0 };
                let explicit_full =
                    !full_path_matches_derived(&row.parent_path, &row.name, &row.full_path);
                if explicit_full {
                    flags |= ROW_FLAG_EXPLICIT_FULL_PATH;
                }
                let explicit_ext = row.extension != derive_extension(&row.name, row.is_dir);
                if explicit_ext {
                    flags |= ROW_FLAG_EXPLICIT_EXT;
                }

                out.extend_from_slice(&pid.to_le_bytes());
                put_str(out, &row.name);
                out.push(flags);
                if explicit_full {
                    put_str(out, &row.full_path);
                }
                if explicit_ext {
                    put_str(out, &row.extension);
                }
                out.extend_from_slice(&row.size.to_le_bytes());
                out.extend_from_slice(&row.mtime.to_le_bytes());
                out.extend_from_slice(&row.ctime.to_le_bytes());
                out.extend_from_slice(&row.file_attributes.to_le_bytes());
            }
        }
        IpcResponse::Ack { message } => {
            out.push(TAG_RESP_ACK);
            put_str(out, message);
        }
        IpcResponse::IndexVersion {
            version,
            total_entries,
        } => {
            out.push(TAG_RESP_VERSION);
            out.extend_from_slice(&version.to_le_bytes());
            out.extend_from_slice(&total_entries.to_le_bytes());
        }
        IpcResponse::Sources {
            exclusions,
            folders,
            efu_files,
        } => {
            out.push(TAG_RESP_SOURCES);
            out.extend_from_slice(&(exclusions.len() as u32).to_le_bytes());
            for s in exclusions {
                put_str(out, s);
            }
            out.extend_from_slice(&(folders.len() as u32).to_le_bytes());
            for s in folders {
                put_str(out, s);
            }
            out.extend_from_slice(&(efu_files.len() as u32).to_le_bytes());
            for s in efu_files {
                put_str(out, s);
            }
        }
        IpcResponse::Error { message } => {
            out.push(TAG_RESP_ERROR);
            put_str(out, message);
        }
    }
}

/// Encodes a length-prefixed `TAG_RESP_SEARCH_V2` frame directly from borrowed row tuples
/// `(name, parent_path, size, mtime, ctime, file_attributes, is_dir)` without allocating `Vec<IpcRow>`.
pub fn encode_search_v2_framed_from_views(
    total_matches: u64,
    elapsed_us: u64,
    index_version: u64,
    rows: &[(&str, &str, u64, i64, i64, u32, bool)],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(52 + rows.len().saturating_mul(48));
    out.extend_from_slice(&0u32.to_le_bytes());
    out.push(TAG_RESP_SEARCH_V2);
    out.extend_from_slice(&total_matches.to_le_bytes());
    out.extend_from_slice(&elapsed_us.to_le_bytes());
    out.extend_from_slice(&index_version.to_le_bytes());

    let mut parent_map: HashMap<&str, u32> = HashMap::new();
    let mut parents: Vec<&str> = Vec::new();
    let mut row_parent_ids: Vec<u32> = Vec::with_capacity(rows.len());
    for &(_, p, _, _, _, _, _) in rows {
        let pid = if let Some(&id) = parent_map.get(p) {
            id
        } else {
            let id = parents.len() as u32;
            parents.push(p);
            parent_map.insert(p, id);
            id
        };
        row_parent_ids.push(pid);
    }

    out.extend_from_slice(&(parents.len() as u32).to_le_bytes());
    for p in &parents {
        put_str(&mut out, p);
    }
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for (&(name, _, size, mtime, ctime, file_attributes, is_dir), pid) in
        rows.iter().zip(row_parent_ids.iter().copied())
    {
        let flags = if is_dir { ROW_FLAG_IS_DIR } else { 0 };
        out.extend_from_slice(&pid.to_le_bytes());
        put_str(&mut out, name);
        out.push(flags);
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&mtime.to_le_bytes());
        out.extend_from_slice(&ctime.to_le_bytes());
        out.extend_from_slice(&file_attributes.to_le_bytes());
    }
    let len = (out.len() - 4) as u32;
    out[0..4].copy_from_slice(&len.to_le_bytes());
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
            index_version: r.u64()?,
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
            let index_version = r.u64()?;
            let count = r.u32()? as usize;
            let mut rows = Vec::with_capacity(count.min(8192));
            for _ in 0..count {
                rows.push(IpcRow {
                    name: r.str()?,
                    parent_path: r.str()?,
                    full_path: r.str()?,
                    extension: r.str()?,
                    size: r.u64()?,
                    mtime: r.i64()?,
                    ctime: r.i64()?,
                    is_dir: r.u8()? != 0,
                    file_attributes: r.u32()?,
                });
            }
            Ok(IpcResponse::SearchResult {
                total_matches,
                elapsed_us,
                index_version,
                rows,
            })
        }
        TAG_RESP_SEARCH_V2 => {
            let total_matches = r.u64()?;
            let elapsed_us = r.u64()?;
            let index_version = r.u64()?;
            let parent_count = r.u32()? as usize;
            let mut parents = Vec::with_capacity(parent_count.min(8192));
            for _ in 0..parent_count {
                parents.push(r.str()?);
            }
            let count = r.u32()? as usize;
            let mut rows = Vec::with_capacity(count.min(8192));
            for _ in 0..count {
                let parent_idx = r.u32()? as usize;
                let parent_path = parents
                    .get(parent_idx)
                    .ok_or(IpcError::Protocol("parent_path table index out of bounds"))?
                    .clone();
                let name = r.str()?;
                let flags = r.u8()?;
                let is_dir = (flags & ROW_FLAG_IS_DIR) != 0;
                let full_path = if (flags & ROW_FLAG_EXPLICIT_FULL_PATH) != 0 {
                    r.str()?
                } else if parent_path.is_empty() {
                    name.clone()
                } else {
                    let mut fp = String::with_capacity(parent_path.len() + 1 + name.len());
                    fp.push_str(&parent_path);
                    fp.push('\\');
                    fp.push_str(&name);
                    fp
                };
                let extension = if (flags & ROW_FLAG_EXPLICIT_EXT) != 0 {
                    r.str()?
                } else {
                    derive_extension(&name, is_dir).to_string()
                };
                rows.push(IpcRow {
                    name,
                    parent_path,
                    full_path,
                    extension,
                    size: r.u64()?,
                    mtime: r.i64()?,
                    ctime: r.i64()?,
                    is_dir,
                    file_attributes: r.u32()?,
                });
            }
            Ok(IpcResponse::SearchResult {
                total_matches,
                elapsed_us,
                index_version,
                rows,
            })
        }
        TAG_RESP_ACK => Ok(IpcResponse::Ack { message: r.str()? }),
        TAG_RESP_VERSION => Ok(IpcResponse::IndexVersion {
            version: r.u64()?,
            total_entries: r.u64()?,
        }),
        TAG_RESP_SOURCES => {
            let ex_count = r.u32()? as usize;
            if ex_count > MAX_EXCLUSION_RULES {
                return Err(IpcError::Protocol("Sources exclusions count too large"));
            }
            let mut exclusions = Vec::with_capacity(ex_count.min(256));
            for _ in 0..ex_count {
                exclusions.push(r.str()?);
            }
            let fd_count = r.u32()? as usize;
            if fd_count > MAX_EXCLUSION_RULES {
                return Err(IpcError::Protocol("Sources folders count too large"));
            }
            let mut folders = Vec::with_capacity(fd_count.min(256));
            for _ in 0..fd_count {
                folders.push(r.str()?);
            }
            let efu_count = r.u32()? as usize;
            if efu_count > MAX_EXCLUSION_RULES {
                return Err(IpcError::Protocol("Sources efu_files count too large"));
            }
            let mut efu_files = Vec::with_capacity(efu_count.min(256));
            for _ in 0..efu_count {
                efu_files.push(r.str()?);
            }
            Ok(IpcResponse::Sources {
                exclusions,
                folders,
                efu_files,
            })
        }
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
            filter_id: 3,
            dupe_mode: 1,
            match_flags: IPC_MATCH_CASE | IPC_MATCH_PATH,
        };
        let encoded_v2 = encode_request(&req);
        assert_eq!(encoded_v2[0], TAG_REQ_SEARCH_V2);
        assert_eq!(decode_request(&encoded_v2).unwrap(), req);

        // Verify legacy TAG_REQ_SEARCH decodes cleanly with zeroed extended fields.
        let mut legacy = Vec::new();
        legacy.push(TAG_REQ_SEARCH);
        put_str(&mut legacy, "foo");
        legacy.push(1);
        legacy.push(0);
        legacy.extend_from_slice(&0u32.to_le_bytes());
        legacy.extend_from_slice(&50u32.to_le_bytes());
        legacy.push(1);
        assert_eq!(
            decode_request(&legacy).unwrap(),
            IpcRequest::Search {
                query: "foo".into(),
                sort_col: 1,
                sort_desc: false,
                offset: 0,
                limit: 50,
                pinyin_enabled: true,
                filter_id: 0,
                dupe_mode: 0,
                match_flags: 0,
            }
        );

        let rm_req = IpcRequest::RemoveFolder {
            path: r"D:\proj".into(),
        };
        assert_eq!(decode_request(&encode_request(&rm_req)).unwrap(), rm_req);
        let ue_req = IpcRequest::UnloadEfu {
            path: r"D:\old.efu".into(),
        };
        assert_eq!(decode_request(&encode_request(&ue_req)).unwrap(), ue_req);
        assert_eq!(
            decode_request(&encode_request(&IpcRequest::GetSources)).unwrap(),
            IpcRequest::GetSources
        );
        let src_resp = IpcResponse::Sources {
            exclusions: vec![r"\target\".into()],
            folders: vec![r"D:\work".into()],
            efu_files: vec![r"E:\list.efu".into()],
        };
        assert_eq!(decode_response(&encode_response(&src_resp)).unwrap(), src_resp);

        // Zero-copy view framing matches encode_response_framed byte-for-byte.
        let views = [
            ("main.rs", r"C:\proj\src", 4096u64, 100i64, 90i64, 0x20u32, false),
            ("src", r"C:\proj", 0u64, 100i64, 90i64, 0x10u32, true),
        ];
        let zero_copy_framed = encode_search_v2_framed_from_views(2, 55, 7, &views);
        let typed_resp = IpcResponse::SearchResult {
            total_matches: 2,
            elapsed_us: 55,
            index_version: 7,
            rows: vec![
                IpcRow {
                    name: "main.rs".into(),
                    parent_path: r"C:\proj\src".into(),
                    full_path: r"C:\proj\src\main.rs".into(),
                    extension: "rs".into(),
                    size: 4096,
                    mtime: 100,
                    ctime: 90,
                    is_dir: false,
                    file_attributes: 0x20,
                },
                IpcRow {
                    name: "src".into(),
                    parent_path: r"C:\proj".into(),
                    full_path: r"C:\proj\src".into(),
                    extension: String::new(),
                    size: 0,
                    mtime: 100,
                    ctime: 90,
                    is_dir: true,
                    file_attributes: 0x10,
                },
            ],
        };
        assert_eq!(zero_copy_framed, encode_response_framed(&typed_resp));

        let ex_req = IpcRequest::SetExclusions {
            fragments: vec![r"\node_modules\".into(), r"\.git\".into()],
        };
        assert_eq!(decode_request(&encode_request(&ex_req)).unwrap(), ex_req);

        let efu_req = IpcRequest::LoadEfu {
            path: r"D:\archive.efu".into(),
        };
        assert_eq!(decode_request(&encode_request(&efu_req)).unwrap(), efu_req);

        assert_eq!(
            decode_request(&encode_request(&IpcRequest::GetIndexVersion)).unwrap(),
            IpcRequest::GetIndexVersion
        );

        let resp = IpcResponse::SearchResult {
            total_matches: 42,
            elapsed_us: 1234,
            index_version: 9,
            rows: vec![IpcRow {
                name: "main.rs".into(),
                parent_path: r"C:\proj\src".into(),
                full_path: r"C:\proj\src\main.rs".into(),
                extension: "rs".into(),
                size: 4096,
                mtime: 133_800_000_000_000_000,
                ctime: 133_700_000_000_000_000,
                is_dir: false,
                file_attributes: 0x20,
            }],
        };
        assert_eq!(decode_response(&encode_response(&resp)).unwrap(), resp);

        let ver = IpcResponse::IndexVersion {
            version: 77,
            total_entries: 2_500_000,
        };
        assert_eq!(decode_response(&encode_response(&ver)).unwrap(), ver);
    }

    #[test]
    fn test_set_exclusions_hard_cap_rejected() {
        let mut crafted = Vec::new();
        crafted.push(TAG_REQ_SET_EXCLUSIONS);
        crafted.extend_from_slice(&((MAX_EXCLUSION_RULES as u32) + 1).to_le_bytes());
        let err = decode_request(&crafted).unwrap_err();
        assert!(matches!(err, IpcError::Protocol(_)));

        // Boundary: exactly MAX_EXCLUSION_RULES empty strings succeeds.
        let ok_req = IpcRequest::SetExclusions {
            fragments: vec!["x".to_string(); MAX_EXCLUSION_RULES],
        };
        let decoded = decode_request(&encode_request(&ok_req)).unwrap();
        assert_eq!(decoded, ok_req);
    }

    #[test]
    fn test_search_v2_parent_dedup_and_lossless_roundtrip() {
        let mut rows = vec![IpcRow {
            name: ".".into(),
            parent_path: String::new(),
            full_path: "C:".into(),
            extension: String::new(),
            size: 0,
            mtime: 100,
            ctime: 100,
            is_dir: true,
            file_attributes: 0x10,
        }];
        rows.push(IpcRow {
            name: "C:".into(),
            parent_path: String::new(),
            full_path: "C:".into(),
            extension: String::new(),
            size: 0,
            mtime: 100,
            ctime: 100,
            is_dir: true,
            file_attributes: 0x10,
        });
        rows.push(IpcRow {
            name: "special".into(),
            parent_path: r"C:\Long\Shared\Directory\Path".into(),
            full_path: r"C:\Long\Shared\Directory\Path\special".into(),
            extension: "custom".into(),
            size: 10,
            mtime: 100,
            ctime: 100,
            is_dir: false,
            file_attributes: 0x20,
        });
        for i in 0..64 {
            let name = format!("file_{i:02}.txt");
            rows.push(IpcRow {
                full_path: format!(r"C:\Long\Shared\Directory\Path\{name}"),
                parent_path: r"C:\Long\Shared\Directory\Path".into(),
                name,
                extension: "txt".into(),
                size: 1024 + i as u64,
                mtime: 1000,
                ctime: 900,
                is_dir: false,
                file_attributes: 0x20,
            });
        }
        let resp = IpcResponse::SearchResult {
            total_matches: rows.len() as u64,
            elapsed_us: 42,
            index_version: 3,
            rows: rows.clone(),
        };
        let v2_bytes = encode_response(&resp);
        assert_eq!(v2_bytes[0], TAG_RESP_SEARCH_V2);
        assert_eq!(decode_response(&v2_bytes).unwrap(), resp);

        // Compare against legacy V1 wire size to confirm substantial deduplication savings.
        let mut v1_bytes = Vec::new();
        v1_bytes.push(TAG_RESP_SEARCH);
        v1_bytes.extend_from_slice(&(rows.len() as u64).to_le_bytes());
        v1_bytes.extend_from_slice(&42u64.to_le_bytes());
        v1_bytes.extend_from_slice(&3u64.to_le_bytes());
        v1_bytes.extend_from_slice(&(rows.len() as u32).to_le_bytes());
        for row in &rows {
            put_str(&mut v1_bytes, &row.name);
            put_str(&mut v1_bytes, &row.parent_path);
            put_str(&mut v1_bytes, &row.full_path);
            put_str(&mut v1_bytes, &row.extension);
            v1_bytes.extend_from_slice(&row.size.to_le_bytes());
            v1_bytes.extend_from_slice(&row.mtime.to_le_bytes());
            v1_bytes.extend_from_slice(&row.ctime.to_le_bytes());
            v1_bytes.push(u8::from(row.is_dir));
            v1_bytes.extend_from_slice(&row.file_attributes.to_le_bytes());
        }
        assert_eq!(decode_response(&v1_bytes).unwrap(), resp);
        assert!(
            v2_bytes.len() * 2 < v1_bytes.len(),
            "expected >50% shrink: v2={} vs v1={}",
            v2_bytes.len(),
            v1_bytes.len()
        );
    }
}
