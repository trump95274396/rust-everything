//! Native Windows file operations: Recycle Bin / Permanent Delete, Cut (`DROPEFFECT_MOVE`),
//! Export (`.efu`/`.csv`/`.txt`), File/Folder pickers, and Single / Batch Regex Renamer.

use crate::shell::to_wide_null;
use crate::theme::ThemePalette;
use index_engine::{ExportRow, export_csv, export_efu, export_txt};
use regex::Regex;
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DeleteObject,
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FW_NORMAL, HBRUSH, HDC, HFONT, SetBkColor,
    SetTextColor,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_HDROP, DROPEFFECT_MOVE};
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_FILEMUSTEXIST, OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST,
    OPENFILENAMEW,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows::Win32::UI::Shell::{
    DROPFILES, FO_DELETE, FOF_ALLOWUNDO, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
    SHFILEOPSTRUCTW, SHFileOperationW, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CreateWindowExW,
    DefWindowProcW, DestroyWindow, DispatchMessageW, EN_CHANGE, ES_AUTOHSCROLL, ES_MULTILINE,
    ES_READONLY, GetMessageW, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW,
    GWLP_USERDATA, HMENU, IDC_ARROW, LoadCursorW, MSG, RegisterClassExW, SW_SHOW, SendMessageW,
    SetWindowLongPtrW, SetWindowTextW, ShowWindow, TranslateMessage, WINDOW_STYLE, WM_CLOSE,
    WM_COMMAND, WM_CTLCOLORBTN, WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DESTROY, WM_SETFONT,
    WNDCLASSEXW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP,
    WS_VISIBLE, WS_VSCROLL,
};
use windows::core::{PCWSTR, PWSTR, w};

/// Deletes paths via Windows Shell (`FOF_ALLOWUNDO` sends to Recycle Bin; `!permanent` = safe!).
pub fn delete_paths(hwnd: HWND, paths: &[String], permanent: bool) -> bool {
    if paths.is_empty() {
        return false;
    }
    let mut wide: Vec<u16> = Vec::new();
    for p in paths {
        wide.extend(p.encode_utf16());
        wide.push(0);
    }
    wide.push(0); // double-null required by SHFileOperationW

    let mut op = SHFILEOPSTRUCTW {
        hwnd,
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide.as_ptr()),
        pTo: PCWSTR::null(),
        fFlags: if permanent { 0 } else { FOF_ALLOWUNDO.0 as u16 },
        ..Default::default()
    };
    // SAFETY: Valid double-null-terminated UTF-16 buffer passed to `SHFileOperationW`.
    let rc = unsafe { SHFileOperationW(&mut op) };
    rc == 0 && !op.fAnyOperationsAborted.as_bool()
}

/// Cuts file path(s) to the Windows clipboard (`CF_HDROP` + `Preferred DropEffect = DROPEFFECT_MOVE`).
pub fn cut_files_to_clipboard(hwnd: HWND, paths: &[String]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let mut wide_list: Vec<u16> = Vec::new();
    for p in paths {
        wide_list.extend(p.encode_utf16());
        wide_list.push(0);
    }
    wide_list.push(0);

    let header_len = size_of::<DROPFILES>();
    let total_bytes = header_len + wide_list.len() * 2;

    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return false;
        }
        let _ = EmptyClipboard();

        let Ok(hdrop) = GlobalAlloc(GMEM_MOVEABLE, total_bytes) else {
            let _ = CloseClipboard();
            return false;
        };
        let ptr = GlobalLock(hdrop) as *mut u8;
        if ptr.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        let df = DROPFILES {
            pFiles: header_len as u32,
            pt: POINT { x: 0, y: 0 },
            fNC: false.into(),
            fWide: true.into(),
        };
        std::ptr::copy_nonoverlapping(&df as *const DROPFILES as *const u8, ptr, header_len);
        std::ptr::copy_nonoverlapping(
            wide_list.as_ptr() as *const u8,
            ptr.add(header_len),
            wide_list.len() * 2,
        );
        let _ = GlobalUnlock(hdrop);
        let ok1 = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hdrop.0))).is_ok();

        let fmt_effect = RegisterClipboardFormatW(w!("Preferred DropEffect"));
        if fmt_effect != 0
            && let Ok(heff) = GlobalAlloc(GMEM_MOVEABLE, 4)
        {
            let eptr = GlobalLock(heff) as *mut u32;
            if !eptr.is_null() {
                *eptr = DROPEFFECT_MOVE.0;
                let _ = GlobalUnlock(heff);
                let _ = SetClipboardData(fmt_effect, Some(HANDLE(heff.0)));
            }
        }

        let _ = CloseClipboard();
        ok1
    }
}

/// Prompts the user with a native Save File dialog to export search results as `.efu`, `.csv`, or `.txt`.
pub fn export_results_dialog(hwnd: HWND, rows: &[ExportRow]) -> Result<Option<PathBuf>, String> {
    let filter: Vec<u16> = "Everything 文件列表 (*.efu)\0*.efu\0CSV 表格 (*.csv)\0*.csv\0纯文本路径 (*.txt)\0*.txt\0\0"
        .encode_utf16()
        .collect();
    let mut file_buf = vec![0u16; 1024];
    let default_name: Vec<u16> = "results.efu".encode_utf16().collect();
    file_buf[..default_name.len()].copy_from_slice(&default_name);
    let title = to_wide_null("导出搜索结果");
    let def_ext = to_wide_null("efu");

    let mut ofn = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: PWSTR(file_buf.as_mut_ptr()),
        nMaxFile: file_buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        lpstrDefExt: PCWSTR(def_ext.as_ptr()),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST,
        ..Default::default()
    };

    let picked = unsafe { GetSaveFileNameW(&mut ofn).as_bool() };
    if !picked {
        return Ok(None);
    }
    let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
    let path = PathBuf::from(String::from_utf16_lossy(&file_buf[..end]));
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("efu")
        .to_ascii_lowercase();

    match ext.as_str() {
        "csv" => export_csv(rows, &path).map_err(|e| e.to_string())?,
        "txt" => export_txt(rows, &path).map_err(|e| e.to_string())?,
        _ => export_efu(rows, &path).map_err(|e| e.to_string())?,
    };
    Ok(Some(path))
}

/// Prompts the user to pick an `.efu` file list to mount into the index.
pub fn open_efu_dialog(hwnd: HWND) -> Option<PathBuf> {
    let filter: Vec<u16> = "Everything 文件列表 (*.efu)\0*.efu\0所有文件 (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let mut file_buf = vec![0u16; 1024];
    let title = to_wide_null("导入 Everything 文件列表 (.efu)");

    let mut ofn = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: PWSTR(file_buf.as_mut_ptr()),
        nMaxFile: file_buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST,
        ..Default::default()
    };

    if unsafe { GetOpenFileNameW(&mut ofn).as_bool() } {
        let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
        Some(PathBuf::from(String::from_utf16_lossy(&file_buf[..end])))
    } else {
        None
    }
}

/// Opens the modern Windows 11 Folder Picker (`IFileOpenDialog` + `FOS_PICKFOLDERS`).
pub fn pick_folder_dialog(hwnd: HWND) -> Option<PathBuf> {
    unsafe {
        let dlg: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dlg.GetOptions().ok()?;
        dlg.SetOptions(opts | FOS_PICKFOLDERS).ok()?;
        dlg.SetTitle(w!("选择要加入索引的文件夹")).ok()?;
        if dlg.Show(Some(hwnd)).is_err() {
            return None;
        }
        let item = dlg.GetResult().ok()?;
        let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0 as *const c_void));
        s.map(PathBuf::from)
    }
}

/// Computes `(old_path, new_path)` rename pairs supporting plain replace, regex captures (`$1`),
/// `${n}` sequential numbering, `${stem}`, and `${ext}`.
pub fn compute_batch_renames(
    paths: &[String],
    find: &str,
    replace: &str,
    use_regex: bool,
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    let compiled_re = if use_regex && !find.is_empty() {
        Some(Regex::new(find).map_err(|e| format!("正则表达式无效: {e}"))?)
    } else {
        None
    };

    let mut out = Vec::with_capacity(paths.len());
    for (idx, raw) in paths.iter().enumerate() {
        let old_path = PathBuf::from(raw);
        let Some(name) = old_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let parent = old_path.parent().unwrap_or_else(|| Path::new(""));
        let stem = old_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(name);
        let ext = old_path.extension().and_then(|e| e.to_str()).unwrap_or("");

        let seq = (idx + 1).to_string();
        let expanded_repl = replace
            .replace("${n}", &seq)
            .replace("${stem}", stem)
            .replace("${ext}", ext);

        let new_name = if find.is_empty() {
            if expanded_repl.is_empty() {
                name.to_string()
            } else {
                expanded_repl
            }
        } else if let Some(ref re) = compiled_re {
            re.replace_all(name, expanded_repl.as_str()).into_owned()
        } else {
            name.replace(find, &expanded_repl)
        };

        out.push((old_path.clone(), parent.join(new_name)));
    }
    Ok(out)
}

// ============================================================================
// Single-Item Rename & Multi-Item Batch Regex Renamer Native Modal Dialog
// ============================================================================

const ID_REN_FIND: usize = 3101;
const ID_REN_REPL: usize = 3102;
const ID_REN_REGEX: usize = 3103;
const ID_REN_PREVIEW: usize = 3104;
const ID_REN_OK: usize = 3105;
const ID_REN_CANCEL: usize = 3106;

struct RenameModalState {
    paths: Vec<String>,
    single_mode: bool,
    find_edit: HWND,
    repl_edit: HWND,
    regex_chk: HWND,
    preview_edit: HWND,
    palette: ThemePalette,
    bg_brush: HBRUSH,
    input_brush: HBRUSH,
    font: HFONT,
    done: bool,
    renamed_count: usize,
}

impl RenameModalState {
    fn refresh_preview(&self) {
        if self.single_mode || self.preview_edit.is_invalid() {
            return;
        }
        let find = read_hwnd_text(self.find_edit);
        let repl = read_hwnd_text(self.repl_edit);
        let use_re = unsafe { SendMessageW(self.regex_chk, BM_GETCHECK, None, None).0 != 0 };
        let preview_txt = match compute_batch_renames(&self.paths, &find, &repl, use_re) {
            Ok(pairs) => {
                let mut buf = String::new();
                for (old_p, new_p) in pairs.iter().take(200) {
                    let o = old_p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    let n = new_p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                    buf.push_str(&format!("{o}   →   {n}\r\n"));
                }
                buf
            }
            Err(e) => e,
        };
        let w = to_wide_null(&preview_txt);
        unsafe {
            let _ = SetWindowTextW(self.preview_edit, PCWSTR(w.as_ptr()));
        }
    }

    fn execute_rename(&mut self) -> Result<usize, String> {
        if self.single_mode {
            let new_name = read_hwnd_text(self.find_edit).trim().to_string();
            if new_name.is_empty() {
                return Err("新文件名不能为空".into());
            }
            let old_p = PathBuf::from(&self.paths[0]);
            let new_p = old_p.parent().unwrap_or_else(|| Path::new("")).join(&new_name);
            if old_p == new_p {
                return Ok(0);
            }
            std::fs::rename(&old_p, &new_p).map_err(|e| format!("重命名失败: {e}"))?;
            Ok(1)
        } else {
            let find = read_hwnd_text(self.find_edit);
            let repl = read_hwnd_text(self.repl_edit);
            let use_re = unsafe { SendMessageW(self.regex_chk, BM_GETCHECK, None, None).0 != 0 };
            let pairs = compute_batch_renames(&self.paths, &find, &repl, use_re)?;
            let mut count = 0usize;
            for (old_p, new_p) in pairs {
                if old_p != new_p && !new_p.exists() && std::fs::rename(&old_p, &new_p).is_ok() {
                    count += 1;
                }
            }
            Ok(count)
        }
    }
}

/// Shows a sleek single-item rename modal (when 1 item selected) or Batch Regex Renamer (when 2+ selected).
pub fn show_rename_dialog(hwnd: HWND, paths: &[String], palette: ThemePalette) -> usize {
    if paths.is_empty() {
        return 0;
    }
    let single_mode = paths.len() == 1;

    unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let cls = w!("RustEverythingRenameDlg");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(rename_wnd_proc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassExW(&wc);

        let (w_px, h_px, title) = if single_mode {
            (460, 155, w!("重命名"))
        } else {
            (620, 430, w!("批量重命名（支持正则与 ${n} 编号）"))
        };

        let dlg = CreateWindowExW(
            Default::default(),
            cls,
            title,
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            260,
            200,
            w_px,
            h_px,
            Some(hwnd),
            None,
            Some(hinst.into()),
            None,
        )
        .expect("create rename dlg");

        crate::theme::apply_window_theme(dlg, dlg, palette);
        let font = CreateFontW(
            -15,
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
        );

        let mut st = Box::new(RenameModalState {
            paths: paths.to_vec(),
            single_mode,
            find_edit: HWND::default(),
            repl_edit: HWND::default(),
            regex_chk: HWND::default(),
            preview_edit: HWND::default(),
            palette,
            bg_brush: CreateSolidBrush(palette.chrome_bg),
            input_brush: CreateSolidBrush(palette.input_bg),
            font,
            done: false,
            renamed_count: 0,
        });

        let add_lbl = |text: &str, x: i32, y: i32, w: i32, h: i32| {
            let tw = to_wide_null(text);
            let c = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                PCWSTR(tw.as_ptr()),
                WS_CHILD | WS_VISIBLE,
                x,
                y,
                w,
                h,
                Some(dlg),
                None,
                Some(hinst.into()),
                None,
            )
            .unwrap();
            SendMessageW(c, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        };

        if single_mode {
            add_lbl("新文件名：", 16, 16, 410, 20);
            let cur_name = Path::new(&paths[0])
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("");
            let cur_w = to_wide_null(cur_name);
            let edit = CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                PCWSTR(cur_w.as_ptr()),
                WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                16,
                42,
                412,
                28,
                Some(dlg),
                Some(HMENU(ID_REN_FIND as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .unwrap();
            SendMessageW(edit, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            // Pre-select filename stem (excluding extension) just like Explorer & Everything!
            let sel_end = cur_name
                .rfind('.')
                .filter(|&d| d > 0)
                .map(|d| cur_name[..d].encode_utf16().count())
                .unwrap_or_else(|| cur_name.encode_utf16().count());
            SendMessageW(edit, 0x00B1, Some(WPARAM(0)), Some(LPARAM(sel_end as isize)));
            st.find_edit = edit;

            create_btn(dlg, hinst.into(), font, "确定", ID_REN_OK, 250, 82, 84, 30, true);
            create_btn(dlg, hinst.into(), font, "取消", ID_REN_CANCEL, 344, 82, 84, 30, false);
        } else {
            add_lbl(&format!("已选 {} 项 — 查找模式（留空匹配整个文件名）：", paths.len()), 16, 14, 570, 20);
            let find_e = CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                PCWSTR::null(),
                WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                16,
                36,
                450,
                26,
                Some(dlg),
                Some(HMENU(ID_REN_FIND as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .unwrap();
            SendMessageW(find_e, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            st.find_edit = find_e;

            let chk = CreateWindowExW(
                Default::default(),
                w!("BUTTON"),
                w!("正则"),
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                478,
                38,
                95,
                22,
                Some(dlg),
                Some(HMENU(ID_REN_REGEX as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .unwrap();
            SendMessageW(chk, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            SendMessageW(chk, BM_SETCHECK, Some(WPARAM(1)), None);
            st.regex_chk = chk;

            add_lbl("替换为（支持 $1、${n} 序号、${stem} 原名、${ext} 扩展名）：", 16, 70, 570, 20);
            let repl_def = to_wide_null("${stem}_${n}.${ext}");
            let repl_e = CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                PCWSTR(repl_def.as_ptr()),
                WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                16,
                92,
                570,
                26,
                Some(dlg),
                Some(HMENU(ID_REN_REPL as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .unwrap();
            SendMessageW(repl_e, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            st.repl_edit = repl_e;

            add_lbl("实时预览：", 16, 126, 570, 20);
            let prev = CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                PCWSTR::null(),
                WS_CHILD
                    | WS_VISIBLE
                    | WS_BORDER
                    | WS_VSCROLL
                    | WINDOW_STYLE((ES_MULTILINE | ES_READONLY | ES_AUTOHSCROLL) as u32),
                16,
                148,
                570,
                194,
                Some(dlg),
                Some(HMENU(ID_REN_PREVIEW as *mut c_void)),
                Some(hinst.into()),
                None,
            )
            .unwrap();
            SendMessageW(prev, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
            st.preview_edit = prev;

            create_btn(dlg, hinst.into(), font, "执行重命名", ID_REN_OK, 396, 352, 96, 30, true);
            create_btn(dlg, hinst.into(), font, "取消", ID_REN_CANCEL, 502, 352, 84, 30, false);
        }

        st.refresh_preview();
        let raw_ptr = Box::into_raw(st);
        SetWindowLongPtrW(dlg, GWLP_USERDATA, raw_ptr as isize);

        let _ = EnableWindow(hwnd, false);
        let _ = ShowWindow(dlg, SW_SHOW);
        let _ = SetFocus(Some((*raw_ptr).find_edit));

        let mut msg = MSG::default();
        while !(*raw_ptr).done && GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN {
                if msg.wParam.0 == 0x1B {
                    // ESC
                    (*raw_ptr).done = true;
                    break;
                }
                if msg.wParam.0 == 0x0D && msg.hwnd != (*raw_ptr).preview_edit {
                    // ENTER
                    SendMessageW(dlg, WM_COMMAND, Some(WPARAM(ID_REN_OK)), None);
                    continue;
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let count = (*raw_ptr).renamed_count;
        let _ = EnableWindow(hwnd, true);
        let _ = DestroyWindow(dlg);
        let _ = SetFocus(Some(hwnd));
        let owned = Box::from_raw(raw_ptr);
        let _ = DeleteObject(owned.bg_brush.into());
        let _ = DeleteObject(owned.input_brush.into());
        let _ = DeleteObject(owned.font.into());
        count
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn create_btn(
    parent: HWND,
    hinst: windows::Win32::Foundation::HINSTANCE,
    font: HFONT,
    label: &str,
    id: usize,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    default: bool,
) {
    let lw = to_wide_null(label);
    let style = if default { BS_DEFPUSHBUTTON } else { BS_PUSHBUTTON };
    unsafe {
        let b = CreateWindowExW(
            Default::default(),
            w!("BUTTON"),
            PCWSTR(lw.as_ptr()),
            WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(style as u32),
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
        SendMessageW(b, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
    }
}

unsafe extern "system" fn rename_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut RenameModalState;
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
        windows::Win32::UI::WindowsAndMessaging::WM_ERASEBKGND => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let mut rc = windows::Win32::Foundation::RECT::default();
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);
                windows::Win32::Graphics::Gdi::FillRect(hdc, &rc, st.bg_brush);
            }
            LRESULT(1)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            let code = ((wparam.0 >> 16) & 0xFFFF) as u32;
            if ((id == ID_REN_FIND || id == ID_REN_REPL) && code == EN_CHANGE)
                || id == ID_REN_REGEX
            {
                st.refresh_preview();
            } else if id == ID_REN_OK {
                match st.execute_rename() {
                    Ok(n) => {
                        st.renamed_count = n;
                        st.done = true;
                    }
                    Err(err) => {
                        let e = to_wide_null(&err);
                        unsafe {
                            windows::Win32::UI::WindowsAndMessaging::MessageBoxW(
                                Some(hwnd),
                                PCWSTR(e.as_ptr()),
                                w!("重命名失败"),
                                windows::Win32::UI::WindowsAndMessaging::MB_OK
                                    | windows::Win32::UI::WindowsAndMessaging::MB_ICONWARNING,
                            );
                        }
                    }
                }
            } else if id == ID_REN_CANCEL {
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

pub fn read_hwnd_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let got = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..got as usize])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_batch_renames_regex_and_tokens() {
        let paths = vec![
            r"C:\photos\IMG_001.jpg".to_string(),
            r"C:\photos\IMG_002.jpg".to_string(),
        ];
        let pairs = compute_batch_renames(&paths, r"^IMG_(\d+)\.jpg$", "trip_${n}_$1.jpg", true)
            .unwrap();
        assert_eq!(pairs[0].1, PathBuf::from(r"C:\photos\trip_1_001.jpg"));
        assert_eq!(pairs[1].1, PathBuf::from(r"C:\photos\trip_2_002.jpg"));

        let pairs2 = compute_batch_renames(&paths, "", "${stem}_v${n}.${ext}", false).unwrap();
        assert_eq!(pairs2[0].1, PathBuf::from(r"C:\photos\IMG_001_v1.jpg"));
    }
}
