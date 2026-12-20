//! Asynchronous `IShellItemImageFactory` thumbnail cache with bounded LIFO scheduling,
//! 3 concurrent STA workers, true LRU promotion, and coalesced `WM_APP_THUMB_READY` notifications.

use crate::backend::{ActiveResults, GuiBackend, post_ui};
use crate::shell::{IconCache, to_wide_null};
use crate::theme::{ThemePalette, draw_text_safe};
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::Condvar;
use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::{HWND, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    BITMAP, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreatePen, CreateSolidBrush,
    DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_WORDBREAK, DeleteDC, DeleteObject, FillRect,
    GetObjectW, HBITMAP, HDC, HFONT, PS_SOLID, RoundRect, SRCCOPY, STRETCH_BLT_MODE,
    STRETCH_HALFTONE, SelectObject, SetBkMode, SetStretchBltMode, SetTextColor, StretchBlt,
    TRANSPARENT,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::UI::Controls::{HIMAGELIST, ILD_TRANSPARENT, ImageList_Draw};
use windows::Win32::UI::Shell::{
    IShellItemImageFactory, SHCreateItemFromParsingName, SIIGBF_RESIZETOFIT,
};
use windows::Win32::UI::WindowsAndMessaging::WM_APP;
use windows::core::PCWSTR;

pub const WM_APP_THUMB_READY: u32 = WM_APP + 12;

const THUMB_WORKERS: usize = 3;
const THUMB_QUEUE_CAP: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ThumbKey {
    path: String,
    size: i32,
}

/// Reference-counted RAII wrapper around a Win32 GDI `HBITMAP`.
pub struct OwnedBitmap {
    hbmp: HBITMAP,
    pub w: i32,
    pub h: i32,
}

unsafe impl Send for OwnedBitmap {}
unsafe impl Sync for OwnedBitmap {}

impl OwnedBitmap {
    pub fn new(hbmp: HBITMAP, w: i32, h: i32) -> Self {
        Self { hbmp, w, h }
    }

    pub fn raw(&self) -> HBITMAP {
        self.hbmp
    }
}

impl Drop for OwnedBitmap {
    fn drop(&mut self) {
        if !self.hbmp.is_invalid() {
            unsafe {
                let _ = DeleteObject(self.hbmp.into());
            }
        }
    }
}

struct ThumbCacheInner {
    map: HashMap<ThumbKey, Option<Arc<OwnedBitmap>>>,
    order: VecDeque<ThumbKey>,
    max_entries: usize,
}

impl ThumbCacheInner {
    fn new(max_entries: usize) -> Self {
        let cap = max_entries.max(1);
        Self {
            map: HashMap::with_capacity(cap),
            order: VecDeque::with_capacity(cap),
            max_entries: cap,
        }
    }

    fn promote(&mut self, key: &ThumbKey) {
        if let Some(pos) = self.order.iter().position(|k| k == key)
            && pos + 1 < self.order.len()
            && let Some(k) = self.order.remove(pos)
        {
            self.order.push_back(k);
        }
    }

    fn insert(&mut self, key: ThumbKey, val: Option<Arc<OwnedBitmap>>) {
        if let Some(existing) = self.map.get_mut(&key) {
            *existing = val;
            self.promote(&key);
            return;
        }
        while self.order.len() >= self.max_entries {
            if let Some(old_k) = self.order.pop_front() {
                self.map.remove(&old_k);
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
    }

    fn clear_all(&mut self) {
        self.map.clear();
        self.order.clear();
    }
}

impl Drop for ThumbCacheInner {
    fn drop(&mut self) {
        self.clear_all();
    }
}

struct LifoThumbQueue {
    items: VecDeque<ThumbKey>,
    pending: HashSet<ThumbKey>,
    shutdown: bool,
}

/// Off-thread COM `IShellItemImageFactory` LRU thumbnail cache with 3 STA workers and LIFO queue.
pub struct ThumbCache {
    inner: Arc<Mutex<ThumbCacheInner>>,
    queue: Arc<(std::sync::Mutex<LifoThumbQueue>, Condvar)>,
    ready_pending: Arc<AtomicBool>,
}

impl ThumbCache {
    pub fn start(notify_hwnd: HWND, max_entries: usize) -> Self {
        let inner = Arc::new(Mutex::new(ThumbCacheInner::new(max_entries)));
        let queue = Arc::new((
            std::sync::Mutex::new(LifoThumbQueue {
                items: VecDeque::with_capacity(THUMB_QUEUE_CAP),
                pending: HashSet::with_capacity(THUMB_QUEUE_CAP * 2),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let ready_pending = Arc::new(AtomicBool::new(false));
        let hwnd_raw = notify_hwnd.0 as usize;

        for worker_idx in 0..THUMB_WORKERS {
            let cache_bg = Arc::clone(&inner);
            let queue_bg = Arc::clone(&queue);
            let ready_bg = Arc::clone(&ready_pending);
            let _ = std::thread::Builder::new()
                .name(format!("gui-thumb-worker-{worker_idx}"))
                .spawn(move || {
                    let com_ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
                    loop {
                        let key = {
                            let (lock, cv) = &*queue_bg;
                            let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
                            while q.items.is_empty() && !q.shutdown {
                                q = cv.wait(q).unwrap_or_else(|e| e.into_inner());
                            }
                            if q.shutdown {
                                break;
                            }
                            // LIFO: serve most recently visible items first!
                            q.items.pop_back()
                        };
                        let Some(key) = key else { continue };
                        let bmp = fetch_shell_thumbnail(&key.path, key.size).map(Arc::new);
                        cache_bg.lock().insert(key.clone(), bmp);
                        {
                            let mut q = queue_bg.0.lock().unwrap_or_else(|e| e.into_inner());
                            q.pending.remove(&key);
                        }
                        if ready_bg
                            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                        {
                            post_ui(hwnd_raw, WM_APP_THUMB_READY);
                        }
                    }
                    if com_ok {
                        unsafe {
                            CoUninitialize();
                        }
                    }
                });
        }

        Self {
            inner,
            queue,
            ready_pending,
        }
    }

    pub fn clear_ready_flag(&self) {
        self.ready_pending.store(false, Ordering::Release);
    }

    /// Returns a reference-counted cached bitmap immediately if ready (promoting LRU);
    /// otherwise pushes/promotes `key` to the LIFO queue back (evicting oldest off-screen items).
    pub fn get_or_request(&self, path: &str, size: i32) -> Option<Arc<OwnedBitmap>> {
        let size = size.clamp(32, 512);
        let key = ThumbKey {
            path: path.to_string(),
            size,
        };
        {
            let mut guard = self.inner.lock();
            if let Some(entry) = guard.map.get(&key).cloned() {
                guard.promote(&key);
                return entry;
            }
        }
        let (lock, cv) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        if q.shutdown {
            return None;
        }
        if q.pending.contains(&key) {
            if let Some(pos) = q.items.iter().position(|k| k == &key)
                && pos + 1 < q.items.len()
                && let Some(k) = q.items.remove(pos)
            {
                q.items.push_back(k);
            }
            return None;
        }
        while q.items.len() >= THUMB_QUEUE_CAP {
            if let Some(dropped) = q.items.pop_front() {
                q.pending.remove(&dropped);
            }
        }
        q.pending.insert(key.clone());
        q.items.push_back(key);
        cv.notify_one();
        None
    }

    pub fn shutdown(&self) {
        let (lock, cv) = &*self.queue;
        let mut q = lock.lock().unwrap_or_else(|e| e.into_inner());
        q.shutdown = true;
        q.items.clear();
        cv.notify_all();
    }
}

fn fetch_shell_thumbnail(path: &str, size: i32) -> Option<OwnedBitmap> {
    let wide = to_wide_null(path);
    unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()?;
        let hbmp = factory
            .GetImage(SIZE { cx: size, cy: size }, SIIGBF_RESIZETOFIT)
            .ok()?;
        if hbmp.is_invalid() {
            return None;
        }
        let mut bm = BITMAP::default();
        let got = GetObjectW(
            hbmp.into(),
            size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut BITMAP as *mut _),
        );
        if got == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
            let _ = DeleteObject(hbmp.into());
            return None;
        }
        Some(OwnedBitmap::new(hbmp, bm.bmWidth, bm.bmHeight))
    }
}

/// Draws a bitmap centered inside `target_rc`, using 1:1 `BitBlt` when dimensions already match
/// and halftone `StretchBlt` otherwise.
pub unsafe fn draw_bitmap_fit(hdc: HDC, bmp: &OwnedBitmap, target_rc: RECT) {
    if bmp.raw().is_invalid() || bmp.w <= 0 || bmp.h <= 0 {
        return;
    }
    let avail_w = (target_rc.right - target_rc.left).max(1);
    let avail_h = (target_rc.bottom - target_rc.top).max(1);
    let scale_x = avail_w as f64 / bmp.w as f64;
    let scale_y = avail_h as f64 / bmp.h as f64;
    let scale = scale_x.min(scale_y).min(1.0);
    let dst_w = ((bmp.w as f64) * scale).round().max(1.0) as i32;
    let dst_h = ((bmp.h as f64) * scale).round().max(1.0) as i32;
    let dst_x = target_rc.left + (avail_w - dst_w) / 2;
    let dst_y = target_rc.top + (avail_h - dst_h) / 2;

    unsafe {
        let src_dc = CreateCompatibleDC(Some(hdc));
        if src_dc.is_invalid() {
            return;
        }
        let old = SelectObject(src_dc, bmp.raw().into());
        if dst_w == bmp.w && dst_h == bmp.h {
            let _ = BitBlt(hdc, dst_x, dst_y, dst_w, dst_h, Some(src_dc), 0, 0, SRCCOPY);
        } else {
            let prev_mode = SetStretchBltMode(hdc, STRETCH_HALFTONE);
            let _ = StretchBlt(
                hdc,
                dst_x,
                dst_y,
                dst_w,
                dst_h,
                Some(src_dc),
                0,
                0,
                bmp.w,
                bmp.h,
                SRCCOPY,
            );
            SetStretchBltMode(hdc, STRETCH_BLT_MODE(prev_mode));
        }
        let _ = SelectObject(src_dc, old);
        let _ = DeleteDC(src_dc);
    }
}

/// Virtual thumbnail grid geometry, multi-selection & painting state rendered cleanly inside main window area.
pub struct ThumbGridState {
    pub scroll_y: i64,
    pub selected: BTreeSet<usize>,
    pub excluded: BTreeSet<usize>,
    pub select_all: bool,
    pub anchor_idx: Option<usize>,
    pub focus_idx: Option<usize>,
    pub wheel_accum_x120: i64,
    pub cell_w: i32,
    pub cell_h: i32,
    pub pad: i32,
}

impl Default for ThumbGridState {
    fn default() -> Self {
        Self {
            scroll_y: 0,
            selected: BTreeSet::new(),
            excluded: BTreeSet::new(),
            select_all: false,
            anchor_idx: None,
            focus_idx: None,
            wheel_accum_x120: 0,
            cell_w: 136,
            cell_h: 146,
            pad: 12,
        }
    }
}

impl ThumbGridState {
    #[inline]
    pub fn is_selected(&self, idx: usize, total: usize) -> bool {
        if idx >= total {
            return false;
        }
        if self.select_all {
            !self.excluded.contains(&idx)
        } else {
            self.selected.contains(&idx)
        }
    }

    pub fn selected_count(&self, total: usize) -> usize {
        if total == 0 {
            return 0;
        }
        if self.select_all {
            let ex = self.excluded.iter().filter(|&&i| i < total).count();
            total.saturating_sub(ex)
        } else {
            self.selected.iter().filter(|&&i| i < total).count()
        }
    }

    pub fn selected_indices(&self, total: usize, max: usize) -> Vec<usize> {
        if total == 0 || max == 0 {
            return Vec::new();
        }
        if self.select_all {
            (0..total)
                .filter(|i| !self.excluded.contains(i))
                .take(max)
                .collect()
        } else {
            self.selected
                .iter()
                .copied()
                .filter(|&i| i < total)
                .take(max)
                .collect()
        }
    }

    pub fn primary_selected(&self, total: usize) -> Option<usize> {
        if total == 0 {
            return None;
        }
        if let Some(f) = self.focus_idx
            && self.is_selected(f, total)
        {
            return Some(f);
        }
        if self.select_all {
            (0..total).find(|i| !self.excluded.contains(i))
        } else {
            self.selected.iter().copied().find(|&i| i < total)
        }
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
        self.excluded.clear();
        self.select_all = false;
        self.anchor_idx = None;
        self.focus_idx = None;
    }

    pub fn select_single(&mut self, idx: usize, total: usize) {
        if idx >= total {
            self.clear_selection();
            return;
        }
        self.select_all = false;
        self.excluded.clear();
        self.selected.clear();
        self.selected.insert(idx);
        self.anchor_idx = Some(idx);
        self.focus_idx = Some(idx);
    }

    pub fn select_all_items(&mut self, total: usize) {
        if total == 0 {
            self.clear_selection();
            return;
        }
        self.selected.clear();
        self.excluded.clear();
        self.select_all = true;
        if self.focus_idx.is_none_or(|f| f >= total) {
            self.focus_idx = Some(0);
        }
        if self.anchor_idx.is_none_or(|a| a >= total) {
            self.anchor_idx = Some(0);
        }
    }

    pub fn toggle_item(&mut self, idx: usize, total: usize) {
        if idx >= total {
            return;
        }
        if self.select_all {
            if !self.excluded.remove(&idx) {
                self.excluded.insert(idx);
            }
        } else if !self.selected.remove(&idx) {
            self.selected.insert(idx);
        }
        self.anchor_idx = Some(idx);
        self.focus_idx = Some(idx);
    }

    pub fn select_range_to(&mut self, idx: usize, total: usize, extend: bool) {
        if total == 0 || idx >= total {
            return;
        }
        let anchor = self.anchor_idx.filter(|&a| a < total).unwrap_or(0);
        let (lo, hi) = if anchor <= idx {
            (anchor, idx)
        } else {
            (idx, anchor)
        };
        if !extend {
            self.select_all = false;
            self.selected.clear();
            self.excluded.clear();
        }
        if lo == 0 && hi + 1 == total {
            self.select_all = true;
            self.selected.clear();
            self.excluded.clear();
        } else if self.select_all {
            for i in lo..=hi {
                self.excluded.remove(&i);
            }
        } else {
            for i in lo..=hi {
                self.selected.insert(i);
            }
        }
        self.anchor_idx = Some(anchor);
        self.focus_idx = Some(idx);
    }

    pub fn click_item(&mut self, hit: Option<usize>, total: usize, ctrl: bool, shift: bool) {
        match hit {
            None => {
                if !ctrl && !shift {
                    self.clear_selection();
                }
            }
            Some(idx) if idx < total => {
                if shift {
                    self.select_range_to(idx, total, ctrl);
                } else if ctrl {
                    self.toggle_item(idx, total);
                } else {
                    self.select_single(idx, total);
                }
            }
            Some(_) => {}
        }
    }

    pub fn navigate_to(&mut self, target: usize, total: usize, shift: bool) {
        if total == 0 || target >= total {
            return;
        }
        if shift {
            if self.anchor_idx.is_none_or(|a| a >= total) {
                self.anchor_idx = self.focus_idx.filter(|&f| f < total).or(Some(0));
            }
            self.select_range_to(target, total, false);
        } else {
            self.select_single(target, total);
        }
    }

    #[inline]
    fn metrics(&self, dpi: u32) -> (i64, i64, i64, i64, i64) {
        let dpi = dpi.max(96) as i64;
        let cw = ((self.cell_w as i64) * dpi / 96).max(1);
        let ch = ((self.cell_h as i64) * dpi / 96).max(1);
        let pad = ((self.pad as i64) * dpi / 96).max(1);
        let stride_x = (cw + pad).max(1);
        let stride_y = (ch + pad).max(1);
        (cw, ch, pad, stride_x, stride_y)
    }

    pub fn cols_for_width(&self, area_w: i32, dpi: u32) -> usize {
        let (cw, _, pad, stride_x, _) = self.metrics(dpi);
        let w = (area_w as i64).max(cw + pad);
        ((w - pad).max(cw) / stride_x).max(1) as usize
    }

    pub fn max_scroll(&self, total: usize, area: RECT, dpi: u32) -> i64 {
        let cols = self.cols_for_width(area.right - area.left, dpi);
        let rows = total.div_ceil(cols) as i64;
        let (_, _, pad, _, stride_y) = self.metrics(dpi);
        let content_h = rows.saturating_mul(stride_y).saturating_add(pad);
        let view_h = (area.bottom - area.top).max(0) as i64;
        (content_h - view_h).max(0)
    }

    pub fn clamp_state(&mut self, total: usize, area: RECT, dpi: u32) {
        if total == 0 {
            self.clear_selection();
            self.scroll_y = 0;
            self.wheel_accum_x120 = 0;
            return;
        }
        self.selected.retain(|&i| i < total);
        self.excluded.retain(|&i| i < total);
        if self.focus_idx.is_some_and(|f| f >= total) {
            self.focus_idx = None;
        }
        if self.anchor_idx.is_some_and(|a| a >= total) {
            self.anchor_idx = None;
        }
        let max_s = self.max_scroll(total, area, dpi);
        self.scroll_y = self.scroll_y.clamp(0, max_s);
    }

    pub fn ensure_visible(&mut self, idx: usize, total: usize, area: RECT, dpi: u32) {
        if total == 0 || idx >= total {
            return;
        }
        let cols = self.cols_for_width(area.right - area.left, dpi);
        let (_, ch, pad, _, stride_y) = self.metrics(dpi);
        let row = (idx / cols) as i64;
        let item_top = pad.saturating_add(row.saturating_mul(stride_y));
        let item_bottom = item_top.saturating_add(ch).saturating_add(pad);
        let view_h = (area.bottom - area.top).max(1) as i64;

        if item_top - pad < self.scroll_y {
            self.scroll_y = (item_top - pad).max(0);
        } else if item_bottom > self.scroll_y.saturating_add(view_h) {
            self.scroll_y = (item_bottom - view_h).max(0);
        }
        let max_s = self.max_scroll(total, area, dpi);
        self.scroll_y = self.scroll_y.clamp(0, max_s);
    }

    pub fn scroll_by_wheel(&mut self, delta: i32, total: usize, area: RECT, dpi: u32) {
        let dpi = dpi.max(96);
        let step = ((80 * dpi as i64) / 96).max(1);
        let added = i64::from(delta).saturating_mul(step);
        if (added > 0 && self.wheel_accum_x120 < 0) || (added < 0 && self.wheel_accum_x120 > 0) {
            self.wheel_accum_x120 = 0;
        }
        self.wheel_accum_x120 = self.wheel_accum_x120.saturating_add(added);
        let pixels = self.wheel_accum_x120 / 120;
        self.wheel_accum_x120 %= 120;
        if pixels != 0 {
            let max_s = self.max_scroll(total, area, dpi);
            self.scroll_y = self.scroll_y.saturating_sub(pixels).clamp(0, max_s);
        }
    }

    pub fn hit_test(&self, total: usize, area: RECT, x: i32, y: i32, dpi: u32) -> Option<usize> {
        if x < area.left || x >= area.right || y < area.top || y >= area.bottom {
            return None;
        }
        let (cw, ch, pad, stride_x, stride_y) = self.metrics(dpi);
        let cols = self.cols_for_width(area.right - area.left, dpi);

        let rx = (x - area.left) as i64 - pad;
        let ry = (y - area.top) as i64 + self.scroll_y - pad;
        if rx < 0 || ry < 0 {
            return None;
        }
        let col = (rx / stride_x) as usize;
        let row = (ry / stride_y) as usize;
        if col >= cols {
            return None;
        }
        let in_x = rx % stride_x;
        let in_y = ry % stride_y;
        if in_x > cw || in_y > ch {
            return None;
        }
        let idx = row.checked_mul(cols)?.checked_add(col)?;
        if idx < total { Some(idx) } else { None }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn paint(
        &self,
        hdc: HDC,
        area: RECT,
        dpi: u32,
        palette: ThemePalette,
        font_small: HFONT,
        backend: &GuiBackend,
        results: &mut ActiveResults,
        thumbs: &ThumbCache,
        icons: &mut IconCache,
        sys_imagelist: HIMAGELIST,
    ) {
        let dpi = dpi.max(96);
        let area_w = (area.right - area.left).max(1);
        let area_h = (area.bottom - area.top).max(1);
        let (cw64, ch64, pad64, stride_x64, stride_y64) = self.metrics(dpi);
        let cw = cw64 as i32;
        let ch = ch64 as i32;
        let thumb_sz = ((84 * dpi as i32) / 96).max(32);
        let cols = self.cols_for_width(area_w, dpi);

        unsafe {
            let mem = CreateCompatibleDC(Some(hdc));
            if mem.is_invalid() {
                return;
            }
            let bmp = CreateCompatibleBitmap(hdc, area_w, area_h);
            if bmp.is_invalid() {
                let _ = DeleteDC(mem);
                return;
            }
            let old_bmp = SelectObject(mem, bmp.into());

            let full = RECT {
                left: 0,
                top: 0,
                right: area_w,
                bottom: area_h,
            };
            let bg_br = CreateSolidBrush(palette.surface_bg);
            FillRect(mem, &full, bg_br);
            let _ = DeleteObject(bg_br.into());

            let first_row = (self.scroll_y / stride_y64).max(0) as usize;
            let visible_rows = ((area_h as i64 / stride_y64) + 2).max(1) as usize;
            let start_idx = first_row.saturating_mul(cols);
            let end_idx = first_row
                .saturating_add(visible_rows)
                .saturating_mul(cols)
                .min(results.total_matches);

            SetBkMode(mem, TRANSPARENT);
            let old_f = SelectObject(mem, font_small.into());
            let mut path_scratch = String::with_capacity(260);
            let card_br_sel = CreateSolidBrush(palette.row_selected);
            let card_br_norm = CreateSolidBrush(palette.row_alt);
            let card_pen_sel = CreatePen(PS_SOLID, 2, palette.accent_fg);
            let card_pen_norm = CreatePen(PS_SOLID, 1, palette.divider);
            let rad = (10 * dpi as i32) / 96;

            for idx in start_idx..end_idx {
                let row_i = idx / cols;
                let col_i = idx % cols;
                let cx_i64 = pad64.saturating_add((col_i as i64).saturating_mul(stride_x64));
                let cy_i64 = pad64
                    .saturating_add((row_i as i64).saturating_mul(stride_y64))
                    .saturating_sub(self.scroll_y);
                if cy_i64 + ch64 < 0 || cy_i64 > area_h as i64 {
                    continue;
                }
                let cx = cx_i64 as i32;
                let cy = cy_i64 as i32;

                let selected = self.is_selected(idx, results.total_matches);
                let _ = backend.with_row_view(results, idx, &mut path_scratch, |row| {
                    let op = SelectObject(
                        mem,
                        if selected {
                            card_pen_sel.into()
                        } else {
                            card_pen_norm.into()
                        },
                    );
                    let ob = SelectObject(
                        mem,
                        if selected {
                            card_br_sel.into()
                        } else {
                            card_br_norm.into()
                        },
                    );
                    let _ = RoundRect(mem, cx, cy, cx + cw, cy + ch, rad, rad);
                    let _ = SelectObject(mem, ob);
                    let _ = SelectObject(mem, op);

                    let img_rc = RECT {
                        left: cx + (cw - thumb_sz) / 2,
                        top: cy + (10 * dpi as i32) / 96,
                        right: cx + (cw + thumb_sz) / 2,
                        bottom: cy + (10 * dpi as i32) / 96 + thumb_sz,
                    };

                    // Request DPI-scaled thumbnail size directly for fast 1:1 BitBlt.
                    if let Some(tbmp) = thumbs.get_or_request(row.full_path, thumb_sz) {
                        draw_bitmap_fit(mem, &tbmp, img_rc);
                    } else if !sys_imagelist.is_invalid() {
                        let icon_idx = icons.icon_for(row.name, row.is_dir);
                        if icon_idx >= 0 {
                            let ix = img_rc.left + (img_rc.right - img_rc.left - 16) / 2;
                            let iy = img_rc.top + (img_rc.bottom - img_rc.top - 16) / 2;
                            let _ = ImageList_Draw(
                                sys_imagelist,
                                icon_idx,
                                mem,
                                ix,
                                iy,
                                ILD_TRANSPARENT,
                            );
                        }
                    }

                    SetTextColor(mem, palette.text_fg);
                    let mut lbl_rc = RECT {
                        left: cx + (6 * dpi as i32) / 96,
                        top: img_rc.bottom + (6 * dpi as i32) / 96,
                        right: cx + cw - (6 * dpi as i32) / 96,
                        bottom: cy + ch - (6 * dpi as i32) / 96,
                    };
                    let _ = draw_text_safe(
                        mem,
                        row.name,
                        &mut lbl_rc,
                        DT_CENTER | DT_WORDBREAK | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );
                });
            }

            let _ = DeleteObject(card_br_sel.into());
            let _ = DeleteObject(card_br_norm.into());
            let _ = DeleteObject(card_pen_sel.into());
            let _ = DeleteObject(card_pen_norm.into());

            let _ = SelectObject(mem, old_f);
            let _ = BitBlt(
                hdc,
                area.left,
                area.top,
                area_w,
                area_h,
                Some(mem),
                0,
                0,
                SRCCOPY,
            );
            let _ = SelectObject(mem, old_bmp);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_thumb_grid_large_index_no_overflow() {
        let mut grid = ThumbGridState::default();
        let area = RECT {
            left: 0,
            top: 0,
            right: 800,
            bottom: 600,
        };
        let max_s = grid.max_scroll(50_000_000, area, 192);
        assert!(max_s > i32::MAX as i64);

        grid.scroll_y = max_s;
        grid.clamp_state(10, area, 192);
        assert_eq!(grid.scroll_y, grid.max_scroll(10, area, 192));
        assert!(grid.cols_for_width(800, 0) >= 1);
    }

    #[test]
    fn test_thumb_grid_precision_touchpad_wheel() {
        let mut grid = ThumbGridState::default();
        let area = RECT {
            left: 0,
            top: 0,
            right: 400,
            bottom: 300,
        };
        grid.scroll_by_wheel(-15, 200, area, 96);
        assert_eq!(grid.scroll_y, 10);
        grid.scroll_by_wheel(-15, 200, area, 96);
        assert_eq!(grid.scroll_y, 20);
        let before = grid.scroll_y;
        grid.scroll_by_wheel(-1, 200, area, 96);
        grid.scroll_by_wheel(-1, 200, area, 96);
        assert!(grid.scroll_y > before);
    }

    #[test]
    fn test_thumb_grid_ensure_visible_scrolls() {
        let mut grid = ThumbGridState::default();
        let area = RECT {
            left: 0,
            top: 0,
            right: 500,
            bottom: 300,
        };
        grid.ensure_visible(100, 500, area, 96);
        assert!(grid.scroll_y > 0);
        grid.ensure_visible(0, 500, area, 96);
        assert_eq!(grid.scroll_y, 0);
    }

    #[test]
    fn test_thumb_grid_multi_selection_ctrl_a_shift_click_ctrl_click() {
        let mut grid = ThumbGridState::default();
        let total = 20;

        grid.click_item(Some(3), total, false, false);
        assert_eq!(grid.selected_count(total), 1);
        assert_eq!(grid.selected_indices(total, 100), vec![3]);
        assert_eq!(grid.anchor_idx, Some(3));
        assert_eq!(grid.focus_idx, Some(3));

        grid.click_item(Some(6), total, false, true);
        assert_eq!(grid.selected_count(total), 4);
        assert_eq!(grid.selected_indices(total, 100), vec![3, 4, 5, 6]);

        grid.click_item(Some(4), total, true, false);
        grid.click_item(Some(10), total, true, false);
        assert_eq!(grid.selected_indices(total, 100), vec![3, 5, 6, 10]);
        assert_eq!(grid.selected_count(total), 4);

        grid.select_all_items(total);
        assert_eq!(grid.selected_count(total), 20);
        assert!(grid.is_selected(0, total));
        assert!(grid.is_selected(19, total));

        grid.click_item(Some(5), total, true, false);
        assert_eq!(grid.selected_count(total), 19);
        assert!(!grid.is_selected(5, total));
        assert!(grid.is_selected(6, total));

        grid.select_single(2, total);
        grid.navigate_to(5, total, true);
        assert_eq!(grid.selected_indices(total, 100), vec![2, 3, 4, 5]);

        grid.clear_selection();
        assert_eq!(grid.selected_count(total), 0);
        assert_eq!(grid.primary_selected(total), None);
    }

    #[test]
    fn test_thumb_cache_lru_promote_updates_eviction_order() {
        let mut cache = ThumbCacheInner::new(2);
        let k1 = ThumbKey {
            path: "a".into(),
            size: 64,
        };
        let k2 = ThumbKey {
            path: "b".into(),
            size: 64,
        };
        let k3 = ThumbKey {
            path: "c".into(),
            size: 64,
        };
        cache.insert(k1.clone(), None);
        cache.insert(k2.clone(), None);
        // Touch k1 so k2 becomes oldest
        cache.promote(&k1);
        cache.insert(k3.clone(), None);
        assert!(cache.map.contains_key(&k1));
        assert!(!cache.map.contains_key(&k2));
        assert!(cache.map.contains_key(&k3));
    }
}
