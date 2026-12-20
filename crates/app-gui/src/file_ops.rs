//! Native Windows file operations: Recycle Bin / Permanent Delete, Cut (`DROPEFFECT_MOVE`),
//! Export (`.efu`/`.csv`/`.txt`), File/Folder pickers, and Single / Batch Regex Renamer.

use crate::backend::GuiBackend;
use crate::shell::to_wide_null;
use crate::theme::ThemePalette;
use regex::Regex;
use std::cell::RefCell;
use std::collections::HashSet;
use std::ffi::c_void;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use windows::Win32::Foundation::{
    GlobalFree, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DeleteObject,
    FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FW_NORMAL, FillRect, HBRUSH, HDC, HFONT,
    SetBkColor, SetTextColor,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{CF_HDROP, DROPEFFECT_MOVE};
use windows::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
    OFN_PATHMUSTEXIST, OPENFILENAMEW,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows::Win32::UI::Shell::{
    DROPFILES, FO_DELETE, FOF_ALLOWUNDO, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
    SHFILEOPSTRUCTW, SHFileOperationW, SIGDN_FILESYSPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BM_GETCHECK, BM_SETCHECK, BS_AUTOCHECKBOX, BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CreateWindowExW,
    DefWindowProcW, DestroyWindow, DispatchMessageW, EN_CHANGE, ES_AUTOHSCROLL, ES_MULTILINE,
    ES_READONLY, GWLP_USERDATA, GetClientRect, GetMessageW, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, HMENU, IDC_ARROW, IDCANCEL, IDOK, IDYES,
    IsDialogMessageW, LoadCursorW, MB_ICONWARNING, MB_OK, MB_YESNO, MSG, MessageBoxW,
    PostQuitMessage, RegisterClassExW, SW_SHOW, SendMessageW, SetWindowLongPtrW, SetWindowTextW,
    ShowWindow, TranslateMessage, WINDOW_STYLE, WM_CLOSE, WM_COMMAND, WM_CTLCOLORBTN,
    WM_CTLCOLOREDIT, WM_CTLCOLORSTATIC, WM_DESTROY, WM_ERASEBKGND, WM_SETFONT, WNDCLASSEXW,
    WS_BORDER, WS_CAPTION, WS_CHILD, WS_OVERLAPPED, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WS_VSCROLL,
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

/// Cuts file path(s) to the Windows clipboard (`CF_HDROP` + `Preferred DropEffect = DROPEFFECT_MOVE`),
/// freeing `HGLOBAL` handles on any failure path.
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
            let _ = GlobalFree(Some(hdrop));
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
        if !ok1 {
            let _ = GlobalFree(Some(hdrop));
            let _ = CloseClipboard();
            return false;
        }

        let fmt_effect = RegisterClipboardFormatW(w!("Preferred DropEffect"));
        if fmt_effect != 0
            && let Ok(heff) = GlobalAlloc(GMEM_MOVEABLE, 4)
        {
            let eptr = GlobalLock(heff) as *mut u32;
            if eptr.is_null() {
                let _ = GlobalFree(Some(heff));
            } else {
                *eptr = DROPEFFECT_MOVE.0;
                let _ = GlobalUnlock(heff);
                if SetClipboardData(fmt_effect, Some(HANDLE(heff.0))).is_err() {
                    let _ = GlobalFree(Some(heff));
                }
            }
        }

        let _ = CloseClipboard();
        ok1
    }
}

/// Resolves the output path and export format (`"efu"`, `"csv"`, or `"txt"`) from the user's
/// picked path and `OPENFILENAMEW::nFilterIndex`.
pub fn resolve_export_path_and_format(
    mut path: PathBuf,
    filter_index: u32,
) -> (PathBuf, &'static str) {
    let filter_ext = match filter_index {
        2 => "csv",
        3 => "txt",
        _ => "efu",
    };
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
    {
        Some(ref e) if e == "csv" => (path, "csv"),
        Some(ref e) if e == "txt" => (path, "txt"),
        Some(ref e) if e == "efu" => (path, "efu"),
        Some(ref e) if !e.is_empty() => (path, filter_ext),
        _ => {
            path.set_extension(filter_ext);
            (path, filter_ext)
        }
    }
}

/// Prompts the user with a native Save File dialog and returns the picked output path
/// without loading rows upfront, enabling unbounded off-thread streaming export.
pub fn pick_export_path_dialog(hwnd: HWND) -> Option<PathBuf> {
    let filter: Vec<u16> =
        "Everything 文件列表 (*.efu)\0*.efu\0CSV 表格 (*.csv)\0*.csv\0纯文本路径 (*.txt)\0*.txt\0\0"
            .encode_utf16()
            .collect();
    let mut file_buf = vec![0u16; 1024];
    let default_name: Vec<u16> = "results".encode_utf16().collect();
    file_buf[..default_name.len()].copy_from_slice(&default_name);
    let title = to_wide_null("导出搜索结果");

    let mut ofn = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: PCWSTR(filter.as_ptr()),
        nFilterIndex: 1,
        lpstrFile: PWSTR(file_buf.as_mut_ptr()),
        nMaxFile: file_buf.len() as u32,
        lpstrTitle: PCWSTR(title.as_ptr()),
        lpstrDefExt: PCWSTR::null(),
        Flags: OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };

    let picked = unsafe { GetSaveFileNameW(&mut ofn).as_bool() };
    if !picked {
        return None;
    }
    let end = file_buf
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(file_buf.len());
    let raw_path = PathBuf::from(String::from_utf16_lossy(&file_buf[..end]));
    let (path, _fmt) = resolve_export_path_and_format(raw_path.clone(), ofn.nFilterIndex);

    if path != raw_path && path.exists() {
        let prompt = to_wide_null(&format!("文件已存在：\n{}\n\n是否覆盖？", path.display()));
        let choice = unsafe {
            MessageBoxW(
                Some(hwnd),
                PCWSTR(prompt.as_ptr()),
                w!("确认覆盖文件"),
                MB_YESNO | MB_ICONWARNING,
            )
        };
        if choice != IDYES {
            return None;
        }
    }

    Some(path)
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
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
        ..Default::default()
    };

    if unsafe { GetOpenFileNameW(&mut ofn).as_bool() } {
        let end = file_buf
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(file_buf.len());
        Some(PathBuf::from(String::from_utf16_lossy(&file_buf[..end])))
    } else {
        None
    }
}

/// Opens the modern Windows 11 Folder Picker (`IFileOpenDialog` + `FOS_PICKFOLDERS`).
pub fn pick_folder_dialog(hwnd: HWND) -> Option<PathBuf> {
    unsafe {
        let dlg: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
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

/// Validates a single Windows filename component, rejecting path separators, traversal (`..`),
/// drive prefixes (`C:\foo`), trailing dots/spaces, control chars, forbidden chars, and DOS devices.
pub fn validate_new_filename(name: &str) -> Result<(), String> {
    if name.trim().is_empty() {
        return Err("文件名不能为空".into());
    }
    if name == "." || name == ".." {
        return Err("文件名不能为 . 或 ..".into());
    }
    if name.contains(['\\', '/', '\0']) {
        return Err("文件名不能包含路径分隔符（\\ 或 /）".into());
    }
    if name
        .chars()
        .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) < 0x20)
    {
        return Err("文件名包含 Windows 非法字符 (< > : \" | ? *) 或控制字符".into());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("Windows 文件名不能以空格或点号结尾".into());
    }

    // Reject reserved Windows DOS device names (CON, PRN, AUX, NUL, COM1-9, LPT1-9).
    let base_upper = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    if matches!(
        base_upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return Err(format!("文件名不能使用 Windows 保留设备名 ({base_upper})"));
    }

    let mut comps = Path::new(name).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err("文件名必须是单个合法路径组件，不能包含盘符或目录跳转".into()),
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
        // Omit the dot before `${ext}` on extensionless files/folders (e.g. `${stem}_${n}.${ext}` -> `README_1`).
        let repl_template = if ext.is_empty() {
            replace.replace(".${ext}", "")
        } else {
            replace.to_string()
        };
        // In regex mode, escape literal `$` inside filename stem/ext so `Regex::replace_all`
        // does not misinterpret `$5` or `$foo` in a filename as a capture group.
        let (stem_sub, ext_sub) = if compiled_re.is_some() {
            (stem.replace('$', "$$"), ext.replace('$', "$$"))
        } else {
            (stem.to_string(), ext.to_string())
        };
        let expanded_repl = repl_template
            .replace("${n}", &seq)
            .replace("${stem}", &stem_sub)
            .replace("${ext}", &ext_sub);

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

        validate_new_filename(&new_name)
            .map_err(|e| format!("第 {} 项（{name} -> {new_name}）: {e}", idx + 1))?;
        out.push((old_path.clone(), parent.join(&new_name)));
    }
    Ok(out)
}

fn is_same_dir_case_only_rename(old_p: &Path, new_p: &Path) -> bool {
    if old_p == new_p || old_p.parent() != new_p.parent() {
        return false;
    }
    match (
        old_p.file_name().and_then(|s| s.to_str()),
        new_p.file_name().and_then(|s| s.to_str()),
    ) {
        (Some(a), Some(b)) => a != b && a.to_lowercase() == b.to_lowercase(),
        _ => false,
    }
}

/// Structured outcome of a batch rename so partial failures preserve `succeeded`
/// and retain only the un-renamed paths for retry.
#[derive(Debug, Default)]
pub struct BatchRenameOutcome {
    pub succeeded: usize,
    pub remaining_paths: Vec<String>,
    pub errors: Vec<String>,
}

impl BatchRenameOutcome {
    pub fn format_error_message(&self) -> Option<String> {
        if self.errors.is_empty() {
            return None;
        }
        let preview = self
            .errors
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n");
        let extra = if self.errors.len() > 5 {
            format!("\n...以及另外 {} 项失败", self.errors.len() - 5)
        } else {
            String::new()
        };
        Some(format!(
            "已完成 {} 项，但有 {} 项重命名失败：\n{preview}{extra}",
            self.succeeded,
            self.errors.len()
        ))
    }
}

/// Executes validated batch renames, allowing NTFS case-only renames, preserving partial progress,
/// and retaining only un-renamed paths when any item fails.
pub fn execute_batch_renames(pairs: &[(PathBuf, PathBuf)]) -> BatchRenameOutcome {
    // Reject colliding targets within the same batch before touching the filesystem.
    let mut seen_targets: HashSet<String> = HashSet::with_capacity(pairs.len());
    for (_, new_p) in pairs {
        let key = new_p.to_string_lossy().to_lowercase();
        if !seen_targets.insert(key) {
            return BatchRenameOutcome {
                succeeded: 0,
                remaining_paths: pairs
                    .iter()
                    .map(|(old_p, _)| old_p.to_string_lossy().into_owned())
                    .collect(),
                errors: vec![format!("目标文件名重复冲突: {}", new_p.display())],
            };
        }
    }

    let mut outcome = BatchRenameOutcome::default();
    for (old_p, new_p) in pairs {
        if old_p == new_p {
            outcome
                .remaining_paths
                .push(old_p.to_string_lossy().into_owned());
            continue;
        }
        let case_only = is_same_dir_case_only_rename(old_p, new_p);
        if !case_only && new_p.exists() {
            outcome
                .errors
                .push(format!("目标已存在: {}", new_p.display()));
            outcome
                .remaining_paths
                .push(old_p.to_string_lossy().into_owned());
            continue;
        }
        match std::fs::rename(old_p, new_p) {
            Ok(()) => outcome.succeeded += 1,
            Err(e) => {
                outcome
                    .errors
                    .push(format!("{} -> {}: {e}", old_p.display(), new_p.display()));
                outcome
                    .remaining_paths
                    .push(old_p.to_string_lossy().into_owned());
            }
        }
    }
    outcome
}

// ============================================================================
// Single-Item Rename & Multi-Item Batch Regex Renamer Native Modal Dialog
// ============================================================================

const ID_REN_OK: usize = IDOK.0 as usize;
const ID_REN_CANCEL: usize = IDCANCEL.0 as usize;
const ID_REN_FIND: usize = 3101;
const ID_REN_REPL: usize = 3102;
const ID_REN_REGEX: usize = 3103;
const ID_REN_PREVIEW: usize = 3104;

struct RenameModalState {
    paths: Vec<String>,
    single_mode: bool,
    async_backend: Option<GuiBackend>,
    notify_hwnd_raw: usize,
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

impl Drop for RenameModalState {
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

impl RenameModalState {
    fn compute_preview_text(&self) -> Option<(HWND, String)> {
        if self.single_mode || self.preview_edit.is_invalid() {
            return None;
        }
        let find = read_hwnd_text(self.find_edit);
        let repl = read_hwnd_text(self.repl_edit);
        let use_re = unsafe { SendMessageW(self.regex_chk, BM_GETCHECK, None, None).0 != 0 };
        let sample_len = self.paths.len().min(200);
        let preview_txt =
            match compute_batch_renames(&self.paths[..sample_len], &find, &repl, use_re) {
                Ok(pairs) => {
                    let mut buf = String::new();
                    for (old_p, new_p) in &pairs {
                        let o = old_p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                        let n = new_p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                        buf.push_str(&format!("{o}   →   {n}\r\n"));
                    }
                    if self.paths.len() > sample_len {
                        buf.push_str(&format!(
                            "...（仅预览前 {sample_len} 项，共 {} 项）",
                            self.paths.len()
                        ));
                    }
                    buf
                }
                Err(e) => e,
            };
        Some((self.preview_edit, preview_txt))
    }

    fn execute_rename(&self) -> BatchRenameOutcome {
        if self.single_mode {
            let new_name = read_hwnd_text(self.find_edit).trim().to_string();
            if let Err(err) = validate_new_filename(&new_name) {
                return BatchRenameOutcome {
                    succeeded: 0,
                    remaining_paths: self.paths.clone(),
                    errors: vec![err],
                };
            }
            let old_p = PathBuf::from(&self.paths[0]);
            let new_p = old_p
                .parent()
                .unwrap_or_else(|| Path::new(""))
                .join(&new_name);
            if old_p == new_p {
                return BatchRenameOutcome::default();
            }
            let case_only = is_same_dir_case_only_rename(&old_p, &new_p);
            if !case_only && new_p.exists() {
                return BatchRenameOutcome {
                    succeeded: 0,
                    remaining_paths: self.paths.clone(),
                    errors: vec![format!("目标文件已存在: {}", new_p.display())],
                };
            }
            match std::fs::rename(&old_p, &new_p) {
                Ok(()) => BatchRenameOutcome {
                    succeeded: 1,
                    remaining_paths: Vec::new(),
                    errors: Vec::new(),
                },
                Err(e) => BatchRenameOutcome {
                    succeeded: 0,
                    remaining_paths: self.paths.clone(),
                    errors: vec![format!("重命名失败: {e}")],
                },
            }
        } else {
            let find = read_hwnd_text(self.find_edit);
            let repl = read_hwnd_text(self.repl_edit);
            let use_re = unsafe { SendMessageW(self.regex_chk, BM_GETCHECK, None, None).0 != 0 };
            match compute_batch_renames(&self.paths, &find, &repl, use_re) {
                Ok(pairs) => execute_batch_renames(&pairs),
                Err(err) => BatchRenameOutcome {
                    succeeded: 0,
                    remaining_paths: self.paths.clone(),
                    errors: vec![err],
                },
            }
        }
    }
}

fn centered_pos(owner: HWND, w: i32, h: i32) -> (i32, i32) {
    let mut orc = RECT::default();
    if unsafe { GetWindowRect(owner, &mut orc) }.is_ok() {
        let x = orc.left + ((orc.right - orc.left) - w) / 2;
        let y = orc.top + ((orc.bottom - orc.top) - h) / 2;
        (x.max(20), y.max(20))
    } else {
        (200, 160)
    }
}

/// Shows a sleek single-item rename modal (when 1 item selected) or Batch Regex Renamer (when 2+ selected).
/// Batches larger than 500 items execute on a background thread and report completion via `WM_APP_OP_DONE`.
pub fn show_rename_dialog(
    hwnd: HWND,
    paths: &[String],
    palette: ThemePalette,
    async_backend: Option<GuiBackend>,
) -> usize {
    if paths.is_empty() {
        return 0;
    }
    let single_mode = paths.len() == 1;

    unsafe {
        let Ok(hinst) = GetModuleHandleW(None) else {
            return 0;
        };
        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let sc = |px: i32| (px * dpi) / 96;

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

        let (base_w, base_h, title) = if single_mode {
            (460, 155, w!("重命名"))
        } else {
            (620, 430, w!("批量重命名（支持正则与 ${n} 编号）"))
        };
        let w_px = sc(base_w);
        let h_px = sc(base_h);
        let (x_px, y_px) = centered_pos(hwnd, w_px, h_px);

        let Ok(dlg) = CreateWindowExW(
            Default::default(),
            cls,
            title,
            WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
            x_px,
            y_px,
            w_px,
            h_px,
            Some(hwnd),
            None,
            Some(hinst.into()),
            None,
        ) else {
            return 0;
        };

        crate::theme::apply_window_theme(dlg, dlg, palette);
        let font = CreateFontW(
            -sc(15).max(11),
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

        let state_rc = Rc::new(RefCell::new(RenameModalState {
            paths: paths.to_vec(),
            single_mode,
            async_backend,
            notify_hwnd_raw: hwnd.0 as usize,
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
        }));

        let add_lbl = |text: &str, x: i32, y: i32, w: i32, h: i32| {
            let tw = to_wide_null(text);
            if let Ok(c) = CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                PCWSTR(tw.as_ptr()),
                WS_CHILD | WS_VISIBLE,
                sc(x),
                sc(y),
                sc(w),
                sc(h),
                Some(dlg),
                None,
                Some(hinst.into()),
                None,
            ) {
                SendMessageW(
                    c,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
            }
        };

        let controls_ok = (|| -> Option<()> {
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
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_BORDER
                        | WS_TABSTOP
                        | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                    sc(16),
                    sc(42),
                    sc(412),
                    sc(28),
                    Some(dlg),
                    Some(HMENU(ID_REN_FIND as *mut c_void)),
                    Some(hinst.into()),
                    None,
                )
                .ok()?;
                SendMessageW(
                    edit,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
                let sel_end = cur_name
                    .rfind('.')
                    .filter(|&d| d > 0)
                    .map(|d| cur_name[..d].encode_utf16().count())
                    .unwrap_or_else(|| cur_name.encode_utf16().count());
                SendMessageW(
                    edit,
                    0x00B1,
                    Some(WPARAM(0)),
                    Some(LPARAM(sel_end as isize)),
                );
                state_rc.borrow_mut().find_edit = edit;

                create_btn(
                    dlg,
                    hinst.into(),
                    font,
                    "确定",
                    ID_REN_OK,
                    sc(250),
                    sc(82),
                    sc(84),
                    sc(30),
                    true,
                )?;
                create_btn(
                    dlg,
                    hinst.into(),
                    font,
                    "取消",
                    ID_REN_CANCEL,
                    sc(344),
                    sc(82),
                    sc(84),
                    sc(30),
                    false,
                )?;
            } else {
                add_lbl(
                    &format!("已选 {} 项 — 查找模式（留空匹配整个文件名）：", paths.len()),
                    16,
                    14,
                    570,
                    20,
                );
                let find_e = CreateWindowExW(
                    Default::default(),
                    w!("EDIT"),
                    PCWSTR::null(),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_BORDER
                        | WS_TABSTOP
                        | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                    sc(16),
                    sc(36),
                    sc(450),
                    sc(26),
                    Some(dlg),
                    Some(HMENU(ID_REN_FIND as *mut c_void)),
                    Some(hinst.into()),
                    None,
                )
                .ok()?;
                SendMessageW(
                    find_e,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
                state_rc.borrow_mut().find_edit = find_e;

                let chk = CreateWindowExW(
                    Default::default(),
                    w!("BUTTON"),
                    w!("正则"),
                    WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_AUTOCHECKBOX as u32),
                    sc(478),
                    sc(38),
                    sc(95),
                    sc(22),
                    Some(dlg),
                    Some(HMENU(ID_REN_REGEX as *mut c_void)),
                    Some(hinst.into()),
                    None,
                )
                .ok()?;
                SendMessageW(
                    chk,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
                SendMessageW(chk, BM_SETCHECK, Some(WPARAM(1)), None);
                state_rc.borrow_mut().regex_chk = chk;

                add_lbl(
                    "替换为（支持 $1、${n} 序号、${stem} 原名、${ext} 扩展名）：",
                    16,
                    70,
                    570,
                    20,
                );
                let repl_def = to_wide_null("${stem}_${n}.${ext}");
                let repl_e = CreateWindowExW(
                    Default::default(),
                    w!("EDIT"),
                    PCWSTR(repl_def.as_ptr()),
                    WS_CHILD
                        | WS_VISIBLE
                        | WS_BORDER
                        | WS_TABSTOP
                        | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                    sc(16),
                    sc(92),
                    sc(570),
                    sc(26),
                    Some(dlg),
                    Some(HMENU(ID_REN_REPL as *mut c_void)),
                    Some(hinst.into()),
                    None,
                )
                .ok()?;
                SendMessageW(
                    repl_e,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
                state_rc.borrow_mut().repl_edit = repl_e;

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
                    sc(16),
                    sc(148),
                    sc(570),
                    sc(194),
                    Some(dlg),
                    Some(HMENU(ID_REN_PREVIEW as *mut c_void)),
                    Some(hinst.into()),
                    None,
                )
                .ok()?;
                SendMessageW(
                    prev,
                    WM_SETFONT,
                    Some(WPARAM(font.0 as usize)),
                    Some(LPARAM(1)),
                );
                state_rc.borrow_mut().preview_edit = prev;

                create_btn(
                    dlg,
                    hinst.into(),
                    font,
                    "执行重命名",
                    ID_REN_OK,
                    sc(396),
                    sc(352),
                    sc(96),
                    sc(30),
                    true,
                )?;
                create_btn(
                    dlg,
                    hinst.into(),
                    font,
                    "取消",
                    ID_REN_CANCEL,
                    sc(502),
                    sc(352),
                    sc(84),
                    sc(30),
                    false,
                )?;
            }
            Some(())
        })();

        if controls_ok.is_none() {
            let _ = DestroyWindow(dlg);
            return 0;
        }

        if let Some((prev_hwnd, txt)) = state_rc.borrow().compute_preview_text() {
            let w = to_wide_null(&txt);
            let _ = SetWindowTextW(prev_hwnd, PCWSTR(w.as_ptr()));
        }

        let raw_ptr = Rc::into_raw(Rc::clone(&state_rc));
        SetWindowLongPtrW(dlg, GWLP_USERDATA, raw_ptr as isize);

        let focus_hwnd = state_rc.borrow().find_edit;
        let _ = EnableWindow(hwnd, false);
        let _ = ShowWindow(dlg, SW_SHOW);
        let _ = SetFocus(Some(focus_hwnd));

        let mut msg = MSG::default();
        loop {
            if state_rc.borrow().done {
                break;
            }
            let ret = GetMessageW(&mut msg, None, 0, 0).0;
            if ret < 0 {
                break;
            }
            if ret == 0 {
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            if crate::dialogs::handle_modal_edit_ctrl_a(&msg) {
                continue;
            }
            if IsDialogMessageW(dlg, &msg).as_bool() {
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let count = state_rc.borrow().renamed_count;
        // Zero GWLP_USERDATA BEFORE DestroyWindow so no late WM_DESTROY touches dangling pointers.
        SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
        let _ = EnableWindow(hwnd, true);
        let _ = DestroyWindow(dlg);
        let _ = SetFocus(Some(hwnd));
        // Balance the `Rc::into_raw` reference held by GWLP_USERDATA.
        drop(Rc::from_raw(raw_ptr));
        count
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn create_btn(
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
    let lw = to_wide_null(label);
    let style = if default {
        BS_DEFPUSHBUTTON
    } else {
        BS_PUSHBUTTON
    };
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
        .ok()?;
        SendMessageW(
            b,
            WM_SETFONT,
            Some(WPARAM(font.0 as usize)),
            Some(LPARAM(1)),
        );
        Some(b)
    }
}

fn clone_rename_rc(hwnd: HWND) -> Option<Rc<RefCell<RenameModalState>>> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const RefCell<RenameModalState>;
    if ptr.is_null() {
        None
    } else {
        unsafe {
            Rc::increment_strong_count(ptr);
            Some(Rc::from_raw(ptr))
        }
    }
}

unsafe extern "system" fn rename_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let Some(state_rc) = clone_rename_rc(hwnd) else {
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
        WM_CTLCOLOREDIT => {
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
            if ((id == ID_REN_FIND || id == ID_REN_REPL) && code == EN_CHANGE) || id == ID_REN_REGEX
            {
                let preview = state_rc
                    .try_borrow()
                    .ok()
                    .and_then(|st| st.compute_preview_text());
                if let Some((prev_hwnd, txt)) = preview {
                    let w = to_wide_null(&txt);
                    unsafe {
                        let _ = SetWindowTextW(prev_hwnd, PCWSTR(w.as_ptr()));
                    }
                }
            } else if id == ID_REN_OK {
                let async_spec = state_rc.try_borrow().ok().and_then(|st| {
                    if !st.single_mode && st.paths.len() > 500 && st.async_backend.is_some() {
                        let find = read_hwnd_text(st.find_edit);
                        let repl = read_hwnd_text(st.repl_edit);
                        let use_re =
                            unsafe { SendMessageW(st.regex_chk, BM_GETCHECK, None, None).0 != 0 };
                        Some((
                            st.paths.clone(),
                            find,
                            repl,
                            use_re,
                            st.async_backend.clone().unwrap(),
                            st.notify_hwnd_raw,
                        ))
                    } else {
                        None
                    }
                });
                if let Some((all_paths, find, repl, use_re, backend, notify_raw)) = async_spec {
                    match compute_batch_renames(&all_paths, &find, &repl, use_re) {
                        Ok(pairs) => {
                            let _ = std::thread::Builder::new()
                                .name("gui-batch-rename".into())
                                .spawn(move || {
                                    let outcome = execute_batch_renames(&pairs);
                                    if let Some(err) = outcome.format_error_message() {
                                        backend
                                            .push_op_notification("批量重命名部分失败".into(), err);
                                    } else {
                                        backend.push_op_notification(
                                            "批量重命名完成".into(),
                                            format!("已成功重命名 {} 项。", outcome.succeeded),
                                        );
                                    }
                                    crate::backend::post_ui(
                                        notify_raw,
                                        crate::backend::WM_APP_INDEX_READY,
                                    );
                                });
                            if let Ok(mut st) = state_rc.try_borrow_mut() {
                                st.done = true;
                            }
                        }
                        Err(err) => {
                            let e = to_wide_null(&err);
                            unsafe {
                                MessageBoxW(
                                    Some(hwnd),
                                    PCWSTR(e.as_ptr()),
                                    w!("重命名规则无效"),
                                    MB_OK | MB_ICONWARNING,
                                );
                            }
                        }
                    }
                    return LRESULT(0);
                }
                let outcome_opt = state_rc.try_borrow().ok().map(|st| st.execute_rename());
                if let Some(outcome) = outcome_opt {
                    let err_msg = outcome.format_error_message();
                    let preview_update = if let Ok(mut st) = state_rc.try_borrow_mut() {
                        st.renamed_count += outcome.succeeded;
                        if err_msg.is_none() {
                            st.done = true;
                            None
                        } else {
                            // Retain only un-renamed paths so retry never re-attempts already-moved files.
                            st.paths = outcome.remaining_paths;
                            st.compute_preview_text()
                        }
                    } else {
                        None
                    };
                    if let Some((prev_hwnd, txt)) = preview_update {
                        let w = to_wide_null(&txt);
                        unsafe {
                            let _ = SetWindowTextW(prev_hwnd, PCWSTR(w.as_ptr()));
                        }
                    }
                    if let Some(err) = err_msg {
                        // Borrow is fully dropped before MessageBoxW pumps messages!
                        let e = to_wide_null(&err);
                        unsafe {
                            MessageBoxW(
                                Some(hwnd),
                                PCWSTR(e.as_ptr()),
                                w!("重命名失败"),
                                MB_OK | MB_ICONWARNING,
                            );
                        }
                    }
                }
            } else if id == ID_REN_CANCEL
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
        let pairs =
            compute_batch_renames(&paths, r"^IMG_(\d+)\.jpg$", "trip_${n}_$1.jpg", true).unwrap();
        assert_eq!(pairs[0].1, PathBuf::from(r"C:\photos\trip_1_001.jpg"));
        assert_eq!(pairs[1].1, PathBuf::from(r"C:\photos\trip_2_002.jpg"));

        let pairs2 = compute_batch_renames(&paths, "", "${stem}_v${n}.${ext}", false).unwrap();
        assert_eq!(pairs2[0].1, PathBuf::from(r"C:\photos\IMG_001_v1.jpg"));
    }

    #[test]
    fn test_batch_rename_rejects_path_traversal_and_drive_prefix() {
        assert!(validate_new_filename("..\\evil.txt").is_err());
        assert!(validate_new_filename("a/b.txt").is_err());
        assert!(validate_new_filename("a\\b.txt").is_err());
        assert!(validate_new_filename("..").is_err());
        assert!(validate_new_filename(".").is_err());
        assert!(validate_new_filename("").is_err());
        assert!(validate_new_filename("   ").is_err());
        assert!(validate_new_filename(r"C:\Windows\foo.txt").is_err());
        assert!(validate_new_filename("C:foo.txt").is_err());
        assert!(validate_new_filename("trailing.").is_err());
        assert!(validate_new_filename("CON.txt").is_err());
        assert!(validate_new_filename("valid_name-1.txt").is_ok());

        let paths = vec![r"C:\dir\a.txt".to_string()];
        assert!(compute_batch_renames(&paths, "", r"..\escaped.txt", false).is_err());
        assert!(compute_batch_renames(&paths, "", r"C:\other\b.txt", false).is_err());
    }

    #[test]
    fn test_batch_rename_extensionless_and_dollar_in_regex() {
        // Default template on extensionless file/folder must not leave a trailing '.'
        let paths = vec![
            r"C:\docs\README".to_string(),
            r"C:\docs\Makefile".to_string(),
        ];
        let pairs = compute_batch_renames(&paths, "", "${stem}_${n}.${ext}", false).unwrap();
        assert_eq!(pairs[0].1, PathBuf::from(r"C:\docs\README_1"));
        assert_eq!(pairs[1].1, PathBuf::from(r"C:\docs\Makefile_2"));

        // Literal '$' in filename stem must survive regex mode without being eaten as capture group
        let dollar_paths = vec![r"C:\shop\price$5.txt".to_string()];
        let dpairs =
            compute_batch_renames(&dollar_paths, r"^(.+)\.txt$", "${stem}_${n}.bak", true).unwrap();
        assert_eq!(dpairs[0].1, PathBuf::from(r"C:\shop\price$5_1.bak"));
    }

    #[test]
    fn test_execute_batch_renames_allows_case_only_and_reports_errors() {
        let tmp = std::env::temp_dir().join(format!(
            "rust_everything_rename_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        let src = tmp.join("IMG_CASE.JPG");
        let dst = tmp.join("img_case.jpg");
        std::fs::write(&src, b"ok").unwrap();

        // Case-only rename on Windows NTFS must succeed!
        let outcome = execute_batch_renames(&[(src.clone(), dst.clone())]);
        assert_eq!(outcome.succeeded, 1);
        assert!(outcome.errors.is_empty());
        assert!(outcome.remaining_paths.is_empty());
        assert!(dst.exists());

        // Partial failure preserves succeeded count and retains ONLY the failed path for retry
        let ok_src = tmp.join("ok_src.txt");
        let ok_dst = tmp.join("ok_dst.txt");
        let missing = tmp.join("does_not_exist.txt");
        let target = tmp.join("target.txt");
        std::fs::write(&ok_src, b"data").unwrap();
        let partial =
            execute_batch_renames(&[(ok_src.clone(), ok_dst.clone()), (missing.clone(), target)]);
        assert_eq!(partial.succeeded, 1);
        assert_eq!(partial.errors.len(), 1);
        assert_eq!(
            partial.remaining_paths,
            vec![missing.to_string_lossy().into_owned()]
        );
        assert!(ok_dst.exists());
        assert!(partial.format_error_message().is_some());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_resolve_export_path_and_format_respects_filter_index() {
        assert_eq!(
            resolve_export_path_and_format(PathBuf::from(r"C:\tmp\out"), 1),
            (PathBuf::from(r"C:\tmp\out.efu"), "efu")
        );
        assert_eq!(
            resolve_export_path_and_format(PathBuf::from(r"C:\tmp\out"), 2),
            (PathBuf::from(r"C:\tmp\out.csv"), "csv")
        );
        assert_eq!(
            resolve_export_path_and_format(PathBuf::from(r"C:\tmp\out"), 3),
            (PathBuf::from(r"C:\tmp\out.txt"), "txt")
        );
        assert_eq!(
            resolve_export_path_and_format(PathBuf::from(r"C:\tmp\custom.csv"), 1),
            (PathBuf::from(r"C:\tmp\custom.csv"), "csv")
        );
    }
}
