//! Native Fluent-themed Windows dialogs:
//! - Options / Settings (`Ctrl+P`) backed by `AppConfig` + HKCU startup + live exclusion push + folder/EFU import
//! - Bookmarks Manager (`Ctrl+B`)
//! - Advanced Search Query Builder (`Ctrl+Shift+F`)

use crate::backend::GuiBackend;
use crate::file_ops::{open_efu_dialog, pick_folder_dialog, read_hwnd_text};
use crate::shell::to_wide_null;
use crate::theme::ThemePalette;
use index_engine::{AppConfig, Bookmark, BuiltInFilter, SortColumn, SortOrder};
use std::ffi::c_void;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DeleteObject,
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FW_NORMAL, FillRect, HBRUSH, HDC, HFONT,
    SetBkColor, SetTextColor,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegSetValueExW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CreateWindowExW,
    DefWindowProcW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, ES_MULTILINE, ES_WANTRETURN,
    GetClientRect, GetMessageW, GetWindowLongPtrW, GWLP_USERDATA, HMENU, IDC_ARROW, LB_ADDSTRING,
    LB_DELETESTRING, LB_GETCURSEL, LoadCursorW, MB_ICONINFORMATION, MB_OK, MSG, MessageBoxW,
    RegisterClassExW, SW_SHOW, SendMessageW, SetWindowLongPtrW, ShowWindow, TranslateMessage,
    WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORLISTBOX,
    WM_CTLCOLORSTATIC, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_SETFONT, WNDCLASSEXW, WS_BORDER,
    WS_CAPTION, WS_CHILD, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{PCWSTR, w};

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "RustEverything";

pub fn is_run_at_startup() -> bool {
    let sub = to_wide_null(RUN_SUBKEY);
    let val = to_wide_null(RUN_VALUE_NAME);
    let mut size: u32 = 0;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            PCWSTR(val.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut size),
        )
        .is_ok()
    }
}

pub fn set_run_at_startup(enabled: bool) {
    let sub = to_wide_null(RUN_SUBKEY);
    let val = to_wide_null(RUN_VALUE_NAME);
    unsafe {
        let mut hkey = HKEY::default();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sub.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
        .is_err()
        {
            return;
        }
        if enabled {
            if let Ok(exe) = std::env::current_exe() {
                let cmd = format!(r#""{}""#, exe.display());
                let cmd_w = to_wide_null(&cmd);
                let bytes =
                    std::slice::from_raw_parts(cmd_w.as_ptr() as *const u8, cmd_w.len() * 2);
                let _ = RegSetValueExW(hkey, PCWSTR(val.as_ptr()), None, REG_SZ, Some(bytes));
            }
        } else {
            let _ = RegDeleteValueW(hkey, PCWSTR(val.as_ptr()));
        }
        let _ = RegCloseKey(hkey);
    }
}

// ============================================================================
// 1. Options / Settings Dialog (Ctrl+P)
// ============================================================================

const ID_OPT_STARTUP: usize = 4101;
const ID_OPT_TRAY: usize = 4102;
const ID_OPT_PINYIN: usize = 4103;
const ID_OPT_DARK: usize = 4104;
const ID_OPT_COL_EXT: usize = 4105;
const ID_OPT_COL_DC: usize = 4106;
const ID_OPT_COL_ATTR: usize = 4107;
const ID_OPT_EXCL: usize = 4108;
const ID_OPT_ADD_FOLDER: usize = 4109;
const ID_OPT_LOAD_EFU: usize = 4110;
const ID_OPT_SAVE: usize = 4111;
const ID_OPT_CANCEL: usize = 4112;

struct OptionsState<'a> {
    cfg: &'a mut AppConfig,
    backend: &'a GuiBackend,
    palette: ThemePalette,
    bg_brush: HBRUSH,
    input_brush: HBRUSH,
    chk_startup: HWND,
    chk_tray: HWND,
    chk_pinyin: HWND,
    chk_dark: HWND,
    chk_col_ext: HWND,
    chk_col_dc: HWND,
    chk_col_attr: HWND,
    edit_excl: HWND,
    done: bool,
    saved: bool,
}

/// Opens the native Options dialog (`Ctrl+P`). Returns `true` if user clicked Save.
pub fn show_options_dialog(
    parent: HWND,
    cfg: &mut AppConfig,
    backend: &GuiBackend,
    palette: ThemePalette,
) -> bool {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let cls = w!("RustEverythingOptionsDlg");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(options_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let dlg = CreateWindowExW(
            Default::default(),
            cls,
            w!("选项与索引设置 — rust-everything"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            240,
            160,
            560,
            490,
            Some(parent),
            None,
            Some(hinst.into()),
            None,
        )
        .expect("create options dlg");

        crate::theme::apply_window_theme(dlg, dlg, palette);
        let font = make_dlg_font();
        let bg_brush = CreateSolidBrush(palette.chrome_bg);
        let input_brush = CreateSolidBrush(palette.input_bg);

        let chk_startup = add_chk(dlg, hinst.into(), font, "开机自动启动 (HKCU Run)", ID_OPT_STARTUP, 18, 16, 260, 24, is_run_at_startup());
        let chk_tray = add_chk(dlg, hinst.into(), font, "关闭窗口时最小化到系统托盘", ID_OPT_TRAY, 18, 44, 260, 24, cfg.minimize_to_tray);
        let chk_pinyin = add_chk(dlg, hinst.into(), font, "默认开启中文拼音首字母/全拼搜索", ID_OPT_PINYIN, 18, 72, 280, 24, cfg.pinyin_enabled);
        let chk_dark = add_chk(dlg, hinst.into(), font, "使用暗黑模式 (Dark Fluent)", ID_OPT_DARK, 18, 100, 260, 24, palette.dark);

        add_lbl(dlg, hinst.into(), font, "额外显示列（也可在表头右键切换）：", 310, 16, 230, 22);
        let chk_col_ext = add_chk(dlg, hinst.into(), font, "扩展名 (Extension)", ID_OPT_COL_EXT, 310, 44, 210, 24, (cfg.extra_columns_mask & 1) != 0);
        let chk_col_dc = add_chk(dlg, hinst.into(), font, "创建时间 (Date Created)", ID_OPT_COL_DC, 310, 72, 210, 24, (cfg.extra_columns_mask & 2) != 0);
        let chk_col_attr = add_chk(dlg, hinst.into(), font, "文件属性 (Attributes)", ID_OPT_COL_ATTR, 310, 100, 210, 24, (cfg.extra_columns_mask & 4) != 0);

        add_lbl(dlg, hinst.into(), font, "排除路径片段（每行一条，实时生效，如 \\node_modules\\、\\.git\\）：", 18, 138, 510, 22);
        let excl_text = cfg.excluded_fragments.join("\r\n");
        let excl_w = to_wide_null(&excl_text);
        let edit_excl = CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            PCWSTR(excl_w.as_ptr()),
            WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | WS_TABSTOP
                | WS_VSCROLL
                | WINDOW_STYLE((ES_MULTILINE | ES_AUTOHSCROLL | ES_WANTRETURN) as u32),
            18,
            164,
            510,
            180,
            Some(dlg),
            Some(HMENU(ID_OPT_EXCL as *mut c_void)),
            Some(hinst.into()),
            None,
        )
        .unwrap();
        SendMessageW(edit_excl, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));

        add_btn(dlg, hinst.into(), font, "添加监控文件夹...", ID_OPT_ADD_FOLDER, 18, 360, 152, 32, false);
        add_btn(dlg, hinst.into(), font, "导入 .efu 文件列表...", ID_OPT_LOAD_EFU, 180, 360, 166, 32, false);

        add_btn(dlg, hinst.into(), font, "保存并应用", ID_OPT_SAVE, 332, 408, 100, 32, true);
        add_btn(dlg, hinst.into(), font, "取消", ID_OPT_CANCEL, 442, 408, 86, 32, false);

        let mut state = OptionsState {
            cfg,
            backend,
            palette,
            bg_brush,
            input_brush,
            chk_startup,
            chk_tray,
            chk_pinyin,
            chk_dark,
            chk_col_ext,
            chk_col_dc,
            chk_col_attr,
            edit_excl,
            done: false,
            saved: false,
        };
        let ptr = &mut state as *mut OptionsState<'_>;
        SetWindowLongPtrW(dlg, GWLP_USERDATA, ptr as isize);

        let _ = EnableWindow(parent, false);
        let _ = ShowWindow(dlg, SW_SHOW);
        let _ = SetFocus(Some(edit_excl));

        let mut msg = MSG::default();
        while !state.done && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_KEYDOWN && msg.wParam.0 == 0x1B {
                state.done = true;
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let saved = state.saved;
        let _ = EnableWindow(parent, true);
        let _ = DestroyWindow(dlg);
        let _ = SetFocus(Some(parent));
        let _ = DeleteObject(bg_brush.into());
        let _ = DeleteObject(input_brush.into());
        let _ = DeleteObject(font.into());
        saved
    }
}

unsafe extern "system" fn options_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut OptionsState<'_>;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *ptr };

    match msg {
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = HDC(wparam.0 as *mut c_void);
            unsafe {
                SetTextColor(hdc, st.palette.text_fg);
                SetBkColor(hdc, st.palette.chrome_bg);
            }
            LRESULT(st.bg_brush.0 as isize)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut c_void);
            unsafe {
                SetTextColor(hdc, st.palette.text_fg);
                SetBkColor(hdc, st.palette.input_bg);
            }
            LRESULT(st.input_brush.0 as isize)
        }
        WM_ERASEBKGND => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut rc);
                FillRect(hdc, &rc, st.bg_brush);
            }
            LRESULT(1)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            match id {
                ID_OPT_ADD_FOLDER => {
                    if let Some(folder) = pick_folder_dialog(hwnd) {
                        match st.backend.add_folder(&folder) {
                            Ok(m) => {
                                let p_str = folder.to_string_lossy().into_owned();
                                if !st.cfg.watched_folders.contains(&p_str) {
                                    st.cfg.watched_folders.push(p_str);
                                }
                                msg_box(hwnd, "已添加目录索引", &m);
                            }
                            Err(e) => msg_box(hwnd, "添加目录失败", &e),
                        }
                    }
                }
                ID_OPT_LOAD_EFU => {
                    if let Some(efu) = open_efu_dialog(hwnd) {
                        match st.backend.load_efu(&efu) {
                            Ok(m) => {
                                let p_str = efu.to_string_lossy().into_owned();
                                if !st.cfg.efu_files.contains(&p_str) {
                                    st.cfg.efu_files.push(p_str);
                                }
                                msg_box(hwnd, "已加载 EFU 文件列表", &m);
                            }
                            Err(e) => msg_box(hwnd, "加载 EFU 失败", &e),
                        }
                    }
                }
                ID_OPT_SAVE => {
                    let startup = is_checked(st.chk_startup);
                    set_run_at_startup(startup);
                    st.cfg.start_with_windows = startup;
                    st.cfg.minimize_to_tray = is_checked(st.chk_tray);
                    st.cfg.pinyin_enabled = is_checked(st.chk_pinyin);
                    st.cfg.dark_mode = Some(is_checked(st.chk_dark));
                    st.cfg.extra_columns_mask = u8::from(is_checked(st.chk_col_ext))
                        | (u8::from(is_checked(st.chk_col_dc)) << 1)
                        | (u8::from(is_checked(st.chk_col_attr)) << 2);

                    let raw = read_hwnd_text(st.edit_excl);
                    st.cfg.excluded_fragments = raw
                        .lines()
                        .map(str::trim)
                        .filter(|l| !l.is_empty())
                        .map(ToString::to_string)
                        .collect();
                    st.backend.set_exclusions(st.cfg.excluded_fragments.clone());
                    let _ = st.cfg.save_default();
                    st.saved = true;
                    st.done = true;
                }
                ID_OPT_CANCEL => st.done = true,
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            st.done = true;
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ============================================================================
// 2. Bookmarks Manager Dialog (Ctrl+B)
// ============================================================================

const ID_BM_LIST: usize = 4201;
const ID_BM_NAME: usize = 4202;
const ID_BM_ADD: usize = 4203;
const ID_BM_APPLY: usize = 4204;
const ID_BM_DEL: usize = 4205;
const ID_BM_CLOSE: usize = 4206;

struct BookmarksState<'a> {
    cfg: &'a mut AppConfig,
    cur_query: String,
    cur_filter: BuiltInFilter,
    cur_sort_col: SortColumn,
    cur_sort_order: SortOrder,
    palette: ThemePalette,
    bg_brush: HBRUSH,
    input_brush: HBRUSH,
    list_hwnd: HWND,
    name_hwnd: HWND,
    chosen: Option<Bookmark>,
    done: bool,
}

/// Opens the Bookmarks Manager dialog (`Ctrl+B`). Returns `Some(Bookmark)` when the user applies one.
#[allow(clippy::too_many_arguments)]
pub fn show_bookmarks_dialog(
    parent: HWND,
    cfg: &mut AppConfig,
    cur_query: &str,
    cur_filter: BuiltInFilter,
    cur_sort_col: SortColumn,
    cur_sort_order: SortOrder,
    palette: ThemePalette,
) -> Option<Bookmark> {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let cls = w!("RustEverythingBookmarksDlg");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(bookmarks_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let dlg = CreateWindowExW(
            Default::default(),
            cls,
            w!("书签管理 — rust-everything"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            260,
            180,
            520,
            390,
            Some(parent),
            None,
            Some(hinst.into()),
            None,
        )
        .expect("create bookmarks dlg");

        crate::theme::apply_window_theme(dlg, dlg, palette);
        let font = make_dlg_font();
        let bg_brush = CreateSolidBrush(palette.chrome_bg);
        let input_brush = CreateSolidBrush(palette.input_bg);

        add_lbl(dlg, hinst.into(), font, "已保存的搜索书签（双击或点「应用」切换）：", 16, 14, 470, 20);
        let list_hwnd = CreateWindowExW(
            Default::default(),
            w!("LISTBOX"),
            PCWSTR::null(),
            WS_CHILD
                | WS_VISIBLE
                | WS_BORDER
                | WS_VSCROLL
                | WS_TABSTOP
                | WINDOW_STYLE(0x0001), // LBS_NOTIFY
            16,
            38,
            474,
            210,
            Some(dlg),
            Some(HMENU(ID_BM_LIST as *mut c_void)),
            Some(hinst.into()),
            None,
        )
        .unwrap();
        SendMessageW(list_hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));

        for bm in &cfg.bookmarks {
            let line = format!(
                "{}   [{}]   {}",
                bm.name,
                BuiltInFilter::from_u8(bm.filter_id).label_zh(),
                bm.query
            );
            let lw = to_wide_null(&line);
            SendMessageW(list_hwnd, LB_ADDSTRING, None, Some(LPARAM(lw.as_ptr() as isize)));
        }

        add_lbl(dlg, hinst.into(), font, "将当前搜索存为新书签：", 16, 258, 220, 20);
        let def_name = if cur_query.trim().is_empty() {
            cur_filter.label_zh().to_string()
        } else {
            cur_query.trim().to_string()
        };
        let def_w = to_wide_null(&def_name);
        let name_hwnd = CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            PCWSTR(def_w.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            16,
            280,
            356,
            26,
            Some(dlg),
            Some(HMENU(ID_BM_NAME as *mut c_void)),
            Some(hinst.into()),
            None,
        )
        .unwrap();
        SendMessageW(name_hwnd, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));

        add_btn(dlg, hinst.into(), font, "保存当前", ID_BM_ADD, 382, 279, 108, 28, false);
        add_btn(dlg, hinst.into(), font, "应用选中", ID_BM_APPLY, 16, 316, 100, 30, true);
        add_btn(dlg, hinst.into(), font, "删除选中", ID_BM_DEL, 126, 316, 100, 30, false);
        add_btn(dlg, hinst.into(), font, "关闭", ID_BM_CLOSE, 404, 316, 86, 30, false);

        let mut state = BookmarksState {
            cfg,
            cur_query: cur_query.to_string(),
            cur_filter,
            cur_sort_col,
            cur_sort_order,
            palette,
            bg_brush,
            input_brush,
            list_hwnd,
            name_hwnd,
            chosen: None,
            done: false,
        };
        let ptr = &mut state as *mut BookmarksState<'_>;
        SetWindowLongPtrW(dlg, GWLP_USERDATA, ptr as isize);

        let _ = EnableWindow(parent, false);
        let _ = ShowWindow(dlg, SW_SHOW);
        let _ = SetFocus(Some(list_hwnd));

        let mut msg = MSG::default();
        while !state.done && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_KEYDOWN && msg.wParam.0 == 0x1B {
                state.done = true;
                break;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let chosen = state.chosen.take();
        let _ = EnableWindow(parent, true);
        let _ = DestroyWindow(dlg);
        let _ = SetFocus(Some(parent));
        let _ = DeleteObject(bg_brush.into());
        let _ = DeleteObject(input_brush.into());
        let _ = DeleteObject(font.into());
        chosen
    }
}

unsafe extern "system" fn bookmarks_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut BookmarksState<'_>;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *ptr };

    match msg {
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = HDC(wparam.0 as *mut c_void);
            unsafe {
                SetTextColor(hdc, st.palette.text_fg);
                SetBkColor(hdc, st.palette.chrome_bg);
            }
            LRESULT(st.bg_brush.0 as isize)
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let hdc = HDC(wparam.0 as *mut c_void);
            unsafe {
                SetTextColor(hdc, st.palette.text_fg);
                SetBkColor(hdc, st.palette.input_bg);
            }
            LRESULT(st.input_brush.0 as isize)
        }
        WM_ERASEBKGND => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut rc);
                FillRect(hdc, &rc, st.bg_brush);
            }
            LRESULT(1)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
            match id {
                ID_BM_ADD => {
                    let name = read_hwnd_text(st.name_hwnd).trim().to_string();
                    if !name.is_empty() {
                        let bm = Bookmark {
                            name: name.clone(),
                            query: st.cur_query.clone(),
                            filter_id: st.cur_filter as u8,
                            sort_col: st.cur_sort_col as u8,
                            sort_desc: st.cur_sort_order == SortOrder::Desc,
                        };
                        let line = format!(
                            "{}   [{}]   {}",
                            bm.name,
                            st.cur_filter.label_zh(),
                            bm.query
                        );
                        let lw = to_wide_null(&line);
                        unsafe {
                            SendMessageW(
                                st.list_hwnd,
                                LB_ADDSTRING,
                                None,
                                Some(LPARAM(lw.as_ptr() as isize)),
                            );
                        }
                        st.cfg.bookmarks.push(bm);
                        let _ = st.cfg.save_default();
                    }
                }
                ID_BM_APPLY => {
                    let sel = unsafe { SendMessageW(st.list_hwnd, LB_GETCURSEL, None, None).0 };
                    if sel >= 0
                        && let Some(bm) = st.cfg.bookmarks.get(sel as usize)
                    {
                        st.chosen = Some(bm.clone());
                        st.done = true;
                    }
                }
                ID_BM_LIST if code == 2 => {
                    // LBN_DBLCLK
                    let sel = unsafe { SendMessageW(st.list_hwnd, LB_GETCURSEL, None, None).0 };
                    if sel >= 0
                        && let Some(bm) = st.cfg.bookmarks.get(sel as usize)
                    {
                        st.chosen = Some(bm.clone());
                        st.done = true;
                    }
                }
                ID_BM_DEL => {
                    let sel = unsafe { SendMessageW(st.list_hwnd, LB_GETCURSEL, None, None).0 };
                    if sel >= 0 && (sel as usize) < st.cfg.bookmarks.len() {
                        st.cfg.bookmarks.remove(sel as usize);
                        unsafe {
                            SendMessageW(st.list_hwnd, LB_DELETESTRING, Some(WPARAM(sel as usize)), None);
                        }
                        let _ = st.cfg.save_default();
                    }
                }
                ID_BM_CLOSE => st.done = true,
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            st.done = true;
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ============================================================================
// 3. Advanced Search Builder Dialog (Ctrl+Shift+F)
// ============================================================================

const ID_ADV_OK: usize = 4301;
const ID_ADV_CANCEL: usize = 4302;

struct AdvSearchState {
    palette: ThemePalette,
    bg_brush: HBRUSH,
    input_brush: HBRUSH,
    e_all: HWND,
    e_exact: HWND,
    e_not: HWND,
    e_ext: HWND,
    e_size: HWND,
    e_date: HWND,
    e_content: HWND,
    chk_folder: HWND,
    chk_dupe: HWND,
    result_query: Option<String>,
    done: bool,
}

/// Opens the structured Advanced Search Builder (`Ctrl+Shift+F`) and returns the synthesized query.
pub fn show_advanced_search_dialog(parent: HWND, palette: ThemePalette) -> Option<String> {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let cls = w!("RustEverythingAdvSearchDlg");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(adv_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let dlg = CreateWindowExW(
            Default::default(),
            cls,
            w!("高级搜索 — rust-everything"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            260,
            160,
            520,
            395,
            Some(parent),
            None,
            Some(hinst.into()),
            None,
        )
        .expect("create adv search dlg");

        crate::theme::apply_window_theme(dlg, dlg, palette);
        let font = make_dlg_font();
        let bg_brush = CreateSolidBrush(palette.chrome_bg);
        let input_brush = CreateSolidBrush(palette.input_bg);

        let e_all = add_labeled_edit(dlg, hinst.into(), font, "包含全部关键词：", 16, 18);
        let e_exact = add_labeled_edit(dlg, hinst.into(), font, "精确短语：", 16, 54);
        let e_not = add_labeled_edit(dlg, hinst.into(), font, "排除以下关键词：", 16, 90);
        let e_ext = add_labeled_edit(dlg, hinst.into(), font, "扩展名 (如 rs;md)：", 16, 126);
        let e_size = add_labeled_edit(dlg, hinst.into(), font, "文件大小 (如 >10mb)：", 16, 162);
        let e_date = add_labeled_edit(dlg, hinst.into(), font, "修改日期 (如 today)：", 16, 198);
        let e_content = add_labeled_edit(dlg, hinst.into(), font, "包含文件内容：", 16, 234);

        let chk_folder = add_chk(dlg, hinst.into(), font, "仅匹配文件夹 (folder:)", 0, 16, 274, 210, 24, false);
        let chk_dupe = add_chk(dlg, hinst.into(), font, "仅显示重复文件名 (dupe:)", 0, 240, 274, 230, 24, false);

        add_btn(dlg, hinst.into(), font, "立即搜索", ID_ADV_OK, 296, 314, 96, 30, true);
        add_btn(dlg, hinst.into(), font, "取消", ID_ADV_CANCEL, 402, 314, 86, 30, false);

        let mut state = AdvSearchState {
            palette,
            bg_brush,
            input_brush,
            e_all,
            e_exact,
            e_not,
            e_ext,
            e_size,
            e_date,
            e_content,
            chk_folder,
            chk_dupe,
            result_query: None,
            done: false,
        };
        let ptr = &mut state as *mut AdvSearchState;
        SetWindowLongPtrW(dlg, GWLP_USERDATA, ptr as isize);

        let _ = EnableWindow(parent, false);
        let _ = ShowWindow(dlg, SW_SHOW);
        let _ = SetFocus(Some(e_all));

        let mut msg = MSG::default();
        while !state.done && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == WM_KEYDOWN {
                if msg.wParam.0 == 0x1B {
                    state.done = true;
                    break;
                }
                if msg.wParam.0 == 0x0D {
                    SendMessageW(dlg, WM_COMMAND, Some(WPARAM(ID_ADV_OK)), None);
                    continue;
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let out = state.result_query.take();
        let _ = EnableWindow(parent, true);
        let _ = DestroyWindow(dlg);
        let _ = SetFocus(Some(parent));
        let _ = DeleteObject(bg_brush.into());
        let _ = DeleteObject(input_brush.into());
        let _ = DeleteObject(font.into());
        out
    }
}

unsafe extern "system" fn adv_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut AdvSearchState;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let st = unsafe { &mut *ptr };

    match msg {
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            let hdc = HDC(wparam.0 as *mut c_void);
            unsafe {
                SetTextColor(hdc, st.palette.text_fg);
                SetBkColor(hdc, st.palette.chrome_bg);
            }
            LRESULT(st.bg_brush.0 as isize)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut c_void);
            unsafe {
                SetTextColor(hdc, st.palette.text_fg);
                SetBkColor(hdc, st.palette.input_bg);
            }
            LRESULT(st.input_brush.0 as isize)
        }
        WM_ERASEBKGND => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let mut rc = RECT::default();
            unsafe {
                let _ = GetClientRect(hwnd, &mut rc);
                FillRect(hdc, &rc, st.bg_brush);
            }
            LRESULT(1)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if id == ID_ADV_OK {
                let mut parts: Vec<String> = Vec::new();
                let all = read_hwnd_text(st.e_all);
                if !all.trim().is_empty() {
                    parts.push(all.trim().to_string());
                }
                let exact = read_hwnd_text(st.e_exact);
                if !exact.trim().is_empty() {
                    parts.push(format!("\"{}\"", exact.trim()));
                }
                let not_s = read_hwnd_text(st.e_not);
                for w in not_s.split_whitespace() {
                    parts.push(format!("!{w}"));
                }
                let ext = read_hwnd_text(st.e_ext);
                if !ext.trim().is_empty() {
                    parts.push(format!("ext:{}", ext.trim().trim_start_matches('.')));
                }
                let sz = read_hwnd_text(st.e_size);
                if !sz.trim().is_empty() {
                    parts.push(format!("size:{}", sz.trim()));
                }
                let dm = read_hwnd_text(st.e_date);
                if !dm.trim().is_empty() {
                    parts.push(format!("dm:{}", dm.trim()));
                }
                let content = read_hwnd_text(st.e_content);
                if !content.trim().is_empty() {
                    let ct = content.trim();
                    if ct.contains(' ') {
                        parts.push(format!("content:\"{ct}\""));
                    } else {
                        parts.push(format!("content:{ct}"));
                    }
                }
                if is_checked(st.chk_folder) {
                    parts.push("folder:".into());
                }
                if is_checked(st.chk_dupe) {
                    parts.push("dupe:".into());
                }
                st.result_query = Some(parts.join(" "));
                st.done = true;
            } else if id == ID_ADV_CANCEL {
                st.done = true;
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            st.done = true;
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ============================================================================
// Shared Win32 dialog control helpers
// ============================================================================

unsafe fn make_dlg_font() -> HFONT {
    unsafe {
        CreateFontW(
            -14,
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
            w!("Microsoft YaHei UI"),
        )
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn add_lbl(
    parent: HWND,
    hinst: HINSTANCE,
    font: HFONT,
    text: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
) {
    let tw = to_wide_null(text);
    unsafe {
        let c = CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            PCWSTR(tw.as_ptr()),
            WS_CHILD | WS_VISIBLE,
            x,
            y,
            w,
            h,
            Some(parent),
            None,
            Some(hinst),
            None,
        )
        .unwrap();
        SendMessageW(c, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    }
}

unsafe fn add_labeled_edit(
    parent: HWND,
    hinst: HINSTANCE,
    font: HFONT,
    label: &str,
    x: i32,
    y: i32,
) -> HWND {
    unsafe {
        add_lbl(parent, hinst, font, label, x, y + 3, 154, 22);
        let e = CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            x + 158,
            y,
            316,
            26,
            Some(parent),
            None,
            Some(hinst),
            None,
        )
        .unwrap();
        SendMessageW(e, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        e
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn add_chk(
    parent: HWND,
    hinst: HINSTANCE,
    font: HFONT,
    label: &str,
    id: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    checked: bool,
) -> HWND {
    let tw = to_wide_null(label);
    unsafe {
        let c = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            PCWSTR(tw.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
            x,
            y,
            w,
            h,
            Some(parent),
            if id != 0 {
                Some(HMENU(id as *mut c_void))
            } else {
                None
            },
            Some(hinst),
            None,
        )
        .unwrap();
        SendMessageW(c, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        SendMessageW(c, BM_SETCHECK, Some(WPARAM(usize::from(checked))), None);
        c
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn add_btn(
    parent: HWND,
    hinst: HINSTANCE,
    font: HFONT,
    label: &str,
    id: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    default: bool,
) {
    let tw = to_wide_null(label);
    let st = if default { BS_DEFPUSHBUTTON } else { BS_PUSHBUTTON };
    unsafe {
        let c = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            PCWSTR(tw.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(st as u32),
            x,
            y,
            w,
            h,
            Some(parent),
            Some(HMENU(id as *mut c_void)),
            Some(hinst),
            None,
        )
        .unwrap();
        SendMessageW(c, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    }
}

fn is_checked(hwnd: HWND) -> bool {
    unsafe { SendMessageW(hwnd, BM_GETCHECK, None, None).0 != 0 }
}

fn msg_box(hwnd: HWND, title: &str, body: &str) {
    let t = to_wide_null(title);
    let b = to_wide_null(body);
    unsafe {
        MessageBoxW(
            Some(hwnd),
            PCWSTR(b.as_ptr()),
            PCWSTR(t.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}
