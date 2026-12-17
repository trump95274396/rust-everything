#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod shell;
mod theme;

use crate::backend::{
    ActiveResults, GuiBackend, QueryParams, WM_APP_INDEX_READY, WM_APP_SEARCH_DONE,
};
use crate::shell::{
    IconCache, copy_files_to_clipboard, copy_text_to_clipboard, launch_elevated, open_path,
    reveal_in_explorer, show_explorer_context_menu, start_file_drag, system_small_image_list,
    to_wide_null,
};
use crate::theme::{ThemeBrushes, ThemePalette, apply_window_theme, detect_system_dark_mode};
use index_engine::{SortColumn, SortOrder, format_filetime};
use std::ffi::c_void;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CreateFontW, DEFAULT_CHARSET, DeleteObject, FONT_CLIP_PRECISION,
    FONT_OUTPUT_PRECISION, FW_NORMAL, FillRect, HFONT, InvalidateRect, SetBkColor, SetTextColor,
    UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::UI::Controls::{
    CDDS_ITEMPREPAINT, CDDS_PREPAINT, CDDS_SUBITEM, CDRF_NEWFONT, CDRF_NOTIFYITEMDRAW,
    CDRF_NOTIFYSUBITEMDRAW, HDF_SORTDOWN, HDF_SORTUP, HDITEMW, HDI_FORMAT, HDM_GETITEMW,
    HDM_SETITEMW, HEADER_CONTROL_FORMAT_FLAGS, ICC_LISTVIEW_CLASSES, ICC_STANDARD_CLASSES,
    INITCOMMONCONTROLSEX, InitCommonControlsEx, LIST_VIEW_ITEM_STATE_FLAGS, LVCFMT_LEFT,
    LVCFMT_RIGHT, LVCF_FMT, LVCF_SUBITEM, LVCF_TEXT, LVCF_WIDTH, LVCOLUMNW, LVCOLUMNW_FORMAT,
    LVIF_IMAGE, LVIF_TEXT, LVIS_FOCUSED, LVIS_SELECTED, LVM_GETHEADER, LVM_GETNEXTITEM,
    LVM_INSERTCOLUMNW, LVM_SETBKCOLOR, LVM_SETEXTENDEDLISTVIEWSTYLE, LVM_SETIMAGELIST,
    LVM_SETITEMCOUNT, LVM_SETITEMSTATE, LVM_SETTEXTBKCOLOR, LVM_SETTEXTCOLOR, LVN_BEGINDRAG,
    LVN_COLUMNCLICK, LVN_GETDISPINFOW, LVN_ITEMACTIVATE, LVN_KEYDOWN, LVS_EX_DOUBLEBUFFER,
    LVS_EX_FULLROWSELECT, LVS_EX_HEADERDRAGDROP, LVS_OWNERDATA, LVS_REPORT, LVS_SHOWSELALWAYS,
    LVSICF_NOINVALIDATEALL, LVSICF_NOSCROLL, LVSIL_SMALL, LVNI_SELECTED, NM_CUSTOMDRAW, NM_RCLICK,
    NMLISTVIEW, NMLVCUSTOMDRAW, NMLVDISPINFOW, NMLVKEYDOWN, NMHDR, SB_SETTEXTW, STATUSCLASSNAMEW,
    WC_LISTVIEWW,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, MOD_ALT, MOD_CONTROL, RegisterHotKey, SetFocus, UnregisterHotKey, VK_C, VK_CONTROL,
    VK_D, VK_DOWN, VK_ESCAPE, VK_F, VK_F5, VK_L, VK_RETURN, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CW_USEDEFAULT, CheckMenuItem, CreateMenu, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyMenu, DispatchMessageW, EN_CHANGE, ES_AUTOHSCROLL, GetClientRect,
    GetCursorPos, GetMessageW, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW,
    GWLP_USERDATA, HMENU, IDC_ARROW, IDI_APPLICATION, LoadCursorW, LoadIconW, MB_ICONINFORMATION,
    MB_OK, MF_BYCOMMAND, MF_CHECKED, MF_POPUP, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG,
    PostQuitMessage, RegisterClassExW, SW_HIDE, SW_RESTORE, SW_SHOW, SendMessageW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowTextW, ShowWindow, TPM_BOTTOMALIGN,
    TPM_LEFTALIGN, TrackPopupMenu, TranslateMessage, WM_APP, WM_CLOSE, WM_COMMAND, WM_CREATE,
    WM_CTLCOLOREDIT, WM_DESTROY, WM_DPICHANGED, WM_ERASEBKGND, WM_HOTKEY, WM_NOTIFY, WM_SETFONT,
    WM_SIZE, WNDCLASSEXW, WS_BORDER, WS_CHILD, WS_CLIPSIBLINGS, WS_EX_CLIENTEDGE,
    WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{PCWSTR, PWSTR, w};

const ID_EDIT_SEARCH: usize = 1001;
const ID_LISTVIEW: usize = 1002;
const ID_STATUSBAR: usize = 1003;

const IDM_FILE_OPEN: usize = 2001;
const IDM_FILE_REVEAL: usize = 2002;
const IDM_FILE_COPY_PATH: usize = 2003;
const IDM_FILE_COPY_FILE: usize = 2004;
const IDM_FILE_RESCAN: usize = 2005;
const IDM_FILE_EXIT: usize = 2006;

const IDM_SEARCH_PINYIN: usize = 2101;
const IDM_SEARCH_FILES_ONLY: usize = 2102;
const IDM_SEARCH_FOLDERS_ONLY: usize = 2103;
const IDM_SEARCH_DUPES: usize = 2104;
const IDM_SEARCH_HELP: usize = 2105;

const IDM_VIEW_DARK: usize = 2201;
const IDM_VIEW_STATS: usize = 2202;

const IDM_SVC_RECONNECT: usize = 2301;
const IDM_SVC_ELEVATE: usize = 2302;

const IDM_TRAY_SHOW: usize = 2401;
const IDM_TRAY_EXIT: usize = 2402;

const WM_APP_TRAY: u32 = WM_APP + 10;
const HOTKEY_TOGGLE_ID: i32 = 1;

struct AppState {
    hwnd: HWND,
    edit_hwnd: HWND,
    list_hwnd: HWND,
    status_hwnd: HWND,
    menu: HMENU,
    font: HFONT,
    palette: ThemePalette,
    brushes: ThemeBrushes,
    icons: IconCache,
    backend: GuiBackend,
    results: ActiveResults,
    sort_col: SortColumn,
    sort_order: SortOrder,
    pinyin_enabled: bool,
    force_exit: bool,
    /// Persistent scratch buffer for `LVN_GETDISPINFOW` (valid until next callback).
    disp_buf: Vec<u16>,
    /// Current UI DPI (default 96).
    dpi: u32,
}

impl AppState {
    fn scale(&self, px: i32) -> i32 {
        (px * self.dpi as i32) / 96
    }

    fn current_query_text(&self) -> String {
        // SAFETY: Reads UTF-16 text from owned Edit control.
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

    fn set_query_text(&self, text: &str) {
        let w = to_wide_null(text);
        // SAFETY: Updates Edit control text.
        unsafe {
            let _ = SetWindowTextW(self.edit_hwnd, PCWSTR(w.as_ptr()));
        }
    }

    fn trigger_search(&self) {
        let text = self.current_query_text();
        self.backend.request_search(QueryParams {
            text,
            sort_col: self.sort_col,
            sort_order: self.sort_order,
            pinyin_enabled: self.pinyin_enabled,
        });
    }

    fn update_layout(&self) {
        let mut rc = RECT::default();
        // SAFETY: Queries client area of owned main window and positions child controls cleanly.
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
            let w = (rc.right - rc.left).max(100);
            let h = (rc.bottom - rc.top).max(100);
            let pad = self.scale(6);
            let edit_h = self.scale(28);
            let status_h = self.scale(24);
            let list_y = pad + edit_h + pad;
            let list_h = (h - list_y - status_h).max(40);

            let _ = windows::Win32::UI::WindowsAndMessaging::MoveWindow(
                self.edit_hwnd,
                pad,
                pad,
                w - pad * 2,
                edit_h,
                true,
            );
            let _ = windows::Win32::UI::WindowsAndMessaging::MoveWindow(
                self.list_hwnd,
                0,
                list_y,
                w,
                list_h,
                true,
            );
            let _ = windows::Win32::UI::WindowsAndMessaging::MoveWindow(
                self.status_hwnd,
                0,
                h - status_h,
                w,
                status_h,
                true,
            );
        }
    }

    fn apply_theme(&mut self, dark: bool) {
        self.palette = ThemePalette::for_mode(dark);
        self.brushes = ThemeBrushes::new(self.palette);
        apply_window_theme(self.hwnd, self.list_hwnd, dark);

        // SAFETY: Configures ListView background & foreground colors and refreshes menu check state.
        unsafe {
            SendMessageW(
                self.list_hwnd,
                LVM_SETBKCOLOR,
                None,
                Some(LPARAM(self.palette.list_bg.0 as isize)),
            );
            SendMessageW(
                self.list_hwnd,
                LVM_SETTEXTBKCOLOR,
                None,
                Some(LPARAM(self.palette.list_bg.0 as isize)),
            );
            SendMessageW(
                self.list_hwnd,
                LVM_SETTEXTCOLOR,
                None,
                Some(LPARAM(self.palette.text_fg.0 as isize)),
            );
            let flag = if dark { MF_CHECKED } else { MF_UNCHECKED };
            let _ = CheckMenuItem(self.menu, IDM_VIEW_DARK as u32, (MF_BYCOMMAND | flag).0);
            let _ = InvalidateRect(Some(self.hwnd), None, true);
            let _ = InvalidateRect(Some(self.edit_hwnd), None, true);
            let _ = InvalidateRect(Some(self.list_hwnd), None, true);
        }
    }

    fn update_status_bar(&self) {
        let mode_label = self.backend.mode_info().label();
        let total_idx = self.backend.total_indexed_entries();
        let py_tag = if self.pinyin_enabled { "拼音:开" } else { "拼音:关" };
        let status = format!(
            "  {} 个匹配 / 共 {} 个对象  |  {:.2} ms  |  {}  |  {}  |  快捷键: Ctrl+Alt+F",
            self.results.total_matches,
            total_idx,
            self.results.elapsed_us as f64 / 1000.0,
            py_tag,
            mode_label
        );
        let wide = to_wide_null(&status);
        // SAFETY: Sets text on pane 0 of owned status bar.
        unsafe {
            SendMessageW(
                self.status_hwnd,
                SB_SETTEXTW,
                Some(WPARAM(0)),
                Some(LPARAM(wide.as_ptr() as isize)),
            );
        }
    }

    fn update_header_sort_arrows(&self) {
        // SAFETY: Updates ListView column header sort chevron (`HDF_SORTUP` / `HDF_SORTDOWN`).
        unsafe {
            let hdr_raw = SendMessageW(self.list_hwnd, LVM_GETHEADER, None, None).0;
            if hdr_raw == 0 {
                return;
            }
            let hdr = HWND(hdr_raw as *mut c_void);
            for col in 0..4i32 {
                let mut hdi = HDITEMW {
                    mask: HDI_FORMAT,
                    ..Default::default()
                };
                if SendMessageW(
                    hdr,
                    HDM_GETITEMW,
                    Some(WPARAM(col as usize)),
                    Some(LPARAM(&mut hdi as *mut HDITEMW as isize)),
                )
                .0 != 0
                {
                    let mut fmt = hdi.fmt.0 & !(HDF_SORTUP.0 | HDF_SORTDOWN.0);
                    if col == self.sort_col as i32 {
                        fmt |= if self.sort_order == SortOrder::Asc {
                            HDF_SORTUP.0
                        } else {
                            HDF_SORTDOWN.0
                        };
                    }
                    hdi.fmt = HEADER_CONTROL_FORMAT_FLAGS(fmt);
                    SendMessageW(
                        hdr,
                        HDM_SETITEMW,
                        Some(WPARAM(col as usize)),
                        Some(LPARAM(&hdi as *const HDITEMW as isize)),
                    );
                }
            }
        }
    }

    fn selected_indices(&self) -> Vec<usize> {
        let mut out = Vec::new();
        let mut idx: isize = -1;
        // SAFETY: Iterates selected rows in virtual ListView via `LVM_GETNEXTITEM`.
        unsafe {
            loop {
                let next = SendMessageW(
                    self.list_hwnd,
                    LVM_GETNEXTITEM,
                    Some(WPARAM(idx as usize)),
                    Some(LPARAM(LVNI_SELECTED as isize)),
                )
                .0;
                if next < 0 {
                    break;
                }
                out.push(next as usize);
                idx = next;
                if out.len() >= 1024 {
                    break;
                }
            }
        }
        out
    }

    fn selected_paths(&mut self) -> Vec<String> {
        let indices = self.selected_indices();
        let mut paths = Vec::with_capacity(indices.len());
        for idx in indices {
            if let Some(row) = self.backend.get_row(&mut self.results, idx) {
                paths.push(row.full_path);
            }
        }
        paths
    }

    fn first_selected_path(&mut self) -> Option<String> {
        let idx = *self.selected_indices().first()?;
        self.backend
            .get_row(&mut self.results, idx)
            .map(|r| r.full_path)
    }

    fn toggle_sort(&mut self, col: SortColumn) {
        if self.sort_col == col {
            self.sort_order = match self.sort_order {
                SortOrder::Asc => SortOrder::Desc,
                SortOrder::Desc => SortOrder::Asc,
            };
        } else {
            self.sort_col = col;
            self.sort_order = match col {
                SortColumn::Size | SortColumn::DateModified => SortOrder::Desc,
                _ => SortOrder::Asc,
            };
        }
        self.update_header_sort_arrows();
        self.trigger_search();
    }

    fn recreate_font(&mut self) {
        // SAFETY: Replaces owned GDI font scaled cleanly for current monitor DPI.
        unsafe {
            if !self.font.is_invalid() {
                let _ = DeleteObject(self.font.into());
            }
            let height = -self.scale(15);
            self.font = CreateFontW(
                height,
                0,
                0,
                0,
                FW_NORMAL.0 as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                FONT_OUTPUT_PRECISION(0),
                FONT_CLIP_PRECISION(0),
                CLEARTYPE_QUALITY,
                0,
                w!("Segoe UI"),
            );
            let wp = Some(WPARAM(self.font.0 as usize));
            let lp = Some(LPARAM(1));
            SendMessageW(self.edit_hwnd, WM_SETFONT, wp, lp);
            SendMessageW(self.list_hwnd, WM_SETFONT, wp, lp);
            SendMessageW(self.status_hwnd, WM_SETFONT, wp, lp);
        }
    }
}

impl Drop for AppState {
    fn drop(&mut self) {
        self.backend.shutdown();
        // SAFETY: Releases owned font, global hotkey, and tray icon.
        unsafe {
            let _ = UnregisterHotKey(Some(self.hwnd), HOTKEY_TOGGLE_ID);
            remove_tray_icon(self.hwnd);
            if !self.font.is_invalid() {
                let _ = DeleteObject(self.font.into());
            }
        }
    }
}

fn main() {
    // SAFETY: Initializes OLE (needed for Shell Drag & Drop + IContextMenu) and Common Controls v6.
    unsafe {
        let _ = OleInitialize(None);
        let icc = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_LISTVIEW_CLASSES | ICC_STANDARD_CLASSES,
        };
        let _ = InitCommonControlsEx(&icc);

        let hinstance = GetModuleHandleW(None).unwrap();
        let class_name = w!("RustEverythingMainWindow");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: LoadIconW(None, IDI_APPLICATION).unwrap_or_default(),
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let menu = build_main_menu();
        let hwnd = CreateWindowExW(
            Default::default(),
            class_name,
            w!("rust-everything — 极速本地文件搜索"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1160,
            720,
            None,
            Some(menu),
            Some(hinstance.into()),
            Some(menu.0),
        )
        .expect("CreateWindowExW failed");

        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if !handle_global_key_accel(hwnd, &msg) {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        OleUninitialize();
    }
}

/// Intercepts common Everything keyboard shortcuts across Search Edit and ListView.
unsafe fn handle_global_key_accel(main_hwnd: HWND, msg: &MSG) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN;
    if msg.message != WM_KEYDOWN {
        return false;
    }
    let ptr = unsafe { GetWindowLongPtrW(main_hwnd, GWLP_USERDATA) } as *mut AppState;
    if ptr.is_null() {
        return false;
    }
    let state = unsafe { &mut *ptr };
    let vk = msg.wParam.0 as u16;
    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;

    if ctrl && (vk == VK_F.0 || vk == VK_L.0) {
        unsafe {
            let _ = SetFocus(Some(state.edit_hwnd));
            // Select all text in search edit.
            SendMessageW(state.edit_hwnd, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
        }
        return true;
    }
    if ctrl && vk == VK_D.0 {
        let next = !state.palette.dark;
        state.apply_theme(next);
        return true;
    }
    if vk == VK_F5.0 {
        state.backend.request_rescan();
        return true;
    }

    if msg.hwnd == state.edit_hwnd {
        if vk == VK_DOWN.0 {
            unsafe {
                let _ = SetFocus(Some(state.list_hwnd));
                select_row(state.list_hwnd, 0);
            }
            return true;
        }
        if vk == VK_RETURN.0 {
            if let Some(row) = state.backend.get_row(&mut state.results, 0) {
                if ctrl {
                    reveal_in_explorer(&row.full_path);
                } else {
                    open_path(main_hwnd, &row.full_path);
                }
            }
            return true;
        }
        if vk == VK_ESCAPE.0 {
            if !state.current_query_text().is_empty() {
                state.set_query_text("");
            } else {
                unsafe {
                    let _ = ShowWindow(main_hwnd, SW_HIDE);
                }
            }
            return true;
        }
    } else if msg.hwnd == state.list_hwnd {
        if vk == VK_ESCAPE.0 {
            unsafe {
                let _ = SetFocus(Some(state.edit_hwnd));
            }
            return true;
        }
        if ctrl && shift && vk == VK_C.0 {
            let paths = state.selected_paths();
            if !paths.is_empty() {
                copy_text_to_clipboard(main_hwnd, &paths.join("\r\n"));
            }
            return true;
        }
        if ctrl && vk == VK_C.0 {
            let paths = state.selected_paths();
            if !paths.is_empty() {
                copy_files_to_clipboard(main_hwnd, &paths);
            }
            return true;
        }
        if ctrl && vk == VK_RETURN.0 {
            if let Some(p) = state.first_selected_path() {
                reveal_in_explorer(&p);
            }
            return true;
        }
    }

    false
}

unsafe fn select_row(list_hwnd: HWND, idx: usize) {
    use windows::Win32::UI::Controls::LVITEMW;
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

unsafe fn build_main_menu() -> HMENU {
    unsafe {
        let menu = CreateMenu().unwrap();

        let file_menu = CreatePopupMenu().unwrap();
        let _ = AppendMenuW(file_menu, MF_STRING, IDM_FILE_OPEN, w!("打开\tEnter"));
        let _ = AppendMenuW(
            file_menu,
            MF_STRING,
            IDM_FILE_REVEAL,
            w!("打开所在文件夹\tCtrl+Enter"),
        );
        let _ = AppendMenuW(file_menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(
            file_menu,
            MF_STRING,
            IDM_FILE_COPY_PATH,
            w!("复制完整路径\tCtrl+Shift+C"),
        );
        let _ = AppendMenuW(
            file_menu,
            MF_STRING,
            IDM_FILE_COPY_FILE,
            w!("复制文件\tCtrl+C"),
        );
        let _ = AppendMenuW(file_menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(file_menu, MF_STRING, IDM_FILE_RESCAN, w!("重新扫描索引\tF5"));
        let _ = AppendMenuW(file_menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(file_menu, MF_STRING, IDM_FILE_EXIT, w!("退出(&X)"));
        let _ = AppendMenuW(menu, MF_POPUP, file_menu.0 as usize, w!("文件(&F)"));

        let search_menu = CreatePopupMenu().unwrap();
        let _ = AppendMenuW(
            search_menu,
            MF_STRING | MF_CHECKED,
            IDM_SEARCH_PINYIN,
            w!("启用中文拼音/首字母搜索"),
        );
        let _ = AppendMenuW(search_menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(search_menu, MF_STRING, IDM_SEARCH_FILES_ONLY, w!("仅显示文件 (file:)"));
        let _ = AppendMenuW(
            search_menu,
            MF_STRING,
            IDM_SEARCH_FOLDERS_ONLY,
            w!("仅显示文件夹 (folder:)"),
        );
        let _ = AppendMenuW(
            search_menu,
            MF_STRING,
            IDM_SEARCH_DUPES,
            w!("查找重复文件名 (dupe:)"),
        );
        let _ = AppendMenuW(search_menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(search_menu, MF_STRING, IDM_SEARCH_HELP, w!("搜索语法速查..."));
        let _ = AppendMenuW(menu, MF_POPUP, search_menu.0 as usize, w!("搜索(&S)"));

        let view_menu = CreatePopupMenu().unwrap();
        let _ = AppendMenuW(view_menu, MF_STRING, IDM_VIEW_DARK, w!("暗黑模式\tCtrl+D"));
        let _ = AppendMenuW(view_menu, MF_STRING, IDM_VIEW_STATS, w!("索引与内存统计..."));
        let _ = AppendMenuW(menu, MF_POPUP, view_menu.0 as usize, w!("视图(&V)"));

        let svc_menu = CreatePopupMenu().unwrap();
        let _ = AppendMenuW(svc_menu, MF_STRING, IDM_SVC_RECONNECT, w!("重新连接后台服务"));
        let _ = AppendMenuW(
            svc_menu,
            MF_STRING,
            IDM_SVC_ELEVATE,
            w!("以管理员身份重启（直读全盘 NTFS）"),
        );
        let _ = AppendMenuW(menu, MF_POPUP, svc_menu.0 as usize, w!("服务(&T)"));

        menu
    }
}

unsafe fn add_tray_icon(hwnd: HWND) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: unsafe { LoadIconW(None, IDI_APPLICATION).unwrap_or_default() },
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
            let cs = &*(lparam.0 as *const windows::Win32::UI::WindowsAndMessaging::CREATESTRUCTW);
            let menu = HMENU(cs.lpCreateParams);
            let hinst = GetModuleHandleW(None).unwrap();

            let edit_hwnd = CreateWindowExW(
                WS_EX_CLIENTEDGE,
                w!("EDIT"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WS_BORDER | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                0,
                0,
                100,
                28,
                Some(hwnd),
                Some(HMENU(ID_EDIT_SEARCH as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .expect("create search edit");

            let list_hwnd = CreateWindowExW(
                Default::default(),
                WC_LISTVIEWW,
                PCWSTR::null(),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_TABSTOP
                    | WS_CLIPSIBLINGS
                    | windows::Win32::UI::WindowsAndMessaging::WINDOW_STYLE(
                        LVS_REPORT | LVS_OWNERDATA | LVS_SHOWSELALWAYS,
                    ),
                0,
                36,
                100,
                100,
                Some(hwnd),
                Some(HMENU(ID_LISTVIEW as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .expect("create virtual listview");

            let status_hwnd = CreateWindowExW(
                Default::default(),
                STATUSCLASSNAMEW,
                w!("  正在启动索引引擎..."),
                WS_CHILD | WS_VISIBLE,
                0,
                0,
                0,
                0,
                Some(hwnd),
                Some(HMENU(ID_STATUSBAR as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .expect("create statusbar");

            // Extended ListView styles + System Small Icon ImageList + 4 columns.
            let ex_style = LVS_EX_DOUBLEBUFFER | LVS_EX_FULLROWSELECT | LVS_EX_HEADERDRAGDROP;
            SendMessageW(
                list_hwnd,
                LVM_SETEXTENDEDLISTVIEWSTYLE,
                Some(WPARAM(ex_style as usize)),
                Some(LPARAM(ex_style as isize)),
            );

            let himl = system_small_image_list();
            if !himl.is_invalid() {
                SendMessageW(
                    list_hwnd,
                    LVM_SETIMAGELIST,
                    Some(WPARAM(LVSIL_SMALL as usize)),
                    Some(LPARAM(himl.0)),
                );
            }

            let columns: [(&str, i32, LVCOLUMNW_FORMAT); 4] = [
                ("名称", 320, LVCFMT_LEFT),
                ("路径", 520, LVCFMT_LEFT),
                ("大小", 110, LVCFMT_RIGHT),
                ("修改时间", 160, LVCFMT_LEFT),
            ];
            for (idx, (title, width, fmt)) in columns.iter().enumerate() {
                let mut w_title = to_wide_null(title);
                let col = LVCOLUMNW {
                    mask: LVCF_TEXT | LVCF_WIDTH | LVCF_FMT | LVCF_SUBITEM,
                    fmt: *fmt,
                    cx: *width,
                    pszText: PWSTR(w_title.as_mut_ptr()),
                    iSubItem: idx as i32,
                    ..Default::default()
                };
                SendMessageW(
                    list_hwnd,
                    LVM_INSERTCOLUMNW,
                    Some(WPARAM(idx)),
                    Some(LPARAM(&col as *const LVCOLUMNW as isize)),
                );
            }

            // Placeholder cue banner in Search Edit (`EM_SETCUEBANNER = 0x1501`).
            let cue = to_wide_null("输入关键词、ext:rs、size:>10mb、dm:today、regex:... 或拼音首字母");
            SendMessageW(edit_hwnd, 0x1501, Some(WPARAM(1)), Some(LPARAM(cue.as_ptr() as isize)));

            let dark = detect_system_dark_mode();
            let palette = ThemePalette::for_mode(dark);
            let brushes = ThemeBrushes::new(palette);
            let backend = GuiBackend::start(hwnd);

            let mut state = Box::new(AppState {
                hwnd,
                edit_hwnd,
                list_hwnd,
                status_hwnd,
                menu,
                font: HFONT::default(),
                palette,
                brushes,
                icons: IconCache::new(),
                backend,
                results: ActiveResults::default(),
                sort_col: SortColumn::Name,
                sort_order: SortOrder::Asc,
                pinyin_enabled: true,
                force_exit: false,
                disp_buf: Vec::with_capacity(512),
                dpi: GetDpiForWindow(hwnd).max(96),
            });

            state.recreate_font();
            state.apply_theme(dark);
            state.update_header_sort_arrows();
            state.update_layout();
            add_tray_icon(hwnd);
            let _ = RegisterHotKey(
                Some(hwnd),
                HOTKEY_TOGGLE_ID,
                MOD_CONTROL | MOD_ALT,
                VK_F.0 as u32,
            );
            let _ = SetFocus(Some(edit_hwnd));

            SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(state) as isize);
            LRESULT(0)
        },

        WM_SIZE => {
            if let Some(state) = get_state(hwnd) {
                state.update_layout();
            }
            LRESULT(0)
        }

        WM_DPICHANGED => {
            if let Some(state) = get_state(hwnd) {
                state.dpi = (wparam.0 & 0xFFFF) as u32;
                state.recreate_font();
                state.update_layout();
            }
            LRESULT(0)
        }

        WM_ERASEBKGND => {
            if let Some(state) = get_state(hwnd) {
                let hdc = windows::Win32::Graphics::Gdi::HDC(wparam.0 as *mut c_void);
                let mut rc = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                    FillRect(hdc, &rc, state.brushes.window_bg);
                }
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        WM_CTLCOLOREDIT => {
            if let Some(state) = get_state(hwnd) {
                let hdc = windows::Win32::Graphics::Gdi::HDC(wparam.0 as *mut c_void);
                unsafe {
                    SetTextColor(hdc, state.palette.text_fg);
                    SetBkColor(hdc, state.palette.edit_bg);
                }
                return LRESULT(state.brushes.edit_bg.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        WM_APP_INDEX_READY => {
            if let Some(state) = get_state(hwnd) {
                state.update_status_bar();
                state.trigger_search();
            }
            LRESULT(0)
        }

        WM_APP_SEARCH_DONE => {
            if let Some(state) = get_state(hwnd) {
                state.results = state.backend.take_results();
                unsafe {
                    SendMessageW(
                        state.list_hwnd,
                        LVM_SETITEMCOUNT,
                        Some(WPARAM(state.results.total_matches)),
                        Some(LPARAM((LVSICF_NOINVALIDATEALL | LVSICF_NOSCROLL) as isize)),
                    );
                    let _ = InvalidateRect(Some(state.list_hwnd), None, false);
                }
                state.update_status_bar();
            }
            LRESULT(0)
        }

        WM_HOTKEY => {
            if wparam.0 as i32 == HOTKEY_TOGGLE_ID
                && let Some(state) = get_state(hwnd)
            {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = ShowWindow(hwnd, SW_SHOW);
                    let _ = SetForegroundWindow(hwnd);
                    let _ = SetFocus(Some(state.edit_hwnd));
                    SendMessageW(state.edit_hwnd, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
                }
            }
            LRESULT(0)
        }

        WM_APP_TRAY => {
            let mouse_msg = (lparam.0 & 0xFFFF) as u32;
            use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONUP, WM_RBUTTONUP};
            if mouse_msg == WM_LBUTTONUP {
                if let Some(state) = get_state(hwnd) {
                    unsafe {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = ShowWindow(hwnd, SW_SHOW);
                        let _ = SetForegroundWindow(hwnd);
                        let _ = SetFocus(Some(state.edit_hwnd));
                    }
                }
            } else if mouse_msg == WM_RBUTTONUP {
                unsafe {
                    if let Ok(popup) = CreatePopupMenu() {
                        let _ = AppendMenuW(popup, MF_STRING, IDM_TRAY_SHOW, w!("显示主窗口"));
                        let _ = AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null());
                        let _ = AppendMenuW(popup, MF_STRING, IDM_TRAY_EXIT, w!("退出"));
                        let mut pt = POINT::default();
                        let _ = GetCursorPos(&mut pt);
                        let _ = SetForegroundWindow(hwnd);
                        let _ = TrackPopupMenu(
                            popup,
                            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
                            pt.x,
                            pt.y,
                            None,
                            hwnd,
                            None,
                        );
                        let _ = DestroyMenu(popup);
                    }
                }
            }
            LRESULT(0)
        }

        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
            if let Some(state) = get_state(hwnd) {
                if id == ID_EDIT_SEARCH && code == EN_CHANGE {
                    state.trigger_search();
                    return LRESULT(0);
                }
                match id {
                    IDM_FILE_OPEN => {
                        if let Some(p) = state.first_selected_path() {
                            open_path(hwnd, &p);
                        }
                    }
                    IDM_FILE_REVEAL => {
                        if let Some(p) = state.first_selected_path() {
                            reveal_in_explorer(&p);
                        }
                    }
                    IDM_FILE_COPY_PATH => {
                        let paths = state.selected_paths();
                        if !paths.is_empty() {
                            copy_text_to_clipboard(hwnd, &paths.join("\r\n"));
                        }
                    }
                    IDM_FILE_COPY_FILE => {
                        let paths = state.selected_paths();
                        if !paths.is_empty() {
                            copy_files_to_clipboard(hwnd, &paths);
                        }
                    }
                    IDM_FILE_RESCAN | IDM_SVC_RECONNECT => {
                        state.backend.request_rescan();
                    }
                    IDM_FILE_EXIT | IDM_TRAY_EXIT => {
                        state.force_exit = true;
                        unsafe {
                            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(hwnd);
                        }
                    }
                    IDM_TRAY_SHOW => unsafe {
                        let _ = ShowWindow(hwnd, SW_RESTORE);
                        let _ = ShowWindow(hwnd, SW_SHOW);
                        let _ = SetForegroundWindow(hwnd);
                        let _ = SetFocus(Some(state.edit_hwnd));
                    },
                    IDM_SEARCH_PINYIN => {
                        state.pinyin_enabled = !state.pinyin_enabled;
                        let flag = if state.pinyin_enabled {
                            MF_CHECKED
                        } else {
                            MF_UNCHECKED
                        };
                        unsafe {
                            let _ = CheckMenuItem(
                                state.menu,
                                IDM_SEARCH_PINYIN as u32,
                                (MF_BYCOMMAND | flag).0,
                            );
                        }
                        state.trigger_search();
                    }
                    IDM_SEARCH_FILES_ONLY => state.set_query_text("file: "),
                    IDM_SEARCH_FOLDERS_ONLY => state.set_query_text("folder: "),
                    IDM_SEARCH_DUPES => state.set_query_text("dupe: "),
                    IDM_SEARCH_HELP => {
                        show_info_box(
                            hwnd,
                            "搜索语法速查",
                            "• 空格：逻辑与（如 `cargo toml`）\n\
                             • | ：逻辑或（如 `ext:rs | ext:toml`），支持括号 `(...)`\n\
                             • ! ：逻辑非（如 `ext:rs !target`）\n\
                             • 通配符：`*`、`?`（如 `app-*.exe`）\n\
                             • 正则：`regex:^2026.*\\.pdf$`\n\
                             • 修饰符：`path:`、`case:`、`ww:`（全词）、`exact:`、`parent:`\n\
                             • 类型：`file:`、`folder:`、`ext:rs;md;toml`、`dupe:`\n\
                             • 大小：`size:>10mb`、`size:1kb..5mb`、`size:empty/huge`\n\
                             • 时间：`dm:today`、`dm:last7days`、`dm:2026-01-01..2026-12-31`\n\
                             • 拼音：开启拼音后直接输首字母/全拼（如 `xmgh` 匹配“项目规划”）",
                        );
                    }
                    IDM_VIEW_DARK => {
                        let next = !state.palette.dark;
                        state.apply_theme(next);
                    }
                    IDM_VIEW_STATS => {
                        let text = state.backend.diagnostics_summary();
                        show_info_box(hwnd, "索引与内存统计", &text);
                    }
                    IDM_SVC_ELEVATE => {
                        if let Ok(exe) = std::env::current_exe() {
                            launch_elevated(hwnd, &exe.to_string_lossy(), "");
                        }
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }

        WM_NOTIFY => {
            if let Some(state) = get_state(hwnd) {
                let hdr = unsafe { &*(lparam.0 as *const NMHDR) };
                if hdr.idFrom == ID_LISTVIEW {
                    match hdr.code {
                        LVN_GETDISPINFOW => {
                            let disp = unsafe { &mut *(lparam.0 as *mut NMLVDISPINFOW) };
                            let row_idx = disp.item.iItem as usize;
                            let sub = disp.item.iSubItem;
                            if let Some(row) = state.backend.get_row(&mut state.results, row_idx) {
                                if sub == 0 && (disp.item.mask.0 & LVIF_IMAGE.0) != 0 {
                                    disp.item.iImage = state.icons.icon_for(&row.name, row.is_dir);
                                }
                                if (disp.item.mask.0 & LVIF_TEXT.0) != 0 {
                                    let text = match sub {
                                        0 => row.name,
                                        1 => row.parent_path,
                                        2 => {
                                            if row.is_dir {
                                                String::new()
                                            } else {
                                                format_size(row.size)
                                            }
                                        }
                                        3 => format_filetime(row.mtime, 8 * 3600),
                                        _ => String::new(),
                                    };
                                    state.disp_buf.clear();
                                    state.disp_buf.extend(text.encode_utf16());
                                    state.disp_buf.push(0);
                                    disp.item.pszText = PWSTR(state.disp_buf.as_mut_ptr());
                                }
                            }
                            return LRESULT(0);
                        }
                        LVN_COLUMNCLICK => {
                            let nmlv = unsafe { &*(lparam.0 as *const NMLISTVIEW) };
                            state.toggle_sort(SortColumn::from_u8(nmlv.iSubItem as u8));
                            return LRESULT(0);
                        }
                        LVN_ITEMACTIVATE => {
                            if let Some(p) = state.first_selected_path() {
                                open_path(hwnd, &p);
                            }
                            return LRESULT(0);
                        }
                        LVN_KEYDOWN => {
                            let kd = unsafe { &*(lparam.0 as *const NMLVKEYDOWN) };
                            if kd.wVKey == VK_RETURN.0
                                && let Some(p) = state.first_selected_path()
                            {
                                open_path(hwnd, &p);
                            }
                            return LRESULT(0);
                        }
                        LVN_BEGINDRAG => {
                            let nmlv = unsafe { &*(lparam.0 as *const NMLISTVIEW) };
                            if let Some(row) =
                                state.backend.get_row(&mut state.results, nmlv.iItem as usize)
                            {
                                start_file_drag(hwnd, &row.full_path);
                            }
                            return LRESULT(0);
                        }
                        NM_RCLICK => {
                            if let Some(p) = state.first_selected_path() {
                                let mut pt = POINT::default();
                                unsafe {
                                    let _ = GetCursorPos(&mut pt);
                                }
                                show_explorer_context_menu(hwnd, &p, pt);
                            }
                            return LRESULT(0);
                        }
                        NM_CUSTOMDRAW => {
                            let cd = unsafe { &mut *(lparam.0 as *mut NMLVCUSTOMDRAW) };
                            if cd.nmcd.dwDrawStage == CDDS_PREPAINT {
                                return LRESULT(CDRF_NOTIFYITEMDRAW as isize);
                            }
                            if cd.nmcd.dwDrawStage == CDDS_ITEMPREPAINT {
                                return LRESULT(CDRF_NOTIFYSUBITEMDRAW as isize);
                            }
                            if cd.nmcd.dwDrawStage.0 == (CDDS_ITEMPREPAINT.0 | CDDS_SUBITEM.0) {
                                let row_idx = cd.nmcd.dwItemSpec;
                                cd.clrTextBk = if row_idx.is_multiple_of(2) {
                                    state.palette.list_bg
                                } else {
                                    state.palette.stripe_bg
                                };
                                if cd.iSubItem == 0 {
                                    cd.clrText = state.palette.text_fg;
                                    if let Some(row) =
                                        state.backend.get_row(&mut state.results, row_idx)
                                    {
                                        if row.is_dir {
                                            cd.clrText = state.palette.accent_fg;
                                        } else if !state.results.highlight_terms.is_empty() {
                                            let low = row.name.to_lowercase();
                                            if state
                                                .results
                                                .highlight_terms
                                                .iter()
                                                .any(|t| low.contains(t))
                                            {
                                                cd.clrText = state.palette.text_fg;
                                            }
                                        }
                                    }
                                } else {
                                    cd.clrText = state.palette.muted_fg;
                                }
                                let _ = COLORREF(0);
                                return LRESULT(CDRF_NEWFONT as isize);
                            }
                        }
                        _ => {}
                    }
                }
            }
            LRESULT(0)
        }

        WM_CLOSE => {
            if let Some(state) = get_state(hwnd)
                && !state.force_exit
            {
                // Minimize to system tray cleanly (just like Everything!). Exit via File->Exit or Tray->Exit.
                unsafe {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        WM_DESTROY => {
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *mut AppState;
            if !ptr.is_null() {
                // SAFETY: Reclaims owned `AppState` allocated in `WM_CREATE`.
                drop(unsafe { Box::from_raw(ptr) });
            }
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }

        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn get_state<'a>(hwnd: HWND) -> Option<&'a mut AppState> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut AppState;
    if ptr.is_null() {
        None
    } else {
        // SAFETY: Pointer stays valid from `WM_CREATE` until `WM_DESTROY` on the single UI thread.
        Some(unsafe { &mut *ptr })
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
