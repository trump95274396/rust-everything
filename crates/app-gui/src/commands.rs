use crate::constants::{
    ID_EDIT_SEARCH, IDM_COL_ATTRS, IDM_COL_CREATED, IDM_COL_EXT, IDM_EDIT_SELECT_ALL,
    IDM_FILE_COPY_FILE, IDM_FILE_COPY_PATH, IDM_FILE_CUT_FILE, IDM_FILE_DELETE,
    IDM_FILE_DELETE_PERM, IDM_FILE_EXIT, IDM_FILE_EXPORT, IDM_FILE_LOAD_EFU, IDM_FILE_OPEN,
    IDM_FILE_PROPERTIES, IDM_FILE_RENAME, IDM_FILE_RESCAN, IDM_FILE_REVEAL, IDM_FILTER_BASE,
    IDM_HISTORY_BASE, IDM_SEARCH_ADD_BM, IDM_SEARCH_ADV, IDM_SEARCH_BOOKMARKS, IDM_SEARCH_HELP,
    IDM_SVC_ELEVATE, IDM_SVC_WEB, IDM_TAB_CLOSE, IDM_TAB_NEW, IDM_TRAY_EXIT, IDM_TRAY_SHOW,
    IDM_VIEW_DARK, IDM_VIEW_OPTIONS, IDM_VIEW_PREVIEW, IDM_VIEW_STATS, IDM_VIEW_THUMBS,
    MAX_BULK_OP_ITEMS, PillAction, format_thousands,
};
use crate::dialogs::{
    set_run_at_startup, show_advanced_search_dialog, show_bookmarks_dialog, show_options_dialog,
};
use crate::file_ops::{
    cut_files_to_clipboard, delete_paths, open_efu_dialog, pick_export_path_dialog,
    show_rename_dialog,
};
use crate::shell::{
    copy_files_to_clipboard, copy_text_to_clipboard, launch_elevated, open_path,
    reveal_in_explorer, show_explorer_context_menu, show_explorer_context_menu_multi,
    show_properties_dialog, start_files_drag,
};
use crate::state::AppContext;
use crate::theme::detect_system_dark_mode;
use index_engine::{BuiltInFilter, DupeMode, SearchRow, SortColumn, SortOrder};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::InvalidateRect;
use windows::Win32::UI::Controls::{
    LIST_VIEW_ITEM_STATE_FLAGS, LVIS_FOCUSED, LVIS_SELECTED, LVITEMW, LVM_SETITEMSTATE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_A, VK_B, VK_BACK, VK_C, VK_CONTROL, VK_D, VK_DELETE, VK_DOWN,
    VK_ESCAPE, VK_F, VK_F2, VK_F5, VK_L, VK_LEFT, VK_MENU, VK_P, VK_RETURN, VK_RIGHT, VK_S,
    VK_SHIFT, VK_T, VK_TAB, VK_UP, VK_W, VK_X,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyMenu, DestroyWindow, EN_CHANGE, EN_KILLFOCUS, EN_SETFOCUS, HMENU, MB_ICONINFORMATION,
    MB_OK, MSG, PostMessageW, SW_HIDE, SW_RESTORE, SW_SHOW, SendMessageW, SetForegroundWindow,
    ShowWindow, TRACK_POPUP_MENU_FLAGS, TrackPopupMenu, WM_KEYDOWN, WM_NULL, WM_SYSKEYDOWN,
};
use windows::core::PCWSTR;

pub fn show_info_box(hwnd: HWND, title: &str, body: &str) {
    let t = crate::shell::to_wide_null(title);
    let b = crate::shell::to_wide_null(body);
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::MessageBoxW(
            Some(hwnd),
            PCWSTR(b.as_ptr()),
            PCWSTR(t.as_ptr()),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

pub fn show_info_box_ctx(ctx: &AppContext, hwnd: HWND, title: &str, body: &str) {
    let _guard = ctx.enter_modal();
    show_info_box(hwnd, title, body);
}

pub fn run_popup_menu_ctx(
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

pub fn run_explorer_context_menu_ctx(ctx: &AppContext, hwnd: HWND, path: &str, pt: POINT) {
    if ctx.is_modal_active() {
        return;
    }
    let _guard = ctx.enter_modal();
    show_explorer_context_menu(hwnd, path, pt);
}

pub fn run_context_menu_for_selection_ctx(ctx: &AppContext, hwnd: HWND, pt: POINT) {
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

pub fn select_all_results_ctx(ctx: &AppContext) {
    let list_to_select = if let Ok(mut st) = ctx.state.try_borrow_mut() {
        let total = st.tab().results.total_matches;
        if total == 0 {
            return;
        }
        if st.thumb_mode {
            st.tab_mut().thumb_grid.select_all_items(total);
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
        if let Ok(mut st) = ctx.state.try_borrow_mut() {
            st.invalidate_status();
        }
    }
}

pub fn clear_active_selection_ctx(ctx: &AppContext) {
    let list_hwnd = if let Ok(mut st) = ctx.state.try_borrow_mut() {
        st.tab_mut().thumb_grid.clear_selection();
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

pub unsafe fn clear_listview_selection(list_hwnd: HWND) {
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

pub fn collect_selected_paths_or_warn(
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

pub fn do_properties_selected_ctx(ctx: &AppContext) {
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

pub fn run_files_drag_ctx(ctx: &AppContext, hwnd: HWND, paths: &[String]) {
    if ctx.is_modal_active() || paths.is_empty() {
        return;
    }
    let _guard = ctx.enter_modal();
    start_files_drag(hwnd, paths);
}

pub fn sync_preview_rect_ctx(ctx: &AppContext, rc: RECT) {
    if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
        pv.set_rect(rc);
    }
}

pub fn update_layout_ctx(ctx: &AppContext) {
    let rc_opt = ctx
        .state
        .try_borrow_mut()
        .ok()
        .map(|mut st| st.update_layout());
    if let Some(rc) = rc_opt {
        sync_preview_rect_ctx(ctx, rc);
    }
}

pub fn set_preview_row_ctx(ctx: &AppContext, row: Option<SearchRow>) {
    if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
        pv.set_row(ctx.hwnd, row);
    }
}

pub fn unload_preview_ctx(ctx: &AppContext) {
    if let Ok(mut pv) = ctx.preview.try_borrow_mut() {
        pv.unload_handler();
        pv.invalidate(ctx.hwnd);
    }
}

pub fn refresh_preview_ctx(ctx: &AppContext) {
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

pub fn toggle_preview_pane_ctx(ctx: &AppContext) {
    let toggled = if let Ok(mut st) = ctx.state.try_borrow_mut() {
        st.chrome.preview_visible = !st.chrome.preview_visible;
        st.config.show_preview = st.chrome.preview_visible;
        let vis = st.chrome.preview_visible;
        let rc = st.update_layout();
        let row = if vis {
            st.preview_row_candidate().flatten()
        } else {
            None
        };
        st.mark_config_dirty();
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

pub fn toggle_thumb_mode_ctx(ctx: &AppContext) {
    let rc_opt = ctx
        .state
        .try_borrow_mut()
        .ok()
        .map(|mut st| st.toggle_thumb_mode());
    if let Some(rc) = rc_opt {
        sync_preview_rect_ctx(ctx, rc);
    }
}

pub fn apply_theme_ctx(ctx: &AppContext, dark: bool, save: bool) {
    let rc_opt = ctx.state.try_borrow_mut().ok().map(|mut st| {
        let rc = st.apply_theme(dark);
        if save {
            st.mark_config_dirty();
        }
        rc
    });
    if let Some(rc) = rc_opt {
        sync_preview_rect_ctx(ctx, rc);
    }
}

pub fn new_tab_ctx(ctx: &AppContext) {
    let created = ctx.state.try_borrow_mut().ok().map(|mut st| st.new_tab());
    if let Some((edit_hwnd, rc)) = created {
        unload_preview_ctx(ctx);
        sync_preview_rect_ctx(ctx, rc);
        unsafe {
            let _ = SetFocus(Some(edit_hwnd));
        }
    }
}

pub fn switch_tab_ctx(ctx: &AppContext, idx: usize) {
    let rc_opt = ctx
        .state
        .try_borrow_mut()
        .ok()
        .and_then(|mut st| st.switch_tab(idx));
    if let Some(rc) = rc_opt {
        sync_preview_rect_ctx(ctx, rc);
        refresh_preview_ctx(ctx);
    }
}

pub fn close_tab_ctx(ctx: &AppContext, idx: usize) {
    let rc_opt = ctx
        .state
        .try_borrow_mut()
        .ok()
        .and_then(|mut st| st.close_tab(idx));
    if let Some(rc) = rc_opt {
        sync_preview_rect_ctx(ctx, rc);
        refresh_preview_ctx(ctx);
    }
}

pub fn show_filter_menu_ctx(ctx: &AppContext) {
    let built = ctx
        .state
        .try_borrow()
        .ok()
        .and_then(|st| st.build_filter_menu().map(|m| (st.hwnd, m)));
    if let Some((hwnd, (popup, flags, pt))) = built {
        run_popup_menu_ctx(ctx, hwnd, popup, flags, pt);
    }
}

pub fn show_history_menu_ctx(ctx: &AppContext) {
    let built = ctx
        .state
        .try_borrow()
        .ok()
        .and_then(|st| st.build_history_menu().map(|m| (st.hwnd, m)));
    if let Some((hwnd, (popup, flags, pt))) = built {
        run_popup_menu_ctx(ctx, hwnd, popup, flags, pt);
    }
}

pub fn show_column_menu_ctx(ctx: &AppContext) {
    let built = ctx
        .state
        .try_borrow()
        .ok()
        .and_then(|st| st.build_column_menu().map(|m| (st.hwnd, m)));
    if let Some((hwnd, (popup, flags, pt))) = built {
        run_popup_menu_ctx(ctx, hwnd, popup, flags, pt);
    }
}

pub fn show_overflow_menu_ctx(ctx: &AppContext) {
    let built = ctx
        .state
        .try_borrow()
        .ok()
        .and_then(|st| st.build_overflow_menu().map(|m| (st.hwnd, m)));
    if let Some((hwnd, (popup, flags, pt))) = built {
        run_popup_menu_ctx(ctx, hwnd, popup, flags, pt);
    }
}

pub fn handle_pill_click_ctx(ctx: &AppContext, action: PillAction) {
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
                st.mark_config_dirty();
                st.invalidate_chrome();
                st.mark_background_tabs_stale();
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

pub fn do_delete_selected_ctx(ctx: &AppContext, permanent: bool) {
    if ctx.is_modal_active() {
        return;
    }
    let hwnd_and_list = ctx.state.try_borrow().ok().map(|s| (s.hwnd, s.list_hwnd));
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
        unsafe {
            clear_listview_selection(list_hwnd);
        }
        unload_preview_ctx(ctx);
        if let Ok(mut st) = ctx.state.try_borrow_mut() {
            st.tab_mut().thumb_grid.clear_selection();
            st.invalidate_status();
            st.trigger_search();
        }
    }
}

pub fn do_rename_selected_ctx(ctx: &AppContext) {
    if ctx.is_modal_active() {
        return;
    }
    let meta = ctx
        .state
        .try_borrow()
        .ok()
        .map(|s| (s.hwnd, s.gdi.palette, s.backend.clone()));
    let Some((hwnd, palette, backend)) = meta else {
        return;
    };
    let Some(paths) = collect_selected_paths_or_warn(ctx, hwnd, "重命名") else {
        return;
    };
    let _guard = ctx.enter_modal();
    if show_rename_dialog(hwnd, &paths, palette, Some(backend)) > 0
        && let Ok(mut st) = ctx.state.try_borrow_mut()
    {
        st.trigger_search();
    }
}

pub fn do_export_results_ctx(ctx: &AppContext) {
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
    let picked = {
        let _guard = ctx.enter_modal();
        pick_export_path_dialog(hwnd)
    };
    let Some(out_path) = picked else {
        return;
    };
    // Stream unlimited rows off-thread after the save dialog picks the target path.
    let _ = std::thread::Builder::new()
        .name("gui-export-worker".into())
        .spawn(move || match backend.export_streaming(&params, &out_path) {
            Ok(written) => backend.push_op_notification(
                "导出完成".into(),
                format!(
                    "已成功流式导出 {written} 条结果至：\n{}",
                    out_path.display()
                ),
            ),
            Err(err) => backend.push_op_notification("导出失败".into(), err),
        });
}

pub fn do_load_efu_ctx(ctx: &AppContext) {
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
                st.mark_config_dirty();
            }
        }
        backend.request_load_efu(efu, true);
    }
}

pub fn open_options_ctx(ctx: &AppContext) {
    if ctx.is_modal_active() {
        return;
    }
    let snapshot = if let Ok(st) = ctx.state.try_borrow() {
        let mut cfg = st.config.clone();
        let (excl, folders, efus) = st.backend.active_sources();
        if !excl.is_empty() || !folders.is_empty() || !efus.is_empty() {
            cfg.excluded_fragments = excl;
            cfg.watched_folders = folders;
            cfg.efu_files = efus;
        }
        Some((st.hwnd, cfg, st.gdi.palette))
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
            for folder in res.removed_folders {
                st.backend.request_remove_folder(folder, true);
            }
            for efu in res.removed_efus {
                st.backend.request_unload_efu(efu, true);
            }
            st.backend
                .set_exclusions(st.config.excluded_fragments.clone());
            for folder in res.added_folders {
                st.backend.request_add_folder(folder, true);
            }
            for efu in res.added_efus {
                st.backend.request_load_efu(efu, true);
            }
            st.mark_config_dirty();
            let want_dark = st.config.dark_mode.unwrap_or_else(detect_system_dark_mode);
            let rc = if want_dark != st.gdi.palette.dark {
                Some(st.apply_theme(want_dark))
            } else {
                None
            };
            st.rebuild_visible_columns();
            st.invalidate_chrome();
            st.mark_background_tabs_stale();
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

pub fn open_bookmarks_ctx(ctx: &AppContext) {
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
            st.gdi.palette,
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
                st.mark_config_dirty();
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

pub fn open_advanced_search_ctx(ctx: &AppContext) {
    if ctx.is_modal_active() {
        return;
    }
    let snapshot = if let Ok(st) = ctx.state.try_borrow() {
        Some((st.hwnd, st.gdi.palette))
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

pub fn handle_command_ctx(ctx: &AppContext, hwnd: HWND, id: usize, code: u32) {
    if id == ID_EDIT_SEARCH {
        let mut query_changed = false;
        if let Ok(mut state) = ctx.state.try_borrow_mut() {
            match code {
                EN_CHANGE if !state.suppress_edit_change => {
                    let txt = state.current_raw_text();
                    state.tab_mut().raw_query = txt;
                    state.invalidate_chrome();
                    state.schedule_or_trigger_search();
                    query_changed = true;
                }
                EN_SETFOCUS => {
                    state.search_focused = true;
                    state.invalidate_chrome();
                }
                EN_KILLFOCUS => {
                    state.search_focused =
                        unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetFocus() }
                            == state.edit_hwnd;
                    state.invalidate_chrome();
                }
                _ => {}
            }
        }
        if query_changed {
            clear_active_selection_ctx(ctx);
        }
        return;
    }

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
            clear_active_selection_ctx(ctx);
            sync_preview_rect_ctx(ctx, rc);
        }
        return;
    }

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
            clear_active_selection_ctx(ctx);
        }
        return;
    }

    match id {
        IDM_TAB_NEW => new_tab_ctx(ctx),
        IDM_TAB_CLOSE => {
            let cur = ctx.state.try_borrow().ok().map(|s| s.workspace.active_tab);
            if let Some(c) = cur {
                close_tab_ctx(ctx, c);
            }
        }
        IDM_SEARCH_ADV => open_advanced_search_ctx(ctx),
        IDM_SEARCH_BOOKMARKS => open_bookmarks_ctx(ctx),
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
                state.mark_config_dirty();
                true
            } else {
                false
            };
            if added {
                show_info_box_ctx(
                    ctx,
                    hwnd,
                    "书签已保存",
                    "当前搜索条件已添加到书签列表（Ctrl+B 管理）。",
                );
            }
        }
        IDM_FILE_OPEN => {
            if let Some(paths) = collect_selected_paths_or_warn(ctx, hwnd, "打开") {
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
        IDM_EDIT_SELECT_ALL => select_all_results_ctx(ctx),
        IDM_FILE_COPY_PATH => {
            if let Some(paths) = collect_selected_paths_or_warn(ctx, hwnd, "复制路径") {
                copy_text_to_clipboard(hwnd, &paths.join("\r\n"));
            }
        }
        IDM_FILE_COPY_FILE => {
            if let Some(paths) = collect_selected_paths_or_warn(ctx, hwnd, "复制文件") {
                copy_files_to_clipboard(hwnd, &paths);
            }
        }
        IDM_FILE_CUT_FILE => {
            if let Some(paths) = collect_selected_paths_or_warn(ctx, hwnd, "剪切文件") {
                cut_files_to_clipboard(hwnd, &paths);
            }
        }
        IDM_FILE_RENAME => do_rename_selected_ctx(ctx),
        IDM_FILE_DELETE => do_delete_selected_ctx(ctx, false),
        IDM_FILE_DELETE_PERM => do_delete_selected_ctx(ctx, true),
        IDM_FILE_PROPERTIES => do_properties_selected_ctx(ctx),
        IDM_FILE_EXPORT => do_export_results_ctx(ctx),
        IDM_FILE_LOAD_EFU => do_load_efu_ctx(ctx),
        IDM_FILE_RESCAN => {
            if let Ok(state) = ctx.state.try_borrow() {
                state.backend.request_rescan();
            }
        }
        IDM_FILE_EXIT | IDM_TRAY_EXIT => {
            if ctx.is_modal_active() || ctx.preview.try_borrow_mut().is_err() {
                unsafe {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                    let _ = SetForegroundWindow(hwnd);
                }
                return;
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
        IDM_TRAY_SHOW => restore_and_focus_window_ctx(ctx, hwnd, false),
        IDM_VIEW_PREVIEW => toggle_preview_pane_ctx(ctx),
        IDM_VIEW_THUMBS => toggle_thumb_mode_ctx(ctx),
        IDM_VIEW_DARK => {
            let next_dark = ctx.state.try_borrow().ok().map(|s| !s.gdi.palette.dark);
            if let Some(next) = next_dark {
                apply_theme_ctx(ctx, next, true);
            }
        }
        IDM_VIEW_OPTIONS => open_options_ctx(ctx),
        IDM_VIEW_STATS => {
            let text = ctx
                .state
                .try_borrow()
                .ok()
                .map(|s| s.backend.diagnostics_summary());
            if let Some(t) = text {
                show_info_box_ctx(ctx, hwnd, "索引与内存统计", &t);
            }
        }
        IDM_COL_EXT => {
            if let Ok(mut state) = ctx.state.try_borrow_mut() {
                state.config.extra_columns_mask ^= 1;
                state.rebuild_visible_columns();
                state.mark_config_dirty();
            }
        }
        IDM_COL_CREATED => {
            if let Ok(mut state) = ctx.state.try_borrow_mut() {
                state.config.extra_columns_mask ^= 2;
                state.rebuild_visible_columns();
                state.mark_config_dirty();
            }
        }
        IDM_COL_ATTRS => {
            if let Ok(mut state) = ctx.state.try_borrow_mut() {
                state.config.extra_columns_mask ^= 4;
                state.rebuild_visible_columns();
                state.mark_config_dirty();
            }
        }
        IDM_SEARCH_HELP => {
            show_info_box_ctx(
                ctx,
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
}

pub fn restore_and_focus_window_ctx(ctx: &AppContext, hwnd: HWND, select_all_edit: bool) {
    let modal = ctx.is_modal_active();
    let (edit_hwnd, need_refresh) = match ctx.state.try_borrow_mut() {
        Ok(mut s) => {
            let nr = s.needs_refresh_on_show;
            s.needs_refresh_on_show = false;
            (Some(s.edit_hwnd), nr)
        }
        Err(_) => (None, false),
    };
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        if !modal && let Some(eh) = edit_hwnd {
            let _ = SetFocus(Some(eh));
            if select_all_edit {
                SendMessageW(eh, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
            }
        }
    }
    if need_refresh && let Ok(mut s) = ctx.state.try_borrow_mut() {
        s.mark_background_tabs_stale();
        s.trigger_search();
    }
}

pub unsafe fn select_row(list_hwnd: HWND, idx: usize) {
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

unsafe fn delete_prev_word_in_edit(edit_hwnd: HWND) {
    let mut sel_start: u32 = 0;
    let mut sel_end: u32 = 0;
    unsafe {
        SendMessageW(
            edit_hwnd,
            0x00B0,
            Some(WPARAM(&mut sel_start as *mut u32 as usize)),
            Some(LPARAM(&mut sel_end as *mut u32 as isize)),
        );
    }
    let empty = crate::shell::to_wide_null("");
    if sel_start != sel_end {
        unsafe {
            SendMessageW(
                edit_hwnd,
                0x00C2,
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
                0x00B1,
                Some(WPARAM(del_start)),
                Some(LPARAM(del_end as isize)),
            );
            SendMessageW(
                edit_hwnd,
                0x00C2,
                Some(WPARAM(1)),
                Some(LPARAM(empty.as_ptr() as isize)),
            );
        }
    }
}

pub unsafe fn handle_global_key_accel(main_hwnd: HWND, msg: &MSG) -> bool {
    if msg.message != WM_KEYDOWN && msg.message != WM_SYSKEYDOWN {
        return false;
    }
    let Some(ctx) = crate::get_ctx(main_hwnd) else {
        return false;
    };
    if ctx.is_modal_active() {
        return false;
    }

    let vk = msg.wParam.0 as u16;
    let ctrl = unsafe { GetKeyState(VK_CONTROL.0 as i32) } < 0;
    let shift = unsafe { GetKeyState(VK_SHIFT.0 as i32) } < 0;
    let alt = unsafe { GetKeyState(VK_MENU.0 as i32) } < 0;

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
                state.mark_config_dirty();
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
                .filter(|s| s.workspace.tabs.len() > 1)
                .map(|s| s.workspace.active_tab);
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
                .filter(|s| s.workspace.tabs.len() > 1)
                .map(|s| (s.workspace.active_tab + 1) % s.workspace.tabs.len());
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
            let next_dark = ctx.state.try_borrow().ok().map(|s| !s.gdi.palette.dark);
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
        if ctrl && !alt && !shift && vk == VK_A.0 {
            unsafe {
                SendMessageW(edit_hwnd, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
            }
            return true;
        }
        if ctrl && !alt && !shift && vk == VK_BACK.0 {
            unsafe {
                delete_prev_word_in_edit(edit_hwnd);
            }
            return true;
        }
        if !ctrl && !alt && vk == VK_TAB.0 {
            let (is_thumb, total, should_select_first, preview_row_opt) =
                match ctx.state.try_borrow_mut() {
                    Ok(mut state) => {
                        let total = state.tab().results.total_matches;
                        let sel_cnt = state.selected_count();
                        if state.thumb_mode {
                            let pv_row = if total > 0 && sel_cnt == 0 {
                                let area = state.chrome.list_area_rect;
                                let dpi = state.chrome.dpi;
                                let t = state.tab_mut();
                                t.thumb_grid.select_single(0, total);
                                t.thumb_grid.ensure_visible(0, total, area, dpi);
                                state.invalidate_content();
                                state.invalidate_status();
                                if state.chrome.preview_visible {
                                    Some(state.first_selected_row_nonblocking())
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
                        let area = state.chrome.list_area_rect;
                        let dpi = state.chrome.dpi;
                        let pv_row = if total > 0 {
                            let t = state.tab_mut();
                            t.thumb_grid.select_single(0, total);
                            t.thumb_grid.ensure_visible(0, total, area, dpi);
                            if state.chrome.preview_visible {
                                Some(state.first_selected_row_nonblocking())
                            } else {
                                None
                            }
                        } else {
                            state.tab_mut().thumb_grid.clear_selection();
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
                let active = st.workspace.active_tab;
                st.backend
                    .get_row(&mut st.workspace.tabs[active].results, 0)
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
        if !ctrl && !alt && vk == VK_TAB.0 {
            unsafe {
                let _ = SetFocus(Some(edit_hwnd));
                SendMessageW(edit_hwnd, 0x00B1, Some(WPARAM(0)), Some(LPARAM(-1)));
            }
            return true;
        }
        if alt && !ctrl && vk == VK_RETURN.0 {
            do_properties_selected_ctx(&ctx);
            return true;
        }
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
                    let area = state.chrome.list_area_rect;
                    let dpi = state.chrome.dpi;
                    let cols = state
                        .tab()
                        .thumb_grid
                        .cols_for_width(area.right - area.left, dpi);
                    let cur = state.tab().thumb_grid.focus_idx.unwrap_or(0).min(total - 1);
                    let next_opt = match vk {
                        k if k == VK_RIGHT.0 => Some((cur + 1).min(total - 1)),
                        k if k == VK_LEFT.0 => Some(cur.saturating_sub(1)),
                        k if k == VK_DOWN.0 => Some((cur + cols).min(total - 1)),
                        k if k == VK_UP.0 => Some(cur.saturating_sub(cols)),
                        _ => None,
                    };
                    if let Some(nxt) = next_opt {
                        let t = state.tab_mut();
                        t.thumb_grid.navigate_to(nxt, total, shift);
                        t.thumb_grid.ensure_visible(nxt, total, area, dpi);
                        let pv_row = if state.chrome.preview_visible {
                            Some(state.first_selected_row_nonblocking())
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
