#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod dialogs;
mod everything_ipc;
mod file_ops;
mod icon;
mod preview;
mod shell;
mod theme;
mod thumbnails;

use crate::backend::{
    ActiveResults, GuiBackend, QueryParams, ResultBacking, WM_APP_INDEX_CHANGED,
    WM_APP_INDEX_READY, WM_APP_OP_DONE, WM_APP_SEARCH_DONE, post_ui,
};
use crate::dialogs::{
    set_run_at_startup, show_advanced_search_dialog, show_bookmarks_dialog, show_options_dialog,
};
use crate::everything_ipc::EverythingIpcEndpoint;
use crate::file_ops::{
    cut_files_to_clipboard, delete_paths, export_results_dialog, open_efu_dialog,
    show_rename_dialog,
};
use crate::icon::create_app_icon;
use crate::preview::PreviewPane;
use crate::shell::{
    IconCache, copy_files_to_clipboard, copy_text_to_clipboard, launch_elevated, open_path,
    reveal_in_explorer, show_explorer_context_menu, show_explorer_context_menu_multi,
    show_properties_dialog, start_file_drag, system_small_image_list, to_wide_null,
};
use crate::theme::{
    ThemeBrushes, ThemePalette, apply_window_theme, detect_system_dark_mode, draw_text_safe,
};
use crate::thumbnails::{ThumbCache, ThumbGridState, WM_APP_THUMB_READY};
use index_engine::{
    AppConfig, BuiltInFilter, DupeMode, SearchRow, SortColumn, SortOrder, format_attributes,
    format_filetime, local_utc_offset_secs,
};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CLEARTYPE_QUALITY, ClientToScreen, CreateCompatibleBitmap,
    CreateCompatibleDC, CreateFontW, CreatePen, CreateSolidBrush, DEFAULT_CHARSET, DT_CENTER,
    DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_PATH_ELLIPSIS, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    DeleteDC, DeleteObject, Ellipse, EndPaint, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION,
    FW_NORMAL, FW_SEMIBOLD, FillRect, GetTextExtentPoint32W, HBITMAP, HDC, HFONT, HGDIOBJ,
    InvalidateRect, LineTo, MoveToEx, PAINTSTRUCT, PS_SOLID, RoundRect, SRCCOPY, SelectObject,
    SetBkColor, SetBkMode, SetTextColor, TRANSPARENT, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::UI::Controls::{
    CDDS_ITEMPREPAINT, CDDS_POSTPAINT, CDDS_PREPAINT, CDRF_NOTIFYITEMDRAW, CDRF_NOTIFYPOSTPAINT,
    CDRF_SKIPDEFAULT, DRAWITEMSTRUCT, HIMAGELIST, ICC_LISTVIEW_CLASSES, ICC_STANDARD_CLASSES,
    ILD_TRANSPARENT, INITCOMMONCONTROLSEX, ImageList_Draw, InitCommonControlsEx,
    LIST_VIEW_ITEM_STATE_FLAGS, LVCFMT_LEFT, LVCFMT_RIGHT, LVCF_FMT, LVCF_SUBITEM, LVCF_TEXT,
    LVCF_WIDTH, LVCOLUMNW, LVCOLUMNW_FORMAT, LVITEMW, LVIS_FOCUSED, LVIS_SELECTED,
    LVM_DELETECOLUMN, LVM_GETCOLUMNORDERARRAY, LVM_GETCOLUMNWIDTH, LVM_GETHEADER, LVM_GETNEXTITEM,
    LVM_GETSELECTEDCOUNT, LVM_INSERTCOLUMNW, LVM_SETBKCOLOR, LVM_SETCOLUMNWIDTH,
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETITEMCOUNT, LVM_SETITEMSTATE, LVM_SETTEXTBKCOLOR,
    LVM_SETTEXTCOLOR, LVN_BEGINDRAG, LVN_COLUMNCLICK, LVN_ITEMACTIVATE, LVN_ITEMCHANGED,
    LVN_ODSTATECHANGED, LVS_EX_DOUBLEBUFFER, LVS_EX_FULLROWSELECT, LVS_EX_HEADERDRAGDROP,
    LVS_OWNERDATA, LVS_OWNERDRAWFIXED, LVS_REPORT, LVS_SHOWSELALWAYS, LVSICF_NOINVALIDATEALL,
    LVSICF_NOSCROLL, LVNI_SELECTED, MEASUREITEMSTRUCT, NM_CUSTOMDRAW, NM_RCLICK, NMCUSTOMDRAW,
    NMLISTVIEW, NMHDR, ODS_SELECTED, WC_LISTVIEWW,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, GetKeyState, MOD_ALT, MOD_CONTROL, RegisterHotKey, ReleaseCapture, SetCapture,
    SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, UnregisterHotKey, VK_A, VK_B, VK_BACK,
    VK_C, VK_CONTROL, VK_D, VK_DELETE, VK_DOWN, VK_ESCAPE, VK_F, VK_F2, VK_F5, VK_L, VK_LEFT,
    VK_MENU, VK_P, VK_RETURN, VK_RIGHT, VK_S, VK_SHIFT, VK_T, VK_TAB, VK_UP, VK_W, VK_X,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    RemoveWindowSubclass, SetWindowSubclass, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CW_USEDEFAULT, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, DispatchMessageW, EN_CHANGE, EN_KILLFOCUS, EN_SETFOCUS,
    ES_AUTOHSCROLL, GetClientRect, GetCursorPos, GetMessageW, GetWindowLongPtrW,
    GetWindowTextLengthW, GetWindowTextW, GWLP_USERDATA, HICON, HMENU, ICON_BIG, ICON_SMALL,
    IDC_ARROW, IDC_HAND, IDC_SIZEWE, IDI_APPLICATION, LoadCursorW, LoadIconW, MB_ICONINFORMATION,
    MB_OK, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, MoveWindow, PostMessageW,
    PostQuitMessage, RegisterClassExW, SIZE_MINIMIZED, SW_HIDE, SW_RESTORE, SW_SHOW,
    SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetCursor, SetForegroundWindow, SetWindowLongPtrW,
    SetWindowPos, SetWindowTextW, ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTALIGN,
    TPM_TOPALIGN, TRACK_POPUP_MENU_FLAGS, TrackPopupMenu, TranslateMessage, WINDOW_STYLE, WM_APP,
    WM_CAPTURECHANGED, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLOREDIT, WM_DESTROY, WM_DPICHANGED,
    WM_DRAWITEM, WM_ERASEBKGND, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MEASUREITEM, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NOTIFY, WM_NULL, WM_PAINT,
    WM_RBUTTONUP, WM_SETCURSOR, WM_SETFONT, WM_SETICON, WM_SIZE, WM_SYSKEYDOWN, WNDCLASSEXW,
    WS_CHILD, WS_CLIPSIBLINGS, WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{PCWSTR, PWSTR, w};

const ID_EDIT_SEARCH: usize = 1001;
const ID_LISTVIEW: usize = 1002;

// Menu command IDs
const IDM_FILE_OPEN: usize = 2001;
const IDM_FILE_REVEAL: usize = 2002;
const IDM_FILE_COPY_PATH: usize = 2003;
const IDM_FILE_COPY_FILE: usize = 2004;
const IDM_FILE_CUT_FILE: usize = 2005;
const IDM_FILE_RENAME: usize = 2006;
const IDM_FILE_DELETE: usize = 2007;
const IDM_FILE_EXPORT: usize = 2008;
const IDM_FILE_LOAD_EFU: usize = 2009;
const IDM_FILE_RESCAN: usize = 2010;
const IDM_FILE_EXIT: usize = 2011;
const IDM_EDIT_SELECT_ALL: usize = 2012;
const IDM_FILE_DELETE_PERM: usize = 2013;
const IDM_FILE_PROPERTIES: usize = 2014;

/// Safety cap for single-shot bulk file operations (Delete / Copy / Cut / Rename).
pub const MAX_BULK_OP_ITEMS: usize = 50_000;

const IDM_TAB_NEW: usize = 2101;
const IDM_TAB_CLOSE: usize = 2102;
const IDM_SEARCH_ADV: usize = 2103;
const IDM_SEARCH_BOOKMARKS: usize = 2104;
const IDM_SEARCH_ADD_BM: usize = 2105;
const IDM_SEARCH_HELP: usize = 2106;

const IDM_VIEW_PREVIEW: usize = 2201;
const IDM_VIEW_THUMBS: usize = 2202;
const IDM_VIEW_DARK: usize = 2203;
const IDM_VIEW_OPTIONS: usize = 2204;
const IDM_VIEW_STATS: usize = 2205;

const IDM_COL_EXT: usize = 2251;
const IDM_COL_CREATED: usize = 2252;
const IDM_COL_ATTRS: usize = 2253;

const IDM_SVC_WEB: usize = 2301;
const IDM_SVC_ELEVATE: usize = 2302;

const IDM_TRAY_SHOW: usize = 2401;
const IDM_TRAY_EXIT: usize = 2402;

const IDM_FILTER_BASE: usize = 2500; // 2500..2507 -> BuiltInFilter
const IDM_HISTORY_BASE: usize = 2600; // 2600..2629 -> search_history

const WM_APP_TRAY: u32 = WM_APP + 10;
const WM_APP_HEADER_RCLICK: u32 = WM_APP + 11;
const WM_MOUSELEAVE: u32 = 0x02A3;
const HOTKEY_TOGGLE_ID: i32 = 1;
const SPLITTER_W: i32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PillAction {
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
struct PillRect {
    action: PillAction,
    rect: RECT,
    label: String,
}

struct SearchTab {
    id: u64,
    search_gen: u64,
    raw_query: String,
    filter: BuiltInFilter,
    dupe_mode: DupeMode,
    sort_col: SortColumn,
    sort_order: SortOrder,
    results: ActiveResults,
}

impl SearchTab {
    fn new(id: u64) -> Self {
        Self {
            id,
            search_gen: 0,
            raw_query: String::new(),
            filter: BuiltInFilter::All,
            dupe_mode: DupeMode::None,
            sort_col: SortColumn::Name,
            sort_order: SortOrder::Asc,
            results: ActiveResults::default(),
        }
    }

    fn title(&self) -> String {
        let q = self.raw_query.trim();
        if q.is_empty() {
            if self.filter == BuiltInFilter::All {
                "全部文件".into()
            } else {
                self.filter.label_zh().into()
            }
        } else {
            let mut s: String = q.chars().take(14).collect();
            if q.chars().count() > 14 {
                s.push('…');
            }
            s
        }
    }

    fn effective_query_text(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(4);
        let fp = self.filter.query_prefix();
        if !fp.is_empty() {
            parts.push(fp.to_string());
        }
        match self.dupe_mode {
            DupeMode::None => {}
            DupeMode::Name => parts.push("dupe:".to_string()),
            DupeMode::Size => parts.push("sizedupe:".to_string()),
            DupeMode::DateModified => parts.push("dmdupe:".to_string()),
        }
        let q = self.raw_query.trim();
        if !q.is_empty() {
            if parts.is_empty() {
                parts.push(q.to_string());
            } else {
                // Wrap user query in `(...)` so OR operators (`a | b`) inside the query
                // cannot escape the active filter or dupe prefix.
                parts.push(format!("({q})"));
            }
        }
        parts.join(" ")
    }
}

struct CreateAppParams {
    app_icon: HICON,
    owns_app_icon: bool,
    taken: bool,
}

struct AppContext {
    hwnd: HWND,
    state: RefCell<AppState>,
    preview: RefCell<PreviewPane>,
    modal_depth: Cell<u32>,
    pending_op_notify: Cell<bool>,
}

struct ModalGuard<'a> {
    ctx: &'a AppContext,
}

impl Drop for ModalGuard<'_> {
    fn drop(&mut self) {
        let next = self.ctx.modal_depth.get().saturating_sub(1);
        self.ctx.modal_depth.set(next);
        if next == 0 && self.ctx.pending_op_notify.replace(false) {
            post_ui(self.ctx.hwnd.0 as usize, WM_APP_OP_DONE);
        }
    }
}

impl AppContext {
    fn is_modal_active(&self) -> bool {
        self.modal_depth.get() > 0
    }

    fn enter_modal(&self) -> ModalGuard<'_> {
        self.modal_depth
            .set(self.modal_depth.get().saturating_add(1));
        ModalGuard { ctx: self }
    }
}

struct AppState {
    hwnd: HWND,
    edit_hwnd: HWND,
    list_hwnd: HWND,
    header_hwnd: HWND,
    app_icon: HICON,
    owns_app_icon: bool,
    sys_imagelist: HIMAGELIST,

    font_main: HFONT,
    font_bold: HFONT,
    font_small: HFONT,

    config: AppConfig,
    palette: ThemePalette,
    brushes: ThemeBrushes,
    icons: IconCache,
    backend: GuiBackend,
    thumbs: ThumbCache,
    preview_visible: bool,
    preview_width: i32,
    preview_rect: RECT,
    thumb_grid: ThumbGridState,
    _everything_ipc: Option<EverythingIpcEndpoint>,
    poller_stop: Arc<AtomicBool>,

    tabs: Vec<SearchTab>,
    active_tab: usize,
    next_tab_id: u64,
    visible_columns: Vec<SortColumn>,
    pinyin_enabled: bool,
    thumb_mode: bool,
    search_focused: bool,
    suppress_edit_change: bool,
    force_exit: bool,

    dpi: u32,
    utc_offset_secs: i64,
    tab_bar_h: i32,
    top_chrome_bottom: i32,
    search_capsule_rect: RECT,
    history_btn_rect: RECT,
    clear_btn_rect: RECT,
    list_area_rect: RECT,
    splitter_rect: RECT,
    dragging_splitter: bool,
    pills: Vec<PillRect>,
    hovered_pill: Option<PillAction>,
    tracking_mouse: bool,
    status_rect: RECT,

    row_mem_dc: HDC,
    row_mem_bmp: HBITMAP,
    row_mem_old_bmp: HGDIOBJ,
    row_mem_w: i32,
    row_mem_h: i32,
}

impl AppState {
    #[inline]
    fn s(&self, px: i32) -> i32 {
        (px * self.dpi as i32) / 96
    }

    fn tab(&self) -> &SearchTab {
        &self.tabs[self.active_tab]
    }

    fn tab_mut(&mut self) -> &mut SearchTab {
        &mut self.tabs[self.active_tab]
    }

    fn current_raw_text(&self) -> String {
        unsafe {
            let len = GetWindowTextLengthW(self.edit_hwnd);
            if len <= 0 {
                return String::new();
            }
            let mut buf = vec![0u16; (len + 1) as usize];
            let got = GetWindowTextW(self.edit_hwnd, &mut buf);
            String::from_utf16_lossy(&buf[..got as usize])
        }
    }

    fn set_query_text_silent(&mut self, text: &str) {
        self.suppress_edit_change = true;
        let w = to_wide_null(text);
        unsafe {
            let _ = SetWindowTextW(self.edit_hwnd, PCWSTR(w.as_ptr()));
        }
        self.suppress_edit_change = false;
    }

    fn set_query_text(&mut self, text: &str) {
        self.tab_mut().raw_query = text.to_string();
        self.set_query_text_silent(text);
        self.invalidate_chrome();
        self.trigger_search();
    }

    fn current_query_params(&self) -> QueryParams {
        let t = self.tab();
        QueryParams {
            text: t.effective_query_text(),
            sort_col: t.sort_col,
            sort_order: t.sort_order,
            pinyin_enabled: self.pinyin_enabled,
        }
    }

    fn trigger_search(&mut self) {
        let params = self.current_query_params();
        let tab = self.tab_mut();
        tab.search_gen = tab.search_gen.wrapping_add(1);
        let tab_id = tab.id;
        let sgen = tab.search_gen;
        self.backend.request_search(tab_id, sgen, params);
    }

    fn record_history_if_needed(&mut self) {
        let q = self.tab().raw_query.trim().to_string();
        if !q.is_empty() {
            self.config.push_history(&q);
            let _ = self.config.save_default();
        }
    }

    fn rebuild_visible_columns(&mut self) {
        let old_count = self.visible_columns.len();
        let mut cols = vec![
            SortColumn::Name,
            SortColumn::Path,
            SortColumn::Size,
            SortColumn::DateModified,
        ];
        if (self.config.extra_columns_mask & 1) != 0 {
            cols.push(SortColumn::Extension);
        }
        if (self.config.extra_columns_mask & 2) != 0 {
            cols.push(SortColumn::DateCreated);
        }
        if (self.config.extra_columns_mask & 4) != 0 {
            cols.push(SortColumn::Attributes);
        }
        self.visible_columns = cols;

        unsafe {
            // Never delete column 0 on SysListView32 (preserves user-resized base widths & avoids comctl32 issues).
            let insert_from = if old_count >= 4 {
                for idx in (4..old_count).rev() {
                    SendMessageW(self.list_hwnd, LVM_DELETECOLUMN, Some(WPARAM(idx)), None);
                }
                4
            } else {
                for idx in (0..old_count).rev() {
                    SendMessageW(self.list_hwnd, LVM_DELETECOLUMN, Some(WPARAM(idx)), None);
                }
                0
            };

            for (idx, &col_kind) in self.visible_columns.iter().enumerate().skip(insert_from) {
                let (title, base_w, fmt) = col_spec(col_kind);
                let mut w_title = to_wide_null(title);
                let col = LVCOLUMNW {
                    mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT | LVCF_SUBITEM,
                    fmt,
                    cx: self.s(base_w),
                    pszText: PWSTR(w_title.as_mut_ptr()),
                    iSubItem: idx as i32,
                    ..Default::default()
                };
                SendMessageW(
                    self.list_hwnd,
                    LVM_INSERTCOLUMNW,
                    Some(WPARAM(idx)),
                    Some(LPARAM(&col as *const LVCOLUMNW as isize)),
                );
            }
            let _ = InvalidateRect(Some(self.list_hwnd), None, false);
            if !self.header_hwnd.is_invalid() {
                let _ = InvalidateRect(Some(self.header_hwnd), None, false);
            }
        }
    }

    fn rescale_column_widths(&self, old_dpi: u32, new_dpi: u32) {
        let old_dpi = old_dpi.max(96) as i64;
        let new_dpi = new_dpi.max(96) as i64;
        if old_dpi == new_dpi {
            return;
        }
        unsafe {
            for idx in 0..self.visible_columns.len() {
                let cur_w = SendMessageW(
                    self.list_hwnd,
                    LVM_GETCOLUMNWIDTH,
                    Some(WPARAM(idx)),
                    None,
                )
                .0 as i64;
                let scaled = ((cur_w * new_dpi) / old_dpi).max(24) as isize;
                SendMessageW(
                    self.list_hwnd,
                    LVM_SETCOLUMNWIDTH,
                    Some(WPARAM(idx)),
                    Some(LPARAM(scaled)),
                );
            }
            let _ = InvalidateRect(Some(self.list_hwnd), None, false);
            if !self.header_hwnd.is_invalid() {
                let _ = InvalidateRect(Some(self.header_hwnd), None, false);
            }
        }
    }

    fn column_order(&self) -> Vec<usize> {
        let n = self.visible_columns.len();
        if n == 0 {
            return Vec::new();
        }
        let mut raw = vec![0i32; n];
        let ok = unsafe {
            SendMessageW(
                self.list_hwnd,
                LVM_GETCOLUMNORDERARRAY,
                Some(WPARAM(n)),
                Some(LPARAM(raw.as_mut_ptr() as isize)),
            )
            .0 != 0
        };
        if ok {
            let mut seen = vec![false; n];
            let mut out = Vec::with_capacity(n);
            let mut valid = true;
            for &c in &raw {
                if c >= 0 && (c as usize) < n && !seen[c as usize] {
                    seen[c as usize] = true;
                    out.push(c as usize);
                } else {
                    valid = false;
                    break;
                }
            }
            if valid && out.len() == n {
                return out;
            }
        }
        (0..n).collect()
    }

    fn is_pill_active(&self, action: PillAction) -> bool {
        match action {
            PillAction::Filter => self.tab().filter != BuiltInFilter::All,
            PillAction::Pinyin => self.pinyin_enabled,
            PillAction::Dupes => self.tab().dupe_mode != DupeMode::None,
            PillAction::ViewMode => self.thumb_mode,
            PillAction::Preview => self.preview_visible,
            PillAction::Tab(i) => i == self.active_tab,
            _ => false,
        }
    }

    fn update_layout(&mut self) -> RECT {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        if rc.right <= rc.left || rc.bottom <= rc.top {
            return self.preview_rect;
        }
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);

        self.tab_bar_h = if self.tabs.len() > 1 { self.s(30) } else { 0 };
        let toolbar_h = self.s(54);
        self.top_chrome_bottom = self.tab_bar_h + toolbar_h;
        let status_h = self.s(28);
        let margin_x = self.s(14);
        let pill_h = self.s(30);
        let pill_y = self.tab_bar_h + (toolbar_h - pill_h) / 2;
        let pill_gap = self.s(6);

        self.pills.clear();

        // 1. Optional Fluent Tab Strip (shown when >1 tabs open).
        if self.tab_bar_h > 0 {
            let mut tx = margin_x;
            let tab_h = self.s(24);
            let tab_y = self.s(4);
            let tab_w = self.s(148).min(((w - margin_x * 2 - self.s(34)) / self.tabs.len() as i32).max(self.s(80)));
            for i in 0..self.tabs.len() {
                let title = self.tabs[i].title();
                let tab_rc = RECT {
                    left: tx,
                    top: tab_y,
                    right: tx + tab_w,
                    bottom: tab_y + tab_h,
                };
                let close_w = self.s(18);
                let close_rc = RECT {
                    left: tab_rc.right - close_w - self.s(2),
                    top: tab_y + self.s(3),
                    right: tab_rc.right - self.s(2),
                    bottom: tab_rc.bottom - self.s(3),
                };
                self.pills.push(PillRect {
                    action: PillAction::Tab(i),
                    rect: tab_rc,
                    label: title,
                });
                self.pills.push(PillRect {
                    action: PillAction::TabClose(i),
                    rect: close_rc,
                    label: "×".into(),
                });
                tx += tab_w + self.s(6);
            }
            self.pills.push(PillRect {
                action: PillAction::TabNew,
                rect: RECT {
                    left: tx,
                    top: tab_y,
                    right: tx + self.s(26),
                    bottom: tab_y + tab_h,
                },
                label: "+".into(),
            });
        }

        // 2. Right-aligned Fluent toolbar pills.
        let filter_lbl = format!("{} ▾", self.tab().filter.label_zh());
        let dupe_lbl = match self.tab().dupe_mode {
            DupeMode::None => "重复",
            DupeMode::Name => "重名",
            DupeMode::Size => "同大",
            DupeMode::DateModified => "同时",
        };
        let specs: [(PillAction, String, i32); 6] = [
            (PillAction::Menu, "菜单".into(), 46),
            (PillAction::Preview, "预览".into(), 46),
            (PillAction::ViewMode, if self.thumb_mode { "列表".into() } else { "缩略图".into() }, 54),
            (PillAction::Dupes, dupe_lbl.into(), 46),
            (PillAction::Pinyin, "拼音".into(), 46),
            (PillAction::Filter, filter_lbl, 68),
        ];

        let mut right_cursor = w - margin_x;
        let mut right_pills: Vec<PillRect> = Vec::with_capacity(6);
        for (action, label, base_w) in specs {
            let pw = self.s(base_w);
            let rect = RECT {
                left: right_cursor - pw,
                top: pill_y,
                right: right_cursor,
                bottom: pill_y + pill_h,
            };
            right_pills.push(PillRect {
                action,
                rect,
                label,
            });
            right_cursor = rect.left - pill_gap;
        }
        right_pills.reverse();
        self.pills.extend(right_pills);

        // 3. Rounded search capsule.
        let cap_h = self.s(36);
        let cap_y = self.tab_bar_h + (toolbar_h - cap_h) / 2;
        let cap_right = (right_cursor - self.s(6)).max(margin_x + self.s(180));
        self.search_capsule_rect = RECT {
            left: margin_x,
            top: cap_y,
            right: cap_right,
            bottom: cap_y + cap_h,
        };

        let btn_sz = self.s(22);
        self.history_btn_rect = RECT {
            left: self.search_capsule_rect.right - self.s(6) - btn_sz,
            top: cap_y + (cap_h - btn_sz) / 2,
            right: self.search_capsule_rect.right - self.s(6),
            bottom: cap_y + (cap_h + btn_sz) / 2,
        };
        self.clear_btn_rect = RECT {
            left: self.history_btn_rect.left - btn_sz - self.s(2),
            top: cap_y + (cap_h - btn_sz) / 2,
            right: self.history_btn_rect.left - self.s(2),
            bottom: cap_y + (cap_h + btn_sz) / 2,
        };

        let edit_h = self.s(20);
        let edit_left = self.search_capsule_rect.left + self.s(34);
        let edit_right = self.clear_btn_rect.left - self.s(4);
        let edit_top = cap_y + (cap_h - edit_h) / 2;

        // 4. Content area: List/Thumbnail area + optional Splitter + Right Preview Pane.
        let content_top = self.top_chrome_bottom;
        let content_bottom = (h - status_h).max(content_top + 40);
        self.status_rect = RECT {
            left: 0,
            top: content_bottom,
            right: w,
            bottom: h,
        };

        if self.preview_visible {
            let (list_r, split_r) = compute_split_layout(
                w,
                self.s(self.preview_width),
                self.s(SPLITTER_W),
                self.s(260),
                self.s(220),
            );
            if split_r < w {
                self.list_area_rect = RECT {
                    left: 0,
                    top: content_top,
                    right: list_r,
                    bottom: content_bottom,
                };
                self.splitter_rect = RECT {
                    left: list_r,
                    top: content_top,
                    right: split_r,
                    bottom: content_bottom,
                };
                self.preview_rect = RECT {
                    left: split_r,
                    top: content_top,
                    right: w,
                    bottom: content_bottom,
                };
            } else {
                self.list_area_rect = RECT {
                    left: 0,
                    top: content_top,
                    right: w,
                    bottom: content_bottom,
                };
                self.splitter_rect = RECT::default();
                self.preview_rect = RECT {
                    left: w,
                    top: content_top,
                    right: w,
                    bottom: content_bottom,
                };
            }
        } else {
            self.list_area_rect = RECT {
                left: 0,
                top: content_top,
                right: w,
                bottom: content_bottom,
            };
            self.splitter_rect = RECT::default();
            self.preview_rect = RECT::default();
        }

        // Pass `bRepaint = false` to `MoveWindow` so child controls do not synchronously pump
        // `NM_CUSTOMDRAW` / `WM_PAINT` while `AppState` is mutably borrowed; `InvalidateRect`
        // schedules clean async repaints right after the borrow drops.
        unsafe {
            let _ = MoveWindow(
                self.edit_hwnd,
                edit_left,
                edit_top,
                (edit_right - edit_left).max(60),
                edit_h,
                false,
            );
            let _ = MoveWindow(
                self.list_hwnd,
                self.list_area_rect.left,
                self.list_area_rect.top,
                self.list_area_rect.right - self.list_area_rect.left,
                self.list_area_rect.bottom - self.list_area_rect.top,
                false,
            );
            let _ = ShowWindow(
                self.list_hwnd,
                if self.thumb_mode { SW_HIDE } else { SW_SHOW },
            );
            let _ = InvalidateRect(Some(self.hwnd), None, false);
            let _ = InvalidateRect(Some(self.edit_hwnd), None, true);
            let _ = InvalidateRect(Some(self.list_hwnd), None, false);
            if !self.header_hwnd.is_invalid() {
                let _ = InvalidateRect(Some(self.header_hwnd), None, false);
            }
        }
        self.preview_rect
    }

    fn apply_theme(&mut self, dark: bool) -> RECT {
        self.palette = ThemePalette::for_mode(dark);
        self.brushes = ThemeBrushes::new(self.palette);
        self.config.dark_mode = Some(dark);
        apply_window_theme(self.hwnd, self.list_hwnd, self.palette);

        unsafe {
            SendMessageW(
                self.list_hwnd,
                LVM_SETBKCOLOR,
                None,
                Some(LPARAM(self.palette.surface_bg.0 as isize)),
            );
            SendMessageW(
                self.list_hwnd,
                LVM_SETTEXTBKCOLOR,
                None,
                Some(LPARAM(self.palette.surface_bg.0 as isize)),
            );
            SendMessageW(
                self.list_hwnd,
                LVM_SETTEXTCOLOR,
                None,
                Some(LPARAM(self.palette.text_fg.0 as isize)),
            );
        }
        let preview_rc = self.update_layout();
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), None, true);
            let _ = InvalidateRect(Some(self.edit_hwnd), None, true);
            let _ = InvalidateRect(Some(self.list_hwnd), None, true);
            if !self.header_hwnd.is_invalid() {
                let _ = InvalidateRect(Some(self.header_hwnd), None, true);
            }
        }
        preview_rc
    }

    fn invalidate_chrome(&self) {
        let top_rc = RECT {
            left: 0,
            top: 0,
            right: self.status_rect.right,
            bottom: self.top_chrome_bottom,
        };
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), Some(&top_rc), false);
            let _ = InvalidateRect(Some(self.hwnd), Some(&self.status_rect), false);
        }
    }

    fn invalidate_status(&self) {
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), Some(&self.status_rect), false);
        }
    }

    fn invalidate_content(&self) {
        unsafe {
            if self.thumb_mode {
                let _ = InvalidateRect(Some(self.hwnd), Some(&self.list_area_rect), false);
            } else {
                let _ = InvalidateRect(Some(self.list_hwnd), None, false);
            }
            if self.preview_visible
                && self.preview_rect.right > self.preview_rect.left
                && self.preview_rect.bottom > self.preview_rect.top
            {
                let _ = InvalidateRect(Some(self.hwnd), Some(&self.preview_rect), false);
            }
        }
    }

    fn recreate_fonts(&mut self) {
        unsafe {
            for f in [self.font_main, self.font_bold, self.font_small] {
                if !f.is_invalid() {
                    let _ = DeleteObject(f.into());
                }
            }
            self.font_main = make_font(-self.s(15), FW_NORMAL.0 as i32);
            self.font_bold = make_font(-self.s(15), FW_SEMIBOLD.0 as i32);
            self.font_small = make_font(-self.s(13), FW_NORMAL.0 as i32);

            let wp_main = Some(WPARAM(self.font_main.0 as usize));
            let wp_small = Some(WPARAM(self.font_small.0 as usize));
            let lp = Some(LPARAM(1));
            SendMessageW(self.edit_hwnd, WM_SETFONT, wp_main, lp);
            SendMessageW(self.list_hwnd, WM_SETFONT, wp_main, lp);
            if !self.header_hwnd.is_invalid() {
                SendMessageW(self.header_hwnd, WM_SETFONT, wp_small, lp);
            }
        }
    }

    fn ensure_row_buffer(&mut self, target_dc: HDC, w: i32, h: i32) {
        let w = w.max(1);
        let h = h.max(1);
        if !self.row_mem_dc.is_invalid()
            && !self.row_mem_bmp.is_invalid()
            && self.row_mem_w >= w
            && self.row_mem_h >= h
        {
            return;
        }
        unsafe {
            if self.row_mem_dc.is_invalid() {
                self.row_mem_dc = CreateCompatibleDC(Some(target_dc));
                if self.row_mem_dc.is_invalid() {
                    return;
                }
            }
            if !self.row_mem_bmp.is_invalid() {
                // Must unselect bitmap before deleting it, otherwise Win32 silently leaks it.
                if !self.row_mem_old_bmp.is_invalid() {
                    let _ = SelectObject(self.row_mem_dc, self.row_mem_old_bmp);
                }
                let _ = DeleteObject(self.row_mem_bmp.into());
                self.row_mem_bmp = HBITMAP::default();
            }
            let new_bmp = CreateCompatibleBitmap(target_dc, w, h);
            if new_bmp.is_invalid() {
                return;
            }
            let prev = SelectObject(self.row_mem_dc, new_bmp.into());
            if self.row_mem_old_bmp.is_invalid() {
                self.row_mem_old_bmp = prev;
            }
            self.row_mem_bmp = new_bmp;
        }
        self.row_mem_w = w;
        self.row_mem_h = h;
    }

    fn paint_all(&mut self, hdc: HDC, client: RECT, preview_cell: &RefCell<PreviewPane>) {
        self.paint_chrome(hdc, client);
        if self.thumb_mode {
            let area = self.list_area_rect;
            let dpi = self.dpi;
            let palette = self.palette;
            let font_small = self.font_small;
            let sys_il = self.sys_imagelist;
            let active = self.active_tab;
            self.thumb_grid.paint(
                hdc,
                area,
                dpi,
                palette,
                font_small,
                &self.backend,
                &mut self.tabs[active].results,
                &self.thumbs,
                &mut self.icons,
                sys_il,
            );
        }
        if self.preview_visible {
            unsafe {
                FillRect(hdc, &self.splitter_rect, self.brushes.chrome_bg);
            }
            if let Ok(pv) = preview_cell.try_borrow() {
                pv.paint(
                    hdc,
                    self.palette,
                    self.font_bold,
                    self.font_small,
                    &self.thumbs,
                    self.dpi,
                );
            }
        }
    }

    fn paint_chrome(&self, hdc: HDC, client: RECT) {
        unsafe {
            let mem_dc = CreateCompatibleDC(Some(hdc));
            let bmp = CreateCompatibleBitmap(hdc, client.right.max(1), client.bottom.max(1));
            let old_bmp = SelectObject(mem_dc, bmp.into());

            let top_rc = RECT {
                left: 0,
                top: 0,
                right: client.right,
                bottom: self.top_chrome_bottom,
            };
            FillRect(mem_dc, &top_rc, self.brushes.chrome_bg);
            FillRect(mem_dc, &self.status_rect, self.brushes.chrome_bg);

            // Rounded search capsule.
            let border_color = if self.search_focused {
                self.palette.input_focus
            } else {
                self.palette.input_border
            };
            let pen = CreatePen(PS_SOLID, if self.search_focused { 2 } else { 1 }, border_color);
            let old_pen = SelectObject(mem_dc, pen.into());
            let old_br = SelectObject(mem_dc, self.brushes.input_bg.into());
            let radius = self.s(12);
            let _ = RoundRect(
                mem_dc,
                self.search_capsule_rect.left,
                self.search_capsule_rect.top,
                self.search_capsule_rect.right,
                self.search_capsule_rect.bottom,
                radius,
                radius,
            );
            let _ = SelectObject(mem_dc, old_br);
            let _ = SelectObject(mem_dc, old_pen);
            let _ = DeleteObject(pen.into());

            // Vector magnifying glass icon inside search capsule.
            let icon_pen = CreatePen(
                PS_SOLID,
                self.s(2).max(1),
                if self.search_focused {
                    self.palette.accent_fg
                } else {
                    self.palette.muted_fg
                },
            );
            let old_ip = SelectObject(mem_dc, icon_pen.into());
            let old_ib = SelectObject(mem_dc, self.brushes.input_bg.into());
            let cx = self.search_capsule_rect.left + self.s(17);
            let cy = (self.search_capsule_rect.top + self.search_capsule_rect.bottom) / 2 - self.s(1);
            let r = self.s(5);
            let _ = Ellipse(mem_dc, cx - r, cy - r, cx + r, cy + r);
            let _ = MoveToEx(mem_dc, cx + self.s(4), cy + self.s(4), None);
            let _ = LineTo(mem_dc, cx + self.s(8), cy + self.s(8));
            let _ = SelectObject(mem_dc, old_ib);
            let _ = SelectObject(mem_dc, old_ip);
            let _ = DeleteObject(icon_pen.into());

            // Clear `×` & History `▾` glyphs inside right end of search capsule.
            SetBkMode(mem_dc, TRANSPARENT);
            let old_f = SelectObject(mem_dc, self.font_small.into());
            if !self.tab().raw_query.is_empty() {
                SetTextColor(
                    mem_dc,
                    if self.hovered_pill == Some(PillAction::ClearSearch) {
                        self.palette.text_fg
                    } else {
                        self.palette.muted_fg
                    },
                );
                let mut crc = self.clear_btn_rect;
                let _ = draw_text_safe(mem_dc, "×", &mut crc, DT_SINGLELINE | DT_VCENTER | DT_CENTER);
            }
            SetTextColor(
                mem_dc,
                if self.hovered_pill == Some(PillAction::History) {
                    self.palette.text_fg
                } else {
                    self.palette.muted_fg
                },
            );
            let mut hrc = self.history_btn_rect;
            let _ = draw_text_safe(mem_dc, "▾", &mut hrc, DT_SINGLELINE | DT_VCENTER | DT_CENTER);

            // Tabs & Toolbar pills.
            for pill in &self.pills {
                if matches!(pill.action, PillAction::TabClose(_)) {
                    let hov = self.hovered_pill == Some(pill.action);
                    SetTextColor(
                        mem_dc,
                        if hov {
                            self.palette.text_fg
                        } else {
                            self.palette.muted_fg
                        },
                    );
                    let mut trc = pill.rect;
                    let _ = draw_text_safe(
                        mem_dc,
                        &pill.label,
                        &mut trc,
                        DT_SINGLELINE | DT_VCENTER | DT_CENTER,
                    );
                    continue;
                }

                let active = self.is_pill_active(pill.action);
                let hovered = self.hovered_pill == Some(pill.action);
                let bg = if active {
                    self.palette.pill_active_bg
                } else if hovered {
                    self.palette.pill_hover
                } else {
                    self.palette.pill_bg
                };
                let border = if active {
                    self.palette.accent_fg
                } else {
                    self.palette.divider
                };
                let fg = if active {
                    self.palette.pill_active_fg
                } else if hovered {
                    self.palette.text_fg
                } else {
                    self.palette.muted_fg
                };

                let br = CreateSolidBrush(bg);
                let p = CreatePen(PS_SOLID, 1, border);
                let op = SelectObject(mem_dc, p.into());
                let ob = SelectObject(mem_dc, br.into());
                let pr = self.s(10);
                let _ = RoundRect(
                    mem_dc,
                    pill.rect.left,
                    pill.rect.top,
                    pill.rect.right,
                    pill.rect.bottom,
                    pr,
                    pr,
                );
                let _ = SelectObject(mem_dc, ob);
                let _ = SelectObject(mem_dc, op);
                let _ = DeleteObject(br.into());
                let _ = DeleteObject(p.into());

                SetTextColor(mem_dc, fg);
                let mut trc = if matches!(pill.action, PillAction::Tab(_)) {
                    RECT {
                        left: pill.rect.left + self.s(8),
                        top: pill.rect.top,
                        right: pill.rect.right - self.s(22),
                        bottom: pill.rect.bottom,
                    }
                } else {
                    pill.rect
                };
                let flags = if matches!(pill.action, PillAction::Tab(_)) {
                    DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX
                } else {
                    DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOPREFIX
                };
                let _ = draw_text_safe(mem_dc, &pill.label, &mut trc, flags);
            }

            // Hairline dividers under top chrome and above status bar.
            let div_pen = CreatePen(PS_SOLID, 1, self.palette.divider);
            let op = SelectObject(mem_dc, div_pen.into());
            let _ = MoveToEx(mem_dc, 0, top_rc.bottom - 1, None);
            let _ = LineTo(mem_dc, client.right, top_rc.bottom - 1);
            let _ = MoveToEx(mem_dc, 0, self.status_rect.top, None);
            let _ = LineTo(mem_dc, client.right, self.status_rect.top);
            let _ = SelectObject(mem_dc, op);
            let _ = DeleteObject(div_pen.into());

            // Bottom Fluent status bar.
            let right_str = format!("{}    ·    Ctrl+Alt+F", self.backend.mode_info().label());
            let rw: Vec<u16> = right_str.encode_utf16().collect();
            let mut sz = SIZE::default();
            let _ = GetTextExtentPoint32W(mem_dc, &rw, &mut sz);
            let mut right_rc = RECT {
                left: (client.right - self.s(14) - sz.cx).max(client.right / 2),
                top: self.status_rect.top + 1,
                right: client.right - self.s(14),
                bottom: self.status_rect.bottom,
            };

            // Online status dot.
            let dot_r = self.s(3).max(3);
            let dot_cx = right_rc.left - self.s(10);
            let dot_cy = (self.status_rect.top + self.status_rect.bottom) / 2;

            let tab = self.tab();
            let total_idx = self.backend.total_indexed_entries().max(tab.results.total_matches);
            let sel_count = self.selected_count();
            let sel_prefix = if sel_count > 0 {
                format!("已选 {} 项    ·    ", format_thousands(sel_count))
            } else {
                String::new()
            };
            let left_str = if tab.results.total_matches == total_idx {
                format!(
                    "{}{} 个对象    ·    {:.2} ms",
                    sel_prefix,
                    format_thousands(total_idx),
                    tab.results.elapsed_us as f64 / 1000.0
                )
            } else {
                format!(
                    "{}{} / {} 个对象    ·    {:.2} ms",
                    sel_prefix,
                    format_thousands(tab.results.total_matches),
                    format_thousands(total_idx),
                    tab.results.elapsed_us as f64 / 1000.0
                )
            };
            SetTextColor(mem_dc, self.palette.muted_fg);
            let mut left_rc = RECT {
                left: self.s(14),
                top: self.status_rect.top + 1,
                right: (dot_cx - dot_r - self.s(12)).max(self.s(14)),
                bottom: self.status_rect.bottom,
            };
            let _ = draw_text_safe(
                mem_dc,
                &left_str,
                &mut left_rc,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            let _ = draw_text_safe(
                mem_dc,
                &right_str,
                &mut right_rc,
                DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );

            let dot_br = CreateSolidBrush(self.palette.status_ok_dot);
            let dot_pen = CreatePen(PS_SOLID, 1, self.palette.status_ok_dot);
            let odp = SelectObject(mem_dc, dot_pen.into());
            let odb = SelectObject(mem_dc, dot_br.into());
            let _ = Ellipse(
                mem_dc,
                dot_cx - dot_r,
                dot_cy - dot_r,
                dot_cx + dot_r,
                dot_cy + dot_r,
            );
            let _ = SelectObject(mem_dc, odb);
            let _ = SelectObject(mem_dc, odp);
            let _ = DeleteObject(dot_br.into());
            let _ = DeleteObject(dot_pen.into());
            let _ = SelectObject(mem_dc, old_f);

            let _ = BitBlt(hdc, 0, 0, client.right, top_rc.bottom, Some(mem_dc), 0, 0, SRCCOPY);
            let _ = BitBlt(
                hdc,
                0,
                self.status_rect.top,
                client.right,
                self.status_rect.bottom - self.status_rect.top,
                Some(mem_dc),
                0,
                self.status_rect.top,
                SRCCOPY,
            );

            let _ = SelectObject(mem_dc, old_bmp);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
        }
    }

    fn draw_list_row(&mut self, dis: &DRAWITEMSTRUCT) {
        let row_idx = dis.itemID as usize;
        let rc = dis.rcItem;
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);
        let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;

        self.ensure_row_buffer(dis.hDC, w, h);
        let mem = self.row_mem_dc;
        if mem.is_invalid() || self.row_mem_bmp.is_invalid() {
            return;
        }
        let local_rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };

        unsafe {
            let bg_color = if selected {
                self.palette.row_selected
            } else if row_idx.is_multiple_of(2) {
                self.palette.surface_bg
            } else {
                self.palette.row_alt
            };
            let bg_brush = CreateSolidBrush(bg_color);
            FillRect(mem, &local_rc, bg_brush);
            let _ = DeleteObject(bg_brush.into());

            if selected {
                let bar_w = self.s(3).max(3);
                let bar_pad = self.s(4);
                let bar_rc = RECT {
                    left: self.s(2),
                    top: bar_pad,
                    right: self.s(2) + bar_w,
                    bottom: h - bar_pad,
                };
                let bar_br = CreateSolidBrush(self.palette.accent_fg);
                FillRect(mem, &bar_rc, bar_br);
                let _ = DeleteObject(bar_br.into());
            }

            let active = self.active_tab;
            let Some(row) = self.backend.get_row(&mut self.tabs[active].results, row_idx) else {
                // Always blit the cleared background so missing/outage rows never leave stale pixels.
                let _ = BitBlt(dis.hDC, rc.left, rc.top, w, h, Some(mem), 0, 0, SRCCOPY);
                return;
            };
            let icon_idx = self.icons.icon_for(&row.name, row.is_dir);
            let col_order = self.column_order();
            let tz_off = self.utc_offset_secs;

            SetBkMode(mem, TRANSPARENT);
            let mut x = 0i32;

            for col_idx in col_order {
                let Some(&col_kind) = self.visible_columns.get(col_idx) else {
                    continue;
                };
                let cw = SendMessageW(
                    self.list_hwnd,
                    LVM_GETCOLUMNWIDTH,
                    Some(WPARAM(col_idx)),
                    None,
                )
                .0 as i32;
                let col_right = x + cw;

                match col_kind {
                    SortColumn::Name => {
                        if !self.sys_imagelist.is_invalid() && icon_idx >= 0 {
                            let icon_y = (h - 16) / 2;
                            let _ = ImageList_Draw(
                                self.sys_imagelist,
                                icon_idx,
                                mem,
                                x + self.s(12),
                                icon_y,
                                ILD_TRANSPARENT,
                            );
                        }
                        let text_rc = RECT {
                            left: x + self.s(34),
                            top: 0,
                            right: (col_right - self.s(8)).max(x + self.s(34)),
                            bottom: h,
                        };
                        draw_highlighted_name(
                            mem,
                            &row.name,
                            &self.tabs[active].results.highlight_terms,
                            text_rc,
                            self.font_main,
                            self.font_bold,
                            self.palette.text_fg,
                            self.palette.match_fg,
                        );
                    }
                    SortColumn::Path => {
                        draw_muted_cell(
                            mem,
                            self.font_small,
                            self.palette.muted_fg,
                            &row.parent_path,
                            x + self.s(10),
                            col_right - self.s(10),
                            h,
                            DT_LEFT | DT_PATH_ELLIPSIS,
                        );
                    }
                    SortColumn::Size => {
                        if !row.is_dir || row.size > 0 {
                            let txt = format_size(row.size);
                            draw_muted_cell(
                                mem,
                                self.font_small,
                                self.palette.muted_fg,
                                &txt,
                                x + self.s(6),
                                col_right - self.s(12),
                                h,
                                DT_RIGHT | DT_END_ELLIPSIS,
                            );
                        }
                    }
                    SortColumn::DateModified => {
                        let txt = format_filetime(row.mtime, tz_off);
                        draw_muted_cell(
                            mem,
                            self.font_small,
                            self.palette.muted_fg,
                            &txt,
                            x + self.s(10),
                            col_right - self.s(10),
                            h,
                            DT_LEFT | DT_END_ELLIPSIS,
                        );
                    }
                    SortColumn::DateCreated => {
                        let txt = format_filetime(row.ctime, tz_off);
                        draw_muted_cell(
                            mem,
                            self.font_small,
                            self.palette.muted_fg,
                            &txt,
                            x + self.s(10),
                            col_right - self.s(10),
                            h,
                            DT_LEFT | DT_END_ELLIPSIS,
                        );
                    }
                    SortColumn::Extension => {
                        draw_muted_cell(
                            mem,
                            self.font_small,
                            self.palette.muted_fg,
                            &row.extension,
                            x + self.s(10),
                            col_right - self.s(10),
                            h,
                            DT_LEFT | DT_END_ELLIPSIS,
                        );
                    }
                    SortColumn::Attributes => {
                        let txt = format_attributes(row.file_attributes);
                        draw_muted_cell(
                            mem,
                            self.font_small,
                            self.palette.muted_fg,
                            &txt,
                            x + self.s(10),
                            col_right - self.s(10),
                            h,
                            DT_LEFT | DT_END_ELLIPSIS,
                        );
                    }
                }
                x = col_right;
            }

            let _ = BitBlt(dis.hDC, rc.left, rc.top, w, h, Some(mem), 0, 0, SRCCOPY);
        }
    }

    fn draw_header_custom(&self, nmcd: &NMCUSTOMDRAW) -> LRESULT {
        let hdc = nmcd.hdc;
        let col_count = self.visible_columns.len();
        unsafe {
            if nmcd.dwDrawStage == CDDS_PREPAINT {
                let mut hdr_rc = RECT::default();
                let _ = GetClientRect(self.header_hwnd, &mut hdr_rc);
                let bg_br = CreateSolidBrush(self.palette.header_bg);
                FillRect(hdc, &hdr_rc, bg_br);
                let _ = DeleteObject(bg_br.into());
                let div_pen = CreatePen(PS_SOLID, 1, self.palette.divider);
                let op = SelectObject(hdc, div_pen.into());
                let _ = MoveToEx(hdc, 0, hdr_rc.bottom - 1, None);
                let _ = LineTo(hdc, hdr_rc.right, hdr_rc.bottom - 1);
                let _ = SelectObject(hdc, op);
                let _ = DeleteObject(div_pen.into());
                return LRESULT((CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as isize);
            }

            if nmcd.dwDrawStage == CDDS_POSTPAINT {
                let mut hdr_rc = RECT::default();
                let _ = GetClientRect(self.header_hwnd, &mut hdr_rc);
                let total_cols_w: i32 = (0..col_count)
                    .map(|c| {
                        SendMessageW(self.list_hwnd, LVM_GETCOLUMNWIDTH, Some(WPARAM(c)), None).0
                            as i32
                    })
                    .sum();
                if total_cols_w < hdr_rc.right {
                    let tail = RECT {
                        left: total_cols_w,
                        top: hdr_rc.top,
                        right: hdr_rc.right,
                        bottom: hdr_rc.bottom,
                    };
                    let bg_br = CreateSolidBrush(self.palette.header_bg);
                    FillRect(hdc, &tail, bg_br);
                    let _ = DeleteObject(bg_br.into());
                    let div_pen = CreatePen(PS_SOLID, 1, self.palette.divider);
                    let op = SelectObject(hdc, div_pen.into());
                    let _ = MoveToEx(hdc, tail.left, tail.bottom - 1, None);
                    let _ = LineTo(hdc, tail.right, tail.bottom - 1);
                    let _ = SelectObject(hdc, op);
                    let _ = DeleteObject(div_pen.into());
                }
                return LRESULT(0);
            }

            if nmcd.dwDrawStage == CDDS_ITEMPREPAINT {
                let col_idx = nmcd.dwItemSpec;
                let rc = nmcd.rc;
                let mut hdr_rc = RECT::default();
                let _ = GetClientRect(self.header_hwnd, &mut hdr_rc);
                // Check visual last column (respecting LVS_EX_HEADERDRAGDROP reordering).
                let visual_last = self.column_order().last().copied();
                let is_last = visual_last == Some(col_idx);
                let fill_rc = if is_last {
                    RECT {
                        right: hdr_rc.right.max(rc.right),
                        ..rc
                    }
                } else {
                    rc
                };
                let bg_br = CreateSolidBrush(self.palette.header_bg);
                FillRect(hdc, &fill_rc, bg_br);
                let _ = DeleteObject(bg_br.into());

                let div_pen = CreatePen(PS_SOLID, 1, self.palette.divider);
                let op = SelectObject(hdc, div_pen.into());
                let _ = MoveToEx(hdc, fill_rc.left, fill_rc.bottom - 1, None);
                let _ = LineTo(hdc, fill_rc.right, fill_rc.bottom - 1);
                if !is_last {
                    let _ = MoveToEx(hdc, rc.right - 1, rc.top + self.s(6), None);
                    let _ = LineTo(hdc, rc.right - 1, rc.bottom - self.s(6));
                }
                let _ = SelectObject(hdc, op);
                let _ = DeleteObject(div_pen.into());

                let col_kind = self
                    .visible_columns
                    .get(col_idx)
                    .copied()
                    .unwrap_or(SortColumn::Name);
                let (base_title, _, _) = col_spec(col_kind);
                let tab = self.tab();
                let is_sorted = col_kind == tab.sort_col;
                let label = if is_sorted {
                    let arrow = if tab.sort_order == SortOrder::Asc {
                        "▲"
                    } else {
                        "▼"
                    };
                    format!("{base_title}  {arrow}")
                } else {
                    base_title.to_string()
                };

                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(
                    hdc,
                    if is_sorted {
                        self.palette.accent_fg
                    } else {
                        self.palette.muted_fg
                    },
                );
                let old_f = SelectObject(hdc, self.font_small.into());
                let mut text_rc = RECT {
                    left: rc.left + self.s(12),
                    top: rc.top,
                    right: (rc.right - self.s(12)).max(rc.left + self.s(12)),
                    bottom: rc.bottom - 1,
                };
                let align = if col_kind == SortColumn::Size {
                    DT_RIGHT
                } else {
                    DT_LEFT
                };
                let _ = draw_text_safe(
                    hdc,
                    &label,
                    &mut text_rc,
                    align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                );
                let _ = SelectObject(hdc, old_f);
                return LRESULT(CDRF_SKIPDEFAULT as isize);
            }
        }
        LRESULT(0)
    }

    fn hit_test_pill(&self, x: i32, y: i32) -> Option<PillAction> {
        if !self.tab().raw_query.is_empty() && pt_in_rect(&self.clear_btn_rect, x, y) {
            return Some(PillAction::ClearSearch);
        }
        if pt_in_rect(&self.history_btn_rect, x, y) {
            return Some(PillAction::History);
        }
        // Check TabClose buttons before Tab background rects!
        for p in &self.pills {
            if matches!(p.action, PillAction::TabClose(_)) && pt_in_rect(&p.rect, x, y) {
                return Some(p.action);
            }
        }
        for p in &self.pills {
            if !matches!(p.action, PillAction::TabClose(_)) && pt_in_rect(&p.rect, x, y) {
                return Some(p.action);
            }
        }
        None
    }

    fn preview_row_candidate(&mut self) -> Option<Option<SearchRow>> {
        if !self.preview_visible {
            return None;
        }
        let row = self.first_selected_row().or_else(|| {
            let active = self.active_tab;
            self.backend.get_row(&mut self.tabs[active].results, 0)
        });
        Some(row)
    }

    fn invalidate_header(&self) {
        if !self.header_hwnd.is_invalid() {
            unsafe {
                let _ = InvalidateRect(Some(self.header_hwnd), None, false);
            }
        }
    }

    fn new_tab(&mut self) -> (HWND, RECT) {
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.wrapping_add(1);
        self.tabs.push(SearchTab::new(id));
        self.active_tab = self.tabs.len() - 1;
        self.set_query_text_silent("");
        self.thumb_grid.scroll_y = 0;
        self.thumb_grid.clear_selection();
        self.thumb_grid.wheel_accum_x120 = 0;
        self.sync_listview_count();
        self.invalidate_header();
        self.search_focused = true;
        let rc = self.update_layout();
        self.trigger_search();
        (self.edit_hwnd, rc)
    }

    fn switch_tab(&mut self, idx: usize) -> Option<RECT> {
        if idx >= self.tabs.len() || idx == self.active_tab {
            return None;
        }
        self.active_tab = idx;
        let q = self.tab().raw_query.clone();
        self.set_query_text_silent(&q);
        self.thumb_grid.scroll_y = 0;
        self.thumb_grid.clear_selection();
        self.thumb_grid.wheel_accum_x120 = 0;
        self.sync_listview_count();
        self.invalidate_header();
        let rc = self.update_layout();
        self.trigger_search();
        Some(rc)
    }

    fn close_tab(&mut self, idx: usize) -> Option<RECT> {
        if self.tabs.len() <= 1 || idx >= self.tabs.len() {
            return None;
        }
        self.tabs.remove(idx);
        self.active_tab = adjusted_active_tab_after_close(self.active_tab, idx, self.tabs.len());
        let q = self.tab().raw_query.clone();
        self.set_query_text_silent(&q);
        self.thumb_grid.scroll_y = 0;
        self.thumb_grid.clear_selection();
        self.thumb_grid.wheel_accum_x120 = 0;
        self.sync_listview_count();
        self.invalidate_header();
        let rc = self.update_layout();
        self.trigger_search();
        Some(rc)
    }

    fn toggle_thumb_mode(&mut self) -> RECT {
        self.thumb_mode = !self.thumb_mode;
        self.config.thumbnail_view = self.thumb_mode;
        self.thumb_grid.scroll_y = 0;
        self.thumb_grid.wheel_accum_x120 = 0;
        let rc = self.update_layout();
        self.invalidate_content();
        let _ = self.config.save_default();
        rc
    }

    fn build_filter_menu(&self) -> Option<(HMENU, TRACK_POPUP_MENU_FLAGS, POINT)> {
        unsafe {
            let popup = CreatePopupMenu().ok()?;
            let cur = self.tab().filter;
            for f in BuiltInFilter::ALL {
                let flag = if f == cur { MF_CHECKED } else { MF_UNCHECKED };
                let lbl = to_wide_null(f.label_zh());
                let _ = AppendMenuW(
                    popup,
                    MF_STRING | flag,
                    IDM_FILTER_BASE + f as usize,
                    PCWSTR(lbl.as_ptr()),
                );
            }
            let anchor = self
                .pills
                .iter()
                .find(|p| p.action == PillAction::Filter)
                .map(|p| POINT {
                    x: p.rect.left,
                    y: p.rect.bottom + 4,
                })
                .unwrap_or(POINT { x: 400, y: 48 });
            let mut pt = anchor;
            let _ = ClientToScreen(self.hwnd, &mut pt);
            Some((popup, TPM_LEFTALIGN | TPM_TOPALIGN, pt))
        }
    }

    fn build_history_menu(&self) -> Option<(HMENU, TRACK_POPUP_MENU_FLAGS, POINT)> {
        unsafe {
            let popup = CreatePopupMenu().ok()?;
            if self.config.search_history.is_empty() {
                let _ = AppendMenuW(popup, MF_STRING, 0, w!("（暂无搜索历史）"));
            } else {
                for (i, item) in self.config.search_history.iter().take(20).enumerate() {
                    let w = to_wide_null(item);
                    let _ =
                        AppendMenuW(popup, MF_STRING, IDM_HISTORY_BASE + i, PCWSTR(w.as_ptr()));
                }
            }
            let mut pt = POINT {
                x: self.search_capsule_rect.right,
                y: self.search_capsule_rect.bottom + 4,
            };
            let _ = ClientToScreen(self.hwnd, &mut pt);
            Some((popup, TPM_RIGHTALIGN | TPM_TOPALIGN, pt))
        }
    }

    fn build_column_menu(&self) -> Option<(HMENU, TRACK_POPUP_MENU_FLAGS, POINT)> {
        unsafe {
            let popup = CreatePopupMenu().ok()?;
            let f_ext = if (self.config.extra_columns_mask & 1) != 0 {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            let f_dc = if (self.config.extra_columns_mask & 2) != 0 {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            let f_at = if (self.config.extra_columns_mask & 4) != 0 {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            let _ = AppendMenuW(
                popup,
                MF_STRING | f_ext,
                IDM_COL_EXT,
                w!("扩展名 (Extension)"),
            );
            let _ = AppendMenuW(
                popup,
                MF_STRING | f_dc,
                IDM_COL_CREATED,
                w!("创建时间 (Date Created)"),
            );
            let _ = AppendMenuW(
                popup,
                MF_STRING | f_at,
                IDM_COL_ATTRS,
                w!("属性 (Attributes)"),
            );
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            Some((popup, TPM_LEFTALIGN | TPM_TOPALIGN, pt))
        }
    }

    fn build_overflow_menu(&self) -> Option<(HMENU, TRACK_POPUP_MENU_FLAGS, POINT)> {
        unsafe {
            let popup = CreatePopupMenu().ok()?;
            let _ = AppendMenuW(popup, MF_STRING, IDM_TAB_NEW, w!("新建搜索标签页\tCtrl+T"));
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_SEARCH_ADV,
                w!("高级搜索构造器...\tCtrl+Shift+F"),
            );
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_SEARCH_BOOKMARKS,
                w!("书签管理...\tCtrl+B"),
            );
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_SEARCH_ADD_BM,
                w!("将当前搜索加入书签\tCtrl+Shift+D"),
            );
            let _ = AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null());

            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_OPEN, w!("打开选中项\tEnter"));
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_FILE_REVEAL,
                w!("打开所在文件夹\tCtrl+Enter"),
            );
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_EDIT_SELECT_ALL,
                w!("全选结果\tCtrl+A"),
            );
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_FILE_RENAME,
                w!("重命名 / 批量正则重命名...\tF2"),
            );
            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_CUT_FILE, w!("剪切文件\tCtrl+X"));
            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_COPY_FILE, w!("复制文件\tCtrl+C"));
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_FILE_COPY_PATH,
                w!("复制完整路径\tCtrl+Shift+C"),
            );
            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_DELETE, w!("删除到回收站\tDel"));
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_FILE_PROPERTIES,
                w!("属性...\tAlt+Enter"),
            );
            let _ = AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null());

            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_FILE_EXPORT,
                w!("导出结果 (.efu / .csv / .txt)...\tCtrl+S"),
            );
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_FILE_LOAD_EFU,
                w!("导入离线 .efu 文件列表..."),
            );
            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_RESCAN, w!("强制重新扫描索引\tF5"));
            let _ = AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null());

            let prev_f = if self.preview_visible {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            let th_f = if self.thumb_mode {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            let dk_f = if self.palette.dark {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            let _ = AppendMenuW(
                popup,
                MF_STRING | prev_f,
                IDM_VIEW_PREVIEW,
                w!("右侧预览窗格\tAlt+P"),
            );
            let _ = AppendMenuW(
                popup,
                MF_STRING | th_f,
                IDM_VIEW_THUMBS,
                w!("缩略图网格视图\tCtrl+Shift+2"),
            );
            let _ = AppendMenuW(
                popup,
                MF_STRING | dk_f,
                IDM_VIEW_DARK,
                w!("暗黑模式\tCtrl+D"),
            );
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_VIEW_OPTIONS,
                w!("选项与索引设置...\tCtrl+P"),
            );
            let _ = AppendMenuW(popup, MF_STRING, IDM_VIEW_STATS, w!("索引与内存统计..."));
            let url = self.effective_http_url();
            let web_lbl = to_wide_null(&format!("打开网页检索 ({url})"));
            let _ = AppendMenuW(popup, MF_STRING, IDM_SVC_WEB, PCWSTR(web_lbl.as_ptr()));
            let _ = AppendMenuW(popup, MF_STRING, IDM_SEARCH_HELP, w!("完整搜索语法速查..."));
            let _ = AppendMenuW(popup, MF_STRING, IDM_SVC_ELEVATE, w!("以管理员身份重启"));
            let _ = AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_EXIT, w!("退出程序"));

            let mut pt = self
                .pills
                .iter()
                .find(|p| p.action == PillAction::Menu)
                .map(|p| POINT {
                    x: p.rect.right,
                    y: p.rect.bottom + 4,
                })
                .unwrap_or(POINT { x: 900, y: 48 });
            let _ = ClientToScreen(self.hwnd, &mut pt);
            Some((popup, TPM_RIGHTALIGN | TPM_TOPALIGN, pt))
        }
    }

    fn build_multi_select_menu(&self, count: usize) -> Option<(HMENU, TRACK_POPUP_MENU_FLAGS, POINT)> {
        unsafe {
            let popup = CreatePopupMenu().ok()?;
            let header = to_wide_null(&format!("打开已选 {} 项\tEnter", format_thousands(count)));
            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_OPEN, PCWSTR(header.as_ptr()));
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_FILE_RENAME,
                w!("批量重命名...\tF2"),
            );
            let _ = AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_CUT_FILE, w!("剪切文件\tCtrl+X"));
            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_COPY_FILE, w!("复制文件\tCtrl+C"));
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_FILE_COPY_PATH,
                w!("复制完整路径\tCtrl+Shift+C"),
            );
            let _ = AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_DELETE, w!("删除到回收站\tDel"));
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_FILE_DELETE_PERM,
                w!("永久删除\tShift+Del"),
            );
            let _ = AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null());
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_FILE_PROPERTIES,
                w!("属性...\tAlt+Enter"),
            );
            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            Some((popup, TPM_LEFTALIGN | TPM_TOPALIGN, pt))
        }
    }

    fn effective_http_url(&self) -> &str {
        let u = self.config.http_url.trim();
        if u.is_empty() {
            "http://127.0.0.1:8080/"
        } else {
            u
        }
    }

    fn selected_count(&self) -> usize {
        let total = self.tab().results.total_matches;
        if total == 0 {
            return 0;
        }
        if self.thumb_mode {
            self.thumb_grid.selected_count(total)
        } else {
            let cnt = unsafe { SendMessageW(self.list_hwnd, LVM_GETSELECTEDCOUNT, None, None).0 };
            (cnt.max(0) as usize).min(total)
        }
    }

    fn selected_indices_capped(&self, max: usize) -> Vec<usize> {
        let total = self.tab().results.total_matches;
        if total == 0 || max == 0 {
            return Vec::new();
        }
        if self.thumb_mode {
            return self.thumb_grid.selected_indices(total, max);
        }
        let approx = self.selected_count();
        let mut out = Vec::with_capacity(approx.min(max).min(65_536));
        let mut idx: isize = -1;
        unsafe {
            while out.len() < max {
                let next = SendMessageW(
                    self.list_hwnd,
                    LVM_GETNEXTITEM,
                    Some(WPARAM(idx as usize)),
                    Some(LPARAM(LVNI_SELECTED as isize)),
                )
                .0;
                if next < 0 || next <= idx {
                    break;
                }
                let next_u = next as usize;
                if next_u >= total {
                    break;
                }
                out.push(next_u);
                idx = next;
            }
        }
        out
    }

    /// Collects selected file paths up to `MAX_BULK_OP_ITEMS`.
    /// Returns `Err(selected_count)` when selection exceeds the safety limit, and uses a single
    /// bulk `sync_search` IPC round-trip when `Ctrl+A` or large contiguous ranges are selected in IPC mode.
    fn selected_paths_checked(&mut self) -> Result<Vec<String>, usize> {
        let total = self.tab().results.total_matches;
        let sel_count = self.selected_count();
        if sel_count == 0 {
            return Ok(Vec::new());
        }
        check_bulk_selection_limit(sel_count, MAX_BULK_OP_ITEMS)?;

        let active = self.active_tab;
        let is_ipc_paged = matches!(
            self.tabs[active].results.source,
            ResultBacking::IpcPaged { .. }
        );

        // Fast path 1: all items selected (`Ctrl+A`) in IPC mode -> ONE bulk IPC query!
        if is_ipc_paged && sel_count == total {
            let params = self.current_query_params();
            let (_, rows) = self.backend.sync_search(&params, 0, total);
            return Ok(rows.into_iter().map(|r| r.full_path).collect());
        }

        let indices = self.selected_indices_capped(MAX_BULK_OP_ITEMS);
        if indices.is_empty() {
            return Ok(Vec::new());
        }

        // Fast path 2: large or contiguous selection in IPC mode -> ONE bulk range IPC query!
        if is_ipc_paged {
            let min_i = indices[0];
            let max_i = *indices.last().unwrap_or(&min_i);
            let span = max_i.saturating_sub(min_i).saturating_add(1);
            if span <= MAX_BULK_OP_ITEMS && (indices.len() > 256 || span <= 4_096) {
                let params = self.current_query_params();
                let (_, rows) = self.backend.sync_search(&params, min_i, span);
                let paths = indices
                    .into_iter()
                    .filter_map(|i| rows.get(i - min_i).map(|r| r.full_path.clone()))
                    .collect();
                return Ok(paths);
            }
        }

        let mut paths = Vec::with_capacity(indices.len());
        for idx in indices {
            if let Some(row) = self.backend.get_row(&mut self.tabs[active].results, idx) {
                paths.push(row.full_path);
            }
        }
        Ok(paths)
    }

    fn first_selected_index(&self) -> Option<usize> {
        let total = self.tab().results.total_matches;
        if total == 0 {
            return None;
        }
        if self.thumb_mode {
            return self.thumb_grid.primary_selected(total);
        }
        let next = unsafe {
            SendMessageW(
                self.list_hwnd,
                LVM_GETNEXTITEM,
                Some(WPARAM(usize::MAX)),
                Some(LPARAM(LVNI_SELECTED as isize)),
            )
            .0
        };
        if next >= 0 && (next as usize) < total {
            Some(next as usize)
        } else {
            None
        }
    }

    fn first_selected_row(&mut self) -> Option<SearchRow> {
        let idx = self.first_selected_index()?;
        let active = self.active_tab;
        self.backend.get_row(&mut self.tabs[active].results, idx)
    }

    fn first_selected_path(&mut self) -> Option<String> {
        self.first_selected_row().map(|r| r.full_path)
    }

    fn sync_listview_count(&self) {
        let count = self.tab().results.total_matches;
        unsafe {
            SendMessageW(
                self.list_hwnd,
                LVM_SETITEMCOUNT,
                Some(WPARAM(count)),
                Some(LPARAM((LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize)),
            );
            let _ = InvalidateRect(Some(self.list_hwnd), None, false);
        }
    }

    fn toggle_sort(&mut self, col: SortColumn) {
        let t = self.tab_mut();
        if t.sort_col == col {
            t.sort_order = match t.sort_order {
                SortOrder::Asc => SortOrder::Desc,
                SortOrder::Desc => SortOrder::Asc,
            };
        } else {
            t.sort_col = col;
            t.sort_order = match col {
                SortColumn::Size | SortColumn::DateModified | SortColumn::DateCreated => {
                    SortOrder::Desc
                }
                _ => SortOrder::Asc,
            };
        }
        self.invalidate_header();
        self.trigger_search();
    }
}

/// Runs a Win32 popup menu with KB135788 `PostMessageW(WM_NULL)` dismissal fix and `enter_modal()`
/// guard while NO `AppState` borrow is held.
fn run_popup_menu_ctx(
    ctx: &AppContext,
    hwnd: HWND,
    popup: HMENU,
    flags: TRACK_POPUP_MENU_FLAGS,
    pt: POINT,
) {
    if ctx.is_modal_active() {
        unsafe {
            let _ = DestroyMenu(popup);
        }
        return;
    }
    let _guard = ctx.enter_modal();
    unsafe {
        let _ = SetForegroundWindow(hwnd);
        let _ = TrackPopupMenu(popup, flags, pt.x, pt.y, None, hwnd, None);
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(popup);
    }
}

fn run_explorer_context_menu_ctx(ctx: &AppContext, hwnd: HWND, path: &str, pt: POINT) {
    if ctx.is_modal_active() {
        return;
    }
    let _guard = ctx.enter_modal();
    show_explorer_context_menu(hwnd, path, pt);
}

fn run_context_menu_for_selection_ctx(ctx: &AppContext, hwnd: HWND, pt: POINT) {
    if ctx.is_modal_active() {
        return;
    }
    let sel_count = ctx
        .state
        .try_borrow()
        .ok()
        .map(|s| s.selected_count())
        .unwrap_or(0);
    if sel_count == 0 {
        return;
    }
    if sel_count == 1 {
        let path = ctx
            .state
            .try_borrow_mut()
            .ok()
            .and_then(|mut s| s.first_selected_path());
        if let Some(p) = path {
            run_explorer_context_menu_ctx(ctx, hwnd, &p, pt);
        }
        return;
    }
    // Multi-selection: try native Shell multi-file menu when <= 500 items share the same parent folder;
    // otherwise show our native multi-selection popup menu (handles mixed folders & huge selections cleanly).
    if sel_count <= 500 {
        let paths = ctx
            .state
            .try_borrow_mut()
            .ok()
            .and_then(|mut s| s.selected_paths_checked().ok())
            .unwrap_or_default();
        if paths.len() > 1 {
            let shown = {
                let _guard = ctx.enter_modal();
                show_explorer_context_menu_multi(hwnd, &paths, pt)
            };
            if shown {
                return;
            }
        }
    }
    let menu = ctx
        .state
        .try_borrow()
        .ok()
        .and_then(|s| s.build_multi_select_menu(sel_count));
    if let Some((popup, flags, _)) = menu {
        run_popup_menu_ctx(ctx, hwnd, popup, flags, pt);
    }
}

fn select_all_results_ctx(ctx: &AppContext) {
    let list_to_select = if let Ok(mut st) = ctx.state.try_borrow_mut() {
        let total = st.tab().results.total_matches;
        if total == 0 {
            return;
        }
        if st.thumb_mode {
            st.thumb_grid.select_all_items(total);
            st.invalidate_content();
            st.invalidate_status();
            None
        } else {
            Some(st.list_hwnd)
        }
    } else {
        None
    };

    if let Some(list_hwnd) = list_to_select {
        // Call LVM_SETITEMSTATE(-1, LVIS_SELECTED) outside `RefMut<AppState>` so synchronous
        // `LVN_ODSTATECHANGED` / `LVN_ITEMCHANGED` notifications do not hit borrow contention.
        unsafe {
            let item = LVITEMW {
                state: LVIS_SELECTED,
                stateMask: LVIS_SELECTED,
                ..Default::default()
            };
            SendMessageW(
                list_hwnd,
                LVM_SETITEMSTATE,
                Some(WPARAM(usize::MAX)),
                Some(LPARAM(&item as *const LVITEMW as isize)),
            );
            let _ = InvalidateRect(Some(list_hwnd), None, false);
        }
        if let Ok(st) = ctx.state.try_borrow() {
            st.invalidate_status();
        }
    }
}

fn clear_active_selection_ctx(ctx: &AppContext) {
    let list_hwnd = if let Ok(mut st) = ctx.state.try_borrow_mut() {
        st.thumb_grid.clear_selection();
        st.invalidate_status();
        Some(st.list_hwnd)
    } else {
        None
    };
    if let Some(lh) = list_hwnd {
        unsafe {
            clear_listview_selection(lh);
        }
    }
}

unsafe fn clear_listview_selection(list_hwnd: HWND) {
    let item = LVITEMW {
        state: LIST_VIEW_ITEM_STATE_FLAGS(0),
        stateMask: LVIS_SELECTED,
        ..Default::default()
    };
    unsafe {
        SendMessageW(
            list_hwnd,
            LVM_SETITEMSTATE,
            Some(WPARAM(usize::MAX)),
            Some(LPARAM(&item as *const LVITEMW as isize)),
        );
    }
}

fn collect_selected_paths_or_warn(
    ctx: &AppContext,
    hwnd: HWND,
    action_name: &str,
) -> Option<Vec<String>> {
    let res = ctx
        .state
        .try_borrow_mut()
        .ok()
        .map(|mut s| s.selected_paths_checked())?;
    match res {
        Ok(paths) if !paths.is_empty() => Some(paths),
        Ok(_) => None,
        Err(count) => {
            show_info_box_ctx(
                ctx,
                hwnd,
                "选中数量超出安全上限",
                &format!(
                    "当前已选中 {} 项，超过单次{}安全上限（{} 项）。\n请先缩小搜索范围后再操作。",
                    format_thousands(count),
                    action_name,
                    format_thousands(MAX_BULK_OP_ITEMS)
                ),
            );
            None
        }
    }
}

fn do_properties_selected_ctx(ctx: &AppContext) {
    if ctx.is_modal_active() {
        return;
    }
    let snapshot = ctx
        .state
        .try_borrow_mut()
        .ok()
        .and_then(|mut s| s.first_selected_path().map(|p| (s.hwnd, p)));
    if let Some((hwnd, path)) = snapshot {
        let _ = show_properties_dialog(hwnd, &path);
    }
}

fn run_file_drag_ctx(ctx: &AppContext, hwnd: HWND, path: &str) {
    if ctx.is_modal_active() {
        return;
    }
    let _guard = ctx.enter_modal();
    start_file_drag(hwnd, path);
}

fn sync_preview_rect_ctx(ctx: &AppContext, rc: RECT) {
    if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
        pv.set_rect(rc);
    }
}

fn update_layout_ctx(ctx: &AppContext) {
    let rc_opt = ctx
        .state
        .try_borrow_mut()
        .ok()
        .map(|mut st| st.update_layout());
    if let Some(rc) = rc_opt {
        sync_preview_rect_ctx(ctx, rc);
    }
}

fn set_preview_row_ctx(ctx: &AppContext, row: Option<SearchRow>) {
    if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
        pv.set_row(ctx.hwnd, row);
    }
}

fn unload_preview_ctx(ctx: &AppContext) {
    if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
        pv.unload_handler();
        pv.invalidate(ctx.hwnd);
    }
}

fn refresh_preview_ctx(ctx: &AppContext) {
    let target = ctx
        .state
        .try_borrow_mut()
        .ok()
        .map(|mut st| st.preview_row_candidate());
    match target {
        Some(Some(row)) => set_preview_row_ctx(ctx, row),
        Some(None) => unload_preview_ctx(ctx),
        None => {}
    }
}

fn toggle_preview_pane_ctx(ctx: &AppContext) {
    let toggled = if let Ok(mut st) = ctx.state.try_borrow_mut() {
        st.preview_visible = !st.preview_visible;
        st.config.show_preview = st.preview_visible;
        let vis = st.preview_visible;
        let rc = st.update_layout();
        let row = if vis {
            st.preview_row_candidate().flatten()
        } else {
            None
        };
        let _ = st.config.save_default();
        Some((vis, rc, row))
    } else {
        None
    };
    if let Some((vis, rc, row)) = toggled
        && let Ok(mut pv) = ctx.preview.try_borrow_mut()
    {
        pv.visible = vis;
        if !vis {
            pv.unload_handler();
        }
        pv.set_rect(rc);
        if vis {
            pv.set_row(ctx.hwnd, row);
        }
    }
}

fn toggle_thumb_mode_ctx(ctx: &AppContext) {
    let rc_opt = ctx
        .state
        .try_borrow_mut()
        .ok()
        .map(|mut st| st.toggle_thumb_mode());
    if let Some(rc) = rc_opt {
        sync_preview_rect_ctx(ctx, rc);
    }
}

fn apply_theme_ctx(ctx: &AppContext, dark: bool, save: bool) {
    let rc_opt = ctx.state.try_borrow_mut().ok().map(|mut st| {
        let rc = st.apply_theme(dark);
        if save {
            let _ = st.config.save_default();
        }
        rc
    });
    if let Some(rc) = rc_opt {
        sync_preview_rect_ctx(ctx, rc);
    }
}

fn new_tab_ctx(ctx: &AppContext) {
    let created = ctx.state.try_borrow_mut().ok().map(|mut st| st.new_tab());
    if let Some((edit_hwnd, rc)) = created {
        clear_active_selection_ctx(ctx);
        unload_preview_ctx(ctx);
        sync_preview_rect_ctx(ctx, rc);
        // SetFocus outside `RefMut<AppState>` so synchronous `EN_SETFOCUS` never collides.
        unsafe {
            let _ = SetFocus(Some(edit_hwnd));
        }
    }
}

fn switch_tab_ctx(ctx: &AppContext, idx: usize) {
    let rc_opt = ctx
        .state
        .try_borrow_mut()
        .ok()
        .and_then(|mut st| st.switch_tab(idx));
    if let Some(rc) = rc_opt {
        clear_active_selection_ctx(ctx);
        sync_preview_rect_ctx(ctx, rc);
        refresh_preview_ctx(ctx);
    }
}

fn close_tab_ctx(ctx: &AppContext, idx: usize) {
    let rc_opt = ctx
        .state
        .try_borrow_mut()
        .ok()
        .and_then(|mut st| st.close_tab(idx));
    if let Some(rc) = rc_opt {
        clear_active_selection_ctx(ctx);
        sync_preview_rect_ctx(ctx, rc);
        refresh_preview_ctx(ctx);
    }
}

fn show_filter_menu_ctx(ctx: &AppContext) {
    let built = ctx
        .state
        .try_borrow()
        .ok()
        .and_then(|st| st.build_filter_menu().map(|m| (st.hwnd, m)));
    if let Some((hwnd, (popup, flags, pt))) = built {
        run_popup_menu_ctx(ctx, hwnd, popup, flags, pt);
    }
}

fn show_history_menu_ctx(ctx: &AppContext) {
    let built = ctx
        .state
        .try_borrow()
        .ok()
        .and_then(|st| st.build_history_menu().map(|m| (st.hwnd, m)));
    if let Some((hwnd, (popup, flags, pt))) = built {
        run_popup_menu_ctx(ctx, hwnd, popup, flags, pt);
    }
}

fn show_column_menu_ctx(ctx: &AppContext) {
    let built = ctx
        .state
        .try_borrow()
        .ok()
        .and_then(|st| st.build_column_menu().map(|m| (st.hwnd, m)));
    if let Some((hwnd, (popup, flags, pt))) = built {
        run_popup_menu_ctx(ctx, hwnd, popup, flags, pt);
    }
}

fn show_overflow_menu_ctx(ctx: &AppContext) {
    let built = ctx
        .state
        .try_borrow()
        .ok()
        .and_then(|st| st.build_overflow_menu().map(|m| (st.hwnd, m)));
    if let Some((hwnd, (popup, flags, pt))) = built {
        run_popup_menu_ctx(ctx, hwnd, popup, flags, pt);
    }
}

fn handle_pill_click_ctx(ctx: &AppContext, action: PillAction) {
    match action {
        PillAction::History => show_history_menu_ctx(ctx),
        PillAction::Filter => show_filter_menu_ctx(ctx),
        PillAction::Menu => show_overflow_menu_ctx(ctx),
        PillAction::ClearSearch => {
            let edit_hwnd = if let Ok(mut st) = ctx.state.try_borrow_mut() {
                st.set_query_text("");
                Some(st.edit_hwnd)
            } else {
                None
            };
            clear_active_selection_ctx(ctx);
            if let Some(eh) = edit_hwnd {
                unsafe {
                    let _ = SetFocus(Some(eh));
                }
            }
        }
        PillAction::Pinyin => {
            if let Ok(mut st) = ctx.state.try_borrow_mut() {
                st.pinyin_enabled = !st.pinyin_enabled;
                st.config.pinyin_enabled = st.pinyin_enabled;
                st.invalidate_chrome();
                st.trigger_search();
            }
            clear_active_selection_ctx(ctx);
        }
        PillAction::Dupes => {
            let rc_opt = if let Ok(mut st) = ctx.state.try_borrow_mut() {
                let next = match st.tab().dupe_mode {
                    DupeMode::None => DupeMode::Name,
                    DupeMode::Name => DupeMode::Size,
                    DupeMode::Size => DupeMode::DateModified,
                    DupeMode::DateModified => DupeMode::None,
                };
                st.tab_mut().dupe_mode = next;
                let rc = st.update_layout();
                st.trigger_search();
                Some(rc)
            } else {
                None
            };
            if let Some(rc) = rc_opt {
                clear_active_selection_ctx(ctx);
                sync_preview_rect_ctx(ctx, rc);
            }
        }
        PillAction::ViewMode => toggle_thumb_mode_ctx(ctx),
        PillAction::Preview => toggle_preview_pane_ctx(ctx),
        PillAction::Tab(i) => switch_tab_ctx(ctx, i),
        PillAction::TabClose(i) => close_tab_ctx(ctx, i),
        PillAction::TabNew => new_tab_ctx(ctx),
    }
}

fn show_info_box_ctx(ctx: &AppContext, hwnd: HWND, title: &str, body: &str) {
    let _guard = ctx.enter_modal();
    show_info_box(hwnd, title, body);
}

fn do_delete_selected_ctx(ctx: &AppContext, permanent: bool) {
    if ctx.is_modal_active() {
        return;
    }
    let hwnd_and_list = ctx
        .state
        .try_borrow()
        .ok()
        .map(|s| (s.hwnd, s.list_hwnd));
    let Some((hwnd, list_hwnd)) = hwnd_and_list else {
        return;
    };
    let action_name = if permanent { "永久删除" } else { "删除" };
    let Some(paths) = collect_selected_paths_or_warn(ctx, hwnd, action_name) else {
        return;
    };
    let deleted = {
        let _guard = ctx.enter_modal();
        delete_paths(hwnd, &paths, permanent)
    };
    if deleted {
        // Clear stale selection BEFORE triggering re-search so shifted rows are not left selected.
        unsafe {
            clear_listview_selection(list_hwnd);
        }
        unload_preview_ctx(ctx);
        if let Ok(mut st) = ctx.state.try_borrow_mut() {
            st.thumb_grid.clear_selection();
            st.invalidate_status();
            st.trigger_search();
        }
    }
}

fn do_rename_selected_ctx(ctx: &AppContext) {
    if ctx.is_modal_active() {
        return;
    }
    let meta = ctx
        .state
        .try_borrow()
        .ok()
        .map(|s| (s.hwnd, s.palette));
    let Some((hwnd, palette)) = meta else {
        return;
    };
    let Some(paths) = collect_selected_paths_or_warn(ctx, hwnd, "重命名") else {
        return;
    };
    let _guard = ctx.enter_modal();
    if show_rename_dialog(hwnd, &paths, palette) > 0
        && let Ok(mut st) = ctx.state.try_borrow_mut()
    {
        st.trigger_search();
    }
}

fn do_export_results_ctx(ctx: &AppContext) {
    if ctx.is_modal_active() {
        return;
    }
    let snapshot = if let Ok(st) = ctx.state.try_borrow() {
        Some((st.hwnd, st.current_query_params(), st.backend.clone()))
    } else {
        None
    };
    let Some((hwnd, params, backend)) = snapshot else {
        return;
    };
    let _guard = ctx.enter_modal();
    let rows = backend.fetch_rows_for_export(&params, 50_000);
    match export_results_dialog(hwnd, &rows) {
        Ok(Some(path)) => {
            show_info_box(
                hwnd,
                "导出完成",
                &format!("已成功导出 {} 条结果至：\n{}", rows.len(), path.display()),
            );
        }
        Ok(None) => {}
        Err(err) => show_info_box(hwnd, "导出失败", &err),
    }
}

fn do_load_efu_ctx(ctx: &AppContext) {
    if ctx.is_modal_active() {
        return;
    }
    let snapshot = if let Ok(st) = ctx.state.try_borrow() {
        Some((st.hwnd, st.backend.clone()))
    } else {
        None
    };
    let Some((hwnd, backend)) = snapshot else {
        return;
    };
    let picked = {
        let _guard = ctx.enter_modal();
        open_efu_dialog(hwnd)
    };
    if let Some(efu) = picked {
        if let Ok(mut st) = ctx.state.try_borrow_mut() {
            let p_str = efu.to_string_lossy().into_owned();
            if !st.config.efu_files.contains(&p_str) {
                st.config.efu_files.push(p_str);
                let _ = st.config.save_default();
            }
        }
        backend.request_load_efu(efu, true);
    }
}

fn open_options_ctx(ctx: &AppContext) {
    if ctx.is_modal_active() {
        return;
    }
    let snapshot = if let Ok(st) = ctx.state.try_borrow() {
        Some((st.hwnd, st.config.clone(), st.palette))
    } else {
        None
    };
    let Some((hwnd, initial_cfg, palette)) = snapshot else {
        return;
    };
    let opt_res = {
        let _guard = ctx.enter_modal();
        show_options_dialog(hwnd, initial_cfg, palette)
    };
    if let Some(res) = opt_res {
        set_run_at_startup(res.startup_enabled);
        let rc_opt = if let Ok(mut st) = ctx.state.try_borrow_mut() {
            st.config = res.config;
            st.pinyin_enabled = st.config.pinyin_enabled;
            st.backend
                .set_exclusions(st.config.excluded_fragments.clone());
            for folder in res.added_folders {
                st.backend.request_add_folder(folder, true);
            }
            for efu in res.added_efus {
                st.backend.request_load_efu(efu, true);
            }
            let _ = st.config.save_default();
            let want_dark = st.config.dark_mode.unwrap_or_else(detect_system_dark_mode);
            let rc = if want_dark != st.palette.dark {
                Some(st.apply_theme(want_dark))
            } else {
                None
            };
            st.rebuild_visible_columns();
            st.invalidate_chrome();
            st.trigger_search();
            rc
        } else {
            None
        };
        if let Some(rc) = rc_opt {
            sync_preview_rect_ctx(ctx, rc);
        }
    }
}

fn open_bookmarks_ctx(ctx: &AppContext) {
    if ctx.is_modal_active() {
        return;
    }
    let snapshot = if let Ok(st) = ctx.state.try_borrow() {
        Some((
            st.hwnd,
            st.config.bookmarks.clone(),
            st.tab().raw_query.clone(),
            st.tab().filter,
            st.tab().sort_col,
            st.tab().sort_order,
            st.palette,
        ))
    } else {
        None
    };
    let Some((hwnd, initial_bms, cur_q, cur_f, cur_sc, cur_so, palette)) = snapshot else {
        return;
    };
    let bm_res = {
        let _guard = ctx.enter_modal();
        show_bookmarks_dialog(hwnd, initial_bms, &cur_q, cur_f, cur_sc, cur_so, palette)
    };
    if let Some(res) = bm_res {
        let rc_opt = if let Ok(mut st) = ctx.state.try_borrow_mut() {
            if res.modified {
                st.config.bookmarks = res.bookmarks;
                let _ = st.config.save_default();
            }
            if let Some(bm) = res.chosen {
                {
                    let t = st.tab_mut();
                    t.filter = BuiltInFilter::from_u8(bm.filter_id);
                    t.sort_col = SortColumn::from_u8(bm.sort_col);
                    t.sort_order = if bm.sort_desc {
                        SortOrder::Desc
                    } else {
                        SortOrder::Asc
                    };
                    t.raw_query = bm.query.clone();
                }
                st.set_query_text_silent(&bm.query);
                st.invalidate_header();
                let rc = st.update_layout();
                st.trigger_search();
                Some(rc)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(rc) = rc_opt {
            clear_active_selection_ctx(ctx);
            sync_preview_rect_ctx(ctx, rc);
        }
    }
}

fn open_advanced_search_ctx(ctx: &AppContext) {
    if ctx.is_modal_active() {
        return;
    }
    let snapshot = if let Ok(st) = ctx.state.try_borrow() {
        Some((st.hwnd, st.palette))
    } else {
        None
    };
    let Some((hwnd, palette)) = snapshot else {
        return;
    };
    let query_opt = {
        let _guard = ctx.enter_modal();
        show_advanced_search_dialog(hwnd, palette)
    };
    if let Some(q) = query_opt {
        if let Ok(mut st) = ctx.state.try_borrow_mut() {
            st.set_query_text(&q);
        }
        clear_active_selection_ctx(ctx);
    }
}

fn compute_split_layout(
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

fn adjusted_active_tab_after_close(active_tab: usize, closed_idx: usize, new_len: usize) -> usize {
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

/// Computes the UTF-16 code unit range `[start, end)` to delete when pressing `Ctrl+Backspace`
/// at UTF-16 offset `caret_u16` inside a Win32 `EDIT` control.
pub fn word_delete_range_utf16(text: &str, caret_u16: usize) -> (usize, usize) {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = caret_u16.min(units.len());
    if end == 0 {
        return (0, 0);
    }

    let is_ws = |u: u16| matches!(u, 0x0020 | 0x0009 | 0x000A | 0x000D | 0x3000);
    let is_word = |u: u16| {
        if u < 128 {
            let b = u as u8;
            b.is_ascii_alphanumeric() || b == b'_'
        } else {
            !is_ws(u)
                && !matches!(
                    u,
                    0x3001 | 0x3002 | 0xFF0C | 0xFF0E | 0xFF1A | 0xFF1B | 0xFF08 | 0xFF09
                )
        }
    };

    let mut start = end;
    while start > 0 && is_ws(units[start - 1]) {
        start -= 1;
    }
    if start > 0 {
        if is_word(units[start - 1]) {
            while start > 0 && is_word(units[start - 1]) {
                start -= 1;
            }
        } else {
            while start > 0 && !is_ws(units[start - 1]) && !is_word(units[start - 1]) {
                start -= 1;
            }
        }
    }
    (start, end)
}

/// Executes clean word deletion (`Ctrl+Backspace`) in a Win32 `EDIT` control without inserting `0x7F`.
unsafe fn delete_prev_word_in_edit(edit_hwnd: HWND) {
    let mut sel_start: u32 = 0;
    let mut sel_end: u32 = 0;
    unsafe {
        SendMessageW(
            edit_hwnd,
            0x00B0, // EM_GETSEL
            Some(WPARAM(&mut sel_start as *mut u32 as usize)),
            Some(LPARAM(&mut sel_end as *mut u32 as isize)),
        );
    }
    let empty = to_wide_null("");
    if sel_start != sel_end {
        unsafe {
            SendMessageW(
                edit_hwnd,
                0x00C2, // EM_REPLACESEL
                Some(WPARAM(1)),
                Some(LPARAM(empty.as_ptr() as isize)),
            );
        }
        return;
    }
    let text = crate::file_ops::read_hwnd_text(edit_hwnd);
    let (del_start, del_end) = word_delete_range_utf16(&text, sel_start as usize);
    if del_start < del_end {
        unsafe {
            SendMessageW(
                edit_hwnd,
                0x00B1, // EM_SETSEL
                Some(WPARAM(del_start)),
                Some(LPARAM(del_end as isize)),
            );
            SendMessageW(
                edit_hwnd,
                0x00C2, // EM_REPLACESEL
                Some(WPARAM(1)),
                Some(LPARAM(empty.as_ptr() as isize)),
            );
        }
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        self.poller_stop.store(true, Ordering::SeqCst);
        let _ = self.config.save_default();
        self.thumbs.shutdown();
        self.backend.shutdown();
        unsafe {
            let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_TOGGLE_ID);
            remove_tray_icon(self.hwnd);
            for f in [self.font_main, self.font_bold, self.font_small] {
                if !f.is_invalid() {
                    let _ = DeleteObject(f.into());
                }
            }
            if !self.row_mem_dc.is_invalid() {
                if !self.row_mem_old_bmp.is_invalid() {
                    let _ = SelectObject(self.row_mem_dc, self.row_mem_old_bmp);
                }
                if !self.row_mem_bmp.is_invalid() {
                    let _ = DeleteObject(self.row_mem_bmp.into());
                    self.row_mem_bmp = HBITMAP::default();
                }
                let _ = DeleteDC(self.row_mem_dc);
                self.row_mem_dc = HDC::default();
            } else if !self.row_mem_bmp.is_invalid() {
                let _ = DeleteObject(self.row_mem_bmp.into());
            }
            if self.owns_app_icon && !self.app_icon.is_invalid() {
                SendMessageW(self.hwnd, WM_SETICON, Some(WPARAM(ICON_BIG as usize)), Some(LPARAM(0)));
                SendMessageW(self.hwnd, WM_SETICON, Some(WPARAM(ICON_SMALL as usize)), Some(LPARAM(0)));
                let _ = DestroyIcon(self.app_icon);
            }
        }
    }
}

fn col_spec(col: SortColumn) -> (&'static str, i32, LVCOLUMNW_FORMAT) {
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

#[allow(clippy::too_many_arguments)]
unsafe fn draw_muted_cell(
    hdc: HDC,
    font: HFONT,
    color: COLORREF,
    text: &str,
    left: i32,
    right: i32,
    h: i32,
    align_flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    if text.is_empty() || right <= left || h <= 0 {
        return;
    }
    unsafe {
        let old_f = SelectObject(hdc, font.into());
        SetTextColor(hdc, color);
        let mut rc = RECT {
            left,
            top: 0,
            right,
            bottom: h,
        };
        let _ = draw_text_safe(
            hdc,
            text,
            &mut rc,
            align_flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        let _ = SelectObject(hdc, old_f);
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_highlighted_name(
    hdc: HDC,
    name: &str,
    terms: &[String],
    mut rc: RECT,
    font_regular: HFONT,
    font_bold: HFONT,
    normal_fg: COLORREF,
    highlight_fg: COLORREF,
) {
    if name.is_empty() || rc.right <= rc.left || rc.bottom <= rc.top {
        return;
    }
    let match_span = if !terms.is_empty() {
        let lower = name.to_lowercase();
        let mut best: Option<(usize, usize)> = None;
        for term in terms {
            if !term.is_empty()
                && let Some(pos) = lower.find(term.as_str())
                && pos < name.len()
                && name.is_char_boundary(pos)
                && pos + term.len() <= name.len()
                && name.is_char_boundary(pos + term.len())
            {
                best = match best {
                    None => Some((pos, pos + term.len())),
                    Some((bp, _)) if pos < bp => Some((pos, pos + term.len())),
                    other => other,
                };
            }
        }
        best
    } else {
        None
    };

    unsafe {
        let old_f = SelectObject(hdc, font_regular.into());
        let Some((start, end)) = match_span else {
            SetTextColor(hdc, normal_fg);
            let _ = draw_text_safe(
                hdc,
                name,
                &mut rc,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            let _ = SelectObject(hdc, old_f);
            return;
        };

        let segs = [
            (&name[..start], false, 0usize),
            (&name[start..end], true, start),
            (&name[end..], false, end),
        ];
        let mut cur_x = rc.left;
        for (idx, (part, is_hi, byte_off)) in segs.iter().enumerate() {
            if part.is_empty() || cur_x >= rc.right {
                continue;
            }
            let _ = SelectObject(
                hdc,
                if *is_hi {
                    font_bold.into()
                } else {
                    font_regular.into()
                },
            );
            SetTextColor(hdc, if *is_hi { highlight_fg } else { normal_fg });
            let wide: Vec<u16> = part.encode_utf16().collect();
            let mut sz = SIZE::default();
            if !wide.is_empty() {
                let _ = GetTextExtentPoint32W(hdc, &wide, &mut sz);
            }
            let has_more = segs[idx + 1..].iter().any(|(p, _, _)| !p.is_empty());
            let avail = rc.right - cur_x;
            let overflows = sz.cx > avail || (has_more && sz.cx >= avail);
            let mut seg_rc = RECT {
                left: cur_x,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            };
            if overflows || !has_more {
                // If this segment overflows (or is the last visible segment), draw with DT_END_ELLIPSIS
                // via `draw_text_safe` so long names always ellipsize cleanly regardless of match position.
                let text_to_draw = if overflows && has_more {
                    &name[*byte_off..]
                } else {
                    *part
                };
                let _ = draw_text_safe(
                    hdc,
                    text_to_draw,
                    &mut seg_rc,
                    DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                break;
            }
            let _ = draw_text_safe(
                hdc,
                part,
                &mut seg_rc,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            cur_x += sz.cx;
        }
        let _ = SelectObject(hdc, old_f);
    }
}

unsafe fn make_font(height: i32, weight: i32) -> HFONT {
    unsafe {
        CreateFontW(
            height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            FONT_OUTPUT_PRECISION(0),
            FONT_CLIP_PRECISION(0),
            CLEARTYPE_QUALITY,
            0,
            w!("Microsoft YaHei UI"),
        )
    }
}

#[inline]
fn pt_in_rect(rc: &RECT, x: i32, y: i32) -> bool {
    x >= rc.left && x < rc.right && y >= rc.top && y < rc.bottom
}

fn format_thousands(n: usize) -> String {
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

fn main() {
    unsafe {
        // Track COM/OLE initialization result and only uninitialize if it succeeded (`S_OK`/`S_FALSE`).
        let ole_ok = OleInitialize(None).is_ok();
        let icc = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);

        let Ok(hinstance) = GetModuleHandleW(None) else {
            if ole_ok {
                OleUninitialize();
            }
            return;
        };
        let (custom_icon, owns_app_icon) = match create_app_icon() {
            Some(ic) => (ic, true),
            None => (LoadIconW(None, IDI_APPLICATION).unwrap_or_default(), false),
        };

        let class_name = w!("RustEverythingFluentWindow");
        // Leave class `hIcon`/`hIconSm` empty and assign per-window via `WM_SETICON` so
        // `AppState::drop` destroying an owned custom icon never invalidates a class handle.
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: windows::Win32::UI::WindowsAndMessaging::CS_DBLCLKS,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let mut create_params = CreateAppParams {
            app_icon: custom_icon,
            owns_app_icon,
            taken: false,
        };

        let Ok(hwnd) = CreateWindowExW(
            Default::default(),
            class_name,
            w!("rust-everything"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1220,
            760,
            None,
            None,
            Some(hinstance.into()),
            Some(&mut create_params as *mut CreateAppParams as *const c_void),
        ) else {
            if owns_app_icon && !create_params.taken && !custom_icon.is_invalid() {
                let _ = DestroyIcon(custom_icon);
            }
            if ole_ok {
                OleUninitialize();
            }
            return;
        };

        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_BIG as usize)),
            Some(LPARAM(custom_icon.0 as isize)),
        );
        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_SMALL as usize)),
            Some(LPARAM(custom_icon.0 as isize)),
        );

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);

        let mut msg = MSG::default();
        loop {
            // Check `> 0` so `GetMessageW` returning `-1` never spins forever.
            let ret = GetMessageW(&mut msg, None, 0, 0).0;
            if ret <= 0 {
                break;
            }
            if !handle_global_key_accel(hwnd, &msg) {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        if ole_ok {
            OleUninitialize();
        }
    }
}

unsafe fn handle_global_key_accel(main_hwnd: HWND, msg: &MSG) -> bool {
    if msg.message != WM_KEYDOWN && msg.message != WM_SYSKEYDOWN {
        return false;
    }
    let Some(ctx) = get_ctx(main_hwnd) else {
        return false;
    };
    if ctx.is_modal_active() {
        return false;
    }

    let vk = msg.wParam.0 as u16;
    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
    let alt = unsafe { GetKeyState(VK_MENU.0 as i32) } < 0;

    // Alt+P -> toggle Preview Pane; Alt+Down -> Search History popup.
    if alt && !ctrl {
        if vk == VK_P.0 {
            toggle_preview_pane_ctx(&ctx);
            return true;
        }
        if vk == VK_DOWN.0 {
            show_history_menu_ctx(&ctx);
            return true;
        }
    }

    // Global Ctrl shortcuts
    if ctrl && !alt {
        if shift && vk == VK_F.0 {
            open_advanced_search_ctx(&ctx);
            return true;
        }
        if shift && vk == VK_D.0 {
            if let Ok(mut state) = ctx.state.try_borrow_mut() {
                let name = state.tab().title();
                let bm = index_engine::Bookmark {
                    name,
                    query: state.tab().raw_query.clone(),
                    filter_id: state.tab().filter as u8,
                    sort_col: state.tab().sort_col as u8,
                    sort_desc: state.tab().sort_order == SortOrder::Desc,
                };
                state.config.bookmarks.push(bm);
                let _ = state.config.save_default();
            }
            return true;
        }
        if shift && (vk == b'2' as u16 || vk == b'6' as u16) {
            toggle_thumb_mode_ctx(&ctx);
            return true;
        }
        if vk == VK_F.0 || vk == VK_L.0 {
            let edit_hwnd = ctx.state.try_borrow().ok().map(|s| s.edit_hwnd);
            if let Some(eh) = edit_hwnd {
                unsafe {
                    let _ = SetFocus(Some(eh));
                    SendMessageW(eh, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
                }
            }
            return true;
        }
        if vk == VK_T.0 {
            new_tab_ctx(&ctx);
            return true;
        }
        if vk == VK_W.0 {
            let close_idx = ctx
                .state
                .try_borrow()
                .ok()
                .filter(|s| s.tabs.len() > 1)
                .map(|s| s.active_tab);
            if let Some(cur) = close_idx {
                close_tab_ctx(&ctx, cur);
                return true;
            }
        }
        if vk == VK_TAB.0 {
            let next_idx = ctx
                .state
                .try_borrow()
                .ok()
                .filter(|s| s.tabs.len() > 1)
                .map(|s| (s.active_tab + 1) % s.tabs.len());
            if let Some(next) = next_idx {
                switch_tab_ctx(&ctx, next);
                return true;
            }
        }
        if vk == VK_P.0 {
            open_options_ctx(&ctx);
            return true;
        }
        if vk == VK_B.0 {
            open_bookmarks_ctx(&ctx);
            return true;
        }
        if vk == VK_S.0 {
            do_export_results_ctx(&ctx);
            return true;
        }
        if vk == VK_D.0 {
            let next_dark = ctx.state.try_borrow().ok().map(|s| !s.palette.dark);
            if let Some(next) = next_dark {
                apply_theme_ctx(&ctx, next, true);
            }
            return true;
        }
    }

    if vk == VK_F5.0 {
        if let Ok(state) = ctx.state.try_borrow() {
            state.backend.request_rescan();
        }
        return true;
    }

    let (edit_hwnd, list_hwnd, thumb_mode) = match ctx.state.try_borrow() {
        Ok(s) => (s.edit_hwnd, s.list_hwnd, s.thumb_mode),
        Err(_) => return false,
    };

    if msg.hwnd == edit_hwnd {
        // Ctrl+A -> select all text in search box (prevents Win32 single-line EDIT beep).
        if ctrl && !alt && !shift && vk == VK_A.0 {
            unsafe {
                SendMessageW(edit_hwnd, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
            }
            return true;
        }
        // Ctrl+Backspace -> delete previous word cleanly (no ugly 0x7F glyph).
        if ctrl && !alt && !shift && vk == VK_BACK.0 {
            unsafe {
                delete_prev_word_in_edit(edit_hwnd);
            }
            return true;
        }
        // Tab / Shift+Tab -> move focus from search box to results list / thumbnail grid.
        if !ctrl && !alt && vk == VK_TAB.0 {
            let (is_thumb, total, should_select_first, preview_row_opt) =
                match ctx.state.try_borrow_mut() {
                    Ok(mut state) => {
                        let total = state.tab().results.total_matches;
                        let sel_cnt = state.selected_count();
                        if state.thumb_mode {
                            let pv_row = if total > 0 && sel_cnt == 0 {
                                state.thumb_grid.select_single(0, total);
                                let area = state.list_area_rect;
                                let dpi = state.dpi;
                                state.thumb_grid.ensure_visible(0, total, area, dpi);
                                state.invalidate_content();
                                state.invalidate_status();
                                if state.preview_visible {
                                    Some(state.first_selected_row())
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            (true, total, false, pv_row)
                        } else {
                            (false, total, total > 0 && sel_cnt == 0, None)
                        }
                    }
                    Err(_) => return true,
                };
            if let Some(row) = preview_row_opt {
                set_preview_row_ctx(&ctx, row);
            }
            unsafe {
                if is_thumb {
                    let _ = SetFocus(Some(main_hwnd));
                } else {
                    let _ = SetFocus(Some(list_hwnd));
                    if should_select_first && total > 0 {
                        select_row(list_hwnd, 0);
                    }
                }
            }
            return true;
        }
        if vk == VK_DOWN.0 {
            let (is_thumb, total, preview_row_opt) = match ctx.state.try_borrow_mut() {
                Ok(mut state) => {
                    let total = state.tab().results.total_matches;
                    if state.thumb_mode {
                        let pv_row = if total > 0 {
                            state.thumb_grid.select_single(0, total);
                            let area = state.list_area_rect;
                            let dpi = state.dpi;
                            state.thumb_grid.ensure_visible(0, total, area, dpi);
                            if state.preview_visible {
                                Some(state.first_selected_row())
                            } else {
                                None
                            }
                        } else {
                            state.thumb_grid.clear_selection();
                            None
                        };
                        state.invalidate_content();
                        state.invalidate_status();
                        (true, total, pv_row)
                    } else {
                        (false, total, None)
                    }
                }
                Err(_) => return true,
            };
            if let Some(row) = preview_row_opt {
                set_preview_row_ctx(&ctx, row);
            }
            unsafe {
                if is_thumb {
                    let _ = SetFocus(Some(main_hwnd));
                } else {
                    let _ = SetFocus(Some(list_hwnd));
                    if total > 0 {
                        select_row(list_hwnd, 0);
                    }
                }
            }
            return true;
        }
        if vk == VK_RETURN.0 {
            let open_target = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                let st = &mut *state;
                st.record_history_if_needed();
                let active = st.active_tab;
                st.backend
                    .get_row(&mut st.tabs[active].results, 0)
                    .map(|r| r.full_path)
            } else {
                None
            };
            if let Some(full_path) = open_target {
                if ctrl {
                    reveal_in_explorer(&full_path);
                } else {
                    open_path(main_hwnd, &full_path);
                }
            }
            return true;
        }
        if vk == VK_ESCAPE.0 {
            let (cleared, should_hide) = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                if !state.tab().raw_query.is_empty() {
                    state.set_query_text("");
                    (true, false)
                } else {
                    (false, state.config.minimize_to_tray)
                }
            } else {
                (false, false)
            };
            if cleared {
                clear_active_selection_ctx(&ctx);
            } else if should_hide {
                unsafe {
                    let _ = ShowWindow(main_hwnd, SW_HIDE);
                }
            }
            return true;
        }
    } else if msg.hwnd == list_hwnd || (thumb_mode && msg.hwnd == main_hwnd) {
        // Tab / Shift+Tab -> jump back to search box and select all text (Voidtools Everything parity).
        if !ctrl && !alt && vk == VK_TAB.0 {
            unsafe {
                let _ = SetFocus(Some(edit_hwnd));
                SendMessageW(edit_hwnd, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
            }
            return true;
        }
        // Alt+Enter -> native Windows Properties dialog for selected item.
        if alt && !ctrl && vk == VK_RETURN.0 {
            do_properties_selected_ctx(&ctx);
            return true;
        }
        // Ctrl+A -> Select All results in ListView or Thumbnail Grid!
        if ctrl && !alt && !shift && vk == VK_A.0 {
            select_all_results_ctx(&ctx);
            return true;
        }
        if vk == VK_ESCAPE.0 {
            unsafe {
                let _ = SetFocus(Some(edit_hwnd));
            }
            return true;
        }
        if vk == VK_DELETE.0 {
            do_delete_selected_ctx(&ctx, shift);
            return true;
        }
        if vk == VK_F2.0 {
            do_rename_selected_ctx(&ctx);
            return true;
        }
        if ctrl && shift && vk == VK_C.0 {
            if let Some(paths) = collect_selected_paths_or_warn(&ctx, main_hwnd, "复制路径") {
                copy_text_to_clipboard(main_hwnd, &paths.join("\r\n"));
            }
            return true;
        }
        if ctrl && vk == VK_C.0 {
            if let Some(paths) = collect_selected_paths_or_warn(&ctx, main_hwnd, "复制文件") {
                copy_files_to_clipboard(main_hwnd, &paths);
            }
            return true;
        }
        if ctrl && vk == VK_X.0 {
            if let Some(paths) = collect_selected_paths_or_warn(&ctx, main_hwnd, "剪切文件") {
                cut_files_to_clipboard(main_hwnd, &paths);
            }
            return true;
        }
        if ctrl && vk == VK_RETURN.0 {
            let path = ctx
                .state
                .try_borrow_mut()
                .ok()
                .and_then(|mut s| s.first_selected_path());
            if let Some(p) = path {
                reveal_in_explorer(&p);
            }
            return true;
        }
        if thumb_mode {
            if vk == VK_RETURN.0 {
                let path = ctx
                    .state
                    .try_borrow_mut()
                    .ok()
                    .and_then(|mut s| s.first_selected_path());
                if let Some(p) = path {
                    open_path(main_hwnd, &p);
                }
                return true;
            }
            let nav_result = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                let total = state.tab().results.total_matches;
                if total > 0 {
                    let cols = state.thumb_grid.cols_for_width(
                        state.list_area_rect.right - state.list_area_rect.left,
                        state.dpi,
                    );
                    let cur = state.thumb_grid.focus_idx.unwrap_or(0).min(total - 1);
                    let next_opt = match vk {
                        k if k == VK_RIGHT.0 => Some((cur + 1).min(total - 1)),
                        k if k == VK_LEFT.0 => Some(cur.saturating_sub(1)),
                        k if k == VK_DOWN.0 => Some((cur + cols).min(total - 1)),
                        k if k == VK_UP.0 => Some(cur.saturating_sub(cols)),
                        _ => None,
                    };
                    if let Some(nxt) = next_opt {
                        state.thumb_grid.navigate_to(nxt, total, shift);
                        let area = state.list_area_rect;
                        let dpi = state.dpi;
                        state.thumb_grid.ensure_visible(nxt, total, area, dpi);
                        let pv_row = if state.preview_visible {
                            Some(state.first_selected_row())
                        } else {
                            None
                        };
                        state.invalidate_content();
                        state.invalidate_status();
                        Some(pv_row)
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(pv_row_opt) = nav_result {
                if let Some(row) = pv_row_opt {
                    set_preview_row_ctx(&ctx, row);
                }
                return true;
            }
        }
    }

    false
}

unsafe fn select_row(list_hwnd: HWND, idx: usize) {
    let sel = LIST_VIEW_ITEM_STATE_FLAGS(LVIS_SELECTED.0 | LVIS_FOCUSED.0);
    let item = LVITEMW {
        state: sel,
        stateMask: sel,
        ..Default::default()
    };
    unsafe {
        SendMessageW(
            list_hwnd,
            LVM_SETITEMSTATE,
            Some(WPARAM(idx)),
            Some(LPARAM(&item as *const LVITEMW as isize)),
        );
    }
}

unsafe fn add_tray_icon(hwnd: HWND, icon: HICON) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    let tip = to_wide_null("rust-everything (Ctrl+Alt+F 呼出)");
    let copy_len = tip.len().min(nid.szTip.len());
    nid.szTip[..copy_len].copy_from_slice(&tip[..copy_len]);
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => unsafe {
            if lparam.0 == 0 {
                return LRESULT(-1);
            }
            let cs = &*(lparam.0 as *const windows::Win32::UI::WindowsAndMessaging::CREATESTRUCTW);
            let (app_icon, owns_app_icon) = if !cs.lpCreateParams.is_null() {
                let cp = &mut *(cs.lpCreateParams as *mut CreateAppParams);
                cp.taken = true;
                (cp.app_icon, cp.owns_app_icon)
            } else {
                (HICON::default(), false)
            };
            let Ok(hinst) = GetModuleHandleW(None) else {
                return LRESULT(-1);
            };

            let Ok(edit_hwnd) = CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                0,
                0,
                100,
                22,
                Some(hwnd),
                Some(HMENU(ID_EDIT_SEARCH as *mut c_void)),
                Some(hinst.into()),
                None,
            ) else {
                return LRESULT(-1);
            };

            let Ok(list_hwnd) = CreateWindowExW(
                Default::default(),
                WC_LISTVIEWW,
                PCWSTR::null(),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | WS_CLIPSIBLINGS
                    | WINDOW_STYLE(
                        LVS_REPORT | LVS_OWNERDATA | LVS_OWNERDRAWFIXED | LVS_SHOWSELALWAYS,
                    ),
                0,
                54,
                100,
                100,
                Some(hwnd),
                Some(HMENU(ID_LISTVIEW as *mut c_void)),
                Some(hinst.into()),
                None,
            ) else {
                return LRESULT(-1);
            };

            let ex_style = LVS_EX_DOUBLEBUFFER | LVS_EX_FULLROWSELECT | LVS_EX_HEADERDRAGDROP;
            SendMessageW(
                list_hwnd,
                LVM_SETEXTENDEDLISTVIEWSTYLE,
                Some(WPARAM(ex_style as usize)),
                Some(LPARAM(ex_style as isize)),
            );

            let header_raw = SendMessageW(list_hwnd, LVM_GETHEADER, None, None).0;
            let header_hwnd = HWND(header_raw as *mut c_void);

            let cue = to_wide_null(
                "搜索文件名、ext:rs、size:>10mb、dm:today、content:todo、sizedupe: 或拼音首字母...",
            );
            SendMessageW(
                edit_hwnd,
                0x1501,
                Some(WPARAM(1)),
                Some(LPARAM(cue.as_ptr() as isize)),
            );

            let config = AppConfig::load_default();
            let dark = config.dark_mode.unwrap_or_else(detect_system_dark_mode);
            let palette = ThemePalette::for_mode(dark);
            let brushes = ThemeBrushes::new(palette);
            let dpi = GetDpiForWindow(hwnd).max(96);
            let backend = GuiBackend::start(
                hwnd,
                config.excluded_fragments.clone(),
                config.watched_folders.clone(),
                config.efu_files.clone(),
            );
            let thumbs = ThumbCache::start(hwnd, 512);
            let preview = PreviewPane::new(config.show_preview, config.preview_width, dpi);
            let everything_ipc = EverythingIpcEndpoint::start(backend.clone());

            // Lightweight background index-version poller driving live USN auto-refresh without UI stalls.
            let poller_stop = Arc::new(AtomicBool::new(false));
            {
                let b_poll = backend.clone();
                let stop_poll = Arc::clone(&poller_stop);
                let hwnd_raw = hwnd.0 as usize;
                let _ = std::thread::Builder::new()
                    .name("gui-live-refresh".into())
                    .spawn(move || {
                        let mut last_ver = 0u64;
                        while !stop_poll.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(750));
                            if stop_poll.load(Ordering::Relaxed) {
                                break;
                            }
                            if let Some(v) = b_poll.poll_index_version()
                                && v != 0
                                && v != last_ver
                            {
                                last_ver = v;
                                post_ui(hwnd_raw, WM_APP_INDEX_CHANGED);
                            }
                        }
                    });
            }

            let pinyin_init = config.pinyin_enabled;
            let thumb_mode_init = config.thumbnail_view;
            let preview_visible_init = preview.visible;
            let preview_width_init = preview.width;
            let mut preview = preview;
            let mut state = AppState {
                hwnd,
                edit_hwnd,
                list_hwnd,
                header_hwnd,
                app_icon,
                owns_app_icon,
                sys_imagelist: system_small_image_list(),
                font_main: HFONT::default(),
                font_bold: HFONT::default(),
                font_small: HFONT::default(),
                config,
                palette,
                brushes,
                icons: IconCache::new(),
                backend,
                thumbs,
                preview_visible: preview_visible_init,
                preview_width: preview_width_init,
                preview_rect: RECT::default(),
                thumb_grid: ThumbGridState::default(),
                _everything_ipc: everything_ipc,
                poller_stop,
                tabs: vec![SearchTab::new(1)],
                active_tab: 0,
                next_tab_id: 2,
                visible_columns: Vec::new(),
                pinyin_enabled: pinyin_init,
                thumb_mode: thumb_mode_init,
                search_focused: true,
                suppress_edit_change: false,
                force_exit: false,
                dpi,
                utc_offset_secs: local_utc_offset_secs(),
                tab_bar_h: 0,
                top_chrome_bottom: 54,
                search_capsule_rect: RECT::default(),
                history_btn_rect: RECT::default(),
                clear_btn_rect: RECT::default(),
                list_area_rect: RECT::default(),
                splitter_rect: RECT::default(),
                dragging_splitter: false,
                pills: Vec::new(),
                hovered_pill: None,
                tracking_mouse: false,
                status_rect: RECT::default(),
                row_mem_dc: HDC::default(),
                row_mem_bmp: HBITMAP::default(),
                row_mem_old_bmp: HGDIOBJ::default(),
                row_mem_w: 0,
                row_mem_h: 0,
            };

            state.rebuild_visible_columns();
            state.recreate_fonts();
            let initial_preview_rc = state.apply_theme(dark);
            preview.set_rect(initial_preview_rc);
            add_tray_icon(hwnd, app_icon);
            let _ = RegisterHotKey(
                Some(hwnd),
                HOTKEY_TOGGLE_ID,
                MOD_CONTROL | MOD_ALT,
                VK_F.0 as u32,
            );
            let _ = SetFocus(Some(edit_hwnd));

            let ctx = Rc::new(AppContext {
                hwnd,
                state: RefCell::new(state),
                preview: RefCell::new(preview),
                modal_depth: Cell::new(0),
                pending_op_notify: Cell::new(false),
            });
            let raw_ctx = Rc::into_raw(ctx);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ctx as isize);
            // Pass main `hwnd` (not raw pointer) so subclass safely looks up via `get_ctx`.
            let _ = SetWindowSubclass(list_hwnd, Some(listview_subclass_proc), 1, hwnd.0 as usize);
            LRESULT(0)
        },

        WM_MEASUREITEM => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let mis = unsafe { &mut *(lparam.0 as *mut MEASUREITEMSTRUCT) };
            if mis.CtlID == ID_LISTVIEW as u32 {
                let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
                mis.itemHeight = (30 * dpi) / 96;
                return LRESULT(1);
            }
            LRESULT(0)
        }

        WM_DRAWITEM => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let dis = unsafe { &*(lparam.0 as *const DRAWITEMSTRUCT) };
            if dis.CtlID == ID_LISTVIEW as u32
                && let Some(ctx) = get_ctx(hwnd)
                && let Ok(mut state) = ctx.state.try_borrow_mut()
            {
                state.draw_list_row(dis);
                return LRESULT(1);
            }
            LRESULT(0)
        }

        WM_SIZE => {
            if wparam.0 == SIZE_MINIMIZED as usize {
                return LRESULT(0);
            }
            if let Some(ctx) = get_ctx(hwnd) {
                let preview_rc = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    let rc = state.update_layout();
                    let total = state.tab().results.total_matches;
                    let area = state.list_area_rect;
                    let dpi = state.dpi;
                    state.thumb_grid.clamp_state(total, area, dpi);
                    Some(rc)
                } else {
                    None
                };
                if let Some(rc) = preview_rc {
                    sync_preview_rect_ctx(&ctx, rc);
                }
            }
            LRESULT(0)
        }

        WM_CAPTURECHANGED => {
            if let Some(ctx) = get_ctx(hwnd)
                && let Ok(mut state) = ctx.state.try_borrow_mut()
                && state.dragging_splitter
            {
                state.dragging_splitter = false;
                let _ = state.config.save_default();
            }
            LRESULT(0)
        }

        WM_DPICHANGED => {
            let new_dpi = ((wparam.0 & 0xFFFF) as u32).max(96);
            let suggested_rc = if lparam.0 != 0 {
                Some(unsafe { *(lparam.0 as *const RECT) })
            } else {
                None
            };
            if let Some(ctx) = get_ctx(hwnd) {
                if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    let old_dpi = state.dpi.max(96);
                    state.dpi = new_dpi;
                    state.recreate_fonts();
                    state.rescale_column_widths(old_dpi, new_dpi);
                }
                if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
                    pv.set_dpi(new_dpi);
                }
                // Apply Win32 suggested rect AFTER dropping borrows so synchronous `WM_SIZE` succeeds.
                if let Some(rc) = suggested_rc {
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            rc.left,
                            rc.top,
                            (rc.right - rc.left).max(1),
                            (rc.bottom - rc.top).max(1),
                            SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                }
                update_layout_ctx(&ctx);
            }
            LRESULT(0)
        }

        WM_ERASEBKGND => LRESULT(1),

        WM_PAINT => {
            if let Some(ctx) = get_ctx(hwnd)
                && let Ok(mut state) = ctx.state.try_borrow_mut()
            {
                let mut ps = PAINTSTRUCT::default();
                let mut rc = RECT::default();
                unsafe {
                    let hdc = BeginPaint(hwnd, &mut ps);
                    let _ = GetClientRect(hwnd, &mut rc);
                    state.paint_all(hdc, rc, &ctx.preview);
                    let _ = EndPaint(hwnd, &ps);
                }
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        WM_CTLCOLOREDIT => {
            if let Some(ctx) = get_ctx(hwnd)
                && let Ok(state) = ctx.state.try_borrow()
            {
                let hdc = HDC(wparam.0 as *mut c_void);
                unsafe {
                    SetTextColor(hdc, state.palette.text_fg);
                    SetBkColor(hdc, state.palette.input_bg);
                }
                return LRESULT(state.brushes.input_bg.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        WM_LBUTTONDOWN => {
            let mut want_capture = false;
            let mut want_focus = false;
            let mut preview_row_opt: Option<Option<SearchRow>> = None;
            if let Some(ctx) = get_ctx(hwnd) {
                if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    if state.preview_visible && pt_in_rect(&state.splitter_rect, x, y) {
                        state.dragging_splitter = true;
                        want_capture = true;
                    } else if state.thumb_mode && pt_in_rect(&state.list_area_rect, x, y) {
                        let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                        let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
                        let total = state.tab().results.total_matches;
                        let hit = state
                            .thumb_grid
                            .hit_test(total, state.list_area_rect, x, y, state.dpi);
                        state.thumb_grid.click_item(hit, total, ctrl, shift);
                        if state.preview_visible {
                            preview_row_opt = Some(state.first_selected_row());
                        }
                        state.invalidate_content();
                        state.invalidate_status();
                        want_focus = true;
                    }
                }
                if let Some(row) = preview_row_opt {
                    set_preview_row_ctx(&ctx, row);
                }
            }
            if want_capture {
                unsafe {
                    let _ = SetCapture(hwnd);
                }
            } else if want_focus {
                unsafe {
                    let _ = SetFocus(Some(hwnd));
                }
            }
            LRESULT(0)
        }

        WM_LBUTTONDBLCLK => {
            let open_target = if let Some(ctx) = get_ctx(hwnd)
                && let Ok(mut state) = ctx.state.try_borrow_mut()
                && state.thumb_mode
            {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let total = state.tab().results.total_matches;
                if let Some(idx) = state
                    .thumb_grid
                    .hit_test(total, state.list_area_rect, x, y, state.dpi)
                {
                    state.thumb_grid.select_single(idx, total);
                    state.invalidate_content();
                    state.invalidate_status();
                    state.first_selected_path()
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(p) = open_target {
                open_path(hwnd, &p);
            }
            LRESULT(0)
        }

        WM_RBUTTONUP => {
            if let Some(ctx) = get_ctx(hwnd) {
                let hit_thumb = if let Ok(mut state) = ctx.state.try_borrow_mut()
                    && state.thumb_mode
                {
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    let total = state.tab().results.total_matches;
                    if let Some(idx) = state
                        .thumb_grid
                        .hit_test(total, state.list_area_rect, x, y, state.dpi)
                    {
                        // Preserve multi-selection when right-clicking an already-selected card!
                        if !state.thumb_grid.is_selected(idx, total) {
                            state.thumb_grid.select_single(idx, total);
                            state.invalidate_content();
                            state.invalidate_status();
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if hit_thumb {
                    let mut pt = POINT::default();
                    unsafe {
                        let _ = GetCursorPos(&mut pt);
                    }
                    run_context_menu_for_selection_ctx(&ctx, hwnd, pt);
                }
            }
            LRESULT(0)
        }

        WM_MOUSEWHEEL => {
            if let Some(ctx) = get_ctx(hwnd)
                && let Ok(mut state) = ctx.state.try_borrow_mut()
                && state.thumb_mode
            {
                let delta = ((wparam.0 >> 16) as i16) as i32;
                let total = state.tab().results.total_matches;
                let area = state.list_area_rect;
                let dpi = state.dpi;
                state.thumb_grid.scroll_by_wheel(delta, total, area, dpi);
                state.invalidate_content();
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        WM_MOUSEMOVE => {
            if let Some(ctx) = get_ctx(hwnd) {
                let splitter_update = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    let x = (lparam.0 & 0xFFFF) as i16 as i32;
                    let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                    if state.dragging_splitter {
                        let mut rc = RECT::default();
                        unsafe {
                            let _ = GetClientRect(hwnd, &mut rc);
                        }
                        let new_px =
                            (rc.right - x).clamp(state.s(220), (rc.right / 2).max(state.s(240)));
                        let new_w = ((new_px * 96) / state.dpi.max(96) as i32).clamp(220, 680);
                        state.preview_width = new_w;
                        state.config.preview_width = new_w;
                        let prc = state.update_layout();
                        Some((new_w, prc))
                    } else {
                        let hit = state.hit_test_pill(x, y);
                        if hit != state.hovered_pill {
                            state.hovered_pill = hit;
                            state.invalidate_chrome();
                        }
                        if !state.tracking_mouse {
                            let mut tme = TRACKMOUSEEVENT {
                                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                                dwFlags: TME_LEAVE,
                                hwndTrack: hwnd,
                                dwHoverTime: 0,
                            };
                            unsafe {
                                let _ = TrackMouseEvent(&mut tme);
                            }
                            state.tracking_mouse = true;
                        }
                        None
                    }
                } else {
                    None
                };
                if let Some((new_w, prc)) = splitter_update
                    && let Ok(mut pv) = ctx.preview.try_borrow_mut()
                {
                    pv.width = new_w;
                    pv.set_rect(prc);
                }
            }
            LRESULT(0)
        }

        WM_MOUSELEAVE => {
            if let Some(ctx) = get_ctx(hwnd)
                && let Ok(mut state) = ctx.state.try_borrow_mut()
            {
                state.tracking_mouse = false;
                if state.hovered_pill.is_some() {
                    state.hovered_pill = None;
                    state.invalidate_chrome();
                }
            }
            LRESULT(0)
        }

        WM_SETCURSOR => {
            if let Some(ctx) = get_ctx(hwnd)
                && let Ok(state) = ctx.state.try_borrow()
            {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                    let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
                }
                if state.dragging_splitter
                    || (state.preview_visible && pt_in_rect(&state.splitter_rect, pt.x, pt.y))
                {
                    unsafe {
                        if let Ok(cur) = LoadCursorW(None, IDC_SIZEWE) {
                            SetCursor(Some(cur));
                            return LRESULT(1);
                        }
                    }
                }
                if state.hovered_pill.is_some() {
                    unsafe {
                        if let Ok(hand) = LoadCursorW(None, IDC_HAND) {
                            SetCursor(Some(hand));
                            return LRESULT(1);
                        }
                    }
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        WM_LBUTTONUP => {
            if let Some(ctx) = get_ctx(hwnd) {
                let mut released_splitter = false;
                let mut clicked_pill: Option<PillAction> = None;
                let mut focus_edit: Option<HWND> = None;

                if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    if state.dragging_splitter {
                        state.dragging_splitter = false;
                        let _ = state.config.save_default();
                        released_splitter = true;
                    } else {
                        let x = (lparam.0 & 0xFFFF) as i16 as i32;
                        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                        if let Some(action) = state.hit_test_pill(x, y) {
                            clicked_pill = Some(action);
                        } else if pt_in_rect(&state.search_capsule_rect, x, y) {
                            focus_edit = Some(state.edit_hwnd);
                        }
                    }
                }

                if released_splitter {
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                } else if let Some(action) = clicked_pill {
                    handle_pill_click_ctx(&ctx, action);
                } else if let Some(eh) = focus_edit {
                    unsafe {
                        let _ = SetFocus(Some(eh));
                    }
                }
            }
            LRESULT(0)
        }

        WM_APP_INDEX_READY => {
            if let Some(ctx) = get_ctx(hwnd)
                && let Ok(mut state) = ctx.state.try_borrow_mut()
            {
                state.invalidate_status();
                state.trigger_search();
            }
            LRESULT(0)
        }

        WM_APP_INDEX_CHANGED => {
            if let Some(ctx) = get_ctx(hwnd)
                && let Ok(mut state) = ctx.state.try_borrow_mut()
            {
                state.trigger_search();
            }
            LRESULT(0)
        }

        WM_APP_OP_DONE => {
            if let Some(ctx) = get_ctx(hwnd) {
                // Never pop a MessageBoxW owned by main_hwnd while another modal dialog is active;
                // defer and re-post automatically when `ModalGuard` drops `modal_depth` to 0.
                if ctx.is_modal_active() {
                    ctx.pending_op_notify.set(true);
                    return LRESULT(0);
                }
                let notes = ctx
                    .state
                    .try_borrow()
                    .ok()
                    .map(|s| s.backend.take_op_notifications())
                    .unwrap_or_default();
                for (title, body) in notes {
                    show_info_box_ctx(&ctx, hwnd, &title, &body);
                }
            }
            LRESULT(0)
        }

        WM_APP_SEARCH_DONE => {
            if let Some(ctx) = get_ctx(hwnd) {
                let updated_active = if let Ok(mut state) = ctx.state.try_borrow_mut()
                    && let Some((tab_id, search_gen, res)) = state.backend.take_results()
                    && let Some(tab_pos) = state
                        .tabs
                        .iter()
                        .position(|t| t.id == tab_id && t.search_gen == search_gen)
                {
                    state.tabs[tab_pos].results = res;
                    if tab_pos == state.active_tab {
                        let total = state.tabs[tab_pos].results.total_matches;
                        let area = state.list_area_rect;
                        let dpi = state.dpi;
                        state.thumb_grid.clamp_state(total, area, dpi);
                        state.sync_listview_count();
                        state.invalidate_status();
                        if state.thumb_mode {
                            state.invalidate_content();
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if updated_active {
                    refresh_preview_ctx(&ctx);
                }
            }
            LRESULT(0)
        }

        WM_APP_THUMB_READY => {
            if let Some(ctx) = get_ctx(hwnd)
                && let Ok(state) = ctx.state.try_borrow()
            {
                state.invalidate_content();
            }
            LRESULT(0)
        }

        WM_APP_HEADER_RCLICK => {
            if let Some(ctx) = get_ctx(hwnd) {
                show_column_menu_ctx(&ctx);
            }
            LRESULT(0)
        }

        WM_HOTKEY => {
            if wparam.0 as i32 == HOTKEY_TOGGLE_ID
                && let Some(ctx) = get_ctx(hwnd)
            {
                let modal = ctx.is_modal_active();
                let edit_hwnd = ctx.state.try_borrow().ok().map(|s| s.edit_hwnd);
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                    if !modal
                        && let Some(eh) = edit_hwnd
                    {
                        let _ = SetFocus(Some(eh));
                        SendMessageW(eh, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
                    }
                }
            }
            LRESULT(0)
        }

        WM_APP_TRAY => {
            let mouse_msg = (lparam.0 & 0xFFFF) as u32;
            if mouse_msg == WM_LBUTTONUP {
                if let Some(ctx) = get_ctx(hwnd) {
                    let modal = ctx.is_modal_active();
                    let edit_hwnd = ctx.state.try_borrow().ok().map(|s| s.edit_hwnd);
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = ShowWindow(hwnd, SW_SHOW);
                        let _ = SetForegroundWindow(hwnd);
                        if !modal
                            && let Some(eh) = edit_hwnd
                        {
                            let _ = SetFocus(Some(eh));
                        }
                    }
                }
            } else if mouse_msg == WM_RBUTTONUP
                && let Some(ctx) = get_ctx(hwnd)
            {
                unsafe {
                    if let Ok(popup) = CreatePopupMenu() {
                        let _ = AppendMenuW(popup, MF_STRING, IDM_TRAY_SHOW, w!("显示主窗口"));
                        let _ = AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null());
                        let _ = AppendMenuW(popup, MF_STRING, IDM_TRAY_EXIT, w!("退出程序"));
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        run_popup_menu_ctx(&ctx, hwnd, popup, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt);
                    }
                }
            }
            LRESULT(0)
        }

        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
            let Some(ctx) = get_ctx(hwnd) else {
                return LRESULT(0);
            };

            if id == ID_EDIT_SEARCH {
                let mut query_changed = false;
                if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    match code {
                        EN_CHANGE if !state.suppress_edit_change => {
                            let txt = state.current_raw_text();
                            state.tab_mut().raw_query = txt;
                            state.invalidate_chrome();
                            state.trigger_search();
                            query_changed = true;
                        }
                        EN_SETFOCUS => {
                            state.search_focused = true;
                            state.invalidate_chrome();
                        }
                        EN_KILLFOCUS => {
                            state.search_focused = unsafe { GetFocus() } == state.edit_hwnd;
                            state.invalidate_chrome();
                        }
                        _ => {}
                    }
                }
                if query_changed {
                    clear_active_selection_ctx(&ctx);
                }
                return LRESULT(0);
            }

            // Built-in filter menu items (2500..2507)
            if (IDM_FILTER_BASE..IDM_FILTER_BASE + 8).contains(&id) {
                let rc_opt = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    let f = BuiltInFilter::from_u8((id - IDM_FILTER_BASE) as u8);
                    state.tab_mut().filter = f;
                    let rc = state.update_layout();
                    state.trigger_search();
                    Some(rc)
                } else {
                    None
                };
                if let Some(rc) = rc_opt {
                    clear_active_selection_ctx(&ctx);
                    sync_preview_rect_ctx(&ctx, rc);
                }
                return LRESULT(0);
            }

            // History popup items (2600..2629)
            if (IDM_HISTORY_BASE..IDM_HISTORY_BASE + 30).contains(&id) {
                let mut changed = false;
                if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    let idx = id - IDM_HISTORY_BASE;
                    if let Some(q) = state.config.search_history.get(idx).cloned() {
                        state.set_query_text(&q);
                        changed = true;
                    }
                }
                if changed {
                    clear_active_selection_ctx(&ctx);
                }
                return LRESULT(0);
            }

            match id {
                IDM_TAB_NEW => new_tab_ctx(&ctx),
                IDM_TAB_CLOSE => {
                    let cur = ctx.state.try_borrow().ok().map(|s| s.active_tab);
                    if let Some(c) = cur {
                        close_tab_ctx(&ctx, c);
                    }
                }
                IDM_SEARCH_ADV => open_advanced_search_ctx(&ctx),
                IDM_SEARCH_BOOKMARKS => open_bookmarks_ctx(&ctx),
                IDM_SEARCH_ADD_BM => {
                    let added = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                        let name = state.tab().title();
                        let bm = index_engine::Bookmark {
                            name,
                            query: state.tab().raw_query.clone(),
                            filter_id: state.tab().filter as u8,
                            sort_col: state.tab().sort_col as u8,
                            sort_desc: state.tab().sort_order == SortOrder::Desc,
                        };
                        state.config.bookmarks.push(bm);
                        let _ = state.config.save_default();
                        true
                    } else {
                        false
                    };
                    if added {
                        show_info_box_ctx(
                            &ctx,
                            hwnd,
                            "书签已保存",
                            "当前搜索条件已添加到书签列表（Ctrl+B 管理）。",
                        );
                    }
                }
                IDM_FILE_OPEN => {
                    if let Some(paths) = collect_selected_paths_or_warn(&ctx, hwnd, "打开") {
                        for p in paths.iter().take(16) {
                            open_path(hwnd, p);
                        }
                    }
                }
                IDM_FILE_REVEAL => {
                    let path = ctx
                        .state
                        .try_borrow_mut()
                        .ok()
                        .and_then(|mut s| s.first_selected_path());
                    if let Some(p) = path {
                        reveal_in_explorer(&p);
                    }
                }
                IDM_EDIT_SELECT_ALL => select_all_results_ctx(&ctx),
                IDM_FILE_COPY_PATH => {
                    if let Some(paths) = collect_selected_paths_or_warn(&ctx, hwnd, "复制路径") {
                        copy_text_to_clipboard(hwnd, &paths.join("\r\n"));
                    }
                }
                IDM_FILE_COPY_FILE => {
                    if let Some(paths) = collect_selected_paths_or_warn(&ctx, hwnd, "复制文件") {
                        copy_files_to_clipboard(hwnd, &paths);
                    }
                }
                IDM_FILE_CUT_FILE => {
                    if let Some(paths) = collect_selected_paths_or_warn(&ctx, hwnd, "剪切文件") {
                        cut_files_to_clipboard(hwnd, &paths);
                    }
                }
                IDM_FILE_RENAME => do_rename_selected_ctx(&ctx),
                IDM_FILE_DELETE => do_delete_selected_ctx(&ctx, false),
                IDM_FILE_DELETE_PERM => do_delete_selected_ctx(&ctx, true),
                IDM_FILE_PROPERTIES => do_properties_selected_ctx(&ctx),
                IDM_FILE_EXPORT => do_export_results_ctx(&ctx),
                IDM_FILE_LOAD_EFU => do_load_efu_ctx(&ctx),
                IDM_FILE_RESCAN => {
                    if let Ok(state) = ctx.state.try_borrow() {
                        state.backend.request_rescan();
                    }
                }
                IDM_FILE_EXIT | IDM_TRAY_EXIT => {
                    // Block destroying main_hwnd while a modal dialog, state borrow, or preview COM call is active.
                    if ctx.is_modal_active() || ctx.preview.try_borrow_mut().is_err() {
                        unsafe {
                            let _ = ShowWindow(hwnd, SW_RESTORE);
                            let _ = SetForegroundWindow(hwnd);
                        }
                        return LRESULT(0);
                    }
                    let can_exit = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                        state.force_exit = true;
                        true
                    } else {
                        false
                    };
                    if can_exit {
                        unsafe {
                            let _ = DestroyWindow(hwnd);
                        }
                    }
                }
                IDM_TRAY_SHOW => {
                    let modal = ctx.is_modal_active();
                    let edit_hwnd = ctx.state.try_borrow().ok().map(|s| s.edit_hwnd);
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = ShowWindow(hwnd, SW_SHOW);
                        let _ = SetForegroundWindow(hwnd);
                        if !modal
                            && let Some(eh) = edit_hwnd
                        {
                            let _ = SetFocus(Some(eh));
                        }
                    }
                }
                IDM_VIEW_PREVIEW => toggle_preview_pane_ctx(&ctx),
                IDM_VIEW_THUMBS => toggle_thumb_mode_ctx(&ctx),
                IDM_VIEW_DARK => {
                    let next_dark = ctx.state.try_borrow().ok().map(|s| !s.palette.dark);
                    if let Some(next) = next_dark {
                        apply_theme_ctx(&ctx, next, true);
                    }
                }
                IDM_VIEW_OPTIONS => open_options_ctx(&ctx),
                IDM_VIEW_STATS => {
                    let text = ctx
                        .state
                        .try_borrow()
                        .ok()
                        .map(|s| s.backend.diagnostics_summary());
                    if let Some(t) = text {
                        show_info_box_ctx(&ctx, hwnd, "索引与内存统计", &t);
                    }
                }
                IDM_COL_EXT => {
                    if let Ok(mut state) = ctx.state.try_borrow_mut() {
                        state.config.extra_columns_mask ^= 1;
                        state.rebuild_visible_columns();
                        let _ = state.config.save_default();
                    }
                }
                IDM_COL_CREATED => {
                    if let Ok(mut state) = ctx.state.try_borrow_mut() {
                        state.config.extra_columns_mask ^= 2;
                        state.rebuild_visible_columns();
                        let _ = state.config.save_default();
                    }
                }
                IDM_COL_ATTRS => {
                    if let Ok(mut state) = ctx.state.try_borrow_mut() {
                        state.config.extra_columns_mask ^= 4;
                        state.rebuild_visible_columns();
                        let _ = state.config.save_default();
                    }
                }
                IDM_SEARCH_HELP => {
                    show_info_box_ctx(
                        &ctx,
                        hwnd,
                        "完整搜索语法速查",
                        "• 逻辑运算：空格（与）、|（或）、!（非）、(...) 分组\n\
                         • 通配与正则：*、?、regex:^2026.*\\.pdf$\n\
                         • 修饰符：path:、case:、ww:、exact:、startwith:、endwith:\n\
                         • 筛选宏：file:、folder:、ext:rs;md、audio:、zip:、doc:、exe:、pic:、video:\n\
                         • 大小与时间：size:>10mb、size:1kb..5mb、dm:today、dm:last7days、dc:2026\n\
                         • 高级函数：content:关键词（全文搜）、attrib:H/S/R、len:>40、depth:3、\n\
                                     child:Cargo.toml、childcount:>50、empty:、root:\n\
                         • 查重模式：dupe:（重名）、sizedupe:（同大小）、dmdupe:（同修改时间）\n\
                         • 快捷键：Alt+P 预览 | Ctrl+T 标签 | Ctrl+B 书签 | Ctrl+P 选项 |\n\
                                   Ctrl+Shift+F 高级搜索 | F2 批量重命名 | Del 删除 | Ctrl+S 导出",
                    );
                }
                IDM_SVC_WEB => {
                    let url = ctx
                        .state
                        .try_borrow()
                        .ok()
                        .map(|s| s.effective_http_url().to_string())
                        .unwrap_or_else(|| "http://127.0.0.1:8080/".to_string());
                    open_path(hwnd, &url);
                }
                IDM_SVC_ELEVATE => {
                    if let Ok(exe) = std::env::current_exe() {
                        launch_elevated(hwnd, &exe.to_string_lossy(), "");
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }

        WM_NOTIFY => {
            if lparam.0 == 0 {
                return LRESULT(0);
            }
            let Some(ctx) = get_ctx(hwnd) else {
                return LRESULT(0);
            };
            let hdr = unsafe { &*(lparam.0 as *const NMHDR) };

            let is_header = ctx
                .state
                .try_borrow()
                .ok()
                .is_some_and(|s| hdr.hwndFrom == s.header_hwnd);
            if is_header && hdr.code == NM_CUSTOMDRAW {
                if let Ok(state) = ctx.state.try_borrow() {
                    let nmcd = unsafe { &*(lparam.0 as *const NMCUSTOMDRAW) };
                    return state.draw_header_custom(nmcd);
                }
                return LRESULT(0);
            }

            if hdr.idFrom == ID_LISTVIEW {
                match hdr.code {
                    LVN_COLUMNCLICK => {
                        let nmlv = unsafe { &*(lparam.0 as *const NMLISTVIEW) };
                        let sorted = if nmlv.iSubItem >= 0
                            && let Ok(mut state) = ctx.state.try_borrow_mut()
                            && let Some(&col) =
                                state.visible_columns.get(nmlv.iSubItem as usize)
                        {
                            state.toggle_sort(col);
                            true
                        } else {
                            false
                        };
                        if sorted {
                            clear_active_selection_ctx(&ctx);
                        }
                        return LRESULT(0);
                    }
                    LVN_ITEMCHANGED => {
                        let nmlv = unsafe { &*(lparam.0 as *const NMLISTVIEW) };
                        let sel_changed = ((nmlv.uNewState ^ nmlv.uOldState) & LVIS_SELECTED.0) != 0;
                        let row_opt = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                            if sel_changed {
                                state.invalidate_status();
                            }
                            if nmlv.iItem >= 0
                                && (nmlv.uNewState & LVIS_SELECTED.0) != 0
                                && state.preview_visible
                            {
                                let st = &mut *state;
                                let active = st.active_tab;
                                Some(
                                    st.backend
                                        .get_row(&mut st.tabs[active].results, nmlv.iItem as usize),
                                )
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(row) = row_opt {
                            set_preview_row_ctx(&ctx, row);
                        }
                        return LRESULT(0);
                    }
                    LVN_ODSTATECHANGED => {
                        if let Ok(state) = ctx.state.try_borrow() {
                            state.invalidate_status();
                        }
                        return LRESULT(0);
                    }
                    LVN_ITEMACTIVATE => {
                        // Handles both Enter and double-click (no duplicate LVN_KEYDOWN open!).
                        let path = ctx
                            .state
                            .try_borrow_mut()
                            .ok()
                            .and_then(|mut s| s.first_selected_path());
                        if let Some(p) = path {
                            open_path(hwnd, &p);
                        }
                        return LRESULT(0);
                    }
                    LVN_BEGINDRAG => {
                        let nmlv = unsafe { &*(lparam.0 as *const NMLISTVIEW) };
                        let drag_path = if nmlv.iItem >= 0
                            && let Ok(mut state) = ctx.state.try_borrow_mut()
                        {
                            let st = &mut *state;
                            let active = st.active_tab;
                            st.backend
                                .get_row(&mut st.tabs[active].results, nmlv.iItem as usize)
                                .map(|r| r.full_path)
                        } else {
                            None
                        };
                        // Drop `RefMut` and enter modal guard before `DoDragDrop` pumps nested OLE messages!
                        if let Some(full_path) = drag_path {
                            run_file_drag_ctx(&ctx, hwnd, &full_path);
                        }
                        return LRESULT(0);
                    }
                    NM_RCLICK => {
                        let mut pt = POINT::default();
                        unsafe {
                            let _ = GetCursorPos(&mut pt);
                        }
                        run_context_menu_for_selection_ctx(&ctx, hwnd, pt);
                        return LRESULT(0);
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }

        WM_CLOSE => {
            if let Some(ctx) = get_ctx(hwnd) {
                if ctx.is_modal_active() || ctx.preview.try_borrow_mut().is_err() {
                    return LRESULT(0);
                }
                let Ok(s) = ctx.state.try_borrow() else {
                    return LRESULT(0);
                };
                if !s.force_exit && s.config.minimize_to_tray {
                    drop(s);
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    return LRESULT(0);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        WM_DESTROY => {
            // Clear GWLP_USERDATA first so no subsequent callback dereferences it.
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *const AppContext;
            if !ptr.is_null() {
                let ctx = unsafe { Rc::from_raw(ptr) };
                if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
                    pv.unload_handler();
                }
                if let Ok(st) = ctx.state.try_borrow() {
                    unsafe {
                        let _ = RemoveWindowSubclass(st.list_hwnd, Some(listview_subclass_proc), 1);
                    }
                }
                drop(ctx);
            }
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }

        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn listview_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid_subclass: usize,
    ref_data: usize,
) -> LRESULT {
    if msg == WM_NOTIFY && ref_data != 0 && lparam.0 != 0 {
        let main_hwnd = HWND(ref_data as *mut c_void);
        if let Some(ctx) = get_ctx(main_hwnd)
            && let Ok(state) = ctx.state.try_borrow()
        {
            let hdr = unsafe { &*(lparam.0 as *const NMHDR) };
            if hdr.hwndFrom == state.header_hwnd {
                if hdr.code == NM_CUSTOMDRAW {
                    let nmcd = unsafe { &*(lparam.0 as *const NMCUSTOMDRAW) };
                    return state.draw_header_custom(nmcd);
                }
                if hdr.code == NM_RCLICK {
                    post_ui(state.hwnd.0 as usize, WM_APP_HEADER_RCLICK);
                    return LRESULT(1);
                }
            }
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

fn get_ctx(hwnd: HWND) -> Option<Rc<AppContext>> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const AppContext;
    if ptr.is_null() {
        None
    } else {
        unsafe {
            Rc::increment_strong_count(ptr);
            Some(Rc::from_raw(ptr))
        }
    }
}

fn show_info_box(hwnd: HWND, title: &str, body: &str) {
    let t = to_wide_null(title);
    let b = to_wide_null(body);
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::MessageBoxW(
            Some(hwnd),
            PCWSTR(b.as_ptr()),
            PCWSTR(t.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_effective_query_wraps_user_query_when_filter_or_dupe_active() {
        let mut tab = SearchTab::new(1);
        tab.raw_query = "foo | bar".into();
        assert_eq!(tab.effective_query_text(), "foo | bar");

        tab.filter = BuiltInFilter::Folder;
        assert_eq!(tab.effective_query_text(), "folder: (foo | bar)");

        tab.dupe_mode = DupeMode::Size;
        assert_eq!(tab.effective_query_text(), "folder: sizedupe: (foo | bar)");

        tab.raw_query = "   ".into();
        assert_eq!(tab.effective_query_text(), "folder: sizedupe:");
    }

    #[test]
    fn test_compute_split_layout_never_exceeds_width() {
        // Very narrow window at 200% DPI: must collapse preview safely instead of exceeding `w`
        let (list_r, split_r) = compute_split_layout(320, 680, 10, 520, 440);
        assert!(list_r <= 320);
        assert!(split_r <= 320);
        assert!(list_r <= split_r);

        // Normal window: 0 <= list_r < split_r < w
        let (list_r2, split_r2) = compute_split_layout(1220, 340, 5, 260, 220);
        assert!(list_r2 > 0 && list_r2 < split_r2 && split_r2 < 1220);
        assert_eq!(1220 - split_r2, 340);
    }

    #[test]
    fn test_adjusted_active_tab_after_close() {
        // Closing a tab before active_tab decrements active_tab to stay on the same tab
        assert_eq!(adjusted_active_tab_after_close(2, 0, 3), 1);
        assert_eq!(adjusted_active_tab_after_close(2, 1, 3), 1);
        // Closing a tab after active_tab preserves active_tab
        assert_eq!(adjusted_active_tab_after_close(1, 2, 3), 1);
        // Closing the last tab when it is active clamps to new_len - 1
        assert_eq!(adjusted_active_tab_after_close(2, 2, 2), 1);
    }

    #[test]
    fn test_word_delete_range_utf16_ascii_punctuation_and_cjk() {
        assert_eq!(word_delete_range_utf16("foo bar", 7), (4, 7));
        assert_eq!(word_delete_range_utf16("foo   ", 6), (0, 6));
        assert_eq!(word_delete_range_utf16("ext:rs", 6), (4, 6));
        assert_eq!(word_delete_range_utf16("ext:", 4), (3, 4));
        assert_eq!(word_delete_range_utf16(r"C:\Users\test", 13), (9, 13));
        assert_eq!(word_delete_range_utf16("你好 世界", 5), (3, 5));
        assert_eq!(word_delete_range_utf16("hi 🚀", 5), (3, 5));
        assert_eq!(word_delete_range_utf16("", 0), (0, 0));
        assert_eq!(word_delete_range_utf16("abc", 0), (0, 0));
    }

    #[test]
    fn test_check_bulk_selection_limit() {
        assert_eq!(check_bulk_selection_limit(0, MAX_BULK_OP_ITEMS), Ok(0));
        assert_eq!(
            check_bulk_selection_limit(MAX_BULK_OP_ITEMS, MAX_BULK_OP_ITEMS),
            Ok(MAX_BULK_OP_ITEMS)
        );
        assert_eq!(
            check_bulk_selection_limit(MAX_BULK_OP_ITEMS + 1, MAX_BULK_OP_ITEMS),
            Err(MAX_BULK_OP_ITEMS + 1)
        );
    }
}
