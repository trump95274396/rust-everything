use index_engine::SortColumn;
use windows::Win32::Foundation::RECT;
use windows::Win32::UI::Controls::{LVCFMT_LEFT, LVCFMT_RIGHT, LVCOLUMNW_FORMAT};
use windows::Win32::UI::WindowsAndMessaging::WM_APP;

pub const ID_EDIT_SEARCH: usize = 1001;
pub const ID_LISTVIEW: usize = 1002;

// Menu command IDs
pub const IDM_FILE_OPEN: usize = 2001;
pub const IDM_FILE_REVEAL: usize = 2002;
pub const IDM_FILE_COPY_PATH: usize = 2003;
pub const IDM_FILE_COPY_FILE: usize = 2004;
pub const IDM_FILE_CUT_FILE: usize = 2005;
pub const IDM_FILE_RENAME: usize = 2006;
pub const IDM_FILE_DELETE: usize = 2007;
pub const IDM_FILE_EXPORT: usize = 2008;
pub const IDM_FILE_LOAD_EFU: usize = 2009;
pub const IDM_FILE_RESCAN: usize = 2010;
pub const IDM_FILE_EXIT: usize = 2011;
pub const IDM_EDIT_SELECT_ALL: usize = 2012;
pub const IDM_FILE_DELETE_PERM: usize = 2013;
pub const IDM_FILE_PROPERTIES: usize = 2014;

/// Safety cap for single-shot bulk file operations (Delete / Copy / Cut / Rename).
pub const MAX_BULK_OP_ITEMS: usize = 50_000;

pub const IDM_TAB_NEW: usize = 2101;
pub const IDM_TAB_CLOSE: usize = 2102;
pub const IDM_SEARCH_ADV: usize = 2103;
pub const IDM_SEARCH_BOOKMARKS: usize = 2104;
pub const IDM_SEARCH_ADD_BM: usize = 2105;
pub const IDM_SEARCH_HELP: usize = 2106;

pub const IDM_VIEW_PREVIEW: usize = 2201;
pub const IDM_VIEW_THUMBS: usize = 2202;
pub const IDM_VIEW_DARK: usize = 2203;
pub const IDM_VIEW_OPTIONS: usize = 2204;
pub const IDM_VIEW_STATS: usize = 2205;

pub const IDM_COL_EXT: usize = 2251;
pub const IDM_COL_CREATED: usize = 2252;
pub const IDM_COL_ATTRS: usize = 2253;

pub const IDM_SVC_WEB: usize = 2301;
pub const IDM_SVC_ELEVATE: usize = 2302;

pub const IDM_TRAY_SHOW: usize = 2401;
pub const IDM_TRAY_EXIT: usize = 2402;

pub const IDM_FILTER_BASE: usize = 2500; // 2500..2507 -> BuiltInFilter
pub const IDM_HISTORY_BASE: usize = 2600; // 2600..2629 -> search_history

pub const WM_APP_TRAY: u32 = WM_APP + 10;
pub const WM_APP_HEADER_RCLICK: u32 = WM_APP + 11;
pub const WM_MOUSELEAVE: u32 = 0x02A3;
pub const HOTKEY_TOGGLE_ID: i32 = 1;
pub const SPLITTER_W: i32 = 5;

pub const TIMER_SAVE_CONFIG: usize = 0x5341_5645;
pub const TIMER_CONTENT_DEBOUNCE: usize = 0x434F_4E54;
pub const CONFIG_SAVE_DEBOUNCE_MS: u32 = 500;
pub const CONTENT_DEBOUNCE_MS: u32 = 180;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PillAction {
    Filter,
    Pinyin,
    Dupes,
    ViewMode,
    Preview,
    Menu,
    History,
    ClearSearch,
    Tab(usize),
    TabClose(usize),
    TabNew,
}

#[derive(Debug, Clone)]
pub struct PillRect {
    pub action: PillAction,
    pub rect: RECT,
    pub label: String,
}

pub fn col_spec(col: SortColumn) -> (&'static str, i32, LVCOLUMNW_FORMAT) {
    match col {
        SortColumn::Name => ("名称", 300, LVCFMT_LEFT),
        SortColumn::Path => ("路径", 480, LVCFMT_LEFT),
        SortColumn::Size => ("大小", 105, LVCFMT_RIGHT),
        SortColumn::DateModified => ("修改时间", 155, LVCFMT_LEFT),
        SortColumn::DateCreated => ("创建时间", 155, LVCFMT_LEFT),
        SortColumn::Extension => ("扩展名", 84, LVCFMT_LEFT),
        SortColumn::Attributes => ("属性", 76, LVCFMT_LEFT),
    }
}

#[inline]
pub fn pt_in_rect(rc: &RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

#[inline]
pub fn rects_intersect(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

pub fn format_thousands(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

/// Zero-allocation stack formatter for file sizes in `WM_DRAWITEM`.
pub fn format_size_stack(bytes: u64, buf: &mut [u8; 32]) -> &str {
    use std::io::Write;
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let mut cur = std::io::Cursor::new(&mut buf[..]);
    let b = bytes as f64;
    let _ = if b >= GB {
        write!(cur, "{:.2} GB", b / GB)
    } else if b >= MB {
        write!(cur, "{:.2} MB", b / MB)
    } else if b >= KB {
        write!(cur, "{:.1} KB", b / KB)
    } else {
        write!(cur, "{bytes} B")
    };
    let len = cur.position() as usize;
    std::str::from_utf8(&buf[..len]).unwrap_or("")
}

/// Zero-allocation stack formatter for Windows FILETIME timestamps (`YYYY-MM-DD HH:MM`).
pub fn format_filetime_stack(filetime: i64, tz_offset_secs: i64, buf: &mut [u8; 32]) -> &str {
    use std::io::Write;
    if filetime <= 0 {
        return "";
    }
    const TICKS_PER_SEC: i64 = 10_000_000;
    const EPOCH_DIFF_SECS: i64 = 11_644_473_600;
    let unix_secs = filetime / TICKS_PER_SEC - EPOCH_DIFF_SECS;
    if unix_secs < 0 {
        return "";
    }
    let local_secs = unix_secs + tz_offset_secs;
    let days = local_secs.div_euclid(86_400);
    let secs_of_day = local_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;

    // Howard Hinnant civil-from-days algorithm (UTC/local date without heap allocation).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    let mut cur = std::io::Cursor::new(&mut buf[..]);
    let _ = write!(cur, "{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}");
    let len = cur.position() as usize;
    std::str::from_utf8(&buf[..len]).unwrap_or("")
}

pub fn query_contains_content(q: &str) -> bool {
    q.to_ascii_lowercase().contains("content:")
}

pub fn compute_split_layout(
    w: i32,
    desired_pw: i32,
    split_w: i32,
    min_list_w: i32,
    min_preview_w: i32,
) -> (i32, i32) {
    let w = w.max(1);
    let split_w = split_w.max(4).min(w);
    let min_list = min_list_w.min((w - split_w).max(0));
    let avail_preview = (w - split_w - min_list).max(0);
    if avail_preview < (min_preview_w / 2).max(80) {
        return (w, w);
    }
    let max_pw = (w / 2).max(min_preview_w).min(avail_preview);
    let min_pw = min_preview_w.min(max_pw);
    let pw = desired_pw.clamp(min_pw, max_pw);
    let list_r = (w - pw - split_w).clamp(0, w);
    let split_r = (list_r + split_w).min(w);
    (list_r, split_r)
}

pub fn adjusted_active_tab_after_close(
    active_tab: usize,
    closed_idx: usize,
    new_len: usize,
) -> usize {
    if new_len == 0 {
        return 0;
    }
    if closed_idx < active_tab {
        active_tab - 1
    } else if active_tab >= new_len {
        new_len - 1
    } else {
        active_tab
    }
}

/// Enforces the bulk operation safety cap (`MAX_BULK_OP_ITEMS`).
pub fn check_bulk_selection_limit(selected_count: usize, limit: usize) -> Result<usize, usize> {
    if selected_count <= limit {
        Ok(selected_count)
    } else {
        Err(selected_count)
    }
}
