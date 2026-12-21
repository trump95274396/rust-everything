use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows::Win32::Foundation::{
    DATA_S_SAMEFORMATETC, DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS,
    DV_E_DVASPECT, DV_E_FORMATETC, DV_E_TYMED, E_NOTIMPL, GlobalFree, HANDLE, HWND, LPARAM,
    LRESULT, OLE_E_ADVISENOTSUPPORTED, POINT, S_FALSE, S_OK, WPARAM,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{
    COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize, DVASPECT_CONTENT, FORMATETC,
    IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumFORMATETC_Impl, IEnumSTATDATA,
    STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_MOVE,
    DoDragDrop, IDropSource, IDropSource_Impl,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, HIMAGELIST, ImageList_GetIconSize, MEASUREITEMSTRUCT, ODT_MENU,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    CMF_NORMAL, CMIC_MASK_PTINVOKE, CMINVOKECOMMANDINFOEX, DROPFILES, DefSubclassProc,
    IContextMenu, IContextMenu2, IContextMenu3, IShellFolder, RemoveWindowSubclass,
    SEE_MASK_INVOKEIDLIST, SHBindToParent, SHELLEXECUTEINFOW, SHFILEINFOW, SHGFI_LARGEICON,
    SHGFI_SMALLICON, SHGFI_SYSICONINDEX, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
    SHOpenFolderAndSelectItems, SHParseDisplayName, SetWindowSubclass, ShellExecuteExW,
    ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreatePopupMenu, DestroyMenu, PostMessageW, SW_SHOWNORMAL, SetForegroundWindow, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenuEx, WM_DRAWITEM, WM_INITMENUPOPUP, WM_MEASUREITEM, WM_MENUCHAR,
    WM_NCDESTROY, WM_NULL,
};
use windows::core::{
    BOOL, HRESULT, Interface, PCSTR, PCWSTR, Ref, Result as WinResult, implement, w,
};

const CONTEXT_MENU_SUBCLASS_ID: usize = 0x5245_434D;

pub fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Retrieves the shared Windows System ImageList handle and icon dimensions for the target DPI.
/// Switches to large (32px) icons when `dpi >= 144` (150%+) and keeps small (16px) icons below.
pub fn system_image_list_for_dpi(dpi: u32) -> (HIMAGELIST, i32, i32) {
    let large = dpi >= 144;
    let size_flag = if large {
        SHGFI_LARGEICON
    } else {
        SHGFI_SMALLICON
    };
    let mut sfi = SHFILEINFOW::default();
    // SAFETY: Queries system image list handle without touching disk (`SHGFI_USEFILEATTRIBUTES`).
    let raw = unsafe {
        SHGetFileInfoW(
            w!("file.txt"),
            FILE_ATTRIBUTE_NORMAL,
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | size_flag | SHGFI_USEFILEATTRIBUTES,
        )
    };
    let il = HIMAGELIST(raw as isize);
    let fallback = if large { 32 } else { 16 };
    if il.is_invalid() {
        return (il, fallback, fallback);
    }
    let mut w = 0i32;
    let mut h = 0i32;
    let ok = unsafe { ImageList_GetIconSize(il, Some(&mut w), Some(&mut h)).as_bool() };
    if ok && w > 0 && h > 0 {
        (il, w, h)
    } else {
        (il, fallback, fallback)
    }
}

/// Zero-disk-I/O extension-keyed system icon index cache for 60/120fps Virtual ListView scrolling.
pub struct IconCache {
    large_icons: bool,
    folder_icon: i32,
    default_file_icon: i32,
    by_ext: HashMap<String, i32>,
}

impl IconCache {
    pub fn new_for_dpi(dpi: u32) -> Self {
        let large_icons = dpi >= 144;
        let folder_icon = query_sys_icon_index("folder", true, large_icons);
        let default_file_icon = query_sys_icon_index("file", false, large_icons);
        Self {
            large_icons,
            folder_icon,
            default_file_icon,
            by_ext: HashMap::with_capacity(128),
        }
    }

    pub fn set_large_icons(&mut self, large: bool) {
        if self.large_icons != large {
            self.large_icons = large;
            self.by_ext.clear();
            self.folder_icon = query_sys_icon_index("folder", true, large);
            self.default_file_icon = query_sys_icon_index("file", false, large);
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
        let raw_ext = &name[dot..];
        if raw_ext.is_ascii() && raw_ext.len() <= 24 {
            let mut buf = [0u8; 24];
            for (dst, &b) in buf.iter_mut().zip(raw_ext.as_bytes()) {
                *dst = b.to_ascii_lowercase();
            }
            // SAFETY: Every byte is valid lowercase ASCII.
            let ext_str = unsafe { std::str::from_utf8_unchecked(&buf[..raw_ext.len()]) };
            if let Some(&idx) = self.by_ext.get(ext_str) {
                return idx;
            }
            let mut fake_buf = [0u8; 25];
            fake_buf[0] = b'f';
            fake_buf[1..1 + raw_ext.len()].copy_from_slice(&buf[..raw_ext.len()]);
            let fake_name =
                unsafe { std::str::from_utf8_unchecked(&fake_buf[..1 + raw_ext.len()]) };
            let idx = query_sys_icon_index(fake_name, false, self.large_icons);
            self.by_ext.insert(ext_str.to_string(), idx);
            return idx;
        }
        let ext = raw_ext.to_ascii_lowercase();
        if let Some(&idx) = self.by_ext.get(&ext) {
            return idx;
        }
        let fake_name = format!("f{ext}");
        let idx = query_sys_icon_index(&fake_name, false, self.large_icons);
        self.by_ext.insert(ext, idx);
        idx
    }
}

fn query_sys_icon_index(pseudo_name: &str, is_dir: bool, large: bool) -> i32 {
    let wide = to_wide_null(pseudo_name);
    let mut sfi = SHFILEINFOW::default();
    let attrs = if is_dir {
        FILE_ATTRIBUTE_DIRECTORY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    let size_flag = if large {
        SHGFI_LARGEICON
    } else {
        SHGFI_SMALLICON
    };
    // SAFETY: Pure attribute lookup (`SHGFI_USEFILEATTRIBUTES`), zero disk I/O.
    let res = unsafe {
        SHGetFileInfoW(
            PCWSTR(wide.as_ptr()),
            attrs,
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_SYSICONINDEX | size_flag | SHGFI_USEFILEATTRIBUTES,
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

/// Opens Windows Explorer and highlights the target file/folder on a detached STA worker thread
/// so shell parsing / Explorer launch never blocks the main UI thread.
pub fn reveal_in_explorer(path: &str) {
    let owned = path.to_string();
    let _ = std::thread::Builder::new()
        .name("gui-shell-reveal".into())
        .spawn(move || {
            let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
            let path_w = to_wide_null(&owned);
            let mut pidl: *mut ITEMIDLIST = std::ptr::null_mut();
            unsafe {
                if SHParseDisplayName(PCWSTR(path_w.as_ptr()), None, &mut pidl, 0, None).is_ok()
                    && !pidl.is_null()
                {
                    let _ = SHOpenFolderAndSelectItems(pidl, None, 0);
                    windows::Win32::System::Com::CoTaskMemFree(Some(pidl as *const c_void));
                }
                if com_ok {
                    CoUninitialize();
                }
            }
        });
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

fn hdrop_formatetc() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

fn build_hdrop_hglobal(paths: &[String]) -> WinResult<windows::Win32::Foundation::HGLOBAL> {
    let mut wide_list: Vec<u16> = Vec::new();
    for p in paths {
        wide_list.extend(p.encode_utf16());
        wide_list.push(0);
    }
    wide_list.push(0);
    let header_len = size_of::<DROPFILES>();
    let total_bytes = header_len + wide_list.len() * 2;
    unsafe {
        let hmem = GlobalAlloc(GMEM_MOVEABLE, total_bytes)?;
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(Some(hmem));
            return Err(windows::core::Error::from_hresult(E_NOTIMPL));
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
        Ok(hmem)
    }
}

#[implement(IEnumFORMATETC)]
struct SingleFormatEnum {
    index: AtomicUsize,
}

impl IEnumFORMATETC_Impl for SingleFormatEnum_Impl {
    fn Next(&self, celt: u32, rgelt: *mut FORMATETC, pceltfetched: *mut u32) -> HRESULT {
        if rgelt.is_null() || celt == 0 {
            return S_FALSE;
        }
        let cur = self.index.load(Ordering::Relaxed);
        if cur == 0 {
            self.index.store(1, Ordering::Relaxed);
            unsafe {
                *rgelt = hdrop_formatetc();
                if !pceltfetched.is_null() {
                    *pceltfetched = 1;
                }
            }
            if celt == 1 { S_OK } else { S_FALSE }
        } else {
            if !pceltfetched.is_null() {
                unsafe { *pceltfetched = 0 };
            }
            S_FALSE
        }
    }

    fn Skip(&self, celt: u32) -> WinResult<()> {
        let cur = self.index.load(Ordering::Relaxed);
        let next = cur.saturating_add(celt as usize).min(1);
        self.index.store(next, Ordering::Relaxed);
        if cur + (celt as usize) <= 1 {
            Ok(())
        } else {
            Err(windows::core::Error::from_hresult(S_FALSE))
        }
    }

    fn Reset(&self) -> WinResult<()> {
        self.index.store(0, Ordering::Relaxed);
        Ok(())
    }

    fn Clone(&self) -> WinResult<IEnumFORMATETC> {
        Ok(SingleFormatEnum {
            index: AtomicUsize::new(self.index.load(Ordering::Relaxed)),
        }
        .into())
    }
}

#[implement(IDataObject, IDropSource)]
struct MultiFileDragObject {
    paths: Vec<String>,
}

impl IDataObject_Impl for MultiFileDragObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> WinResult<STGMEDIUM> {
        if pformatetcin.is_null() {
            return Err(windows::core::Error::from_hresult(DV_E_FORMATETC));
        }
        let fmt = unsafe { &*pformatetcin };
        if fmt.cfFormat != CF_HDROP.0 {
            return Err(windows::core::Error::from_hresult(DV_E_FORMATETC));
        }
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return Err(windows::core::Error::from_hresult(DV_E_DVASPECT));
        }
        if (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
            return Err(windows::core::Error::from_hresult(DV_E_TYMED));
        }
        let hmem = build_hdrop_hglobal(&self.paths)?;
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: hmem },
            pUnkForRelease: std::mem::ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> WinResult<()> {
        Err(windows::core::Error::from_hresult(E_NOTIMPL))
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if pformatetc.is_null() {
            return DV_E_FORMATETC;
        }
        let fmt = unsafe { &*pformatetc };
        if fmt.cfFormat != CF_HDROP.0 {
            return DV_E_FORMATETC;
        }
        if fmt.dwAspect != DVASPECT_CONTENT.0 {
            return DV_E_DVASPECT;
        }
        if (fmt.tymed & (TYMED_HGLOBAL.0 as u32)) == 0 {
            return DV_E_TYMED;
        }
        S_OK
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        if !pformatetcout.is_null() {
            unsafe { (*pformatetcout).ptd = std::ptr::null_mut() };
        }
        DATA_S_SAMEFORMATETC
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> WinResult<()> {
        Err(windows::core::Error::from_hresult(E_NOTIMPL))
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> WinResult<IEnumFORMATETC> {
        // DATADIR_GET == 1
        if dwdirection != 1 {
            return Err(windows::core::Error::from_hresult(E_NOTIMPL));
        }
        Ok(SingleFormatEnum {
            index: AtomicUsize::new(0),
        }
        .into())
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Ref<IAdviseSink>,
    ) -> WinResult<u32> {
        Err(windows::core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }

    fn DUnadvise(&self, _dwconnection: u32) -> WinResult<()> {
        Err(windows::core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }

    fn EnumDAdvise(&self) -> WinResult<IEnumSTATDATA> {
        Err(windows::core::Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }
}

impl IDropSource_Impl for MultiFileDragObject_Impl {
    fn QueryContinueDrag(&self, fescapepressed: BOOL, grfkeystate: MODIFIERKEYS_FLAGS) -> HRESULT {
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

/// Initiates native OLE Drag & Drop for single or cross-directory multi-selected `paths`
/// via `CF_HDROP`, advertising copy/move/link drop effects.
pub fn start_files_drag(_hwnd: HWND, paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let drag_obj = MultiFileDragObject {
        paths: paths.to_vec(),
    };
    let com_obj: windows::core::IUnknown = drag_obj.into();
    let Ok(data_obj) = com_obj.cast::<IDataObject>() else {
        return;
    };
    let Ok(drop_source) = com_obj.cast::<IDropSource>() else {
        return;
    };
    let mut effect = DROPEFFECT(0);
    unsafe {
        let _ = DoDragDrop(
            &data_obj,
            &drop_source,
            DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK,
            &mut effect,
        );
    }
}

/// Single-file convenience wrapper delegating to `start_files_drag`.
#[allow(dead_code)]
pub fn start_file_drag(hwnd: HWND, path: &str) {
    start_files_drag(hwnd, &[path.to_string()]);
}
