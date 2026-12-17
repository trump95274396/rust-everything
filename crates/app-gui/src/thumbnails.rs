//! Asynchronous `IShellItemImageFactory` thumbnail cache (96×96 grid & 320×320 preview)
//! plus sleek double-buffered virtual Thumbnail Grid renderer.

use crate::backend::{ActiveResults, GuiBackend, post_ui};
use crate::shell::{IconCache, to_wide_null};
use crate::theme::ThemePalette;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use windows::Win32::Foundation::{HWND, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    BITMAP, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreatePen, CreateSolidBrush,
    DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX, DT_WORDBREAK, DeleteDC, DeleteObject, DrawTextW,
    FillRect, GetObjectW, HBITMAP, HDC, HFONT, PS_SOLID, RoundRect, SRCCOPY, STRETCH_BLT_MODE,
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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ThumbKey {
    path: String,
    size: i32,
}

#[derive(Clone, Copy)]
pub struct CachedBitmap {
    pub hbmp: usize, // raw HBITMAP pointer stored as usize for Send
    pub w: i32,
    pub h: i32,
}

struct ThumbCacheInner {
    map: HashMap<ThumbKey, Option<CachedBitmap>>,
    order: VecDeque<ThumbKey>,
    pending: HashSet<ThumbKey>,
    max_entries: usize,
}

impl ThumbCacheInner {
    fn new(max_entries: usize) -> Self {
        Self {
            map: HashMap::with_capacity(max_entries),
            order: VecDeque::with_capacity(max_entries),
            pending: HashSet::with_capacity(64),
            max_entries,
        }
    }

    fn insert(&mut self, key: ThumbKey, val: Option<CachedBitmap>) {
        self.pending.remove(&key);
        if self.map.contains_key(&key) {
            return;
        }
        while self.order.len() >= self.max_entries {
            if let Some(old_k) = self.order.pop_front()
                && let Some(Some(bmp)) = self.map.remove(&old_k)
            {
                unsafe {
                    let _ = DeleteObject(HBITMAP(bmp.hbmp as *mut _).into());
                }
            }
        }
        self.order.push_back(key.clone());
        self.map.insert(key, val);
    }

    fn clear_all(&mut self) {
        for (_, v) in self.map.drain() {
            if let Some(bmp) = v {
                unsafe {
                    let _ = DeleteObject(HBITMAP(bmp.hbmp as *mut _).into());
                }
            }
        }
        self.order.clear();
        self.pending.clear();
    }
}

impl Drop for ThumbCacheInner {
    fn drop(&mut self) {
        self.clear_all();
    }
}

enum ThumbJob {
    Load(ThumbKey),
    Shutdown,
}

/// Off-thread COM `IShellItemImageFactory` LRU thumbnail cache.
pub struct ThumbCache {
    inner: Arc<Mutex<ThumbCacheInner>>,
    tx: Sender<ThumbJob>,
}

impl ThumbCache {
    pub fn start(notify_hwnd: HWND, max_entries: usize) -> Self {
        let inner = Arc::new(Mutex::new(ThumbCacheInner::new(max_entries)));
        let (tx, rx) = mpsc::channel::<ThumbJob>();
        let cache_bg = Arc::clone(&inner);
        let hwnd_raw = notify_hwnd.0 as usize;

        std::thread::Builder::new()
            .name("gui-thumb-worker".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                }
                while let Ok(job) = rx.recv() {
                    match job {
                        ThumbJob::Load(key) => {
                            let bmp = fetch_shell_thumbnail(&key.path, key.size);
                            cache_bg.lock().insert(key, bmp);
                            post_ui(hwnd_raw, WM_APP_THUMB_READY);
                        }
                        ThumbJob::Shutdown => break,
                    }
                }
                unsafe {
                    CoUninitialize();
                }
            })
            .expect("spawn thumb worker");

        Self { inner, tx }
    }

    /// Returns cached bitmap immediately if ready; otherwise queues async extraction and returns `None`.
    pub fn get_or_request(&self, path: &str, size: i32) -> Option<CachedBitmap> {
        let key = ThumbKey {
            path: path.to_string(),
            size,
        };
        let mut guard = self.inner.lock();
        if let Some(entry) = guard.map.get(&key) {
            return *entry;
        }
        if guard.pending.len() < 128 && guard.pending.insert(key.clone()) {
            let _ = self.tx.send(ThumbJob::Load(key));
        }
        None
    }

    pub fn shutdown(&self) {
        let _ = self.tx.send(ThumbJob::Shutdown);
    }
}

fn fetch_shell_thumbnail(path: &str, size: i32) -> Option<CachedBitmap> {
    let wide = to_wide_null(path);
    unsafe {
        let factory: IShellItemImageFactory =
            SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None).ok()?;
        let hbmp = factory
            .GetImage(SIZE { cx: size, cy: size }, SIIGBF_RESIZETOFIT)
            .ok()?;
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
        Some(CachedBitmap {
            hbmp: hbmp.0 as usize,
            w: bm.bmWidth,
            h: bm.bmHeight,
        })
    }
}

/// Draws a bitmap centered inside `target_rc` preserving its aspect ratio using high-quality halftone scaling.
pub unsafe fn draw_bitmap_fit(hdc: HDC, bmp: CachedBitmap, target_rc: RECT) {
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
        let old = SelectObject(src_dc, HBITMAP(bmp.hbmp as *mut _).into());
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
        let _ = SelectObject(src_dc, old);
        let _ = DeleteDC(src_dc);
    }
}

/// Virtual thumbnail grid geometry & painting state rendered cleanly inside main window area.
pub struct ThumbGridState {
    pub scroll_y: i32,
    pub selected_idx: Option<usize>,
    pub cell_w: i32,
    pub cell_h: i32,
    pub pad: i32,
}

impl Default for ThumbGridState {
    fn default() -> Self {
        Self {
            scroll_y: 0,
            selected_idx: None,
            cell_w: 136,
            cell_h: 146,
            pad: 12,
        }
    }
}

impl ThumbGridState {
    pub fn cols_for_width(&self, area_w: i32, dpi: u32) -> usize {
        let cw = (self.cell_w * dpi as i32) / 96;
        let pad = (self.pad * dpi as i32) / 96;
        ((area_w - pad).max(cw) / (cw + pad)).max(1) as usize
    }

    pub fn max_scroll(&self, total: usize, area: RECT, dpi: u32) -> i32 {
        let cols = self.cols_for_width(area.right - area.left, dpi);
        let rows = total.div_ceil(cols);
        let ch = (self.cell_h * dpi as i32) / 96;
        let pad = (self.pad * dpi as i32) / 96;
        let content_h = (rows as i32) * (ch + pad) + pad;
        (content_h - (area.bottom - area.top)).max(0)
    }

    pub fn hit_test(&self, total: usize, area: RECT, x: i32, y: i32, dpi: u32) -> Option<usize> {
        if x < area.left || x >= area.right || y < area.top || y >= area.bottom {
            return None;
        }
        let cw = (self.cell_w * dpi as i32) / 96;
        let ch = (self.cell_h * dpi as i32) / 96;
        let pad = (self.pad * dpi as i32) / 96;
        let cols = self.cols_for_width(area.right - area.left, dpi);

        let rx = x - area.left - pad;
        let ry = y - area.top + self.scroll_y - pad;
        if rx < 0 || ry < 0 {
            return None;
        }
        let col = (rx / (cw + pad)) as usize;
        let row = (ry / (ch + pad)) as usize;
        if col >= cols {
            return None;
        }
        let in_x = rx % (cw + pad);
        let in_y = ry % (ch + pad);
        if in_x > cw || in_y > ch {
            return None;
        }
        let idx = row * cols + col;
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
        let area_w = (area.right - area.left).max(1);
        let area_h = (area.bottom - area.top).max(1);
        let cw = (self.cell_w * dpi as i32) / 96;
        let ch = (self.cell_h * dpi as i32) / 96;
        let pad = (self.pad * dpi as i32) / 96;
        let thumb_sz = (84 * dpi as i32) / 96;
        let cols = self.cols_for_width(area_w, dpi);

        unsafe {
            let mem = CreateCompatibleDC(Some(hdc));
            let bmp = CreateCompatibleBitmap(hdc, area_w, area_h);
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

            let first_row = (self.scroll_y / (ch + pad)).max(0) as usize;
            let visible_rows = ((area_h / (ch + pad)) + 2) as usize;
            let start_idx = first_row * cols;
            let end_idx = ((first_row + visible_rows) * cols).min(results.total_matches);

            SetBkMode(mem, TRANSPARENT);
            let old_f = SelectObject(mem, font_small.into());

            for idx in start_idx..end_idx {
                let row_i = idx / cols;
                let col_i = idx % cols;
                let cx = pad + (col_i as i32) * (cw + pad);
                let cy = pad + (row_i as i32) * (ch + pad) - self.scroll_y;
                if cy + ch < 0 || cy > area_h {
                    continue;
                }
                let Some(row) = backend.get_row(results, idx) else {
                    continue;
                };

                let selected = self.selected_idx == Some(idx);
                let card_bg = if selected {
                    palette.row_selected
                } else {
                    palette.row_alt
                };
                let card_border = if selected {
                    palette.accent_fg
                } else {
                    palette.divider
                };
                let cbr = CreateSolidBrush(card_bg);
                let cpen = CreatePen(PS_SOLID, if selected { 2 } else { 1 }, card_border);
                let op = SelectObject(mem, cpen.into());
                let ob = SelectObject(mem, cbr.into());
                let rad = (10 * dpi as i32) / 96;
                let _ = RoundRect(mem, cx, cy, cx + cw, cy + ch, rad, rad);
                let _ = SelectObject(mem, ob);
                let _ = SelectObject(mem, op);
                let _ = DeleteObject(cbr.into());
                let _ = DeleteObject(cpen.into());

                let img_rc = RECT {
                    left: cx + (cw - thumb_sz) / 2,
                    top: cy + (10 * dpi as i32) / 96,
                    right: cx + (cw + thumb_sz) / 2,
                    bottom: cy + (10 * dpi as i32) / 96 + thumb_sz,
                };

                if let Some(tbmp) = thumbs.get_or_request(&row.full_path, 96) {
                    draw_bitmap_fit(mem, tbmp, img_rc);
                } else if !sys_imagelist.is_invalid() {
                    let icon_idx = icons.icon_for(&row.name, row.is_dir);
                    if icon_idx >= 0 {
                        let ix = img_rc.left + (img_rc.right - img_rc.left - 16) / 2;
                        let iy = img_rc.top + (img_rc.bottom - img_rc.top - 16) / 2;
                        let _ = ImageList_Draw(sys_imagelist, icon_idx, mem, ix, iy, ILD_TRANSPARENT);
                    }
                }

                SetTextColor(mem, palette.text_fg);
                let mut lbl_rc = RECT {
                    left: cx + (6 * dpi as i32) / 96,
                    top: img_rc.bottom + (6 * dpi as i32) / 96,
                    right: cx + cw - (6 * dpi as i32) / 96,
                    bottom: cy + ch - (6 * dpi as i32) / 96,
                };
                let mut nw: Vec<u16> = row.name.encode_utf16().collect();
                let _ = DrawTextW(
                    mem,
                    &mut nw,
                    &mut lbl_rc,
                    DT_CENTER | DT_WORDBREAK | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
            }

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
