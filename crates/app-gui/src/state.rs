use crate::backend::{
    ActiveResults, GuiBackend, QueryParams, ResultBacking, WM_APP_OP_DONE, post_ui,
    query_spec_has_content,
};
use crate::constants::{
    CONFIG_SAVE_DEBOUNCE_MS, CONTENT_DEBOUNCE_MS, IDM_COL_ATTRS, IDM_COL_CREATED, IDM_COL_EXT,
    IDM_EDIT_SELECT_ALL, IDM_FILE_COPY_FILE, IDM_FILE_COPY_PATH, IDM_FILE_CUT_FILE,
    IDM_FILE_DELETE, IDM_FILE_DELETE_PERM, IDM_FILE_EXIT, IDM_FILE_EXPORT, IDM_FILE_LOAD_EFU,
    IDM_FILE_OPEN, IDM_FILE_PROPERTIES, IDM_FILE_RENAME, IDM_FILE_RESCAN, IDM_FILE_REVEAL,
    IDM_FILTER_BASE, IDM_HISTORY_BASE, IDM_SEARCH_ADD_BM, IDM_SEARCH_ADV, IDM_SEARCH_BOOKMARKS,
    IDM_SEARCH_HELP, IDM_SVC_ELEVATE, IDM_SVC_WEB, IDM_TAB_NEW, IDM_VIEW_DARK, IDM_VIEW_OPTIONS,
    IDM_VIEW_PREVIEW, IDM_VIEW_STATS, IDM_VIEW_THUMBS, MAX_BULK_OP_ITEMS, PillAction, PillRect,
    SPLITTER_W, TIMER_CONTENT_DEBOUNCE, TIMER_SAVE_CONFIG, adjusted_active_tab_after_close,
    check_bulk_selection_limit, col_spec, compute_split_layout, format_thousands, pt_in_rect,
};
use crate::preview::PreviewPane;
use crate::shell::{IconCache, to_wide_null};
use crate::theme::{ThemeBrushes, ThemePalette, apply_window_theme};
use crate::thumbnails::{ThumbCache, ThumbGridState};
use index_engine::{
    AppConfig, BuiltInFilter, DupeMode, MatchFlags, QuerySpec, SearchRow, SortColumn, SortOrder,
};
use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, ClientToScreen, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW,
    DEFAULT_CHARSET, DeleteDC, DeleteObject, FONT_CLIP_PRECISION, FONT_OUTPUT_PRECISION, FW_NORMAL,
    FW_SEMIBOLD, HBITMAP, HDC, HFONT, HGDIOBJ, InvalidateRect, SelectObject,
};
use windows::Win32::UI::Controls::{
    HIMAGELIST, LVCF_FMT, LVCF_SUBITEM, LVCF_TEXT, LVCF_WIDTH, LVCOLUMNW, LVM_DELETECOLUMN,
    LVM_ENSUREVISIBLE, LVM_GETCOLUMNORDERARRAY, LVM_GETCOLUMNWIDTH, LVM_GETNEXTITEM,
    LVM_GETSELECTEDCOUNT, LVM_GETTOPINDEX, LVM_INSERTCOLUMNW, LVM_SETBKCOLOR, LVM_SETCOLUMNWIDTH,
    LVM_SETITEMCOUNT, LVM_SETTEXTBKCOLOR, LVM_SETTEXTCOLOR, LVNI_SELECTED, LVSICF_NOINVALIDATEALL,
    LVSICF_NOSCROLL,
};
use windows::Win32::UI::Input::KeyboardAndMouse::UnregisterHotKey;
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyIcon, GetClientRect, GetCursorPos, GetWindowTextLengthW,
    GetWindowTextW, HICON, HMENU, ICON_BIG, ICON_SMALL, KillTimer, MF_CHECKED, MF_SEPARATOR,
    MF_STRING, MF_UNCHECKED, MoveWindow, SW_HIDE, SW_SHOW, SendMessageW, SetTimer, SetWindowTextW,
    ShowWindow, TPM_LEFTALIGN, TPM_RIGHTALIGN, TPM_TOPALIGN, TRACK_POPUP_MENU_FLAGS, WM_SETFONT,
    WM_SETICON,
};
use windows::core::{PCWSTR, PWSTR, w};

pub struct ChromeStrip {
    pub dc: HDC,
    pub bmp: HBITMAP,
    pub old_bmp: HGDIOBJ,
    pub w: i32,
    pub h: i32,
    pub dirty: bool,
}

impl Default for ChromeStrip {
    fn default() -> Self {
        Self {
            dc: HDC::default(),
            bmp: HBITMAP::default(),
            old_bmp: HGDIOBJ::default(),
            w: 0,
            h: 0,
            dirty: true,
        }
    }
}

impl ChromeStrip {
    pub fn ensure(&mut self, target_dc: HDC, w: i32, h: i32) -> bool {
        let w = w.max(1);
        let h = h.max(1);
        if !self.dc.is_invalid() && !self.bmp.is_invalid() && self.w == w && self.h == h {
            return true;
        }
        unsafe {
            if self.dc.is_invalid() {
                self.dc = CreateCompatibleDC(Some(target_dc));
                if self.dc.is_invalid() {
                    return false;
                }
            }
            if !self.bmp.is_invalid() {
                if !self.old_bmp.is_invalid() {
                    let _ = SelectObject(self.dc, self.old_bmp);
                }
                let _ = DeleteObject(self.bmp.into());
                self.bmp = HBITMAP::default();
            }
            let new_bmp = CreateCompatibleBitmap(target_dc, w, h);
            if new_bmp.is_invalid() {
                return false;
            }
            let prev = SelectObject(self.dc, new_bmp.into());
            if self.old_bmp.is_invalid() {
                self.old_bmp = prev;
            }
            self.bmp = new_bmp;
        }
        self.w = w;
        self.h = h;
        self.dirty = true;
        true
    }

    pub fn release(&mut self) {
        unsafe {
            if !self.dc.is_invalid() {
                if !self.old_bmp.is_invalid() {
                    let _ = SelectObject(self.dc, self.old_bmp);
                    self.old_bmp = HGDIOBJ::default();
                }
                if !self.bmp.is_invalid() {
                    let _ = DeleteObject(self.bmp.into());
                    self.bmp = HBITMAP::default();
                }
                let _ = DeleteDC(self.dc);
                self.dc = HDC::default();
            } else if !self.bmp.is_invalid() {
                let _ = DeleteObject(self.bmp.into());
                self.bmp = HBITMAP::default();
            }
        }
        self.w = 0;
        self.h = 0;
        self.dirty = true;
    }
}

pub struct SearchTab {
    pub id: u64,
    pub search_gen: u64,
    pub raw_query: String,
    pub filter: BuiltInFilter,
    pub dupe_mode: DupeMode,
    pub sort_col: SortColumn,
    pub sort_order: SortOrder,
    pub results: ActiveResults,
    pub thumb_grid: ThumbGridState,
    pub scroll_top_idx: usize,
    pub focus_idx: Option<usize>,
    pub results_index_version: u64,
}

impl SearchTab {
    pub fn new(id: u64) -> Self {
        Self {
            id,
            search_gen: 0,
            raw_query: String::new(),
            filter: BuiltInFilter::All,
            dupe_mode: DupeMode::None,
            sort_col: SortColumn::Name,
            sort_order: SortOrder::Asc,
            results: ActiveResults::default(),
            thumb_grid: ThumbGridState::default(),
            scroll_top_idx: 0,
            focus_idx: None,
            results_index_version: 0,
        }
    }

    pub fn title(&self) -> String {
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

    pub fn to_query_spec(&self) -> QuerySpec {
        QuerySpec {
            text: self.raw_query.trim().to_string(),
            filter: self.filter,
            dupe_mode: self.dupe_mode,
            flags: MatchFlags::default(),
        }
    }
}

pub struct CreateAppParams {
    pub app_icon_big: HICON,
    pub owns_icon_big: bool,
    pub app_icon_small: HICON,
    pub owns_icon_small: bool,
    pub taken: bool,
}

pub struct AppContext {
    pub hwnd: HWND,
    pub state: RefCell<AppState>,
    pub preview: RefCell<PreviewPane>,
    pub modal_depth: Cell<u32>,
    pub pending_op_notify: Cell<bool>,
}

pub struct ModalGuard<'a> {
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
    pub fn is_modal_active(&self) -> bool {
        self.modal_depth.get() > 0
    }

    pub fn enter_modal(&self) -> ModalGuard<'_> {
        self.modal_depth
            .set(self.modal_depth.get().saturating_add(1));
        ModalGuard { ctx: self }
    }
}

pub struct GdiResources {
    pub app_icon_big: HICON,
    pub owns_icon_big: bool,
    pub app_icon_small: HICON,
    pub owns_icon_small: bool,
    pub sys_imagelist: HIMAGELIST,
    pub sys_icon_w: i32,
    pub sys_icon_h: i32,
    pub font_main: HFONT,
    pub font_bold: HFONT,
    pub font_small: HFONT,
    pub palette: ThemePalette,
    pub brushes: ThemeBrushes,
    pub icons: IconCache,
    pub top_strip: ChromeStrip,
    pub status_strip: ChromeStrip,
    pub row_strip: ChromeStrip,
}

pub struct ChromeLayout {
    pub dpi: u32,
    pub tab_bar_h: i32,
    pub top_chrome_bottom: i32,
    pub search_capsule_rect: RECT,
    pub history_btn_rect: RECT,
    pub clear_btn_rect: RECT,
    pub list_area_rect: RECT,
    pub splitter_rect: RECT,
    pub dragging_splitter: bool,
    pub preview_visible: bool,
    pub preview_width: i32,
    pub preview_rect: RECT,
    pub pills: Vec<PillRect>,
    pub hovered_pill: Option<PillAction>,
    pub tracking_mouse: bool,
    pub status_rect: RECT,
}

pub struct WorkspaceTabs {
    pub tabs: Vec<SearchTab>,
    pub active_tab: usize,
    pub next_tab_id: u64,
    pub visible_columns: Vec<SortColumn>,
    pub cached_col_order: Vec<usize>,
    pub cached_col_widths: Vec<i32>,
    pub col_cache_dirty: bool,
}

pub struct AppState {
    pub hwnd: HWND,
    pub edit_hwnd: HWND,
    pub list_hwnd: HWND,
    pub header_hwnd: HWND,
    pub gdi: GdiResources,
    pub chrome: ChromeLayout,
    pub workspace: WorkspaceTabs,

    pub config: AppConfig,
    pub config_dirty: bool,
    pub needs_refresh_on_show: bool,
    pub backend: GuiBackend,
    pub thumbs: ThumbCache,
    pub _everything_ipc: Option<crate::everything_ipc::EverythingIpcEndpoint>,
    pub poller_stop: Arc<AtomicBool>,

    pub pinyin_enabled: bool,
    pub thumb_mode: bool,
    pub search_focused: bool,
    pub suppress_edit_change: bool,
    pub force_exit: bool,
    pub utc_offset_secs: i64,
    pub path_scratch: String,
}

impl AppState {
    #[inline]
    pub fn s(&self, px: i32) -> i32 {
        (px * self.chrome.dpi as i32) / 96
    }

    pub fn tab(&self) -> &SearchTab {
        &self.workspace.tabs[self.workspace.active_tab]
    }

    pub fn tab_mut(&mut self) -> &mut SearchTab {
        &mut self.workspace.tabs[self.workspace.active_tab]
    }

    pub fn mark_config_dirty(&mut self) {
        self.config_dirty = true;
        unsafe {
            let _ = SetTimer(
                Some(self.hwnd),
                TIMER_SAVE_CONFIG,
                CONFIG_SAVE_DEBOUNCE_MS,
                None,
            );
        }
    }

    pub fn flush_config_if_dirty(&mut self) {
        if self.config_dirty {
            self.config_dirty = false;
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_SAVE_CONFIG);
            }
            let _ = self.config.save_default();
        }
    }

    pub fn current_raw_text(&self) -> String {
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

    pub fn set_query_text_silent(&mut self, text: &str) {
        self.suppress_edit_change = true;
        let w = to_wide_null(text);
        unsafe {
            let _ = SetWindowTextW(self.edit_hwnd, PCWSTR(w.as_ptr()));
        }
        self.suppress_edit_change = false;
    }

    pub fn set_query_text(&mut self, text: &str) {
        self.tab_mut().raw_query = text.to_string();
        self.set_query_text_silent(text);
        self.invalidate_chrome();
        self.schedule_or_trigger_search();
    }

    pub fn schedule_or_trigger_search(&mut self) {
        if query_spec_has_content(&self.tab().to_query_spec()) {
            unsafe {
                let _ = SetTimer(
                    Some(self.hwnd),
                    TIMER_CONTENT_DEBOUNCE,
                    CONTENT_DEBOUNCE_MS,
                    None,
                );
            }
        } else {
            unsafe {
                let _ = KillTimer(Some(self.hwnd), TIMER_CONTENT_DEBOUNCE);
            }
            self.trigger_search();
        }
    }

    pub fn current_query_params(&self) -> QueryParams {
        let t = self.tab();
        QueryParams {
            spec: t.to_query_spec(),
            sort_col: t.sort_col,
            sort_order: t.sort_order,
            pinyin_enabled: self.pinyin_enabled,
        }
    }

    pub fn trigger_search(&mut self) {
        let params = self.current_query_params();
        let tab = self.tab_mut();
        tab.search_gen = tab.search_gen.wrapping_add(1);
        let tab_id = tab.id;
        let sgen = tab.search_gen;
        self.backend.request_search(tab_id, sgen, params);
    }

    pub fn record_history_if_needed(&mut self) {
        let q = self.tab().raw_query.trim().to_string();
        if !q.is_empty() {
            self.config.push_history(&q);
            self.mark_config_dirty();
        }
    }

    pub fn sync_col_metrics_cache(&mut self) {
        if !self.workspace.col_cache_dirty {
            return;
        }
        let n = self.workspace.visible_columns.len();
        self.workspace.cached_col_order.clear();
        self.workspace.cached_col_widths.clear();
        if n == 0 {
            self.workspace.col_cache_dirty = false;
            return;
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
            let mut valid = true;
            for &c in &raw {
                if c >= 0 && (c as usize) < n && !seen[c as usize] {
                    seen[c as usize] = true;
                    self.workspace.cached_col_order.push(c as usize);
                } else {
                    valid = false;
                    break;
                }
            }
            if !valid || self.workspace.cached_col_order.len() != n {
                self.workspace.cached_col_order.clear();
                self.workspace.cached_col_order.extend(0..n);
            }
        } else {
            self.workspace.cached_col_order.extend(0..n);
        }

        for idx in 0..n {
            let cw = unsafe {
                SendMessageW(self.list_hwnd, LVM_GETCOLUMNWIDTH, Some(WPARAM(idx)), None).0 as i32
            };
            self.workspace.cached_col_widths.push(cw.max(0));
        }
        self.workspace.col_cache_dirty = false;
    }

    pub fn rebuild_visible_columns(&mut self) {
        let old_count = self.workspace.visible_columns.len();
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
        self.workspace.visible_columns = cols;

        // If a hidden optional column was the active sort column, reset sort back to Name.
        let mut reset_active_sort = false;
        let active_idx = self.workspace.active_tab;
        for (ti, t) in self.workspace.tabs.iter_mut().enumerate() {
            if !self.workspace.visible_columns.contains(&t.sort_col) {
                t.sort_col = SortColumn::Name;
                t.sort_order = SortOrder::Asc;
                t.results_index_version = 0;
                if ti == active_idx {
                    reset_active_sort = true;
                }
            }
        }

        unsafe {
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

            for (idx, &col_kind) in self
                .workspace
                .visible_columns
                .iter()
                .enumerate()
                .skip(insert_from)
            {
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
        self.workspace.col_cache_dirty = true;
        if reset_active_sort {
            self.trigger_search();
        }
    }

    pub fn rescale_column_widths(&mut self, old_dpi: u32, new_dpi: u32) {
        let old_dpi = old_dpi.max(96) as i64;
        let new_dpi = new_dpi.max(96) as i64;
        if old_dpi == new_dpi {
            return;
        }
        unsafe {
            for idx in 0..self.workspace.visible_columns.len() {
                let cur_w =
                    SendMessageW(self.list_hwnd, LVM_GETCOLUMNWIDTH, Some(WPARAM(idx)), None).0
                        as i64;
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
        self.workspace.col_cache_dirty = true;
    }

    pub fn is_pill_active(&self, action: PillAction) -> bool {
        match action {
            PillAction::Filter => self.tab().filter != BuiltInFilter::All,
            PillAction::Pinyin => self.pinyin_enabled,
            PillAction::Dupes => self.tab().dupe_mode != DupeMode::None,
            PillAction::ViewMode => self.thumb_mode,
            PillAction::Preview => self.chrome.preview_visible,
            PillAction::Tab(i) => i == self.workspace.active_tab,
            _ => false,
        }
    }

    pub fn update_layout(&mut self) -> RECT {
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd, &mut rc);
        }
        if rc.right <= rc.left || rc.bottom <= rc.top {
            return self.chrome.preview_rect;
        }
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);

        self.chrome.tab_bar_h = if self.workspace.tabs.len() > 1 {
            self.s(30)
        } else {
            0
        };
        let toolbar_h = self.s(54);
        self.chrome.top_chrome_bottom = self.chrome.tab_bar_h + toolbar_h;
        let status_h = self.s(28);
        let margin_x = self.s(14);
        let pill_h = self.s(30);
        let pill_y = self.chrome.tab_bar_h + (toolbar_h - pill_h) / 2;
        let pill_gap = self.s(6);

        self.chrome.pills.clear();

        if self.chrome.tab_bar_h > 0 {
            let mut tx = margin_x;
            let tab_h = self.s(24);
            let tab_y = self.s(4);
            let tab_w = self.s(148).min(
                ((w - margin_x * 2 - self.s(34)) / self.workspace.tabs.len() as i32)
                    .max(self.s(80)),
            );
            for i in 0..self.workspace.tabs.len() {
                let title = self.workspace.tabs[i].title();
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
                self.chrome.pills.push(PillRect {
                    action: PillAction::Tab(i),
                    rect: tab_rc,
                    label: title,
                });
                self.chrome.pills.push(PillRect {
                    action: PillAction::TabClose(i),
                    rect: close_rc,
                    label: "×".into(),
                });
                tx += tab_w + self.s(6);
            }
            self.chrome.pills.push(PillRect {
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
            (
                PillAction::ViewMode,
                if self.thumb_mode {
                    "列表".into()
                } else {
                    "缩略图".into()
                },
                54,
            ),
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
        self.chrome.pills.extend(right_pills);

        let cap_h = self.s(36);
        let cap_y = self.chrome.tab_bar_h + (toolbar_h - cap_h) / 2;
        let cap_right = (right_cursor - self.s(6)).max(margin_x + self.s(180));
        self.chrome.search_capsule_rect = RECT {
            left: margin_x,
            top: cap_y,
            right: cap_right,
            bottom: cap_y + cap_h,
        };

        let btn_sz = self.s(22);
        self.chrome.history_btn_rect = RECT {
            left: self.chrome.search_capsule_rect.right - self.s(6) - btn_sz,
            top: cap_y + (cap_h - btn_sz) / 2,
            right: self.chrome.search_capsule_rect.right - self.s(6),
            bottom: cap_y + (cap_h + btn_sz) / 2,
        };
        self.chrome.clear_btn_rect = RECT {
            left: self.chrome.history_btn_rect.left - btn_sz - self.s(2),
            top: cap_y + (cap_h - btn_sz) / 2,
            right: self.chrome.history_btn_rect.left - self.s(2),
            bottom: cap_y + (cap_h + btn_sz) / 2,
        };

        let edit_h = self.s(20);
        let edit_left = self.chrome.search_capsule_rect.left + self.s(34);
        let edit_right = self.chrome.clear_btn_rect.left - self.s(4);
        let edit_top = cap_y + (cap_h - edit_h) / 2;

        let content_top = self.chrome.top_chrome_bottom;
        let content_bottom = (h - status_h).max(content_top + 40);
        self.chrome.status_rect = RECT {
            left: 0,
            top: content_bottom,
            right: w,
            bottom: h,
        };

        if self.chrome.preview_visible {
            let (list_r, split_r) = compute_split_layout(
                w,
                self.s(self.chrome.preview_width),
                self.s(SPLITTER_W),
                self.s(260),
                self.s(220),
            );
            if split_r < w {
                self.chrome.list_area_rect = RECT {
                    left: 0,
                    top: content_top,
                    right: list_r,
                    bottom: content_bottom,
                };
                self.chrome.splitter_rect = RECT {
                    left: list_r,
                    top: content_top,
                    right: split_r,
                    bottom: content_bottom,
                };
                self.chrome.preview_rect = RECT {
                    left: split_r,
                    top: content_top,
                    right: w,
                    bottom: content_bottom,
                };
            } else {
                self.chrome.list_area_rect = RECT {
                    left: 0,
                    top: content_top,
                    right: w,
                    bottom: content_bottom,
                };
                self.chrome.splitter_rect = RECT::default();
                self.chrome.preview_rect = RECT {
                    left: w,
                    top: content_top,
                    right: w,
                    bottom: content_bottom,
                };
            }
        } else {
            self.chrome.list_area_rect = RECT {
                left: 0,
                top: content_top,
                right: w,
                bottom: content_bottom,
            };
            self.chrome.splitter_rect = RECT::default();
            self.chrome.preview_rect = RECT::default();
        }

        self.gdi.top_strip.dirty = true;
        self.gdi.status_strip.dirty = true;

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
                self.chrome.list_area_rect.left,
                self.chrome.list_area_rect.top,
                self.chrome.list_area_rect.right - self.chrome.list_area_rect.left,
                self.chrome.list_area_rect.bottom - self.chrome.list_area_rect.top,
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
        self.chrome.preview_rect
    }

    pub fn apply_theme(&mut self, dark: bool) -> RECT {
        self.gdi.palette = ThemePalette::for_mode(dark);
        self.gdi.brushes = ThemeBrushes::new(self.gdi.palette);
        self.config.dark_mode = Some(dark);
        self.gdi.top_strip.dirty = true;
        self.gdi.status_strip.dirty = true;
        apply_window_theme(self.hwnd, self.list_hwnd, self.gdi.palette);

        unsafe {
            SendMessageW(
                self.list_hwnd,
                LVM_SETBKCOLOR,
                None,
                Some(LPARAM(self.gdi.palette.surface_bg.0 as isize)),
            );
            SendMessageW(
                self.list_hwnd,
                LVM_SETTEXTBKCOLOR,
                None,
                Some(LPARAM(self.gdi.palette.surface_bg.0 as isize)),
            );
            SendMessageW(
                self.list_hwnd,
                LVM_SETTEXTCOLOR,
                None,
                Some(LPARAM(self.gdi.palette.text_fg.0 as isize)),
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

    pub fn invalidate_chrome(&mut self) {
        self.gdi.top_strip.dirty = true;
        self.gdi.status_strip.dirty = true;
        let top_rc = RECT {
            left: 0,
            top: 0,
            right: self.chrome.status_rect.right,
            bottom: self.chrome.top_chrome_bottom,
        };
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), Some(&top_rc), false);
            let _ = InvalidateRect(Some(self.hwnd), Some(&self.chrome.status_rect), false);
        }
    }

    pub fn invalidate_status(&mut self) {
        self.gdi.status_strip.dirty = true;
        unsafe {
            let _ = InvalidateRect(Some(self.hwnd), Some(&self.chrome.status_rect), false);
        }
    }

    pub fn invalidate_content(&self) {
        unsafe {
            if self.thumb_mode {
                let _ = InvalidateRect(Some(self.hwnd), Some(&self.chrome.list_area_rect), false);
            } else {
                let _ = InvalidateRect(Some(self.list_hwnd), None, false);
            }
            if self.chrome.preview_visible
                && self.chrome.preview_rect.right > self.chrome.preview_rect.left
                && self.chrome.preview_rect.bottom > self.chrome.preview_rect.top
            {
                let _ = InvalidateRect(Some(self.hwnd), Some(&self.chrome.preview_rect), false);
            }
        }
    }

    pub fn recreate_fonts(&mut self) {
        unsafe {
            for f in [self.gdi.font_main, self.gdi.font_bold, self.gdi.font_small] {
                if !f.is_invalid() {
                    let _ = DeleteObject(f.into());
                }
            }
            self.gdi.font_main = make_font(-self.s(15), FW_NORMAL.0 as i32);
            self.gdi.font_bold = make_font(-self.s(15), FW_SEMIBOLD.0 as i32);
            self.gdi.font_small = make_font(-self.s(13), FW_NORMAL.0 as i32);

            let wp_main = Some(WPARAM(self.gdi.font_main.0 as usize));
            let wp_small = Some(WPARAM(self.gdi.font_small.0 as usize));
            let lp = Some(LPARAM(1));
            SendMessageW(self.edit_hwnd, WM_SETFONT, wp_main, lp);
            SendMessageW(self.list_hwnd, WM_SETFONT, wp_main, lp);
            if !self.header_hwnd.is_invalid() {
                SendMessageW(self.header_hwnd, WM_SETFONT, wp_small, lp);
            }
        }
        self.gdi.top_strip.dirty = true;
        self.gdi.status_strip.dirty = true;
    }

    pub fn hit_test_pill(&self, x: i32, y: i32) -> Option<PillAction> {
        if !self.tab().raw_query.is_empty() && pt_in_rect(&self.chrome.clear_btn_rect, x, y) {
            return Some(PillAction::ClearSearch);
        }
        if pt_in_rect(&self.chrome.history_btn_rect, x, y) {
            return Some(PillAction::History);
        }
        for p in &self.chrome.pills {
            if matches!(p.action, PillAction::TabClose(_)) && pt_in_rect(&p.rect, x, y) {
                return Some(p.action);
            }
        }
        for p in &self.chrome.pills {
            if !matches!(p.action, PillAction::TabClose(_)) && pt_in_rect(&p.rect, x, y) {
                return Some(p.action);
            }
        }
        None
    }

    pub fn preview_row_candidate(&mut self) -> Option<Option<SearchRow>> {
        if !self.chrome.preview_visible {
            return None;
        }
        let active = self.workspace.active_tab;
        if self.workspace.tabs[active].results.total_matches == 0 {
            return Some(None);
        }
        let target_idx = self.first_selected_index().unwrap_or(0);
        let row = self
            .backend
            .get_row_nonblocking(&mut self.workspace.tabs[active].results, target_idx);
        Some(row)
    }

    pub fn mark_background_tabs_stale(&mut self) {
        let active = self.workspace.active_tab;
        for (ti, t) in self.workspace.tabs.iter_mut().enumerate() {
            if ti != active {
                t.results_index_version = 0;
            }
        }
    }

    pub fn refresh_active_tab_if_stale(&mut self) {
        let tab = self.tab();
        let tab_ver = tab.results_index_version;
        let backing_invalid = !self.backend.is_backing_valid(&tab.results);
        let cur_ver = self.backend.current_index_version();
        let version_changed = cur_ver != 0 && tab_ver != cur_ver;
        let is_content = query_spec_has_content(&tab.to_query_spec());
        if tab_ver == 0 || backing_invalid || (version_changed && !is_content) {
            self.trigger_search();
        }
    }

    pub fn invalidate_header(&self) {
        if !self.header_hwnd.is_invalid() {
            unsafe {
                let _ = InvalidateRect(Some(self.header_hwnd), None, false);
            }
        }
    }

    fn save_active_tab_view_state(&mut self) {
        if !self.thumb_mode {
            let top = unsafe { SendMessageW(self.list_hwnd, LVM_GETTOPINDEX, None, None).0 };
            let focus = self.first_selected_index();
            let t = self.tab_mut();
            t.scroll_top_idx = top.max(0) as usize;
            t.focus_idx = focus;
        }
    }

    fn restore_active_tab_view_state(&self) {
        if !self.thumb_mode {
            let total = self.tab().results.total_matches;
            let top = self.tab().scroll_top_idx;
            if total > 0 && top < total {
                unsafe {
                    SendMessageW(
                        self.list_hwnd,
                        LVM_ENSUREVISIBLE,
                        Some(WPARAM(top)),
                        Some(LPARAM(0)),
                    );
                }
            }
        }
    }

    pub fn new_tab(&mut self) -> (HWND, RECT) {
        self.save_active_tab_view_state();
        let id = self.workspace.next_tab_id;
        self.workspace.next_tab_id = self.workspace.next_tab_id.wrapping_add(1);
        self.workspace.tabs.push(SearchTab::new(id));
        self.workspace.active_tab = self.workspace.tabs.len() - 1;
        self.set_query_text_silent("");
        self.sync_listview_count();
        self.invalidate_header();
        self.search_focused = true;
        let rc = self.update_layout();
        self.trigger_search();
        (self.edit_hwnd, rc)
    }

    pub fn switch_tab(&mut self, idx: usize) -> Option<RECT> {
        if idx >= self.workspace.tabs.len() || idx == self.workspace.active_tab {
            return None;
        }
        self.save_active_tab_view_state();
        self.workspace.active_tab = idx;
        let q = self.tab().raw_query.clone();
        self.set_query_text_silent(&q);
        self.sync_listview_count();
        self.restore_active_tab_view_state();
        self.invalidate_header();
        let rc = self.update_layout();
        self.refresh_active_tab_if_stale();
        Some(rc)
    }

    pub fn close_tab(&mut self, idx: usize) -> Option<RECT> {
        if self.workspace.tabs.len() <= 1 || idx >= self.workspace.tabs.len() {
            return None;
        }
        self.save_active_tab_view_state();
        self.workspace.tabs.remove(idx);
        self.workspace.active_tab =
            adjusted_active_tab_after_close(self.workspace.active_tab, idx, self.workspace.tabs.len());
        let q = self.tab().raw_query.clone();
        self.set_query_text_silent(&q);
        self.sync_listview_count();
        self.restore_active_tab_view_state();
        self.invalidate_header();
        let rc = self.update_layout();
        self.refresh_active_tab_if_stale();
        Some(rc)
    }

    pub fn toggle_thumb_mode(&mut self) -> RECT {
        self.thumb_mode = !self.thumb_mode;
        self.config.thumbnail_view = self.thumb_mode;
        let active = self.workspace.active_tab;
        self.workspace.tabs[active].thumb_grid.scroll_y = 0;
        self.workspace.tabs[active].thumb_grid.wheel_accum_x120 = 0;
        let rc = self.update_layout();
        self.invalidate_content();
        self.mark_config_dirty();
        rc
    }

    pub fn build_filter_menu(&self) -> Option<(HMENU, TRACK_POPUP_MENU_FLAGS, POINT)> {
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
                .chrome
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

    pub fn build_history_menu(&self) -> Option<(HMENU, TRACK_POPUP_MENU_FLAGS, POINT)> {
        unsafe {
            let popup = CreatePopupMenu().ok()?;
            if self.config.search_history.is_empty() {
                let _ = AppendMenuW(popup, MF_STRING, 0, w!("（暂无搜索历史）"));
            } else {
                for (i, item) in self.config.search_history.iter().take(20).enumerate() {
                    let w = to_wide_null(item);
                    let _ = AppendMenuW(popup, MF_STRING, IDM_HISTORY_BASE + i, PCWSTR(w.as_ptr()));
                }
            }
            let mut pt = POINT {
                x: self.chrome.search_capsule_rect.right,
                y: self.chrome.search_capsule_rect.bottom + 4,
            };
            let _ = ClientToScreen(self.hwnd, &mut pt);
            Some((popup, TPM_RIGHTALIGN | TPM_TOPALIGN, pt))
        }
    }

    pub fn build_column_menu(&self) -> Option<(HMENU, TRACK_POPUP_MENU_FLAGS, POINT)> {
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

    pub fn build_overflow_menu(&self) -> Option<(HMENU, TRACK_POPUP_MENU_FLAGS, POINT)> {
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
            let _ = AppendMenuW(
                popup,
                MF_STRING,
                IDM_FILE_RESCAN,
                w!("强制重新扫描索引\tF5"),
            );
            let _ = AppendMenuW(popup, MF_SEPARATOR, 0, PCWSTR::null());

            let prev_f = if self.chrome.preview_visible {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            let th_f = if self.thumb_mode {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            let dk_f = if self.gdi.palette.dark {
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
                .chrome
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

    pub fn build_multi_select_menu(
        &self,
        count: usize,
    ) -> Option<(HMENU, TRACK_POPUP_MENU_FLAGS, POINT)> {
        unsafe {
            let popup = CreatePopupMenu().ok()?;
            let header = to_wide_null(&format!("打开已选 {} 项\tEnter", format_thousands(count)));
            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_OPEN, PCWSTR(header.as_ptr()));
            let _ = AppendMenuW(popup, MF_STRING, IDM_FILE_RENAME, w!("批量重命名...\tF2"));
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

    pub fn effective_http_url(&self) -> &str {
        let u = self.config.http_url.trim();
        if u.is_empty() {
            "http://127.0.0.1:8080/"
        } else {
            u
        }
    }

    pub fn selected_count(&self) -> usize {
        let total = self.tab().results.total_matches;
        if total == 0 {
            return 0;
        }
        if self.thumb_mode {
            self.tab().thumb_grid.selected_count(total)
        } else {
            let cnt = unsafe { SendMessageW(self.list_hwnd, LVM_GETSELECTEDCOUNT, None, None).0 };
            (cnt.max(0) as usize).min(total)
        }
    }

    pub fn selected_indices_capped(&self, max: usize) -> Vec<usize> {
        let total = self.tab().results.total_matches;
        if total == 0 || max == 0 {
            return Vec::new();
        }
        if self.thumb_mode {
            return self.tab().thumb_grid.selected_indices(total, max);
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

    pub fn selected_paths_checked(&mut self) -> Result<Vec<String>, usize> {
        let total = self.tab().results.total_matches;
        let sel_count = self.selected_count();
        if sel_count == 0 {
            return Ok(Vec::new());
        }
        check_bulk_selection_limit(sel_count, MAX_BULK_OP_ITEMS)?;

        let active = self.workspace.active_tab;
        let is_ipc_paged = matches!(
            self.workspace.tabs[active].results.source,
            ResultBacking::IpcPaged { .. }
        );

        if is_ipc_paged && sel_count == total {
            let params = self.current_query_params();
            let (_, rows) = self.backend.sync_search(&params, 0, total);
            return Ok(rows.into_iter().map(|r| r.full_path).collect());
        }

        let indices = self.selected_indices_capped(MAX_BULK_OP_ITEMS);
        if indices.is_empty() {
            return Ok(Vec::new());
        }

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
            if let Some(row) = self
                .backend
                .get_row(&mut self.workspace.tabs[active].results, idx)
            {
                paths.push(row.full_path);
            }
        }
        Ok(paths)
    }

    pub fn first_selected_index(&self) -> Option<usize> {
        let total = self.tab().results.total_matches;
        if total == 0 {
            return None;
        }
        if self.thumb_mode {
            return self.tab().thumb_grid.primary_selected(total);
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

    pub fn first_selected_row(&mut self) -> Option<SearchRow> {
        let idx = self.first_selected_index()?;
        let active = self.workspace.active_tab;
        self.backend
            .get_row(&mut self.workspace.tabs[active].results, idx)
    }

    pub fn first_selected_row_nonblocking(&mut self) -> Option<SearchRow> {
        let idx = self.first_selected_index()?;
        let active = self.workspace.active_tab;
        self.backend
            .get_row_nonblocking(&mut self.workspace.tabs[active].results, idx)
    }

    pub fn first_selected_path(&mut self) -> Option<String> {
        self.first_selected_row().map(|r| r.full_path)
    }

    pub fn sync_listview_count(&self) {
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

    pub fn toggle_sort(&mut self, col: SortColumn) {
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

impl Drop for AppState {
    fn drop(&mut self) {
        self.poller_stop.store(true, Ordering::SeqCst);
        self.flush_config_if_dirty();
        self.thumbs.shutdown();
        self.backend.shutdown();
        self.gdi.top_strip.release();
        self.gdi.status_strip.release();
        self.gdi.row_strip.release();
        unsafe {
            let _ = UnregisterHotKey(Some(self.hwnd), crate::constants::HOTKEY_TOGGLE_ID);
            crate::remove_tray_icon(self.hwnd);
            for f in [self.gdi.font_main, self.gdi.font_bold, self.gdi.font_small] {
                if !f.is_invalid() {
                    let _ = DeleteObject(f.into());
                }
            }
            if self.gdi.owns_icon_big && !self.gdi.app_icon_big.is_invalid() {
                SendMessageW(
                    self.hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_BIG as usize)),
                    Some(LPARAM(0)),
                );
                let _ = DestroyIcon(self.gdi.app_icon_big);
            }
            if self.gdi.owns_icon_small && !self.gdi.app_icon_small.is_invalid() {
                SendMessageW(
                    self.hwnd,
                    WM_SETICON,
                    Some(WPARAM(ICON_SMALL as usize)),
                    Some(LPARAM(0)),
                );
                let _ = DestroyIcon(self.gdi.app_icon_small);
            }
        }
    }
}

pub unsafe fn make_font(height: i32, weight: i32) -> HFONT {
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
