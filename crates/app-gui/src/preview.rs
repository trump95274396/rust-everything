//! Native right-side Preview Pane (`Alt+P`):
//! - Debounced Windows Shell `IPreviewHandler` (PDF, Office, HTML, etc.) with `ext -> Option<GUID>` cache
//! - Coalesced background `gui-preview-worker` for non-blocking text/UTF-8 snippet loading (capped to 120 lines / 8 KiB)
//! - High-resolution `IShellItemImageFactory` image/media thumbnail & metadata card fallback

use crate::backend::post_ui;
use crate::shell::to_wide_null;
use crate::theme::{ThemePalette, draw_text_safe};
use crate::thumbnails::{ThumbCache, draw_bitmap_fit};
use index_engine::{SearchRow, format_attributes, format_filetime, local_utc_offset_secs};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::sync::mpsc::{self, Sender};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CLEARTYPE_QUALITY, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DEFAULT_CHARSET, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_PATH_ELLIPSIS,
    DT_SINGLELINE, DT_WORDBREAK, DeleteDC, DeleteObject, FONT_CLIP_PRECISION,
    FONT_OUTPUT_PRECISION, FW_NORMAL, FillRect, HDC, HFONT, InvalidateRect, LineTo, MoveToEx,
    PS_SOLID, SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, CLSIDFromString, CoCreateInstance, STGM_READ,
};
use windows::Win32::System::Registry::{HKEY_CLASSES_ROOT, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::UI::Shell::IPreviewHandler;
use windows::Win32::UI::Shell::PropertiesSystem::IInitializeWithFile;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer, WM_APP};
use windows::core::{GUID, Interface, PCWSTR, w};

pub const WM_APP_PREVIEW_READY: u32 = WM_APP + 6;
pub const TIMER_PREVIEW_DEBOUNCE: usize = 0x5052_4556;
const PREVIEW_DEBOUNCE_MS: u32 = 120;

const PREVIEW_HANDLER_IID: &str = "{8895b1c6-b41f-4c1c-a562-0d564250836f}";
const MAX_TEXT_PREVIEW_BYTES: usize = 8 * 1024;
const MAX_TEXT_PREVIEW_LINES: usize = 120;

pub enum PreviewContent {
    Empty,
    Loading,
    ShellCom,
    Text { text: String },
    ImageOrMeta,
}

enum PreviewJob {
    Load {
        req_gen: u64,
        full_path: String,
        ext: String,
        size: u64,
        has_shell_handler: bool,
    },
    Shutdown,
}

enum LoadedPreviewKind {
    Text(String),
    TryShell { fallback_text: Option<String> },
    ImageOrMeta,
}

pub struct PreviewPane {
    pub visible: bool,
    pub width: i32,
    pub rect: RECT,
    pub current_row: Option<SearchRow>,
    pub content: PreviewContent,
    active_handler: Option<IPreviewHandler>,
    mono_font: HFONT,
    dpi: u32,
    clsid_cache: HashMap<String, Option<GUID>>,
    request_gen: u64,
    pending_com_gen: Option<u64>,
    pending_com_fallback: Option<String>,
    worker_tx: Sender<PreviewJob>,
    ready_slot: Arc<Mutex<Option<(u64, LoadedPreviewKind)>>>,
}

impl PreviewPane {
    pub fn new(visible: bool, width: i32, dpi: u32) -> Self {
        Self::new_with_hwnd(HWND::default(), visible, width, dpi)
    }

    pub fn new_with_hwnd(notify_hwnd: HWND, visible: bool, width: i32, dpi: u32) -> Self {
        let dpi = dpi.max(96);
        let mono_font = create_mono_font(dpi);
        let (tx, rx) = mpsc::channel::<PreviewJob>();
        let ready_slot: Arc<Mutex<Option<(u64, LoadedPreviewKind)>>> = Arc::new(Mutex::new(None));
        let ready_bg = Arc::clone(&ready_slot);
        let hwnd_raw = notify_hwnd.0 as usize;

        if hwnd_raw != 0 {
            let _ = std::thread::Builder::new()
                .name("gui-preview-worker".into())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        let (mut req_gen, mut full_path, mut ext, mut size, mut has_shell) =
                            match job {
                                PreviewJob::Load {
                                    req_gen,
                                    full_path,
                                    ext,
                                    size,
                                    has_shell_handler,
                                } => (req_gen, full_path, ext, size, has_shell_handler),
                                PreviewJob::Shutdown => break,
                            };
                        // Coalesce bursty navigation requests so only the latest file is read.
                        while let Ok(next) = rx.try_recv() {
                            match next {
                                PreviewJob::Load {
                                    req_gen: g2,
                                    full_path: p2,
                                    ext: e2,
                                    size: s2,
                                    has_shell_handler: h2,
                                } => {
                                    req_gen = g2;
                                    full_path = p2;
                                    ext = e2;
                                    size = s2;
                                    has_shell = h2;
                                }
                                PreviewJob::Shutdown => return,
                            }
                        }

                        let result = if is_text_ext(&ext) {
                            match read_utf8_preview(&full_path) {
                                Some(text) => LoadedPreviewKind::Text(text),
                                None => LoadedPreviewKind::ImageOrMeta,
                            }
                        } else if is_image_ext(&ext) {
                            LoadedPreviewKind::ImageOrMeta
                        } else if has_shell {
                            let fallback_text = if size > 0 && size <= 512 * 1024 {
                                read_utf8_preview(&full_path)
                            } else {
                                None
                            };
                            LoadedPreviewKind::TryShell { fallback_text }
                        } else if size > 0
                            && size <= 512 * 1024
                            && let Some(text) = read_utf8_preview(&full_path)
                        {
                            LoadedPreviewKind::Text(text)
                        } else {
                            LoadedPreviewKind::ImageOrMeta
                        };

                        *ready_bg.lock() = Some((req_gen, result));
                        post_ui(hwnd_raw, WM_APP_PREVIEW_READY);
                    }
                });
        }

        Self {
            visible,
            width: width.clamp(220, 680),
            rect: RECT::default(),
            current_row: None,
            content: PreviewContent::Empty,
            active_handler: None,
            mono_font,
            dpi,
            clsid_cache: HashMap::with_capacity(64),
            request_gen: 0,
            pending_com_gen: None,
            pending_com_fallback: None,
            worker_tx: tx,
            ready_slot,
        }
    }

    pub fn set_dpi(&mut self, dpi: u32) {
        let dpi = dpi.max(96);
        if self.dpi == dpi {
            return;
        }
        self.dpi = dpi;
        unsafe {
            if !self.mono_font.is_invalid() {
                let _ = DeleteObject(self.mono_font.into());
            }
        }
        self.mono_font = create_mono_font(dpi);
        if let Some(ref handler) = self.active_handler {
            let content_rc = self.com_content_rect();
            unsafe {
                let _ = handler.SetRect(&content_rc);
            }
        }
    }

    pub fn unload_handler(&mut self) {
        self.pending_com_gen = None;
        self.pending_com_fallback = None;
        if let Some(handler) = self.active_handler.take() {
            unsafe {
                let _ = handler.Unload();
            }
        }
        self.current_row = None;
        self.content = PreviewContent::Empty;
    }

    pub fn set_rect(&mut self, rc: RECT) {
        self.rect = RECT {
            left: rc.left,
            top: rc.top,
            right: rc.right.max(rc.left),
            bottom: rc.bottom.max(rc.top),
        };
        if let Some(ref handler) = self.active_handler {
            let content_rc = self.com_content_rect();
            unsafe {
                let _ = handler.SetRect(&content_rc);
            }
        }
    }

    fn com_content_rect(&self) -> RECT {
        let hdr_h = (86 * self.dpi.max(96) as i32) / 96;
        let left = (self.rect.left + 1).min(self.rect.right);
        let top = (self.rect.top + hdr_h + 2).min(self.rect.bottom);
        RECT {
            left,
            top,
            right: self.rect.right,
            bottom: self.rect.bottom,
        }
    }

    fn lookup_cached_clsid(&mut self, ext_no_dot: &str) -> Option<GUID> {
        if ext_no_dot.is_empty() {
            return None;
        }
        if let Some(&cached) = self.clsid_cache.get(ext_no_dot) {
            return cached;
        }
        let clsid = lookup_preview_handler_clsid(ext_no_dot).and_then(|s| {
            let w = to_wide_null(&s);
            unsafe { CLSIDFromString(PCWSTR(w.as_ptr())).ok() }
        });
        self.clsid_cache.insert(ext_no_dot.to_string(), clsid);
        clsid
    }

    pub fn set_row(&mut self, parent_hwnd: HWND, row: Option<SearchRow>) {
        if !self.visible {
            self.unload_handler();
            return;
        }

        let same = match (&self.current_row, &row) {
            (Some(a), Some(b)) => a.full_path == b.full_path,
            (None, None) => true,
            _ => false,
        };
        if same && !matches!(self.content, PreviewContent::Empty) {
            return;
        }
        if same && row.is_none() {
            return;
        }

        unsafe {
            let _ = KillTimer(Some(parent_hwnd), TIMER_PREVIEW_DEBOUNCE);
        }
        self.unload_handler();
        self.request_gen = self.request_gen.wrapping_add(1);
        self.current_row = row;

        let Some(ref r) = self.current_row else {
            self.content = PreviewContent::Empty;
            self.invalidate(parent_hwnd);
            return;
        };

        if r.is_dir {
            self.content = PreviewContent::ImageOrMeta;
            self.invalidate(parent_hwnd);
            return;
        }

        let ext = r.extension.to_ascii_lowercase();
        let full_path = r.full_path.clone();
        let size = r.size;
        let has_shell_handler =
            !is_text_ext(&ext) && !is_image_ext(&ext) && self.lookup_cached_clsid(&ext).is_some();

        self.content = PreviewContent::Loading;
        let _ = self.worker_tx.send(PreviewJob::Load {
            req_gen: self.request_gen,
            full_path,
            ext,
            size,
            has_shell_handler,
        });
        self.invalidate(parent_hwnd);
    }

    /// Applies completed background text/metadata sniffing results and arms COM debounce if needed.
    pub fn apply_ready(&mut self, parent_hwnd: HWND) {
        let Some((req_gen, loaded)) = self.ready_slot.lock().take() else {
            return;
        };
        if !self.visible || req_gen != self.request_gen {
            return;
        }
        match loaded {
            LoadedPreviewKind::Text(text) => {
                self.content = PreviewContent::Text { text };
            }
            LoadedPreviewKind::ImageOrMeta => {
                self.content = PreviewContent::ImageOrMeta;
            }
            LoadedPreviewKind::TryShell { fallback_text } => {
                self.pending_com_gen = Some(req_gen);
                self.pending_com_fallback = fallback_text;
                unsafe {
                    let _ = SetTimer(
                        Some(parent_hwnd),
                        TIMER_PREVIEW_DEBOUNCE,
                        PREVIEW_DEBOUNCE_MS,
                        None,
                    );
                }
                return;
            }
        }
        self.invalidate(parent_hwnd);
    }

    /// Fired 120 ms after selection settles so fast arrow-key scrolling never spawns COM handlers.
    pub fn on_debounce_timer(&mut self, parent_hwnd: HWND) {
        unsafe {
            let _ = KillTimer(Some(parent_hwnd), TIMER_PREVIEW_DEBOUNCE);
        }
        let Some(req_gen) = self.pending_com_gen.take() else {
            self.pending_com_fallback = None;
            return;
        };
        let fallback_text = self.pending_com_fallback.take();
        if !self.visible || req_gen != self.request_gen {
            return;
        }
        let Some((full_path, ext)) = self
            .current_row
            .as_ref()
            .map(|r| (r.full_path.clone(), r.extension.to_ascii_lowercase()))
        else {
            return;
        };
        let com_rc = self.com_content_rect();
        if com_rc.right > com_rc.left
            && com_rc.bottom > com_rc.top
            && let Some(clsid) = self.lookup_cached_clsid(&ext)
            && let Some(handler) =
                try_load_shell_preview_handler(parent_hwnd, &full_path, clsid, com_rc)
        {
            self.active_handler = Some(handler);
            self.content = PreviewContent::ShellCom;
        } else {
            self.content = match fallback_text {
                Some(text) => PreviewContent::Text { text },
                None => PreviewContent::ImageOrMeta,
            };
        }
        self.invalidate(parent_hwnd);
    }

    pub fn invalidate(&self, parent_hwnd: HWND) {
        if self.visible && self.rect.right > self.rect.left && self.rect.bottom > self.rect.top {
            unsafe {
                let _ = InvalidateRect(Some(parent_hwnd), Some(&self.rect), false);
            }
        }
    }

    pub fn paint(
        &self,
        hdc: HDC,
        palette: ThemePalette,
        font_bold: HFONT,
        font_small: HFONT,
        thumbs: &ThumbCache,
        dpi: u32,
    ) {
        if !self.visible || self.rect.right <= self.rect.left || self.rect.bottom <= self.rect.top {
            return;
        }
        let dpi = dpi.max(96);
        let w = (self.rect.right - self.rect.left).max(1);
        let h = (self.rect.bottom - self.rect.top).max(1);
        let sc = |px: i32| (px * dpi as i32) / 96;

        unsafe {
            let mem = CreateCompatibleDC(Some(hdc));
            if mem.is_invalid() {
                return;
            }
            let bmp = CreateCompatibleBitmap(hdc, w, h);
            if bmp.is_invalid() {
                let _ = DeleteDC(mem);
                return;
            }
            let old_bmp = SelectObject(mem, bmp.into());

            let full = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: h,
            };
            let bg_br = CreateSolidBrush(palette.chrome_bg);
            FillRect(mem, &full, bg_br);
            let _ = DeleteObject(bg_br.into());

            let pen = CreatePen(PS_SOLID, 1, palette.divider);
            let op = SelectObject(mem, pen.into());
            let _ = MoveToEx(mem, 0, 0, None);
            let _ = LineTo(mem, 0, h);
            let _ = SelectObject(mem, op);
            let _ = DeleteObject(pen.into());

            SetBkMode(mem, TRANSPARENT);
            let Some(ref row) = self.current_row else {
                let old_f = SelectObject(mem, font_small.into());
                SetTextColor(mem, palette.muted_fg);
                let mut trc = RECT {
                    left: sc(16),
                    top: h / 2 - sc(12),
                    right: w - sc(16),
                    bottom: h / 2 + sc(24),
                };
                let _ = draw_text_safe(
                    mem,
                    "选择文件以预览内容 (Alt+P 关闭预览窗格)",
                    &mut trc,
                    DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
                );
                let _ = SelectObject(mem, old_f);
                let _ = BitBlt(
                    hdc,
                    self.rect.left,
                    self.rect.top,
                    w,
                    h,
                    Some(mem),
                    0,
                    0,
                    SRCCOPY,
                );
                let _ = SelectObject(mem, old_bmp);
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(mem);
                return;
            };

            let hdr_h = sc(86);
            let old_f = SelectObject(mem, font_bold.into());
            SetTextColor(mem, palette.text_fg);
            let mut name_rc = RECT {
                left: sc(14),
                top: sc(10),
                right: w - sc(14),
                bottom: sc(32),
            };
            let _ = draw_text_safe(
                mem,
                &row.name,
                &mut name_rc,
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            let _ = SelectObject(mem, font_small.into());
            SetTextColor(mem, palette.muted_fg);
            let tz_off = local_utc_offset_secs();
            let meta_line1 = format!(
                "{}  ·  修改 {}  ·  属性 {}",
                if row.is_dir {
                    format!("文件夹 ({})", format_bytes(row.size))
                } else {
                    format_bytes(row.size)
                },
                format_filetime(row.mtime, tz_off),
                format_attributes(row.file_attributes)
            );
            let mut m1_rc = RECT {
                left: sc(14),
                top: sc(36),
                right: w - sc(14),
                bottom: sc(56),
            };
            let _ = draw_text_safe(
                mem,
                &meta_line1,
                &mut m1_rc,
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            let mut path_rc = RECT {
                left: sc(14),
                top: sc(58),
                right: w - sc(14),
                bottom: sc(78),
            };
            let _ = draw_text_safe(
                mem,
                &row.parent_path,
                &mut path_rc,
                DT_LEFT | DT_SINGLELINE | DT_PATH_ELLIPSIS | DT_NOPREFIX,
            );

            let div_pen = CreatePen(PS_SOLID, 1, palette.divider);
            let op2 = SelectObject(mem, div_pen.into());
            let _ = MoveToEx(mem, 1, hdr_h, None);
            let _ = LineTo(mem, w, hdr_h);
            let _ = SelectObject(mem, op2);
            let _ = DeleteObject(div_pen.into());

            let body_rc = RECT {
                left: sc(12),
                top: hdr_h + sc(10),
                right: w - sc(12),
                bottom: h - sc(12),
            };
            match &self.content {
                PreviewContent::Text { text } => {
                    let surf_br = CreateSolidBrush(palette.surface_bg);
                    let surf_rc = RECT {
                        left: 1,
                        top: hdr_h + 1,
                        right: w,
                        bottom: h,
                    };
                    FillRect(mem, &surf_rc, surf_br);
                    let _ = DeleteObject(surf_br.into());

                    let _ = SelectObject(mem, self.mono_font.into());
                    SetTextColor(mem, palette.text_fg);
                    let mut trc = body_rc;
                    let _ =
                        draw_text_safe(mem, text, &mut trc, DT_LEFT | DT_WORDBREAK | DT_NOPREFIX);
                }
                PreviewContent::ImageOrMeta => {
                    let thumb_rc = RECT {
                        left: body_rc.left,
                        top: body_rc.top,
                        right: body_rc.right,
                        bottom: (body_rc.top + sc(300)).min(body_rc.bottom - sc(48)),
                    };
                    if thumb_rc.bottom > thumb_rc.top + 32
                        && let Some(tbmp) = thumbs.get_or_request(&row.full_path, sc(320).min(512))
                    {
                        draw_bitmap_fit(mem, &tbmp, thumb_rc);
                    }
                    let info_y = (thumb_rc.bottom + sc(12)).min(h - sc(42));
                    let mut info_rc = RECT {
                        left: sc(14),
                        top: info_y,
                        right: w - sc(14),
                        bottom: h - sc(8),
                    };
                    let info = format!(
                        "创建时间：{}\n完整路径：{}",
                        format_filetime(row.ctime, tz_off),
                        row.full_path
                    );
                    let _ = draw_text_safe(
                        mem,
                        &info,
                        &mut info_rc,
                        DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
                    );
                }
                PreviewContent::Loading => {
                    let mut lrc = body_rc;
                    let _ = draw_text_safe(
                        mem,
                        "正在加载预览...",
                        &mut lrc,
                        DT_LEFT | DT_SINGLELINE | DT_NOPREFIX,
                    );
                }
                PreviewContent::ShellCom | PreviewContent::Empty => {}
            }

            let _ = SelectObject(mem, old_f);
            let blit_h = if matches!(self.content, PreviewContent::ShellCom) {
                (hdr_h + 1).min(h)
            } else {
                h
            };
            let _ = BitBlt(
                hdc,
                self.rect.left,
                self.rect.top,
                w,
                blit_h,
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

impl Drop for PreviewPane {
    fn drop(&mut self) {
        let _ = self.worker_tx.send(PreviewJob::Shutdown);
        self.unload_handler();
        unsafe {
            if !self.mono_font.is_invalid() {
                let _ = DeleteObject(self.mono_font.into());
            }
        }
    }
}

fn create_mono_font(dpi: u32) -> HFONT {
    let height = -((13 * dpi.max(96) as i32) / 96).max(9);
    unsafe {
        CreateFontW(
            height,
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
            w!("Consolas"),
        )
    }
}

fn try_load_shell_preview_handler(
    parent_hwnd: HWND,
    full_path: &str,
    clsid: GUID,
    rc: RECT,
) -> Option<IPreviewHandler> {
    let path_w = to_wide_null(full_path);

    unsafe {
        let handler: IPreviewHandler =
            CoCreateInstance(&clsid, None, CLSCTX_LOCAL_SERVER | CLSCTX_INPROC_SERVER).ok()?;
        let init_file: IInitializeWithFile = handler.cast().ok()?;
        init_file
            .Initialize(PCWSTR(path_w.as_ptr()), STGM_READ.0)
            .ok()?;
        if handler.SetWindow(parent_hwnd, &rc).is_err() {
            let _ = handler.Unload();
            return None;
        }
        if handler.DoPreview().is_err() {
            let _ = handler.Unload();
            return None;
        }
        Some(handler)
    }
}

fn lookup_preview_handler_clsid(ext_no_dot: &str) -> Option<String> {
    let direct_sub = format!(".{ext_no_dot}\\ShellEx\\{PREVIEW_HANDLER_IID}");
    if let Some(clsid) = reg_read_hkcr_default(&direct_sub) {
        return Some(clsid);
    }
    let ext_key = format!(".{ext_no_dot}");
    if let Some(prog_id) = reg_read_hkcr_default(&ext_key) {
        let prog_sub = format!("{prog_id}\\ShellEx\\{PREVIEW_HANDLER_IID}");
        if let Some(clsid) = reg_read_hkcr_default(&prog_sub) {
            return Some(clsid);
        }
    }
    None
}

fn reg_read_hkcr_default(subkey: &str) -> Option<String> {
    let sub_w = to_wide_null(subkey);
    let mut buf = [0u16; 128];
    let mut byte_len = (buf.len() * 2) as u32;
    let res = unsafe {
        RegGetValueW(
            HKEY_CLASSES_ROOT,
            PCWSTR(sub_w.as_ptr()),
            PCWSTR::null(),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut c_void),
            Some(&mut byte_len),
        )
    };
    if res.is_err() || byte_len < 2 {
        return None;
    }
    let chars = (byte_len as usize / 2).saturating_sub(1);
    let s = String::from_utf16_lossy(&buf[..chars]);
    if s.is_empty() { None } else { Some(s) }
}

fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        "txt"
            | "md"
            | "rs"
            | "toml"
            | "json"
            | "yaml"
            | "yml"
            | "ini"
            | "cfg"
            | "conf"
            | "log"
            | "csv"
            | "efu"
            | "xml"
            | "html"
            | "htm"
            | "css"
            | "js"
            | "ts"
            | "tsx"
            | "jsx"
            | "py"
            | "c"
            | "cpp"
            | "h"
            | "hpp"
            | "go"
            | "java"
            | "cs"
            | "sh"
            | "ps1"
            | "bat"
            | "cmd"
            | "sql"
            | "gitignore"
            | "env"
    )
}

fn is_image_ext(ext: &str) -> bool {
    matches!(
        ext,
        "png"
            | "jpg"
            | "jpeg"
            | "bmp"
            | "gif"
            | "webp"
            | "ico"
            | "tif"
            | "tiff"
            | "avif"
            | "heic"
            | "svg"
    )
}

fn decode_utf8_preview_bytes(buf: &[u8], truncated: bool) -> Option<String> {
    if buf.contains(&0) {
        return None;
    }
    let text = match std::str::from_utf8(buf) {
        Ok(valid) => valid,
        Err(err) => {
            if truncated && err.error_len().is_none() {
                std::str::from_utf8(&buf[..err.valid_up_to()]).ok()?
            } else {
                return None;
            }
        }
    };
    let mut out = String::with_capacity(text.len().min(MAX_TEXT_PREVIEW_BYTES));
    for (idx, line) in text.split('\n').enumerate() {
        if idx >= MAX_TEXT_PREVIEW_LINES {
            break;
        }
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&line.replace('\t', "    "));
        if out.len() >= MAX_TEXT_PREVIEW_BYTES {
            break;
        }
    }
    Some(out)
}

fn read_utf8_preview(path: &str) -> Option<String> {
    let mut f = File::open(Path::new(path)).ok()?;
    let mut buf = [0u8; MAX_TEXT_PREVIEW_BYTES];
    let mut total = 0usize;
    while total < MAX_TEXT_PREVIEW_BYTES {
        match f.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    let truncated = total == MAX_TEXT_PREVIEW_BYTES;
    decode_utf8_preview_bytes(&buf[..total], truncated)
}

fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_utf8_preview_trims_truncated_cjk_tail() {
        let mut bytes = "你好世界".as_bytes().to_vec();
        bytes.extend_from_slice(&[0xE4, 0xB8]);
        assert_eq!(
            decode_utf8_preview_bytes(&bytes, true),
            Some("你好世界".into())
        );
        assert_eq!(decode_utf8_preview_bytes(&bytes, false), None);
        assert_eq!(decode_utf8_preview_bytes(b"hello\0world", true), None);
    }

    #[test]
    fn test_decode_utf8_preview_caps_lines() {
        let many: String = (0..200).map(|i| format!("line {i}\n")).collect();
        let out = decode_utf8_preview_bytes(many.as_bytes(), false).unwrap();
        assert!(out.lines().count() <= MAX_TEXT_PREVIEW_LINES);
    }

    #[test]
    fn test_preview_com_rect_scales_with_dpi() {
        let mut p = PreviewPane::new(true, 320, 192);
        p.set_rect(RECT {
            left: 100,
            top: 50,
            right: 420,
            bottom: 600,
        });
        let com_rc = p.com_content_rect();
        assert_eq!(com_rc.top, 50 + 174);
        assert_eq!(com_rc.left, 101);
        assert_eq!(com_rc.right, 420);
        assert_eq!(com_rc.bottom, 600);
    }

    #[test]
    fn test_preview_shell_failure_falls_back_to_utf8_text() {
        let mut p = PreviewPane::new(true, 320, 96);
        p.request_gen = 4;
        p.pending_com_gen = Some(4);
        p.pending_com_fallback = Some("Windows Registry Editor Version 5.00".into());
        p.current_row = Some(SearchRow {
            name: "sample.reg".into(),
            parent_path: r"C:\Temp".into(),
            full_path: r"C:\Temp\sample.reg".into(),
            extension: "reg".into(),
            size: 128,
            mtime: 0,
            ctime: 0,
            is_dir: false,
            file_attributes: 0,
        });
        // Zero rect skips COM instantiation, mirroring a handler that refuses IInitializeWithFile.
        p.on_debounce_timer(HWND::default());
        assert!(matches!(
            p.content,
            PreviewContent::Text { ref text } if text.contains("Registry Editor")
        ));
    }
}
