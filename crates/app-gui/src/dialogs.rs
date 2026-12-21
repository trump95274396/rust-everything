//! Native Fluent-themed Windows dialogs:
//! - Options / Settings (`Ctrl+P`) with staged edits committed only on Save
//! - Bookmarks Manager (`Ctrl+B`)
//! - Advanced Search Query Builder (`Ctrl+Shift+F`)

use crate::file_ops::{open_efu_dialog, pick_folder_dialog, read_hwnd_text};
use crate::shell::to_wide_null;
use crate::theme::ThemePalette;
use index_engine::{AppConfig, Bookmark, BuiltInFilter, SortColumn, SortOrder};
use std::cell::RefCell;
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;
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
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetKeyState, SetFocus, VK_A, VK_CONTROL, VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CreateWindowExW,
    DefWindowProcW, DestroyWindow, DispatchMessageW, ES_AUTOHSCROLL, ES_MULTILINE, ES_WANTRETURN,
    GWLP_USERDATA, GetClassNameW, GetClientRect, GetMessageW, GetWindowLongPtrW, GetWindowRect,
    HMENU, IDC_ARROW, IDCANCEL, IDOK, IsDialogMessageW, LB_ADDSTRING, LB_DELETESTRING,
    LB_GETCURSEL, LoadCursorW, MB_ICONINFORMATION, MB_OK, MSG, MessageBoxW, PostQuitMessage,
    RegisterClassExW, SW_SHOW, SendMessageW, SetWindowLongPtrW, SetWindowTextW, ShowWindow,
    TranslateMessage, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLOREDIT,
    WM_CTLCOLORLISTBOX, WM_CTLCOLORSTATIC, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_SETFONT,
    WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE, WS_VSCROLL,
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
// 1. Options / Settings Dialog (Ctrl+P) — owned staging, committed only on Save
// ============================================================================

const ID_OPT_SAVE: usize = IDOK.0 as usize;
const ID_OPT_CANCEL: usize = IDCANCEL.0 as usize;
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
const ID_OPT_SOURCES_LIST: usize = 4111;
const ID_OPT_REMOVE_SOURCE: usize = 4112;

/// Committed output of the Options dialog (returned only when the user clicks Save).
pub struct OptionsResult {
    pub config: AppConfig,
    pub added_folders: Vec<PathBuf>,
    pub added_efus: Vec<PathBuf>,
    pub removed_folders: Vec<PathBuf>,
    pub removed_efus: Vec<PathBuf>,
    pub startup_enabled: bool,
}

struct OptionsState {
    cfg: AppConfig,
    staged_folders: Vec<PathBuf>,
    staged_efus: Vec<PathBuf>,
    removed_folders: Vec<PathBuf>,
    removed_efus: Vec<PathBuf>,
    /// `(is_folder, path_string)` aligned 1:1 with `list_sources` rows.
    source_items: Vec<(bool, String)>,
    palette: ThemePalette,
    bg_brush: HBRUSH,
    input_brush: HBRUSH,
    font: HFONT,
    chk_startup: HWND,
    chk_tray: HWND,
    chk_pinyin: HWND,
    chk_dark: HWND,
    chk_col_ext: HWND,
    chk_col_dc: HWND,
    chk_col_attr: HWND,
    edit_excl: HWND,
    list_sources: HWND,
    lbl_staged: HWND,
    result: Option<OptionsResult>,
    done: bool,
}

impl OptionsState {
    fn format_summary(&self) -> String {
        format!(
            "已配置：{} 个目录（+{} / -{}）、{} 个 EFU（+{} / -{}），点击「保存并应用」生效",
            self.cfg.watched_folders.len(),
            self.staged_folders.len(),
            self.removed_folders.len(),
            self.cfg.efu_files.len(),
            self.staged_efus.len(),
            self.removed_efus.len(),
        )
    }

    fn update_summary_label(&self) {
        let w = to_wide_null(&self.format_summary());
        unsafe {
            let _ = SetWindowTextW(self.lbl_staged, PCWSTR(w.as_ptr()));
        }
    }

    fn append_source_row(&mut self, is_folder: bool, path: &str) {
        let label = if is_folder {
            format!("[目录] {path}")
        } else {
            format!("[EFU] {path}")
        };
        let lw = to_wide_null(&label);
        unsafe {
            SendMessageW(
                self.list_sources,
                LB_ADDSTRING,
                None,
                Some(LPARAM(lw.as_ptr() as isize)),
            );
        }
        self.source_items.push((is_folder, path.to_string()));
    }
}

impl Drop for OptionsState {
    fn drop(&mut self) {
        unsafe {
            if !self.bg_brush.is_invalid() {
                let _ = DeleteObject(self.bg_brush.into());
            }
            if !self.input_brush.is_invalid() {
                let _ = DeleteObject(self.input_brush.into());
            }
            if !self.font.is_invalid() {
                let _ = DeleteObject(self.font.into());
            }
        }
    }
}

/// Opens the native Options dialog (`Ctrl+P`). Returns `Some(OptionsResult)` only when user clicks Save.
pub fn show_options_dialog(
    parent: HWND,
    initial_cfg: AppConfig,
    palette: ThemePalette,
) -> Option<OptionsResult> {
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let dpi = GetDpiForWindow(parent).max(96) as i32;
        let sc = |px: i32| (px * dpi) / 96;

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

        let w_px = sc(560);
        let h_px = sc(605);
        let (x_px, y_px) = centered_over(parent, w_px, h_px);

        let dlg = CreateWindowExW(
            Default::default(),
            cls,
            w!("选项与索引设置 — rust-everything"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x_px,
            y_px,
            w_px,
            h_px,
            Some(parent),
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;

        crate::theme::apply_window_theme(dlg, dlg, palette);
        let font = make_dlg_font(dpi);
        let bg_brush = CreateSolidBrush(palette.chrome_bg);
        let input_brush = CreateSolidBrush(palette.input_bg);

        let state_rc = Rc::new(RefCell::new(OptionsState {
            cfg: initial_cfg.clone(),
            staged_folders: Vec::new(),
            staged_efus: Vec::new(),
            removed_folders: Vec::new(),
            removed_efus: Vec::new(),
            source_items: Vec::new(),
            palette,
            bg_brush,
            input_brush,
            font,
            chk_startup: HWND::default(),
            chk_tray: HWND::default(),
            chk_pinyin: HWND::default(),
            chk_dark: HWND::default(),
            chk_col_ext: HWND::default(),
            chk_col_dc: HWND::default(),
            chk_col_attr: HWND::default(),
            edit_excl: HWND::default(),
            list_sources: HWND::default(),
            lbl_staged: HWND::default(),
            result: None,
            done: false,
        }));

        let build_ok = (|| -> Option<()> {
            let chk_startup = add_chk(
                dlg,
                hinst.into(),
                font,
                "开机自动启动 (HKCU Run)",
                ID_OPT_STARTUP,
                sc(18),
                sc(16),
                sc(260),
                sc(24),
                is_run_at_startup(),
            )?;
            let chk_tray = add_chk(
                dlg,
                hinst.into(),
                font,
                "关闭窗口时最小化到系统托盘",
                ID_OPT_TRAY,
                sc(18),
                sc(44),
                sc(260),
                sc(24),
                initial_cfg.minimize_to_tray,
            )?;
            let chk_pinyin = add_chk(
                dlg,
                hinst.into(),
                font,
                "默认开启中文拼音首字母/全拼搜索",
                ID_OPT_PINYIN,
                sc(18),
                sc(72),
                sc(280),
                sc(24),
                initial_cfg.pinyin_enabled,
            )?;
            let chk_dark = add_chk(
                dlg,
                hinst.into(),
                font,
                "使用暗黑模式 (Dark Fluent)",
                ID_OPT_DARK,
                sc(18),
                sc(100),
                sc(260),
                sc(24),
                palette.dark,
            )?;

            add_lbl(
                dlg,
                hinst.into(),
                font,
                "额外显示列（也可在表头右键切换）：",
                sc(310),
                sc(16),
                sc(230),
                sc(22),
            );
            let chk_col_ext = add_chk(
                dlg,
                hinst.into(),
                font,
                "扩展名 (Extension)",
                ID_OPT_COL_EXT,
                sc(310),
                sc(44),
                sc(210),
                sc(24),
                (initial_cfg.extra_columns_mask & 1) != 0,
            )?;
            let chk_col_dc = add_chk(
                dlg,
                hinst.into(),
                font,
                "创建时间 (Date Created)",
                ID_OPT_COL_DC,
                sc(310),
                sc(72),
                sc(210),
                sc(24),
                (initial_cfg.extra_columns_mask & 2) != 0,
            )?;
            let chk_col_attr = add_chk(
                dlg,
                hinst.into(),
                font,
                "文件属性 (Attributes)",
                ID_OPT_COL_ATTR,
                sc(310),
                sc(100),
                sc(210),
                sc(24),
                (initial_cfg.extra_columns_mask & 4) != 0,
            )?;

            add_lbl(
                dlg,
                hinst.into(),
                font,
                "排除路径片段（每行一条，保存后生效，如 \\node_modules\\、\\.git\\）：",
                sc(18),
                sc(138),
                sc(510),
                sc(22),
            );
            let excl_text = initial_cfg.excluded_fragments.join("\r\n");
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
                sc(18),
                sc(164),
                sc(510),
                sc(104),
                Some(dlg),
                Some(HMENU(ID_OPT_EXCL as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .ok()?;
            SendMessageW(
                edit_excl,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );

            add_lbl(
                dlg,
                hinst.into(),
                font,
                "已挂载的监控文件夹与离线 EFU 列表：",
                sc(18),
                sc(278),
                sc(510),
                sc(22),
            );
            let list_sources = CreateWindowExW(
                Default::default(),
                w!("LISTBOX"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | WS_VSCROLL | WINDOW_STYLE(0x0001),
                sc(18),
                sc(302),
                sc(510),
                sc(126),
                Some(dlg),
                Some(HMENU(ID_OPT_SOURCES_LIST as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .ok()?;
            SendMessageW(
                list_sources,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );

            add_btn(
                dlg,
                hinst.into(),
                font,
                "添加监控文件夹...",
                ID_OPT_ADD_FOLDER,
                sc(18),
                sc(440),
                sc(152),
                sc(32),
                false,
            )?;
            add_btn(
                dlg,
                hinst.into(),
                font,
                "导入 .efu 文件列表...",
                ID_OPT_LOAD_EFU,
                sc(180),
                sc(440),
                sc(166),
                sc(32),
                false,
            )?;
            add_btn(
                dlg,
                hinst.into(),
                font,
                "移除选中源",
                ID_OPT_REMOVE_SOURCE,
                sc(356),
                sc(440),
                sc(172),
                sc(32),
                false,
            )?;

            let summary = format!(
                "已配置：{} 个目录、{} 个 EFU（点击「保存并应用」生效）",
                initial_cfg.watched_folders.len(),
                initial_cfg.efu_files.len()
            );
            let lbl_staged = add_lbl(
                dlg,
                hinst.into(),
                font,
                &summary,
                sc(18),
                sc(482),
                sc(510),
                sc(22),
            )?;

            add_btn(
                dlg,
                hinst.into(),
                font,
                "保存并应用",
                ID_OPT_SAVE,
                sc(332),
                sc(514),
                sc(100),
                sc(32),
                true,
            )?;
            add_btn(
                dlg,
                hinst.into(),
                font,
                "取消",
                ID_OPT_CANCEL,
                sc(442),
                sc(514),
                sc(86),
                sc(32),
                false,
            )?;

            let mut st = state_rc.borrow_mut();
            st.chk_startup = chk_startup;
            st.chk_tray = chk_tray;
            st.chk_pinyin = chk_pinyin;
            st.chk_dark = chk_dark;
            st.chk_col_ext = chk_col_ext;
            st.chk_col_dc = chk_col_dc;
            st.chk_col_attr = chk_col_attr;
            st.edit_excl = edit_excl;
            st.list_sources = list_sources;
            st.lbl_staged = lbl_staged;
            for f in initial_cfg.watched_folders.iter() {
                st.append_source_row(true, f);
            }
            for e in initial_cfg.efu_files.iter() {
                st.append_source_row(false, e);
            }
            Some(())
        })();

        if build_ok.is_none() {
            let _ = DestroyWindow(dlg);
            return None;
        }

        let raw_ptr = Rc::into_raw(Rc::clone(&state_rc));
        SetWindowLongPtrW(dlg, GWLP_USERDATA, raw_ptr as isize);

        let focus_hwnd = state_rc.borrow().edit_excl;
        let _ = EnableWindow(parent, false);
        let _ = ShowWindow(dlg, SW_SHOW);
        let _ = SetFocus(Some(focus_hwnd));

        run_modal_loop(dlg, || state_rc.borrow().done);

        let result = state_rc.borrow_mut().result.take();
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        let _ = EnableWindow(parent, true);
        let _ = DestroyWindow(dlg);
        let _ = SetFocus(Some(parent));
        drop(Rc::from_raw(raw_ptr));
        result
    }
}

fn clone_options_rc(hwnd: HWND) -> Option<Rc<RefCell<OptionsState>>> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<OptionsState>;
    if ptr.is_null() {
        None
    } else {
        unsafe {
            Rc::increment_strong_count(ptr);
            Some(Rc::from_raw(ptr))
        }
    }
}

unsafe extern "system" fn options_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(state_rc) = clone_options_rc(hwnd) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };

    match msg {
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            if let Ok(st) = state_rc.try_borrow() {
                let hdc = HDC(wparam.0 as *mut c_void);
                unsafe {
                    SetTextColor(hdc, st.palette.text_fg);
                    SetBkColor(hdc, st.palette.chrome_bg);
                }
                return LRESULT(st.bg_brush.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            if let Ok(st) = state_rc.try_borrow() {
                let hdc = HDC(wparam.0 as *mut c_void);
                unsafe {
                    SetTextColor(hdc, st.palette.text_fg);
                    SetBkColor(hdc, st.palette.input_bg);
                }
                return LRESULT(st.input_brush.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_ERASEBKGND => {
            if let Ok(st) = state_rc.try_borrow() {
                let hdc = HDC(wparam.0 as *mut c_void);
                let mut rc = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                    FillRect(hdc, &rc, st.bg_brush);
                }
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            match id {
                ID_OPT_ADD_FOLDER => {
                    // No RefCell borrow is held across `pick_folder_dialog` or `msg_box`!
                    if let Some(folder) = pick_folder_dialog(hwnd) {
                        if let Ok(mut st) = state_rc.try_borrow_mut() {
                            let p_str = folder.to_string_lossy().into_owned();
                            st.removed_folders
                                .retain(|p| !p.to_string_lossy().eq_ignore_ascii_case(&p_str));
                            if !st
                                .cfg
                                .watched_folders
                                .iter()
                                .any(|p| p.eq_ignore_ascii_case(&p_str))
                            {
                                st.cfg.watched_folders.push(p_str.clone());
                                st.append_source_row(true, &p_str);
                            }
                            if !st.staged_folders.contains(&folder) {
                                st.staged_folders.push(folder.clone());
                            }
                            st.update_summary_label();
                        }
                        msg_box(
                            hwnd,
                            "已暂存监控目录",
                            &format!(
                                "已加入待应用列表：\n{}\n\n点击「保存并应用」后将在后台开始扫描索引。",
                                folder.display()
                            ),
                        );
                    }
                }
                ID_OPT_LOAD_EFU => {
                    // No RefCell borrow is held across `open_efu_dialog` or `msg_box`!
                    if let Some(efu) = open_efu_dialog(hwnd) {
                        if let Ok(mut st) = state_rc.try_borrow_mut() {
                            let p_str = efu.to_string_lossy().into_owned();
                            st.removed_efus
                                .retain(|p| !p.to_string_lossy().eq_ignore_ascii_case(&p_str));
                            if !st
                                .cfg
                                .efu_files
                                .iter()
                                .any(|p| p.eq_ignore_ascii_case(&p_str))
                            {
                                st.cfg.efu_files.push(p_str.clone());
                                st.append_source_row(false, &p_str);
                            }
                            if !st.staged_efus.contains(&efu) {
                                st.staged_efus.push(efu.clone());
                            }
                            st.update_summary_label();
                        }
                        msg_box(
                            hwnd,
                            "已暂存 EFU 文件列表",
                            &format!(
                                "已加入待应用列表：\n{}\n\n点击「保存并应用」后将在后台加载。",
                                efu.display()
                            ),
                        );
                    }
                }
                ID_OPT_REMOVE_SOURCE => {
                    if let Ok(mut st) = state_rc.try_borrow_mut() {
                        let sel = unsafe { SendMessageW(st.list_sources, LB_GETCURSEL, None, None).0 };
                        if sel >= 0 && (sel as usize) < st.source_items.len() {
                            let idx = sel as usize;
                            let (is_folder, path_str) = st.source_items.remove(idx);
                            unsafe {
                                SendMessageW(st.list_sources, LB_DELETESTRING, Some(WPARAM(idx)), None);
                            }
                            let path_buf = PathBuf::from(&path_str);
                            if is_folder {
                                st.cfg
                                    .watched_folders
                                    .retain(|p| !p.eq_ignore_ascii_case(&path_str));
                                let was_staged = st
                                    .staged_folders
                                    .iter()
                                    .position(|p| p.to_string_lossy().eq_ignore_ascii_case(&path_str));
                                if let Some(sp) = was_staged {
                                    st.staged_folders.remove(sp);
                                } else if !st
                                    .removed_folders
                                    .iter()
                                    .any(|p| p.to_string_lossy().eq_ignore_ascii_case(&path_str))
                                {
                                    st.removed_folders.push(path_buf);
                                }
                            } else {
                                st.cfg
                                    .efu_files
                                    .retain(|p| !p.eq_ignore_ascii_case(&path_str));
                                let was_staged = st
                                    .staged_efus
                                    .iter()
                                    .position(|p| p.to_string_lossy().eq_ignore_ascii_case(&path_str));
                                if let Some(sp) = was_staged {
                                    st.staged_efus.remove(sp);
                                } else if !st
                                    .removed_efus
                                    .iter()
                                    .any(|p| p.to_string_lossy().eq_ignore_ascii_case(&path_str))
                                {
                                    st.removed_efus.push(path_buf);
                                }
                            }
                            st.update_summary_label();
                        }
                    }
                }
                ID_OPT_SAVE => {
                    if let Ok(mut st) = state_rc.try_borrow_mut() {
                        let startup = is_checked(st.chk_startup);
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

                        let config = st.cfg.clone();
                        let added_folders = std::mem::take(&mut st.staged_folders);
                        let added_efus = std::mem::take(&mut st.staged_efus);
                        let removed_folders = std::mem::take(&mut st.removed_folders);
                        let removed_efus = std::mem::take(&mut st.removed_efus);
                        st.result = Some(OptionsResult {
                            config,
                            added_folders,
                            added_efus,
                            removed_folders,
                            removed_efus,
                            startup_enabled: startup,
                        });
                        st.done = true;
                    }
                }
                ID_OPT_CANCEL => {
                    if let Ok(mut st) = state_rc.try_borrow_mut() {
                        st.done = true;
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            if let Ok(mut st) = state_rc.try_borrow_mut() {
                st.done = true;
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ============================================================================
// 2. Bookmarks Manager Dialog (Ctrl+B) — owned state, zero &mut AppConfig UAF
// ============================================================================

const ID_BM_APPLY: usize = IDOK.0 as usize;
const ID_BM_CLOSE: usize = IDCANCEL.0 as usize;
const ID_BM_LIST: usize = 4201;
const ID_BM_NAME: usize = 4202;
const ID_BM_ADD: usize = 4203;
const ID_BM_DEL: usize = 4205;

pub struct BookmarksResult {
    pub bookmarks: Vec<Bookmark>,
    pub modified: bool,
    pub chosen: Option<Bookmark>,
}

struct BookmarksState {
    bookmarks: Vec<Bookmark>,
    modified: bool,
    cur_query: String,
    cur_filter: BuiltInFilter,
    cur_sort_col: SortColumn,
    cur_sort_order: SortOrder,
    palette: ThemePalette,
    bg_brush: HBRUSH,
    input_brush: HBRUSH,
    font: HFONT,
    list_hwnd: HWND,
    name_hwnd: HWND,
    chosen: Option<Bookmark>,
    done: bool,
}

impl Drop for BookmarksState {
    fn drop(&mut self) {
        unsafe {
            if !self.bg_brush.is_invalid() {
                let _ = DeleteObject(self.bg_brush.into());
            }
            if !self.input_brush.is_invalid() {
                let _ = DeleteObject(self.input_brush.into());
            }
            if !self.font.is_invalid() {
                let _ = DeleteObject(self.font.into());
            }
        }
    }
}

/// Opens the Bookmarks Manager dialog (`Ctrl+B`). Returns updated bookmarks and optional chosen bookmark.
#[allow(clippy::too_many_arguments)]
pub fn show_bookmarks_dialog(
    parent: HWND,
    initial_bookmarks: Vec<Bookmark>,
    cur_query: &str,
    cur_filter: BuiltInFilter,
    cur_sort_col: SortColumn,
    cur_sort_order: SortOrder,
    palette: ThemePalette,
) -> Option<BookmarksResult> {
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let dpi = GetDpiForWindow(parent).max(96) as i32;
        let sc = |px: i32| (px * dpi) / 96;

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

        let w_px = sc(520);
        let h_px = sc(390);
        let (x_px, y_px) = centered_over(parent, w_px, h_px);

        let dlg = CreateWindowExW(
            Default::default(),
            cls,
            w!("书签管理 — rust-everything"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x_px,
            y_px,
            w_px,
            h_px,
            Some(parent),
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;

        crate::theme::apply_window_theme(dlg, dlg, palette);
        let font = make_dlg_font(dpi);
        let bg_brush = CreateSolidBrush(palette.chrome_bg);
        let input_brush = CreateSolidBrush(palette.input_bg);

        let state_rc = Rc::new(RefCell::new(BookmarksState {
            bookmarks: initial_bookmarks.clone(),
            modified: false,
            cur_query: cur_query.to_string(),
            cur_filter,
            cur_sort_col,
            cur_sort_order,
            palette,
            bg_brush,
            input_brush,
            font,
            list_hwnd: HWND::default(),
            name_hwnd: HWND::default(),
            chosen: None,
            done: false,
        }));

        let build_ok = (|| -> Option<()> {
            add_lbl(
                dlg,
                hinst.into(),
                font,
                "已保存的搜索书签（双击或点「应用」切换）：",
                sc(16),
                sc(14),
                sc(470),
                sc(20),
            );
            let list_hwnd = CreateWindowExW(
                Default::default(),
                w!("LISTBOX"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WS_BORDER | WS_VSCROLL | WS_TABSTOP | WINDOW_STYLE(0x0001), // LBS_NOTIFY
                sc(16),
                sc(38),
                sc(474),
                sc(210),
                Some(dlg),
                Some(HMENU(ID_BM_LIST as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .ok()?;
            SendMessageW(
                list_hwnd,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );

            for bm in &initial_bookmarks {
                let line = format!(
                    "{}   [{}]   {}",
                    bm.name,
                    BuiltInFilter::from_u8(bm.filter_id).label_zh(),
                    bm.query
                );
                let lw = to_wide_null(&line);
                SendMessageW(
                    list_hwnd,
                    LB_ADDSTRING,
                    None,
                    Some(LPARAM(lw.as_ptr() as isize)),
                );
            }

            add_lbl(
                dlg,
                hinst.into(),
                font,
                "将当前搜索存为新书签：",
                sc(16),
                sc(258),
                sc(220),
                sc(20),
            );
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
                WS_CHILD
                    | WS_VISIBLE
                    | WS_BORDER
                    | WS_TABSTOP
                    | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                sc(16),
                sc(280),
                sc(356),
                sc(26),
                Some(dlg),
                Some(HMENU(ID_BM_NAME as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .ok()?;
            SendMessageW(
                name_hwnd,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );

            add_btn(
                dlg,
                hinst.into(),
                font,
                "保存当前",
                ID_BM_ADD,
                sc(382),
                sc(279),
                sc(108),
                sc(28),
                false,
            )?;
            add_btn(
                dlg,
                hinst.into(),
                font,
                "应用选中",
                ID_BM_APPLY,
                sc(16),
                sc(316),
                sc(100),
                sc(30),
                true,
            )?;
            add_btn(
                dlg,
                hinst.into(),
                font,
                "删除选中",
                ID_BM_DEL,
                sc(126),
                sc(316),
                sc(100),
                sc(30),
                false,
            )?;
            add_btn(
                dlg,
                hinst.into(),
                font,
                "关闭",
                ID_BM_CLOSE,
                sc(404),
                sc(316),
                sc(86),
                sc(30),
                false,
            )?;

            let mut st = state_rc.borrow_mut();
            st.list_hwnd = list_hwnd;
            st.name_hwnd = name_hwnd;
            Some(())
        })();

        if build_ok.is_none() {
            let _ = DestroyWindow(dlg);
            return None;
        }

        let raw_ptr = Rc::into_raw(Rc::clone(&state_rc));
        SetWindowLongPtrW(dlg, GWLP_USERDATA, raw_ptr as isize);

        let focus_hwnd = state_rc.borrow().list_hwnd;
        let _ = EnableWindow(parent, false);
        let _ = ShowWindow(dlg, SW_SHOW);
        let _ = SetFocus(Some(focus_hwnd));

        run_modal_loop(dlg, || state_rc.borrow().done);

        let res = {
            let mut st = state_rc.borrow_mut();
            BookmarksResult {
                bookmarks: std::mem::take(&mut st.bookmarks),
                modified: st.modified,
                chosen: st.chosen.take(),
            }
        };
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        let _ = EnableWindow(parent, true);
        let _ = DestroyWindow(dlg);
        let _ = SetFocus(Some(parent));
        drop(Rc::from_raw(raw_ptr));
        Some(res)
    }
}

fn clone_bookmarks_rc(hwnd: HWND) -> Option<Rc<RefCell<BookmarksState>>> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<BookmarksState>;
    if ptr.is_null() {
        None
    } else {
        unsafe {
            Rc::increment_strong_count(ptr);
            Some(Rc::from_raw(ptr))
        }
    }
}

unsafe extern "system" fn bookmarks_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(state_rc) = clone_bookmarks_rc(hwnd) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };

    match msg {
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            if let Ok(st) = state_rc.try_borrow() {
                let hdc = HDC(wparam.0 as *mut c_void);
                unsafe {
                    SetTextColor(hdc, st.palette.text_fg);
                    SetBkColor(hdc, st.palette.chrome_bg);
                }
                return LRESULT(st.bg_brush.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            if let Ok(st) = state_rc.try_borrow() {
                let hdc = HDC(wparam.0 as *mut c_void);
                unsafe {
                    SetTextColor(hdc, st.palette.text_fg);
                    SetBkColor(hdc, st.palette.input_bg);
                }
                return LRESULT(st.input_brush.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_ERASEBKGND => {
            if let Ok(st) = state_rc.try_borrow() {
                let hdc = HDC(wparam.0 as *mut c_void);
                let mut rc = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                    FillRect(hdc, &rc, st.bg_brush);
                }
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
            match id {
                ID_BM_ADD => {
                    let added_line = if let Ok(mut st) = state_rc.try_borrow_mut() {
                        let name = read_hwnd_text(st.name_hwnd).trim().to_string();
                        if !name.is_empty() {
                            let bm = Bookmark {
                                name,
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
                            let list_hwnd = st.list_hwnd;
                            st.bookmarks.push(bm);
                            st.modified = true;
                            Some((list_hwnd, line))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some((list_hwnd, line)) = added_line {
                        let lw = to_wide_null(&line);
                        unsafe {
                            SendMessageW(
                                list_hwnd,
                                LB_ADDSTRING,
                                None,
                                Some(LPARAM(lw.as_ptr() as isize)),
                            );
                        }
                    }
                }
                ID_BM_APPLY => {
                    let list_hwnd = state_rc.try_borrow().ok().map(|s| s.list_hwnd);
                    if let Some(lh) = list_hwnd {
                        let sel = unsafe { SendMessageW(lh, LB_GETCURSEL, None, None).0 };
                        if sel >= 0
                            && let Ok(mut st) = state_rc.try_borrow_mut()
                            && let Some(bm) = st.bookmarks.get(sel as usize).cloned()
                        {
                            st.chosen = Some(bm);
                            st.done = true;
                        }
                    }
                }
                ID_BM_LIST if code == 2 => {
                    // LBN_DBLCLK
                    let list_hwnd = state_rc.try_borrow().ok().map(|s| s.list_hwnd);
                    if let Some(lh) = list_hwnd {
                        let sel = unsafe { SendMessageW(lh, LB_GETCURSEL, None, None).0 };
                        if sel >= 0
                            && let Ok(mut st) = state_rc.try_borrow_mut()
                            && let Some(bm) = st.bookmarks.get(sel as usize).cloned()
                        {
                            st.chosen = Some(bm);
                            st.done = true;
                        }
                    }
                }
                ID_BM_DEL => {
                    let list_hwnd = state_rc.try_borrow().ok().map(|s| s.list_hwnd);
                    if let Some(lh) = list_hwnd {
                        let sel = unsafe { SendMessageW(lh, LB_GETCURSEL, None, None).0 };
                        let removed = if sel >= 0
                            && let Ok(mut st) = state_rc.try_borrow_mut()
                            && (sel as usize) < st.bookmarks.len()
                        {
                            st.bookmarks.remove(sel as usize);
                            st.modified = true;
                            true
                        } else {
                            false
                        };
                        if removed {
                            unsafe {
                                SendMessageW(lh, LB_DELETESTRING, Some(WPARAM(sel as usize)), None);
                            }
                        }
                    }
                }
                ID_BM_CLOSE => {
                    if let Ok(mut st) = state_rc.try_borrow_mut() {
                        st.done = true;
                    }
                }
                _ => {}
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            if let Ok(mut st) = state_rc.try_borrow_mut() {
                st.done = true;
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ============================================================================
// 3. Advanced Search Builder Dialog (Ctrl+Shift+F)
// ============================================================================

const ID_ADV_OK: usize = IDOK.0 as usize;
const ID_ADV_CANCEL: usize = IDCANCEL.0 as usize;

struct AdvSearchState {
    palette: ThemePalette,
    bg_brush: HBRUSH,
    input_brush: HBRUSH,
    font: HFONT,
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

impl Drop for AdvSearchState {
    fn drop(&mut self) {
        unsafe {
            if !self.bg_brush.is_invalid() {
                let _ = DeleteObject(self.bg_brush.into());
            }
            if !self.input_brush.is_invalid() {
                let _ = DeleteObject(self.input_brush.into());
            }
            if !self.font.is_invalid() {
                let _ = DeleteObject(self.font.into());
            }
        }
    }
}

/// Opens the structured Advanced Search Builder (`Ctrl+Shift+F`) and returns the synthesized query.
pub fn show_advanced_search_dialog(parent: HWND, palette: ThemePalette) -> Option<String> {
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let dpi = GetDpiForWindow(parent).max(96) as i32;
        let sc = |px: i32| (px * dpi) / 96;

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

        let w_px = sc(520);
        let h_px = sc(395);
        let (x_px, y_px) = centered_over(parent, w_px, h_px);

        let dlg = CreateWindowExW(
            Default::default(),
            cls,
            w!("高级搜索 — rust-everything"),
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x_px,
            y_px,
            w_px,
            h_px,
            Some(parent),
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?;

        crate::theme::apply_window_theme(dlg, dlg, palette);
        let font = make_dlg_font(dpi);
        let bg_brush = CreateSolidBrush(palette.chrome_bg);
        let input_brush = CreateSolidBrush(palette.input_bg);

        let state_rc = Rc::new(RefCell::new(AdvSearchState {
            palette,
            bg_brush,
            input_brush,
            font,
            e_all: HWND::default(),
            e_exact: HWND::default(),
            e_not: HWND::default(),
            e_ext: HWND::default(),
            e_size: HWND::default(),
            e_date: HWND::default(),
            e_content: HWND::default(),
            chk_folder: HWND::default(),
            chk_dupe: HWND::default(),
            result_query: None,
            done: false,
        }));

        let build_ok = (|| -> Option<()> {
            let e_all = add_labeled_edit(dlg, hinst.into(), font, "包含全部关键词：", 16, 18, dpi)?;
            let e_exact = add_labeled_edit(dlg, hinst.into(), font, "精确短语：", 16, 54, dpi)?;
            let e_not = add_labeled_edit(dlg, hinst.into(), font, "排除以下关键词：", 16, 90, dpi)?;
            let e_ext =
                add_labeled_edit(dlg, hinst.into(), font, "扩展名 (如 rs;md)：", 16, 126, dpi)?;
            let e_size = add_labeled_edit(
                dlg,
                hinst.into(),
                font,
                "文件大小 (如 >10mb)：",
                16,
                162,
                dpi,
            )?;
            let e_date = add_labeled_edit(
                dlg,
                hinst.into(),
                font,
                "修改日期 (如 today)：",
                16,
                198,
                dpi,
            )?;
            let e_content =
                add_labeled_edit(dlg, hinst.into(), font, "包含文件内容：", 16, 234, dpi)?;

            let chk_folder = add_chk(
                dlg,
                hinst.into(),
                font,
                "仅匹配文件夹 (folder:)",
                0,
                sc(16),
                sc(274),
                sc(210),
                sc(24),
                false,
            )?;
            let chk_dupe = add_chk(
                dlg,
                hinst.into(),
                font,
                "仅显示重复文件名 (dupe:)",
                0,
                sc(240),
                sc(274),
                sc(230),
                sc(24),
                false,
            )?;

            add_btn(
                dlg,
                hinst.into(),
                font,
                "立即搜索",
                ID_ADV_OK,
                sc(296),
                sc(314),
                sc(96),
                sc(30),
                true,
            )?;
            add_btn(
                dlg,
                hinst.into(),
                font,
                "取消",
                ID_ADV_CANCEL,
                sc(402),
                sc(314),
                sc(86),
                sc(30),
                false,
            )?;

            let mut st = state_rc.borrow_mut();
            st.e_all = e_all;
            st.e_exact = e_exact;
            st.e_not = e_not;
            st.e_ext = e_ext;
            st.e_size = e_size;
            st.e_date = e_date;
            st.e_content = e_content;
            st.chk_folder = chk_folder;
            st.chk_dupe = chk_dupe;
            Some(())
        })();

        if build_ok.is_none() {
            let _ = DestroyWindow(dlg);
            return None;
        }

        let raw_ptr = Rc::into_raw(Rc::clone(&state_rc));
        SetWindowLongPtrW(dlg, GWLP_USERDATA, raw_ptr as isize);

        let focus_hwnd = state_rc.borrow().e_all;
        let _ = EnableWindow(parent, false);
        let _ = ShowWindow(dlg, SW_SHOW);
        let _ = SetFocus(Some(focus_hwnd));

        run_modal_loop(dlg, || state_rc.borrow().done);

        let out = state_rc.borrow_mut().result_query.take();
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        let _ = EnableWindow(parent, true);
        let _ = DestroyWindow(dlg);
        let _ = SetFocus(Some(parent));
        drop(Rc::from_raw(raw_ptr));
        out
    }
}

fn clone_adv_rc(hwnd: HWND) -> Option<Rc<RefCell<AdvSearchState>>> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<AdvSearchState>;
    if ptr.is_null() {
        None
    } else {
        unsafe {
            Rc::increment_strong_count(ptr);
            Some(Rc::from_raw(ptr))
        }
    }
}

unsafe extern "system" fn adv_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(state_rc) = clone_adv_rc(hwnd) else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };

    match msg {
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN => {
            if let Ok(st) = state_rc.try_borrow() {
                let hdc = HDC(wparam.0 as *mut c_void);
                unsafe {
                    SetTextColor(hdc, st.palette.text_fg);
                    SetBkColor(hdc, st.palette.chrome_bg);
                }
                return LRESULT(st.bg_brush.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            if let Ok(st) = state_rc.try_borrow() {
                let hdc = HDC(wparam.0 as *mut c_void);
                unsafe {
                    SetTextColor(hdc, st.palette.text_fg);
                    SetBkColor(hdc, st.palette.input_bg);
                }
                return LRESULT(st.input_brush.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_ERASEBKGND => {
            if let Ok(st) = state_rc.try_borrow() {
                let hdc = HDC(wparam.0 as *mut c_void);
                let mut rc = RECT::default();
                unsafe {
                    let _ = GetClientRect(hwnd, &mut rc);
                    FillRect(hdc, &rc, st.bg_brush);
                }
                return LRESULT(1);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            if id == ID_ADV_OK {
                if let Ok(mut st) = state_rc.try_borrow_mut() {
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
                }
            } else if id == ID_ADV_CANCEL
                && let Ok(mut st) = state_rc.try_borrow_mut()
            {
                st.done = true;
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_DESTROY => {
            if let Ok(mut st) = state_rc.try_borrow_mut() {
                st.done = true;
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ============================================================================
// Shared Win32 dialog loop & DPI-scaled control helpers
// ============================================================================

/// Handles `Ctrl+A` (`EM_SETSEL(0, -1)`) inside modal dialog `EDIT` controls.
pub(crate) unsafe fn handle_modal_edit_ctrl_a(msg: &MSG) -> bool {
    if msg.message != WM_KEYDOWN || msg.wParam.0 as u16 != VK_A.0 {
        return false;
    }
    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    let alt = unsafe { GetKeyState(VK_MENU.0 as i32) } < 0;
    let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
    if !ctrl || alt || shift || msg.hwnd.is_invalid() {
        return false;
    }
    let mut cls = [0u16; 32];
    let len = unsafe { GetClassNameW(msg.hwnd, &mut cls) };
    if len > 0 && String::from_utf16_lossy(&cls[..len as usize]).eq_ignore_ascii_case("Edit") {
        unsafe {
            SendMessageW(msg.hwnd, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
        }
        return true;
    }
    false
}

/// Standard modal dialog message loop:
/// - Checks `GetMessageW(...).0 > 0` (exits on error `-1` and `WM_QUIT` `0`)
/// - Reposts `WM_QUIT` so outer application shutdown is never swallowed
/// - Handles `Ctrl+A` inside focused `EDIT` controls
/// - Routes through `IsDialogMessageW` for Tab, Space, Enter/Esc, and proper IME/sub-dialog handling
unsafe fn run_modal_loop<F: Fn() -> bool>(dlg: HWND, is_done: F) {
    let mut msg = MSG::default();
    loop {
        if is_done() {
            break;
        }
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0).0 };
        if ret < 0 {
            break;
        }
        if ret == 0 {
            unsafe {
                PostQuitMessage(msg.wParam.0 as i32);
            }
            break;
        }
        if unsafe { handle_modal_edit_ctrl_a(&msg) } {
            continue;
        }
        if unsafe { IsDialogMessageW(dlg, &msg).as_bool() } {
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn centered_over(parent: HWND, w: i32, h: i32) -> (i32, i32) {
    let mut prc = RECT::default();
    if unsafe { GetWindowRect(parent, &mut prc) }.is_ok() {
        let x = prc.left + ((prc.right - prc.left) - w) / 2;
        let y = prc.top + ((prc.bottom - prc.top) - h) / 2;
        (x.max(20), y.max(20))
    } else {
        (220, 160)
    }
}

unsafe fn make_dlg_font(dpi: i32) -> HFONT {
    let h = -((14 * dpi.max(96)) / 96).max(10);
    unsafe {
        CreateFontW(
            h,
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
) -> Option<HWND> {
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
        .ok()?;
        SendMessageW(
            c,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        Some(c)
    }
}

unsafe fn add_labeled_edit(
    parent: HWND,
    hinst: HINSTANCE,
    font: HFONT,
    label: &str,
    x: i32,
    y: i32,
    dpi: i32,
) -> Option<HWND> {
    let sc = |px: i32| (px * dpi) / 96;
    unsafe {
        add_lbl(
            parent,
            hinst,
            font,
            label,
            sc(x),
            sc(y + 3),
            sc(154),
            sc(22),
        );
        let e = CreateWindowExW(
            Default::default(),
            w!("EDIT"),
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
            sc(x + 158),
            sc(y),
            sc(316),
            sc(26),
            Some(parent),
            None,
            Some(hinst),
            None,
        )
        .ok()?;
        SendMessageW(
            e,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        Some(e)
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
) -> Option<HWND> {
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
        .ok()?;
        SendMessageW(
            c,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        SendMessageW(c, BM_SETCHECK, Some(WPARAM(usize::from(checked))), None);
        Some(c)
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
) -> Option<HWND> {
    let tw = to_wide_null(label);
    let st = if default {
        BS_DEFPUSHBUTTON
    } else {
        BS_PUSHBUTTON
    };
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
        .ok()?;
        SendMessageW(
            c,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        Some(c)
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
