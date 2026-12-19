use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;
use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, E_FAIL, GlobalFree, HANDLE,
    HWND, LPARAM, LRESULT, POINT, S_OK, WPARAM,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DoDragDrop,
    IDropSource, IDropSource_Impl,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, HIMAGELIST, MEASUREITEMSTRUCT, ODT_MENU};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFOEX, CMF_NORMAL, DROPFILES, DefSubclassProc,
    IContextMenu, IContextMenu2, IContextMenu3, IShellFolder, RemoveWindowSubclass,
    SEE_MASK_INVOKEIDLIST, SHBindToParent, SHELLEXECUTEINFOW, SHGFI_SMALLICON, SHGFI_SYSICONINDEX,
    SHGFI_USEFILEATTRIBUTES, SHFILEINFOW, SHGetFileInfoW, SHOpenFolderAndSelectItems,
    SHParseDisplayName, SetWindowSubclass, ShellExecuteExW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, DestroyMenu, PostMessageW, SW_SHOWNORMAL, SetForegroundWindow, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR,
    WM_NCDESTROY, WM_NULL,
};
use windows::core::{HRESULT, Interface, PCSTR, PCWSTR, implement, w};

const CONTEXT_MENU_SUBCLASS_ID: usize = 0x5245_434D;

pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Retrieves the shared Windows System Small Icon ImageList handle for ListView (`LVM_SETIMAGELIST`).
pub fn system_small_image_list() -> HIMAGELIST {
    let mut sfi = SHFILEINFOW::default();
    // SAFETY: Queries system image list handle without touching disk (`SHGFI_USEFILEATTRIBUTES`).
    let raw = unsafe {
        SHGetFileInfoW(
            w!("file.txt"),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
        )
    };
    HIMAGELIST(raw as isize)
}

/// Zero-disk-I/O extension-keyed system icon index cache for 60/120fps Virtual ListView scrolling.
pub struct IconCache {
    folder_icon: i32,
    default_file_icon: i32,
    by_ext: HashMap<String, i32>,
}

impl IconCache {
    pub fn new() -> Self {
        let folder_icon = query_sys_icon_index("folder", true);
        let default_file_icon = query_sys_icon_index("file", false);
        Self {
            folder_icon,
            default_file_icon,
            by_ext: HashMap::with_capacity(128),
        }
    }

    pub fn icon_for(&mut self, name: &str, is_dir: bool) -> i32 {
        if is_dir {
            return self.folder_icon;
        }
        let Some(dot) = name.rfind('.') else {
            return self.default_file_icon;
        };
        if dot == 0 || dot + 1 >= name.len() {
            return self.default_file_icon;
        }
        let ext = name[dot..].to_ascii_lowercase();
        if let Some(&idx) = self.by_ext.get(&ext) {
            return idx;
        }
        let fake_name = format!("f{ext}");
        let idx = query_sys_icon_index(&fake_name, false);
        self.by_ext.insert(ext, idx);
        idx
    }
}

fn query_sys_icon_index(pseudo_name: &str, is_dir: bool) -> i32 {
    let wide = to_wide_null(pseudo_name);
    let mut sfi = SHFILEINFOW::default();
    let attrs = if is_dir {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    // SAFETY: Pure attribute lookup (`SHGFI_USEFILEATTRIBUTES`), zero disk I/O.
    let res = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attrs,
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | SHGFI_SMALLICON | SHGFI_USEFILEATTRIBUTES,
        )
    };
    if res != 0 { sfi.iIcon } else { -1 }
}

/// Opens a file or folder with the system default handler (`ShellExecuteW`).
pub fn open_path(hwnd: HWND, path: &str) {
    let path_w = to_wide_null(path);
    // SAFETY: Valid null-terminated UTF-16 path passed to `ShellExecuteW`.
    unsafe {
        ShellExecuteW(
            Some(hwnd),
            w!("open"),
            PCWSTR(path_w.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Launches an executable with UAC elevation (`runas` verb).
pub fn launch_elevated(hwnd: HWND, exe: &str, params: &str) {
    let exe_w = to_wide_null(exe);
    let params_w = to_wide_null(params);
    // SAFETY: Requests standard UAC prompt via `ShellExecuteW("runas")`.
    unsafe {
        ShellExecuteW(
            Some(hwnd),
            w!("runas"),
            PCWSTR(exe_w.as_ptr()),
            PCWSTR(params_w.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Opens Windows Explorer and highlights the target file/folder (`SHOpenFolderAndSelectItems`).
pub fn reveal_in_explorer(path: &str) {
    let path_w = to_wide_null(path);
    let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
    // SAFETY: Parses display path into PIDL, selects it in Explorer, then frees PIDL via `CoTaskMemFree`.
    unsafe {
        if SHParseDisplayName(PCWSTR(path_w.as_ptr()), None, &mut pidl, 0, None).is_ok()
            && !pidl.is_null()
        {
            let _ = SHOpenFolderAndSelectItems(pidl, None, 0);
            windows::Win32::System::Com::CoTaskMemFree(Some(pidl as *const c_void));
        }
    }
}

/// Opens the native Windows Properties dialog for `path` (`ShellExecuteExW("properties")`).
pub fn show_properties_dialog(hwnd: HWND, path: &str) -> bool {
    let path_w = to_wide_null(path);
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST,
        hwnd,
        lpVerb: w!("properties"),
        lpFile: PCWSTR(path_w.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    // SAFETY: Valid null-terminated UTF-16 path and `SHELLEXECUTEINFOW` passed to `ShellExecuteExW`.
    unsafe { ShellExecuteExW(&mut sei).is_ok() }
}

/// Copies a UTF-16 string to the Windows clipboard (`CF_UNICODETEXT`), freeing `HGLOBAL` on any error.
pub fn copy_text_to_clipboard(hwnd: HWND, text: &str) -> bool {
    let wide = to_wide_null(text);
    let byte_len = wide.len() * 2;
    // SAFETY: Allocates moveable global memory, copies UTF-16 text, transfers ownership to clipboard on success,
    // or frees it via `GlobalFree` on any failure path.
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, byte_len) else {
            let _ = CloseClipboard();
            return false;
        };
        let ptr = GlobalLock(hmem) as *mut u16;
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            let _ = CloseClipboard();
            return false;
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
        let _ = GlobalUnlock(hmem);
        let ok = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(hmem.0))).is_ok();
        if !ok {
            let _ = GlobalFree(Some(hmem));
        }
        let _ = CloseClipboard();
        ok
    }
}

/// Copies file path(s) as `CF_HDROP` so `Ctrl+V` pastes real files into Explorer / apps.
pub fn copy_files_to_clipboard(hwnd: HWND, paths: &[String]) -> bool {
    if paths.is_empty() {
        return false;
    }
    let mut wide_list: Vec<u16> = Vec::new();
    for p in paths {
        wide_list.extend(p.encode_utf16());
        wide_list.push(0);
    }
    wide_list.push(0); // double-null terminator

    let header_len = size_of::<DROPFILES>();
    let total_bytes = header_len + wide_list.len() * 2;
    // SAFETY: Constructs standard `DROPFILES` + double-null UTF-16 list for `CF_HDROP`,
    // freeing `HGLOBAL` on any error path.
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, total_bytes) else {
            let _ = CloseClipboard();
            return false;
        };
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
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
        let _ = GlobalUnlock(hmem);
        let ok = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hmem.0))).is_ok();
        if !ok {
            let _ = GlobalFree(Some(hmem));
        }
        let _ = CloseClipboard();
        ok
    }
}

struct ContextMenuMsgForwarder {
    cm2: Option<IContextMenu2>,
    cm3: Option<IContextMenu3>,
}

unsafe extern "system" fn context_menu_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid: usize,
    ref_data: usize,
) -> LRESULT {
    if msg == WM_NCDESTROY {
        unsafe {
            let _ = RemoveWindowSubclass(
                hwnd,
                Some(context_menu_subclass_proc),
                CONTEXT_MENU_SUBCLASS_ID,
            );
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }
    }
    if ref_data != 0 {
        let should_forward = match msg {
            WM_DRAWITEM => {
                lparam.0 != 0
                    && unsafe { (*(lparam.0 as *const DRAWITEMSTRUCT)).CtlType == ODT_MENU }
            }
            WM_MEASUREITEM => {
                lparam.0 != 0
                    && unsafe { (*(lparam.0 as *const MEASUREITEMSTRUCT)).CtlType == ODT_MENU }
            }
            WM_INITMENUPOPUP | WM_MENUCHAR => true,
            _ => false,
        };
        if should_forward {
            let fwd = unsafe { &*(ref_data as *const ContextMenuMsgForwarder) };
            if let Some(ref cm3) = fwd.cm3 {
                let mut res = LRESULT(0);
                if unsafe { cm3.HandleMenuMsg2(msg, wparam, lparam, Some(&mut res)) }.is_ok() {
                    return res;
                }
            } else if msg != WM_MENUCHAR
                && let Some(ref cm2) = fwd.cm2
                && unsafe { cm2.HandleMenuMsg(msg, wparam, lparam) }.is_ok()
            {
                return LRESULT(0);
            }
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Shows the authentic Windows Explorer right-click shell context menu (`IContextMenu`/`2`/`3`) for `path`.
pub fn show_explorer_context_menu(hwnd: HWND, path: &str, pt: POINT) -> bool {
    let path_w = to_wide_null(path);
    let mut full_pidl: *mut ITEMIDLIST = std::ptr::null_mut();

    // SAFETY: Uses COM Shell interfaces (`SHParseDisplayName` -> `SHBindToParent` -> `IContextMenu`),
    // forwarding menu owner-draw/submenu messages through `IContextMenu2`/`IContextMenu3`.
    unsafe {
        if SHParseDisplayName(PCWSTR(path_w.as_ptr()), None, &mut full_pidl, 0, None).is_err()
            || full_pidl.is_null()
        {
            return false;
        }

        let mut child_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        let folder_res: windows::core::Result<IShellFolder> =
            SHBindToParent(full_pidl, Some(&mut child_pidl));
        let Ok(folder) = folder_res else {
            windows::Win32::System::Com::CoTaskMemFree(Some(full_pidl as *const c_void));
            return false;
        };
        if child_pidl.is_null() {
            windows::Win32::System::Com::CoTaskMemFree(Some(full_pidl as *const c_void));
            return false;
        }

        let child_arr = [child_pidl as *const ITEMIDLIST];
        let cm_res: windows::core::Result<IContextMenu> =
            folder.GetUIObjectOf(hwnd, &child_arr, None);
        let Ok(cm) = cm_res else {
            windows::Win32::System::Com::CoTaskMemFree(Some(full_pidl as *const c_void));
            return false;
        };

        let Ok(hmenu) = CreatePopupMenu() else {
            windows::Win32::System::Com::CoTaskMemFree(Some(full_pidl as *const c_void));
            return false;
        };

        const ID_FIRST: u32 = 1;
        const ID_LAST: u32 = 0x7FFF;
        if cm.QueryContextMenu(hmenu, 0, ID_FIRST, ID_LAST, CMF_NORMAL).is_ok() {
            let fwd = ContextMenuMsgForwarder {
                cm2: cm.cast::<IContextMenu2>().ok(),
                cm3: cm.cast::<IContextMenu3>().ok(),
            };
            let installed = SetWindowSubclass(
                hwnd,
                Some(context_menu_subclass_proc),
                CONTEXT_MENU_SUBCLASS_ID,
                &fwd as *const ContextMenuMsgForwarder as usize,
            )
            .as_bool();

            let _ = SetForegroundWindow(hwnd);
            let cmd = TrackPopupMenuEx(
                hmenu,
                (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
                pt.x,
                pt.y,
                hwnd,
                None,
            );
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));

            if installed {
                let _ = RemoveWindowSubclass(
                    hwnd,
                    Some(context_menu_subclass_proc),
                    CONTEXT_MENU_SUBCLASS_ID,
                );
            }

            if cmd.0 > 0 {
                let offset = (cmd.0 as u32).saturating_sub(ID_FIRST) as usize;
                let ici = CMINVOKECOMMANDINFOEX {
                    cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                    fMask: CMIC_MASK_PTINVOKE,
                    hwnd,
                    lpVerb: PCSTR(offset as *const u8),
                    nShow: SW_SHOWNORMAL.0,
                    ptInvoke: pt,
                    ..Default::default()
                };
                let _ = cm.InvokeCommand(&ici as *const CMINVOKECOMMANDINFOEX as *const _);
            }
        }

        let _ = DestroyMenu(hmenu);
        windows::Win32::System::Com::CoTaskMemFree(Some(full_pidl as *const c_void));
        true
    }
}

/// Shows the native multi-file Windows Explorer shell context menu when all `paths` share the same
/// parent folder. Returns `false` if items span multiple directories (caller should show fallback menu).
pub fn show_explorer_context_menu_multi(hwnd: HWND, paths: &[String], pt: POINT) -> bool {
    if paths.is_empty() {
        return false;
    }
    if paths.len() == 1 {
        return show_explorer_context_menu(hwnd, &paths[0], pt);
    }
    // Native IShellFolder::GetUIObjectOf requires all child PIDLs to belong to the same parent folder.
    let Some(first_parent) = Path::new(&paths[0]).parent() else {
        return false;
    };
    let first_parent_lower = first_parent.to_string_lossy().to_lowercase();
    if first_parent_lower.is_empty()
        || !paths[1..].iter().all(|p| {
            Path::new(p)
                .parent()
                .is_some_and(|par| par.to_string_lossy().to_lowercase() == first_parent_lower)
        })
    {
        return false;
    }

    unsafe {
        let mut full_pidls: Vec<*mut ITEMIDLIST> = Vec::with_capacity(paths.len());
        let mut child_pidls: Vec<*const ITEMIDLIST> = Vec::with_capacity(paths.len());
        let mut parent_folder: Option<IShellFolder> = None;

        for path in paths {
            let path_w = to_wide_null(path);
            let mut full_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            if SHParseDisplayName(PCWSTR(path_w.as_ptr()), None, &mut full_pidl, 0, None).is_err()
                || full_pidl.is_null()
            {
                continue;
            }
            let mut child_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            let bound: windows::core::Result<IShellFolder> =
                SHBindToParent(full_pidl, Some(&mut child_pidl));
            if let Ok(folder) = bound
                && !child_pidl.is_null()
            {
                if parent_folder.is_none() {
                    parent_folder = Some(folder);
                }
                full_pidls.push(full_pidl);
                child_pidls.push(child_pidl as *const ITEMIDLIST);
            } else {
                windows::Win32::System::Com::CoTaskMemFree(Some(full_pidl as *const c_void));
            }
        }

        let mut shown = false;
        if let Some(folder) = parent_folder
            && !child_pidls.is_empty()
            && let Ok(cm) = folder.GetUIObjectOf::<IContextMenu>(hwnd, &child_pidls, None)
            && let Ok(hmenu) = CreatePopupMenu()
        {
            const ID_FIRST: u32 = 1;
            const ID_LAST: u32 = 0x7FFF;
            if cm
                .QueryContextMenu(hmenu, 0, ID_FIRST, ID_LAST, CMF_NORMAL)
                .is_ok()
            {
                let fwd = ContextMenuMsgForwarder {
                    cm2: cm.cast::<IContextMenu2>().ok(),
                    cm3: cm.cast::<IContextMenu3>().ok(),
                };
                let installed = SetWindowSubclass(
                    hwnd,
                    Some(context_menu_subclass_proc),
                    CONTEXT_MENU_SUBCLASS_ID,
                    &fwd as *const ContextMenuMsgForwarder as usize,
                )
                .as_bool();

                let _ = SetForegroundWindow(hwnd);
                let cmd = TrackPopupMenuEx(
                    hmenu,
                    (TPM_RETURNCMD | TPM_RIGHTBUTTON).0,
                    pt.x,
                    pt.y,
                    hwnd,
                    None,
                );
                let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));

                if installed {
                    let _ = RemoveWindowSubclass(
                        hwnd,
                        Some(context_menu_subclass_proc),
                        CONTEXT_MENU_SUBCLASS_ID,
                    );
                }

                if cmd.0 > 0 {
                    let offset = (cmd.0 as u32).saturating_sub(ID_FIRST) as usize;
                    let ici = CMINVOKECOMMANDINFOEX {
                        cbSize: size_of::<CMINVOKECOMMANDINFOEX>() as u32,
                        fMask: CMIC_MASK_PTINVOKE,
                        hwnd,
                        lpVerb: PCSTR(offset as *const u8),
                        nShow: SW_SHOWNORMAL.0,
                        ptInvoke: pt,
                        ..Default::default()
                    };
                    let _ = cm.InvokeCommand(&ici as *const CMINVOKECOMMANDINFOEX as *const _);
                }
                shown = true;
            }
            let _ = DestroyMenu(hmenu);
        }

        for pidl in full_pidls {
            windows::Win32::System::Com::CoTaskMemFree(Some(pidl as *const c_void));
        }
        shown
    }
}

#[implement(IDropSource)]
struct SimpleDropSource;

impl IDropSource_Impl for SimpleDropSource_Impl {
    fn QueryContinueDrag(
        &self,
        fescapepressed: windows::core::BOOL,
        grfkeystate: MODIFIERKEYS_FLAGS,
    ) -> HRESULT {
        if fescapepressed.as_bool() {
            return DRAGDROP_S_CANCEL;
        }
        if (grfkeystate.0 & MK_LBUTTON.0) == 0 {
            return DRAGDROP_S_DROP;
        }
        S_OK
    }

    fn GiveFeedback(&self, _dweffect: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// Initiates native OLE Drag & Drop of `path` so users can drag search results into Explorer or other apps.
pub fn start_file_drag(hwnd: HWND, path: &str) {
    let path_w = to_wide_null(path);
    let mut full_pidl: *mut ITEMIDLIST = std::ptr::null_mut();

    // SAFETY: Acquires `IDataObject` from Windows Shell and invokes `DoDragDrop`.
    unsafe {
        if SHParseDisplayName(PCWSTR(path_w.as_ptr()), None, &mut full_pidl, 0, None).is_err()
            || full_pidl.is_null()
        {
            return;
        }
        let mut child_pidl: *mut ITEMIDLIST = std::ptr::null_mut();
        if let Ok(folder) = SHBindToParent::<IShellFolder>(full_pidl, Some(&mut child_pidl))
            && !child_pidl.is_null()
        {
            let child_arr = [child_pidl as *const ITEMIDLIST];
            if let Ok(data_obj) = folder.GetUIObjectOf::<IDataObject>(hwnd, &child_arr, None) {
                let drop_source: IDropSource = SimpleDropSource.into();
                let mut effect = DROPEFFECT(0);
                let _ = DoDragDrop(
                    &data_obj,
                    &drop_source,
                    DROPEFFECT_COPY | DROPEFFECT_LINK,
                    &mut effect,
                );
            }
        }
        windows::Win32::System::Com::CoTaskMemFree(Some(full_pidl as *const c_void));
    }
    let _ = E_FAIL;
}
