//! Voidtools Everything official `WM_COPYDATA` IPC compatibility endpoint.
//!
//! Exposes a hidden message window registered under class `EVERYTHING_TASKBAR_NOTIFICATION`,
//! allowing third-party launchers (Flow Launcher, PowerToys Run, Total Commander, Listary,
//! Everything SDK `Everything_QueryW`) to query `rust-everything` directly.

use crate::backend::GuiBackend;
use index_engine::{BuiltInFilter, DupeMode, MatchFlags, QuerySpec, SearchRow, SortColumn, SortOrder};
use std::ffi::c_void;
use std::sync::mpsc;
use std::thread::JoinHandle;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetMessageW,
    GetWindowLongPtrW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SMTO_ABORTIFHUNG,
    SMTO_NORMAL, SendMessageTimeoutW, SetWindowLongPtrW, TranslateMessage, WM_CLOSE, WM_COPYDATA,
    WM_DESTROY, WM_USER, WNDCLASSEXW,
};
use windows::core::{PCWSTR, w};

// Official Everything IPC constants (everything_ipc.h)
const EVERYTHING_IPC_GET_MAJOR_VERSION: usize = 0;
const EVERYTHING_IPC_GET_MINOR_VERSION: usize = 1;
const EVERYTHING_IPC_GET_REVISION: usize = 2;
const EVERYTHING_IPC_GET_BUILD_NUMBER: usize = 3;
const EVERYTHING_IPC_IS_DB_LOADED: usize = 401;
const EVERYTHING_IPC_IS_DB_BUSY: usize = 402;

const EVERYTHING_IPC_COPYDATAQUERYW: usize = 2;
const EVERYTHING_IPC_COPYDATA_QUERY2W: usize = 18;

const EVERYTHING_IPC_MATCHCASE: u32 = 0x0000_0001;
const EVERYTHING_IPC_MATCHWHOLEWORD: u32 = 0x0000_0002;
const EVERYTHING_IPC_MATCHPATH: u32 = 0x0000_0004;
const EVERYTHING_IPC_REGEX: u32 = 0x0000_0008;

const EVERYTHING_IPC_FOLDER: u32 = 0x0000_0001;
const EVERYTHING_IPC_QUERY2_REQUEST_NAME: u32 = 0x0000_0001;
const EVERYTHING_IPC_QUERY2_REQUEST_PATH: u32 = 0x0000_0002;
const EVERYTHING_IPC_QUERY2_REQUEST_FULL_PATH_AND_NAME: u32 = 0x0000_0004;
const EVERYTHING_IPC_QUERY2_REQUEST_EXTENSION: u32 = 0x0000_0008;
const EVERYTHING_IPC_QUERY2_REQUEST_SIZE: u32 = 0x0000_0010;
const EVERYTHING_IPC_QUERY2_REQUEST_DATE_CREATED: u32 = 0x0000_0020;
const EVERYTHING_IPC_QUERY2_REQUEST_DATE_MODIFIED: u32 = 0x0000_0040;
const EVERYTHING_IPC_QUERY2_REQUEST_ATTRIBUTES: u32 = 0x0000_0100;

/// Bitmask of `EVERYTHING_IPC_QUERY2_REQUEST_*` flags implemented by `encode_ipc_list_v2`.
pub const SUPPORTED_QUERY2_FLAGS: u32 = EVERYTHING_IPC_QUERY2_REQUEST_NAME
    | EVERYTHING_IPC_QUERY2_REQUEST_PATH
    | EVERYTHING_IPC_QUERY2_REQUEST_FULL_PATH_AND_NAME
    | EVERYTHING_IPC_QUERY2_REQUEST_EXTENSION
    | EVERYTHING_IPC_QUERY2_REQUEST_SIZE
    | EVERYTHING_IPC_QUERY2_REQUEST_DATE_CREATED
    | EVERYTHING_IPC_QUERY2_REQUEST_DATE_MODIFIED
    | EVERYTHING_IPC_QUERY2_REQUEST_ATTRIBUTES;

const IPC_MAX_RESULTS_CAP: usize = 10_000;
const IPC_REPLY_TIMEOUT_MS: u32 = 2_000;

pub struct EverythingIpcEndpoint {
    hwnd_raw: usize,
    thread: Option<JoinHandle<()>>,
}

impl EverythingIpcEndpoint {
    /// Registers the hidden `EVERYTHING_TASKBAR_NOTIFICATION` window on a dedicated background
    /// message-loop thread so synchronous third-party launcher queries never stall the main UI.
    pub fn start(backend: GuiBackend) -> Option<Self> {
        let (tx, rx) = mpsc::sync_channel::<Option<usize>>(1);
        let thread = std::thread::Builder::new()
            .name("gui-everything-ipc".into())
            .spawn(move || unsafe {
                let Ok(hinst) = GetModuleHandleW(None) else {
                    let _ = tx.send(None);
                    return;
                };
                let cls = w!("EVERYTHING_TASKBAR_NOTIFICATION");
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(ipc_wnd_proc),
                    hInstance: hinst.into(),
                    lpszClassName: cls,
                    ..Default::default()
                };
                let _ = RegisterClassExW(&wc);

                let Ok(hwnd) = CreateWindowExW(
                    Default::default(),
                    cls,
                    PCWSTR::null(),
                    Default::default(),
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                ) else {
                    let _ = tx.send(None);
                    return;
                };

                let state_ptr = Box::into_raw(Box::new(backend));
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);
                let _ = tx.send(Some(hwnd.0 as usize));

                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }

                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(hwnd);
                drop(Box::from_raw(state_ptr));
            })
            .ok()?;

        match rx.recv() {
            Ok(Some(hwnd_raw)) => Some(Self {
                hwnd_raw,
                thread: Some(thread),
            }),
            _ => {
                let _ = thread.join();
                None
            }
        }
    }
}

impl Drop for EverythingIpcEndpoint {
    fn drop(&mut self) {
        if self.hwnd_raw != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.hwnd_raw as *mut c_void)),
                    WM_CLOSE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
            self.hwnd_raw = 0;
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

unsafe extern "system" fn ipc_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_CLOSE {
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return LRESULT(0);
    }
    if msg == WM_DESTROY {
        unsafe {
            PostQuitMessage(0);
        }
        return LRESULT(0);
    }
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const GuiBackend;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let backend = unsafe { &*ptr };

    match msg {
        WM_USER => match wparam.0 {
            EVERYTHING_IPC_GET_MAJOR_VERSION => LRESULT(1),
            EVERYTHING_IPC_GET_MINOR_VERSION => LRESULT(4),
            EVERYTHING_IPC_GET_REVISION => LRESULT(1),
            EVERYTHING_IPC_GET_BUILD_NUMBER => LRESULT(1024),
            EVERYTHING_IPC_IS_DB_LOADED => LRESULT(isize::from(backend.is_loaded())),
            EVERYTHING_IPC_IS_DB_BUSY => LRESULT(0),
            _ => LRESULT(0),
        },
        WM_COPYDATA => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let cds = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
            if cds.lpData.is_null() || cds.cbData < 20 {
                return LRESULT(0);
            }
            let bytes =
                unsafe { std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize) };
            match cds.dwData {
                EVERYTHING_IPC_COPYDATAQUERYW => {
                    if let Some((reply_hwnd, reply_id, reply_buf)) = handle_query_v1(backend, bytes)
                    {
                        send_reply_copydata(hwnd, reply_hwnd, reply_id, &reply_buf);
                        return LRESULT(1);
                    }
                }
                EVERYTHING_IPC_COPYDATA_QUERY2W => {
                    if let Some((reply_hwnd, reply_id, reply_buf)) = handle_query_v2(backend, bytes)
                    {
                        send_reply_copydata(hwnd, reply_hwnd, reply_id, &reply_buf);
                        return LRESULT(1);
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn send_reply_copydata(from_hwnd: HWND, reply_hwnd: HWND, reply_id: usize, data: &[u8]) {
    if reply_hwnd.is_invalid() {
        return;
    }
    let cds = COPYDATASTRUCT {
        dwData: reply_id,
        cbData: u32::try_from(data.len()).unwrap_or(u32::MAX),
        lpData: data.as_ptr() as *mut c_void,
    };
    let mut result: usize = 0;
    // SAFETY: Uses `SendMessageTimeoutW` with `SMTO_ABORTIFHUNG` so a hung third-party IPC
    // client cannot deadlock the main GUI thread.
    unsafe {
        let _ = SendMessageTimeoutW(
            reply_hwnd,
            WM_COPYDATA,
            WPARAM(from_hwnd.0 as usize),
            LPARAM(&cds as *const COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG | SMTO_NORMAL,
            IPC_REPLY_TIMEOUT_MS,
            Some(&mut result),
        );
    }
}

/// Normalizes Everything SDK `max_results`: `0` requests a count-only query (0 items),
/// `u32::MAX` (`EVERYTHING_IPC_ALLRESULTS`) caps to `IPC_MAX_RESULTS_CAP`.
pub fn normalize_ipc_max_results(raw: u32) -> usize {
    if raw == 0 {
        0
    } else if raw == u32::MAX {
        IPC_MAX_RESULTS_CAP
    } else {
        (raw as usize).min(IPC_MAX_RESULTS_CAP)
    }
}

fn read_u32(bytes: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(off..off + 4)?.try_into().ok()?,
    ))
}

fn decode_utf16_z(bytes: &[u8]) -> String {
    let u16s: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&ch| ch != 0)
        .collect();
    String::from_utf16_lossy(&u16s)
}

fn search_flags_to_query_spec(raw_q: &str, flags: u32) -> QuerySpec {
    QuerySpec {
        text: raw_q.to_string(),
        filter: BuiltInFilter::All,
        dupe_mode: DupeMode::None,
        flags: MatchFlags {
            case_sensitive: (flags & EVERYTHING_IPC_MATCHCASE) != 0,
            whole_word: (flags & EVERYTHING_IPC_MATCHWHOLEWORD) != 0,
            match_path: (flags & EVERYTHING_IPC_MATCHPATH) != 0,
            is_regex: (flags & EVERYTHING_IPC_REGEX) != 0,
        },
    }
}

fn map_ipc_sort(sort_type: u32) -> (SortColumn, SortOrder) {
    match sort_type {
        2 => (SortColumn::Name, SortOrder::Desc),
        3 => (SortColumn::Path, SortOrder::Asc),
        4 => (SortColumn::Path, SortOrder::Desc),
        5 => (SortColumn::Size, SortOrder::Asc),
        6 => (SortColumn::Size, SortOrder::Desc),
        7 => (SortColumn::Extension, SortOrder::Asc),
        8 => (SortColumn::Extension, SortOrder::Desc),
        11 => (SortColumn::DateCreated, SortOrder::Asc),
        12 => (SortColumn::DateCreated, SortOrder::Desc),
        13 => (SortColumn::DateModified, SortOrder::Asc),
        14 => (SortColumn::DateModified, SortOrder::Desc),
        15 => (SortColumn::Attributes, SortOrder::Asc),
        16 => (SortColumn::Attributes, SortOrder::Desc),
        _ => (SortColumn::Name, SortOrder::Asc),
    }
}

fn handle_query_v1(backend: &GuiBackend, bytes: &[u8]) -> Option<(HWND, usize, Vec<u8>)> {
    // EVERYTHING_IPC_QUERYW layout (64-bit / 32-bit standard DWORD fields):
    // reply_hwnd (u32), reply_copydata_message (u32), search_flags (u32), offset (u32), max_results (u32), search_string (UTF-16)
    let reply_hwnd = HWND(read_u32(bytes, 0)? as usize as *mut c_void);
    if reply_hwnd.is_invalid() {
        return None;
    }
    let reply_id = read_u32(bytes, 4)? as usize;
    let search_flags = read_u32(bytes, 8)?;
    let offset = read_u32(bytes, 12)? as usize;
    let max_results = normalize_ipc_max_results(read_u32(bytes, 16)?);
    let raw_q = decode_utf16_z(bytes.get(20..)?);

    let params = crate::backend::QueryParams {
        spec: search_flags_to_query_spec(&raw_q, search_flags),
        sort_col: SortColumn::Name,
        sort_order: SortOrder::Asc,
        pinyin_enabled: true,
    };
    let (total, rows) = backend.sync_search(&params, offset, max_results);
    let buf = encode_ipc_list_v1(total, offset, &rows);
    Some((reply_hwnd, reply_id, buf))
}

fn handle_query_v2(backend: &GuiBackend, bytes: &[u8]) -> Option<(HWND, usize, Vec<u8>)> {
    // EVERYTHING_IPC_QUERY2 layout:
    // reply_hwnd (u32), reply_copydata_message (u32), search_flags (u32), offset (u32),
    // max_results (u32), request_flags (u32), sort_type (u32), search_string (UTF-16)
    if bytes.len() < 28 {
        return None;
    }
    let reply_hwnd = HWND(read_u32(bytes, 0)? as usize as *mut c_void);
    if reply_hwnd.is_invalid() {
        return None;
    }
    let reply_id = read_u32(bytes, 4)? as usize;
    let search_flags = read_u32(bytes, 8)?;
    let offset = read_u32(bytes, 12)? as usize;
    let max_results = normalize_ipc_max_results(read_u32(bytes, 16)?);
    let request_flags = read_u32(bytes, 20)? & SUPPORTED_QUERY2_FLAGS;
    let sort_type = read_u32(bytes, 24)?;
    let raw_q = decode_utf16_z(bytes.get(28..)?);

    let (sort_col, sort_order) = map_ipc_sort(sort_type);
    let params = crate::backend::QueryParams {
        spec: search_flags_to_query_spec(&raw_q, search_flags),
        sort_col,
        sort_order,
        pinyin_enabled: true,
    };
    let (total, rows) = backend.sync_search(&params, offset, max_results);
    let buf = encode_ipc_list_v2(total, offset, request_flags, sort_type, &rows);
    Some((reply_hwnd, reply_id, buf))
}

/// Encodes Voidtools `EVERYTHING_IPC_LISTW` binary buffer.
pub fn encode_ipc_list_v1(total_matches: usize, offset: usize, rows: &[SearchRow]) -> Vec<u8> {
    let header_len = 28usize; // 7 * u32
    let item_table_len = rows.len() * 12; // 3 * u32 per EVERYTHING_IPC_ITEMW
    let mut string_pool: Vec<u8> = Vec::with_capacity(rows.len() * 96);
    let mut items_meta: Vec<(u32, u32, u32)> = Vec::with_capacity(rows.len());

    let mut num_folders = 0u32;
    let mut num_files = 0u32;
    let base_off = (header_len + item_table_len) as u32;

    for r in rows {
        if r.is_dir {
            num_folders += 1;
        } else {
            num_files += 1;
        }
        let flags = if r.is_dir { EVERYTHING_IPC_FOLDER } else { 0 };
        let name_off = base_off + string_pool.len() as u32;
        push_utf16_z(&mut string_pool, &r.name);
        let path_off = base_off + string_pool.len() as u32;
        push_utf16_z(&mut string_pool, &r.parent_path);
        items_meta.push((flags, name_off, path_off));
    }

    let mut out = Vec::with_capacity(header_len + item_table_len + string_pool.len());
    let (tot_folders, tot_files) = if offset == 0 && rows.len() == total_matches {
        (num_folders, num_files)
    } else {
        let rem_unknown = total_matches.saturating_sub(rows.len());
        (num_folders, num_files.saturating_add(rem_unknown as u32))
    };
    out.extend_from_slice(&tot_folders.to_le_bytes()); // totfolders
    out.extend_from_slice(&tot_files.to_le_bytes()); // totfiles
    out.extend_from_slice(&(total_matches as u32).to_le_bytes()); // totitems
    out.extend_from_slice(&num_folders.to_le_bytes());
    out.extend_from_slice(&num_files.to_le_bytes());
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    out.extend_from_slice(&(offset as u32).to_le_bytes());
    for (flags, name_off, path_off) in items_meta {
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&name_off.to_le_bytes());
        out.extend_from_slice(&path_off.to_le_bytes());
    }
    out.extend_from_slice(&string_pool);
    out
}

/// Encodes Voidtools `EVERYTHING_IPC_LIST2` binary buffer with the exact 20-byte header
/// (`totitems`, `numitems`, `offset`, `request_flags`, `sort_type`) and masked `request_flags`.
pub fn encode_ipc_list_v2(
    total_matches: usize,
    offset: usize,
    request_flags: u32,
    sort_type: u32,
    rows: &[SearchRow],
) -> Vec<u8> {
    let effective_flags = request_flags & SUPPORTED_QUERY2_FLAGS;
    let header_len = 20usize; // 5 * u32: totitems, numitems, offset, request_flags, sort_type
    let item_table_len = rows.len() * 8; // EVERYTHING_IPC_ITEM2: flags (u32), data_offset (u32)
    let base_off = (header_len + item_table_len) as u32;
    let mut data_pool: Vec<u8> = Vec::with_capacity(rows.len() * 128);
    let mut items_meta: Vec<(u32, u32)> = Vec::with_capacity(rows.len());

    for r in rows {
        let flags = if r.is_dir { EVERYTHING_IPC_FOLDER } else { 0 };
        let data_off = base_off + data_pool.len() as u32;
        if (effective_flags & EVERYTHING_IPC_QUERY2_REQUEST_NAME) != 0 {
            push_len_utf16_z(&mut data_pool, &r.name);
        }
        if (effective_flags & EVERYTHING_IPC_QUERY2_REQUEST_PATH) != 0 {
            push_len_utf16_z(&mut data_pool, &r.parent_path);
        }
        if (effective_flags & EVERYTHING_IPC_QUERY2_REQUEST_FULL_PATH_AND_NAME) != 0 {
            push_len_utf16_z(&mut data_pool, &r.full_path);
        }
        if (effective_flags & EVERYTHING_IPC_QUERY2_REQUEST_EXTENSION) != 0 {
            push_len_utf16_z(&mut data_pool, &r.extension);
        }
        if (effective_flags & EVERYTHING_IPC_QUERY2_REQUEST_SIZE) != 0 {
            data_pool.extend_from_slice(&r.size.to_le_bytes());
        }
        if (effective_flags & EVERYTHING_IPC_QUERY2_REQUEST_DATE_CREATED) != 0 {
            data_pool.extend_from_slice(&r.ctime.to_le_bytes());
        }
        if (effective_flags & EVERYTHING_IPC_QUERY2_REQUEST_DATE_MODIFIED) != 0 {
            data_pool.extend_from_slice(&r.mtime.to_le_bytes());
        }
        if (effective_flags & EVERYTHING_IPC_QUERY2_REQUEST_ATTRIBUTES) != 0 {
            data_pool.extend_from_slice(&r.file_attributes.to_le_bytes());
        }
        items_meta.push((flags, data_off));
    }

    let mut out = Vec::with_capacity(header_len + item_table_len + data_pool.len());
    out.extend_from_slice(&(total_matches as u32).to_le_bytes());
    out.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    out.extend_from_slice(&(offset as u32).to_le_bytes());
    out.extend_from_slice(&effective_flags.to_le_bytes());
    out.extend_from_slice(&sort_type.to_le_bytes());
    for (flags, data_off) in items_meta {
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&data_off.to_le_bytes());
    }
    out.extend_from_slice(&data_pool);
    out
}

fn push_utf16_z(out: &mut Vec<u8>, s: &str) {
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
}

fn push_len_utf16_z(out: &mut Vec<u8>, s: &str) {
    let len_pos = out.len();
    out.extend_from_slice(&0u32.to_le_bytes());
    let mut unit_count = 0u32;
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
        unit_count += 1;
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out[len_pos..len_pos + 4].copy_from_slice(&unit_count.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_row() -> SearchRow {
        SearchRow {
            name: "Cargo.toml".into(),
            parent_path: r"C:\proj".into(),
            full_path: r"C:\proj\Cargo.toml".into(),
            extension: "toml".into(),
            size: 1234,
            mtime: 133_800_000_000_000_000,
            ctime: 133_700_000_000_000_000,
            is_dir: false,
            file_attributes: 0x20,
        }
    }

    #[test]
    fn test_encode_ipc_list_v1_and_v2_20byte_header_layout() {
        let rows = vec![sample_row()];

        let v1 = encode_ipc_list_v1(1, 0, &rows);
        assert_eq!(u32::from_le_bytes(v1[8..12].try_into().unwrap()), 1); // totitems
        assert_eq!(u32::from_le_bytes(v1[20..24].try_into().unwrap()), 1); // numitems
        let name_off = u32::from_le_bytes(v1[32..36].try_into().unwrap()) as usize;
        assert_eq!(decode_utf16_z(&v1[name_off..]), "Cargo.toml");

        let flags = EVERYTHING_IPC_QUERY2_REQUEST_NAME | EVERYTHING_IPC_QUERY2_REQUEST_SIZE;
        let v2 = encode_ipc_list_v2(1, 0, flags, 1, &rows);
        // Official EVERYTHING_IPC_LIST2 header is exactly 20 bytes:
        // [0..4] totitems, [4..8] numitems, [8..12] offset, [12..16] request_flags, [16..20] sort_type
        assert_eq!(u32::from_le_bytes(v2[0..4].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(v2[4..8].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(v2[8..12].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(v2[12..16].try_into().unwrap()), flags);
        assert_eq!(u32::from_le_bytes(v2[16..20].try_into().unwrap()), 1);
        // First EVERYTHING_IPC_ITEM2 begins immediately at offset 20:
        // [20..24] flags, [24..28] data_offset (must equal 20 + 8 = 28)
        assert_eq!(u32::from_le_bytes(v2[20..24].try_into().unwrap()), 0);
        let data_off = u32::from_le_bytes(v2[24..28].try_into().unwrap()) as usize;
        assert_eq!(data_off, 28);
        let str_len = u32::from_le_bytes(v2[data_off..data_off + 4].try_into().unwrap()) as usize;
        assert_eq!(str_len, "Cargo.toml".len());
        let size_off = data_off + 4 + (str_len + 1) * 2;
        assert_eq!(
            u64::from_le_bytes(v2[size_off..size_off + 8].try_into().unwrap()),
            1234
        );
    }

    #[test]
    fn test_encode_ipc_list_v2_masks_unsupported_request_flags() {
        let rows = vec![sample_row()];
        // Include unsupported DATE_ACCESSED (0x80) and HIGHLIGHTED_NAME (0x2000)
        let raw_flags = EVERYTHING_IPC_QUERY2_REQUEST_NAME | 0x0000_0080 | 0x0000_2000;
        let v2 = encode_ipc_list_v2(1, 0, raw_flags, 1, &rows);
        let header_flags = u32::from_le_bytes(v2[12..16].try_into().unwrap());
        assert_eq!(header_flags, EVERYTHING_IPC_QUERY2_REQUEST_NAME);
        // Total length: 20 header + 8 item + 4 len + (10+1)*2 UTF-16 = 54 bytes
        assert_eq!(v2.len(), 20 + 8 + 4 + ("Cargo.toml".len() + 1) * 2);
    }

    #[test]
    fn test_ipc_max_results_and_count_only_query() {
        assert_eq!(normalize_ipc_max_results(0), 0);
        assert_eq!(normalize_ipc_max_results(u32::MAX), IPC_MAX_RESULTS_CAP);
        assert_eq!(normalize_ipc_max_results(500), 500);
        assert_eq!(normalize_ipc_max_results(99_999), IPC_MAX_RESULTS_CAP);

        // Count-only query encodes 20-byte header with totitems=42, numitems=0
        let v2 = encode_ipc_list_v2(42, 0, EVERYTHING_IPC_QUERY2_REQUEST_NAME, 1, &[]);
        assert_eq!(v2.len(), 20);
        assert_eq!(u32::from_le_bytes(v2[0..4].try_into().unwrap()), 42);
        assert_eq!(u32::from_le_bytes(v2[4..8].try_into().unwrap()), 0);
    }

    #[test]
    fn test_wm_copydata_search_flags_match_case_ww_path_and_multiword_regex() {
        let dir = std::env::temp_dir().join(format!("re-wm-ipc-flags-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sub = dir.join("AlphaDir");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(sub.join("Report Final.txt"), b"x").unwrap();
        std::fs::write(sub.join("report-final.txt"), b"x").unwrap();
        std::fs::write(sub.join("report_final.txt"), b"x").unwrap();
        std::fs::write(sub.join("subreport.txt"), b"x").unwrap();

        let engine = index_engine::MultiVolumeEngine::new();
        engine.upsert_volume(index_engine::scan_directory_tree(&dir, 0, None).unwrap());
        let backend = GuiBackend::new_local_test(engine);

        let build_q2 = |flags: u32, q: &str| -> Vec<u8> {
            let mut b = Vec::new();
            b.extend_from_slice(&1u32.to_le_bytes()); // reply_hwnd
            b.extend_from_slice(&0u32.to_le_bytes()); // reply_id
            b.extend_from_slice(&flags.to_le_bytes());
            b.extend_from_slice(&0u32.to_le_bytes()); // offset
            b.extend_from_slice(&50u32.to_le_bytes()); // max_results
            b.extend_from_slice(&EVERYTHING_IPC_QUERY2_REQUEST_NAME.to_le_bytes());
            b.extend_from_slice(&1u32.to_le_bytes()); // sort name asc
            push_utf16_z(&mut b, q);
            b
        };

        // MATCHCASE
        let (_, _, list) = handle_query_v2(&backend, &build_q2(EVERYTHING_IPC_MATCHCASE, "Report")).unwrap();
        assert_eq!(u32::from_le_bytes(list[0..4].try_into().unwrap()), 1);

        // MATCHWHOLEWORD: matches "Report Final.txt" and "report-final.txt", excludes "report_final.txt" ('_' is a word byte) and "subreport.txt"
        let (_, _, list) = handle_query_v2(&backend, &build_q2(EVERYTHING_IPC_MATCHWHOLEWORD, "report")).unwrap();
        assert_eq!(u32::from_le_bytes(list[0..4].try_into().unwrap()), 2);

        // MATCHPATH
        let (_, _, list) = handle_query_v2(&backend, &build_q2(EVERYTHING_IPC_MATCHPATH, "AlphaDir Final")).unwrap();
        assert_eq!(u32::from_le_bytes(list[0..4].try_into().unwrap()), 3);

        // REGEX + MATCHCASE with spaces and parens (previously broken by string concatenation!)
        let (_, _, list) = handle_query_v2(
            &backend,
            &build_q2(EVERYTHING_IPC_REGEX | EVERYTHING_IPC_MATCHCASE, r"^(Report Final)\.txt$"),
        )
        .unwrap();
        assert_eq!(u32::from_le_bytes(list[0..4].try_into().unwrap()), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
