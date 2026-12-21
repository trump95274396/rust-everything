#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod backend;
mod chrome_paint;
mod commands;
mod constants;
mod dialogs;
mod everything_ipc;
mod file_ops;
mod icon;
mod list_paint;
mod preview;
mod shell;
mod state;
mod theme;
mod thumbnails;

use crate::backend::{
    GuiBackend, WM_APP_INDEX_CHANGED, WM_APP_INDEX_READY, WM_APP_OP_DONE, WM_APP_PAGE_READY,
    WM_APP_SEARCH_DONE, post_ui, query_spec_has_content,
};
use crate::commands::{
    handle_command_ctx, handle_global_key_accel, handle_pill_click_ctx, refresh_preview_ctx,
    restore_and_focus_window_ctx, run_context_menu_for_selection_ctx, run_files_drag_ctx,
    run_popup_menu_ctx, set_preview_row_ctx, show_column_menu_ctx, show_info_box_ctx,
    sync_preview_rect_ctx, update_layout_ctx,
};
use crate::constants::{
    HOTKEY_TOGGLE_ID, ID_EDIT_SEARCH, ID_LISTVIEW, IDM_TRAY_EXIT, IDM_TRAY_SHOW,
    TIMER_CONTENT_DEBOUNCE, TIMER_SAVE_CONFIG, WM_APP_HEADER_RCLICK, WM_APP_TRAY, WM_MOUSELEAVE,
    pt_in_rect,
};
use crate::everything_ipc::EverythingIpcEndpoint;
use crate::icon::create_app_icon;
use crate::preview::{PreviewPane, TIMER_PREVIEW_DEBOUNCE, WM_APP_PREVIEW_READY};
use crate::shell::{IconCache, open_path, system_image_list_for_dpi, to_wide_null};
use crate::state::{
    AppContext, AppState, ChromeLayout, ChromeStrip, CreateAppParams, GdiResources, SearchTab,
    WorkspaceTabs,
};
use crate::theme::{ThemeBrushes, ThemePalette, detect_system_dark_mode};
use crate::thumbnails::{ThumbCache, WM_APP_THUMB_READY};
use index_engine::{AppConfig, SearchRow, local_utc_offset_secs};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, HFONT, InvalidateRect, PAINTSTRUCT, ScreenToClient, UpdateWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, HDN_DIVIDERDBLCLICKW, HDN_ENDDRAG, HDN_ENDTRACKW, ICC_LISTVIEW_CLASSES,
    ICC_STANDARD_CLASSES, INITCOMMONCONTROLSEX, InitCommonControlsEx, LVIS_SELECTED, LVM_GETHEADER,
    LVM_SETEXTENDEDLISTVIEWSTYLE, LVN_BEGINDRAG, LVN_COLUMNCLICK, LVN_ITEMACTIVATE,
    LVN_ITEMCHANGED, LVN_ODSTATECHANGED, LVS_EX_DOUBLEBUFFER, LVS_EX_FULLROWSELECT,
    LVS_EX_HEADERDRAGDROP, LVS_OWNERDATA, LVS_OWNERDRAWFIXED, LVS_REPORT, LVS_SHOWSELALWAYS,
    MEASUREITEMSTRUCT, NM_CUSTOMDRAW, NM_RCLICK, NMCUSTOMDRAW, NMHDR, NMLISTVIEW, WC_LISTVIEWW,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, MOD_ALT, MOD_CONTROL, RegisterHotKey, ReleaseCapture, SetCapture, SetFocus,
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_CONTROL, VK_F, VK_SHIFT,
};
use windows::Win32::UI::Shell::{
    DefSubclassProc, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    SetWindowSubclass, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CW_USEDEFAULT, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DispatchMessageW, ES_AUTOHSCROLL, GWLP_USERDATA, GetClientRect, GetCursorPos, GetMessageW,
    GetSystemMetrics, GetWindowLongPtrW, HICON, HMENU, ICON_BIG, ICON_SMALL, IDC_ARROW, IDC_HAND,
    IDC_SIZEWE, IDI_APPLICATION, IsIconic, IsWindowVisible, KillTimer, LoadCursorW, LoadIconW,
    MF_SEPARATOR, MF_STRING, MSG, RegisterClassExW, SIZE_MINIMIZED, SM_CXICON, SM_CXSMICON,
    SW_HIDE, SWP_NOACTIVATE, SWP_NOZORDER, SendMessageW, SetCursor, SetWindowLongPtrW,
    SetWindowPos, ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TranslateMessage, WINDOW_STYLE,
    WM_CAPTURECHANGED, WM_CLOSE, WM_COMMAND, WM_CREATE, WM_CTLCOLOREDIT, WM_DESTROY, WM_DPICHANGED,
    WM_DRAWITEM, WM_ERASEBKGND, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MEASUREITEM, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NOTIFY, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR,
    WM_SETICON, WM_SHOWWINDOW, WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_CHILD, WS_CLIPSIBLINGS,
    WS_OVERLAPPEDWINDOW, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

fn main() {
    unsafe {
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

        let big_sz = GetSystemMetrics(SM_CXICON).max(32);
        let small_sz = GetSystemMetrics(SM_CXSMICON).max(16);
        let (icon_big, owns_big) = match create_app_icon(big_sz) {
            Some(ic) => (ic, true),
            None => (LoadIconW(None, IDI_APPLICATION).unwrap_or_default(), false),
        };
        let (icon_small, owns_small) = match create_app_icon(small_sz) {
            Some(ic) => (ic, true),
            None => (icon_big, false),
        };

        let class_name = w!("RustEverythingFluentWindow");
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
            app_icon_big: icon_big,
            owns_icon_big: owns_big,
            app_icon_small: icon_small,
            owns_icon_small: owns_small,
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
            if owns_big && !create_params.taken && !icon_big.is_invalid() {
                let _ = DestroyIcon(icon_big);
            }
            if owns_small && !create_params.taken && !icon_small.is_invalid() {
                let _ = DestroyIcon(icon_small);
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
            Some(LPARAM(icon_big.0 as isize)),
        );
        SendMessageW(
            hwnd,
            WM_SETICON,
            Some(WPARAM(ICON_SMALL as usize)),
            Some(LPARAM(icon_small.0 as isize)),
        );

        let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_SHOW);
        let _ = UpdateWindow(hwnd);

        let mut msg = MSG::default();
        loop {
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

/// Removes the tray notification icon owned by `hwnd`.
///
/// # Safety
/// `hwnd` must be a valid window handle owned by the calling process (or invalid/default for a no-op).
pub unsafe fn remove_tray_icon(hwnd: HWND) {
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

pub fn get_ctx(hwnd: HWND) -> Option<Rc<AppContext>> {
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
            let (app_icon_big, owns_icon_big, app_icon_small, owns_icon_small) =
                if !cs.lpCreateParams.is_null() {
                    let cp = &mut *(cs.lpCreateParams as *mut CreateAppParams);
                    cp.taken = true;
                    (
                        cp.app_icon_big,
                        cp.owns_icon_big,
                        cp.app_icon_small,
                        cp.owns_icon_small,
                    )
                } else {
                    (HICON::default(), false, HICON::default(), false)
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
            let mut preview =
                PreviewPane::new_with_hwnd(hwnd, config.show_preview, config.preview_width, dpi);
            let everything_ipc = EverythingIpcEndpoint::start(backend.clone());

            let poller_stop = Arc::new(AtomicBool::new(false));
            {
                let b_poll = backend.clone();
                let stop_poll = Arc::clone(&poller_stop);
                let hwnd_raw = hwnd.0 as usize;
                let _ = std::thread::Builder::new()
                    .name("gui-live-refresh".into())
                    .spawn(move || {
                        let mut last_ver = 0u64;
                        let mut poll_client = None;
                        while !stop_poll.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(750));
                            if stop_poll.load(Ordering::Relaxed) {
                                break;
                            }
                            if let Some(v) = b_poll.poll_index_version_persistent(&mut poll_client)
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
            let (sys_imagelist, sys_icon_w, sys_icon_h) = system_image_list_for_dpi(dpi);
            let mut state = AppState {
                hwnd,
                edit_hwnd,
                list_hwnd,
                header_hwnd,
                gdi: GdiResources {
                    app_icon_big,
                    owns_icon_big,
                    app_icon_small,
                    owns_icon_small,
                    sys_imagelist,
                    sys_icon_w,
                    sys_icon_h,
                    font_main: HFONT::default(),
                    font_bold: HFONT::default(),
                    font_small: HFONT::default(),
                    palette,
                    brushes,
                    icons: IconCache::new_for_dpi(dpi),
                    top_strip: ChromeStrip::default(),
                    status_strip: ChromeStrip::default(),
                    row_strip: ChromeStrip::default(),
                },
                chrome: ChromeLayout {
                    dpi,
                    tab_bar_h: 0,
                    top_chrome_bottom: 54,
                    search_capsule_rect: RECT::default(),
                    history_btn_rect: RECT::default(),
                    clear_btn_rect: RECT::default(),
                    list_area_rect: RECT::default(),
                    splitter_rect: RECT::default(),
                    dragging_splitter: false,
                    preview_visible: preview_visible_init,
                    preview_width: preview_width_init,
                    preview_rect: RECT::default(),
                    pills: Vec::new(),
                    hovered_pill: None,
                    tracking_mouse: false,
                    status_rect: RECT::default(),
                },
                workspace: WorkspaceTabs {
                    tabs: vec![SearchTab::new(1)],
                    active_tab: 0,
                    next_tab_id: 2,
                    visible_columns: Vec::new(),
                    cached_col_order: Vec::new(),
                    cached_col_widths: Vec::new(),
                    col_cache_dirty: true,
                },
                config,
                config_dirty: false,
                needs_refresh_on_show: false,
                backend,
                thumbs,
                _everything_ipc: everything_ipc,
                poller_stop,
                pinyin_enabled: pinyin_init,
                thumb_mode: thumb_mode_init,
                search_focused: true,
                suppress_edit_change: false,
                force_exit: false,
                utc_offset_secs: local_utc_offset_secs(),
                path_scratch: String::with_capacity(260),
            };

            state.rebuild_visible_columns();
            state.recreate_fonts();
            let initial_preview_rc = state.apply_theme(dark);
            preview.set_rect(initial_preview_rc);
            add_tray_icon(hwnd, app_icon_small);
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

        WM_SHOWWINDOW => {
            if wparam.0 != 0
                && let Some(ctx) = get_ctx(hwnd)
                && let Ok(mut state) = ctx.state.try_borrow_mut()
                && state.needs_refresh_on_show
            {
                state.needs_refresh_on_show = false;
                state.trigger_search();
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        WM_SIZE => {
            if wparam.0 == SIZE_MINIMIZED as usize {
                return LRESULT(0);
            }
            if let Some(ctx) = get_ctx(hwnd) {
                let preview_rc = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    if state.needs_refresh_on_show {
                        state.needs_refresh_on_show = false;
                        state.trigger_search();
                    }
                    let rc = state.update_layout();
                    let area = state.chrome.list_area_rect;
                    let dpi = state.chrome.dpi;
                    let total = state.tab().results.total_matches;
                    state.tab_mut().thumb_grid.clamp_state(total, area, dpi);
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

        WM_TIMER => {
            if let Some(ctx) = get_ctx(hwnd) {
                match wparam.0 {
                    TIMER_SAVE_CONFIG => {
                        if let Ok(mut state) = ctx.state.try_borrow_mut() {
                            state.flush_config_if_dirty();
                        }
                    }
                    TIMER_CONTENT_DEBOUNCE => {
                        unsafe {
                            let _ = KillTimer(Some(hwnd), TIMER_CONTENT_DEBOUNCE);
                        }
                        if let Ok(mut state) = ctx.state.try_borrow_mut() {
                            state.trigger_search();
                        }
                    }
                    TIMER_PREVIEW_DEBOUNCE => {
                        if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
                            pv.on_debounce_timer(hwnd);
                        }
                    }
                    _ => {}
                }
            }
            LRESULT(0)
        }

        WM_CAPTURECHANGED => {
            if let Some(ctx) = get_ctx(hwnd)
                && let Ok(mut state) = ctx.state.try_borrow_mut()
                && state.chrome.dragging_splitter
            {
                state.chrome.dragging_splitter = false;
                state.mark_config_dirty();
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
                    let old_dpi = state.chrome.dpi.max(96);
                    state.chrome.dpi = new_dpi;
                    let (il, iw, ih) = system_image_list_for_dpi(new_dpi);
                    state.gdi.sys_imagelist = il;
                    state.gdi.sys_icon_w = iw;
                    state.gdi.sys_icon_h = ih;
                    state.gdi.icons.set_large_icons(new_dpi >= 144);
                    state.recreate_fonts();
                    state.rescale_column_widths(old_dpi, new_dpi);
                }
                if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
                    pv.set_dpi(new_dpi);
                }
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
                    state.paint_all(hdc, rc, ps.rcPaint, &ctx.preview);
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
                let hdc = windows::Win32::Graphics::Gdi::HDC(wparam.0 as *mut c_void);
                unsafe {
                    windows::Win32::Graphics::Gdi::SetTextColor(hdc, state.gdi.palette.text_fg);
                    windows::Win32::Graphics::Gdi::SetBkColor(hdc, state.gdi.palette.input_bg);
                }
                return LRESULT(state.gdi.brushes.input_bg.0 as isize);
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
                    if state.chrome.preview_visible && pt_in_rect(&state.chrome.splitter_rect, x, y) {
                        state.chrome.dragging_splitter = true;
                        want_capture = true;
                    } else if state.thumb_mode && pt_in_rect(&state.chrome.list_area_rect, x, y) {
                        let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
                        let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
                        let area = state.chrome.list_area_rect;
                        let dpi = state.chrome.dpi;
                        let total = state.tab().results.total_matches;
                        let hit = state.tab().thumb_grid.hit_test(total, area, x, y, dpi);
                        state
                            .tab_mut()
                            .thumb_grid
                            .click_item(hit, total, ctrl, shift);
                        if state.chrome.preview_visible {
                            preview_row_opt = Some(state.first_selected_row_nonblocking());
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
                let area = state.chrome.list_area_rect;
                let dpi = state.chrome.dpi;
                let total = state.tab().results.total_matches;
                if let Some(idx) = state.tab().thumb_grid.hit_test(total, area, x, y, dpi) {
                    state.tab_mut().thumb_grid.select_single(idx, total);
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
                    let area = state.chrome.list_area_rect;
                    let dpi = state.chrome.dpi;
                    let total = state.tab().results.total_matches;
                    if let Some(idx) = state.tab().thumb_grid.hit_test(total, area, x, y, dpi) {
                        if !state.tab().thumb_grid.is_selected(idx, total) {
                            state.tab_mut().thumb_grid.select_single(idx, total);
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
                let area = state.chrome.list_area_rect;
                let dpi = state.chrome.dpi;
                let total = state.tab().results.total_matches;
                state
                    .tab_mut()
                    .thumb_grid
                    .scroll_by_wheel(delta, total, area, dpi);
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
                    if state.chrome.dragging_splitter {
                        let mut rc = RECT::default();
                        unsafe {
                            let _ = GetClientRect(hwnd, &mut rc);
                        }
                        let new_px =
                            (rc.right - x).clamp(state.s(220), (rc.right / 2).max(state.s(240)));
                        let new_w = ((new_px * 96) / state.chrome.dpi.max(96) as i32).clamp(220, 680);
                        state.chrome.preview_width = new_w;
                        state.config.preview_width = new_w;
                        let prc = state.update_layout();
                        Some((new_w, prc))
                    } else {
                        let hit = state.hit_test_pill(x, y);
                        if hit != state.chrome.hovered_pill {
                            state.chrome.hovered_pill = hit;
                            state.invalidate_chrome();
                        }
                        if !state.chrome.tracking_mouse {
                            let mut tme = TRACKMOUSEEVENT {
                                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                                dwFlags: TME_LEAVE,
                                hwndTrack: hwnd,
                                dwHoverTime: 0,
                            };
                            unsafe {
                                let _ = TrackMouseEvent(&mut tme);
                            }
                            state.chrome.tracking_mouse = true;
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
                state.chrome.tracking_mouse = false;
                if state.chrome.hovered_pill.is_some() {
                    state.chrome.hovered_pill = None;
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
                    let _ = ScreenToClient(hwnd, &mut pt);
                }
                if state.chrome.dragging_splitter
                    || (state.chrome.preview_visible
                        && pt_in_rect(&state.chrome.splitter_rect, pt.x, pt.y))
                {
                    unsafe {
                        if let Ok(cur) = LoadCursorW(None, IDC_SIZEWE) {
                            SetCursor(Some(cur));
                            return LRESULT(1);
                        }
                    }
                }
                if state.chrome.hovered_pill.is_some() {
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
                let mut clicked_pill = None;
                let mut focus_edit = None;

                if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    if state.chrome.dragging_splitter {
                        state.chrome.dragging_splitter = false;
                        state.mark_config_dirty();
                        released_splitter = true;
                    } else {
                        let x = (lparam.0 & 0xFFFF) as i16 as i32;
                        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                        if let Some(action) = state.hit_test_pill(x, y) {
                            clicked_pill = Some(action);
                        } else if pt_in_rect(&state.chrome.search_capsule_rect, x, y) {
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
            if let Some(ctx) = get_ctx(hwnd) {
                if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    state.invalidate_status();
                    state.mark_background_tabs_stale();
                    state.trigger_search();
                } else {
                    post_ui(hwnd.0 as usize, WM_APP_INDEX_READY);
                }
            }
            LRESULT(0)
        }

        WM_APP_INDEX_CHANGED => {
            if let Some(ctx) = get_ctx(hwnd) {
                if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    let visible =
                        unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() };
                    if !visible {
                        state.needs_refresh_on_show = true;
                        state.mark_background_tabs_stale();
                    } else if !state.backend.is_backing_valid(&state.tab().results)
                        || !query_spec_has_content(&state.tab().to_query_spec())
                    {
                        state.mark_background_tabs_stale();
                        state.trigger_search();
                    }
                } else {
                    post_ui(hwnd.0 as usize, WM_APP_INDEX_CHANGED);
                }
            }
            LRESULT(0)
        }

        WM_APP_OP_DONE => {
            if let Some(ctx) = get_ctx(hwnd) {
                if ctx.is_modal_active() {
                    ctx.pending_op_notify.set(true);
                    return LRESULT(0);
                }
                let notes = match ctx.state.try_borrow() {
                    Ok(s) => s.backend.take_op_notifications(),
                    Err(_) => {
                        post_ui(hwnd.0 as usize, WM_APP_OP_DONE);
                        return LRESULT(0);
                    }
                };
                for (title, body) in notes {
                    show_info_box_ctx(&ctx, hwnd, &title, &body);
                }
            }
            LRESULT(0)
        }

        WM_APP_SEARCH_DONE => {
            if let Some(ctx) = get_ctx(hwnd) {
                let updated_active = match ctx.state.try_borrow_mut() {
                    Ok(mut state) => {
                        if let Some((tab_id, search_gen, res)) = state.backend.take_results()
                            && let Some(tab_pos) = state
                                .workspace
                                .tabs
                                .iter()
                                .position(|t| t.id == tab_id && t.search_gen == search_gen)
                        {
                            let idx_ver = res.index_version;
                            state.workspace.tabs[tab_pos].results = res;
                            state.workspace.tabs[tab_pos].results_index_version = idx_ver;
                            if tab_pos == state.workspace.active_tab {
                                let total = state.workspace.tabs[tab_pos].results.total_matches;
                                let area = state.chrome.list_area_rect;
                                let dpi = state.chrome.dpi;
                                state.workspace.tabs[tab_pos]
                                    .thumb_grid
                                    .clamp_state(total, area, dpi);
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
                        }
                    }
                    Err(_) => {
                        post_ui(hwnd.0 as usize, WM_APP_SEARCH_DONE);
                        return LRESULT(0);
                    }
                };
                if updated_active {
                    refresh_preview_ctx(&ctx);
                }
            }
            LRESULT(0)
        }

        WM_APP_PAGE_READY => {
            if let Some(ctx) = get_ctx(hwnd) {
                let mut touched_active = false;
                let mut want_preview_refresh = false;
                if let Ok(mut state) = ctx.state.try_borrow_mut() {
                    let pages = state.backend.take_ready_pages();
                    let active = state.workspace.active_tab;
                    for p in pages {
                        if let Some(pos) = state
                            .workspace
                            .tabs
                            .iter()
                            .position(|t| t.id == p.tab_id && t.search_gen == p.search_gen)
                        {
                            let st = &mut *state;
                            st.backend
                                .apply_ready_page(&mut st.workspace.tabs[pos].results, p);
                            if pos == active {
                                touched_active = true;
                            }
                        }
                    }
                    if touched_active {
                        state.sync_listview_count();
                        state.invalidate_content();
                        state.invalidate_status();
                        want_preview_refresh = state.chrome.preview_visible;
                    }
                } else {
                    post_ui(hwnd.0 as usize, WM_APP_PAGE_READY);
                    return LRESULT(0);
                }
                if touched_active && want_preview_refresh {
                    refresh_preview_ctx(&ctx);
                }
            }
            LRESULT(0)
        }

        WM_APP_THUMB_READY => {
            if let Some(ctx) = get_ctx(hwnd) {
                if let Ok(state) = ctx.state.try_borrow() {
                    state.thumbs.clear_ready_flag();
                    state.invalidate_content();
                } else {
                    post_ui(hwnd.0 as usize, WM_APP_THUMB_READY);
                }
            }
            LRESULT(0)
        }

        WM_APP_PREVIEW_READY => {
            if let Some(ctx) = get_ctx(hwnd) {
                if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
                    pv.apply_ready(hwnd);
                } else {
                    post_ui(hwnd.0 as usize, WM_APP_PREVIEW_READY);
                }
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
                restore_and_focus_window_ctx(&ctx, hwnd, true);
            }
            LRESULT(0)
        }

        WM_APP_TRAY => {
            let mouse_msg = (lparam.0 & 0xFFFF) as u32;
            if mouse_msg == WM_LBUTTONUP {
                if let Some(ctx) = get_ctx(hwnd) {
                    restore_and_focus_window_ctx(&ctx, hwnd, false);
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
            if let Some(ctx) = get_ctx(hwnd) {
                handle_command_ctx(&ctx, hwnd, id, code);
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

            if hdr.idFrom == ID_LISTVIEW {
                match hdr.code {
                    LVN_COLUMNCLICK => {
                        let nmlv = unsafe { &*(lparam.0 as *const NMLISTVIEW) };
                        let sorted = if nmlv.iSubItem >= 0
                            && let Ok(mut state) = ctx.state.try_borrow_mut()
                            && let Some(&col) =
                                state.workspace.visible_columns.get(nmlv.iSubItem as usize)
                        {
                            state.toggle_sort(col);
                            true
                        } else {
                            false
                        };
                        if sorted {
                            crate::commands::clear_active_selection_ctx(&ctx);
                        }
                        return LRESULT(0);
                    }
                    LVN_ITEMCHANGED => {
                        let nmlv = unsafe { &*(lparam.0 as *const NMLISTVIEW) };
                        let sel_changed =
                            ((nmlv.uNewState ^ nmlv.uOldState) & LVIS_SELECTED.0) != 0;
                        let row_opt = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                            if sel_changed {
                                state.invalidate_status();
                            }
                            if nmlv.iItem >= 0
                                && (nmlv.uNewState & LVIS_SELECTED.0) != 0
                                && state.chrome.preview_visible
                            {
                                let st = &mut *state;
                                let active = st.workspace.active_tab;
                                Some(st.backend.get_row_nonblocking(
                                    &mut st.workspace.tabs[active].results,
                                    nmlv.iItem as usize,
                                ))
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
                        if let Ok(mut state) = ctx.state.try_borrow_mut() {
                            state.invalidate_status();
                        }
                        return LRESULT(0);
                    }
                    LVN_ITEMACTIVATE => {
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
                        let drag_paths = if let Ok(mut state) = ctx.state.try_borrow_mut() {
                            match state.selected_paths_checked() {
                                Ok(paths) if !paths.is_empty() => paths,
                                _ if nmlv.iItem >= 0 => {
                                    let st = &mut *state;
                                    let active = st.workspace.active_tab;
                                    st.backend
                                        .get_row(
                                            &mut st.workspace.tabs[active].results,
                                            nmlv.iItem as usize,
                                        )
                                        .map(|r| vec![r.full_path])
                                        .unwrap_or_default()
                                }
                                _ => Vec::new(),
                            }
                        } else {
                            Vec::new()
                        };
                        if !drag_paths.is_empty() {
                            run_files_drag_ctx(&ctx, hwnd, &drag_paths);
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
            let ptr = unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) } as *const AppContext;
            if !ptr.is_null() {
                let ctx = unsafe { Rc::from_raw(ptr) };
                if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
                    pv.unload_handler();
                }
                if let Ok(mut st) = ctx.state.try_borrow_mut() {
                    st.flush_config_if_dirty();
                    unsafe {
                        let _ = windows::Win32::UI::Shell::RemoveWindowSubclass(
                            st.list_hwnd,
                            Some(listview_subclass_proc),
                            1,
                        );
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
        if let Some(ctx) = get_ctx(main_hwnd) {
            let hdr = unsafe { &*(lparam.0 as *const NMHDR) };
            let header_hwnd = ctx.state.try_borrow().ok().map(|s| s.header_hwnd);
            if header_hwnd == Some(hdr.hwndFrom) {
                if hdr.code == NM_CUSTOMDRAW
                    && let Ok(state) = ctx.state.try_borrow()
                {
                    let nmcd = unsafe { &*(lparam.0 as *const NMCUSTOMDRAW) };
                    return state.draw_header_custom(nmcd);
                }
                if hdr.code == NM_RCLICK {
                    post_ui(main_hwnd.0 as usize, WM_APP_HEADER_RCLICK);
                    return LRESULT(1);
                }
                if (hdr.code == HDN_ENDTRACKW
                    || hdr.code == HDN_ENDDRAG
                    || hdr.code == HDN_DIVIDERDBLCLICKW)
                    && let Ok(mut state) = ctx.state.try_borrow_mut()
                {
                    state.workspace.col_cache_dirty = true;
                    unsafe {
                        let _ = InvalidateRect(Some(state.list_hwnd), None, false);
                    }
                }
            }
        }
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

use windows::Win32::UI::WindowsAndMessaging::PostQuitMessage;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::word_delete_range_utf16;
    use crate::constants::{
        MAX_BULK_OP_ITEMS, adjusted_active_tab_after_close, check_bulk_selection_limit,
        compute_split_layout,
    };
    use index_engine::{BuiltInFilter, DupeMode};

    #[test]
    fn test_tab_to_query_spec_preserves_filter_and_dupe() {
        let mut tab = SearchTab::new(1);
        tab.raw_query = " foo | bar ".into();
        let spec0 = tab.to_query_spec();
        assert_eq!(spec0.text, "foo | bar");
        assert_eq!(spec0.filter, BuiltInFilter::All);
        assert_eq!(spec0.dupe_mode, DupeMode::None);

        tab.filter = BuiltInFilter::Folder;
        tab.dupe_mode = DupeMode::Size;
        let spec1 = tab.to_query_spec();
        assert_eq!(spec1.text, "foo | bar");
        assert_eq!(spec1.filter, BuiltInFilter::Folder);
        assert_eq!(spec1.dupe_mode, DupeMode::Size);
    }

    #[test]
    fn test_compute_split_layout_never_exceeds_width() {
        let (list_r, split_r) = compute_split_layout(320, 680, 10, 520, 440);
        assert!(list_r <= 320);
        assert!(split_r <= 320);
        assert!(list_r <= split_r);

        let (list_r2, split_r2) = compute_split_layout(1220, 340, 5, 260, 220);
        assert!(list_r2 > 0 && list_r2 < split_r2 && split_r2 < 1220);
        assert_eq!(1220 - split_r2, 340);
    }

    #[test]
    fn test_adjusted_active_tab_after_close() {
        assert_eq!(adjusted_active_tab_after_close(2, 0, 3), 1);
        assert_eq!(adjusted_active_tab_after_close(2, 1, 3), 1);
        assert_eq!(adjusted_active_tab_after_close(1, 2, 3), 1);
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

    #[test]
    fn test_app_icon_creates_native_sizes() {
        let big = create_app_icon(48).expect("48x48 icon");
        let small = create_app_icon(16).expect("16x16 icon");
        unsafe {
            let _ = DestroyIcon(big);
            let _ = DestroyIcon(small);
        }
    }
}
