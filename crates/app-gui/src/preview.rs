//! Native right-side Preview Pane (`Alt+P`):
//! - Hosts registered Windows Shell `IPreviewHandler` (PDF, Office, HTML, etc.)
//! - Sleek dark/light built-in UTF-8 code & text previewer (first 64 KiB)
//! - High-resolution `IShellItemImageFactory` image/media thumbnail & metadata card fallback

use crate::shell::to_wide_null;
use crate::theme::ThemePalette;
use crate::thumbnails::{ThumbCache, draw_bitmap_fit};
use index_engine::{SearchRow, format_attributes, format_filetime};
use std::ffi::c_void;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CLEARTYPE_QUALITY, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DEFAULT_CHARSET, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_PATH_ELLIPSIS,
    DT_SINGLELINE, DT_WORDBREAK, DeleteDC, DeleteObject, DrawTextW, FONT_CLIP_PRECISION,
    FONT_OUTPUT_PRECISION, FW_NORMAL, FillRect, HDC, HFONT, InvalidateRect, LineTo, MoveToEx,
    PS_SOLID, SRCCOPY, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CLSCTX_LOCAL_SERVER, CLSIDFromString, CoCreateInstance, STGM_READ,
};
use windows::Win32::System::Registry::{HKEY_CLASSES_ROOT, RRF_RT_REG_SZ, RegGetValueW};
use windows::Win32::UI::Shell::IPreviewHandler;
use windows::Win32::UI::Shell::PropertiesSystem::IInitializeWithFile;
use windows::core::{Interface, PCWSTR, w};

const PREVIEW_HANDLER_IID: &str = "{8895b1c6-b41f-4c1c-a562-0d564250836f}";
const MAX_TEXT_PREVIEW_BYTES: usize = 64 * 1024;

pub enum PreviewContent {
    Empty,
    ShellCom,
    Text { text: String },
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
}

impl PreviewPane {
    pub fn new(visible: bool, width: i32) -> Self {
        let mono_font = unsafe {
            CreateFontW(
                -13,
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
        };
        Self {
            visible,
            width: width.clamp(220, 680),
            rect: RECT::default(),
            current_row: None,
            content: PreviewContent::Empty,
            active_handler: None,
            mono_font,
        }
    }

    pub fn unload_handler(&mut self) {
        if let Some(handler) = self.active_handler.take() {
            unsafe {
                let _ = handler.Unload();
            }
        }
    }

    pub fn set_rect(&mut self, rc: RECT) {
        self.rect = rc;
        if let Some(ref handler) = self.active_handler {
            let content_rc = self.com_content_rect();
            unsafe {
                let _ = handler.SetRect(&content_rc);
            }
        }
    }

    fn com_content_rect(&self) -> RECT {
        RECT {
            left: self.rect.left + 1,
            top: self.rect.top + 88,
            right: self.rect.right,
            bottom: self.rect.bottom,
        }
    }

    pub fn set_row(&mut self, parent_hwnd: HWND, row: Option<SearchRow>) {
        let same = match (&self.current_row, &row) {
            (Some(a), Some(b)) => a.full_path == b.full_path,
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }

        self.unload_handler();
        self.current_row = row;
        self.content = PreviewContent::Empty;

        let Some(ref r) = self.current_row else {
            self.invalidate(parent_hwnd);
            return;
        };

        if !self.visible {
            return;
        }

        if r.is_dir {
            self.content = PreviewContent::ImageOrMeta;
            self.invalidate(parent_hwnd);
            return;
        }

        let ext = r.extension.to_ascii_lowercase();
        if is_text_ext(&ext)
            && let Some(text) = read_utf8_preview(&r.full_path)
        {
            self.content = PreviewContent::Text { text };
            self.invalidate(parent_hwnd);
            return;
        }

        if is_image_ext(&ext) {
            self.content = PreviewContent::ImageOrMeta;
            self.invalidate(parent_hwnd);
            return;
        }

        // Try native Windows Shell IPreviewHandler (PDF, Office, HTML, etc.).
        if !ext.is_empty()
            && let Some(handler) = try_load_shell_preview_handler(
                parent_hwnd,
                &r.full_path,
                &ext,
                self.com_content_rect(),
            )
        {
            self.active_handler = Some(handler);
            self.content = PreviewContent::ShellCom;
            self.invalidate(parent_hwnd);
            return;
        }

        // Fallback: sniff small UTF-8 text files or render high-res Shell thumbnail + metadata card.
        if r.size > 0
            && r.size <= 512 * 1024
            && let Some(text) = read_utf8_preview(&r.full_path)
        {
            self.content = PreviewContent::Text { text };
        } else {
            self.content = PreviewContent::ImageOrMeta;
        }
        self.invalidate(parent_hwnd);
    }

    pub fn invalidate(&self, parent_hwnd: HWND) {
        if self.visible && self.rect.right > self.rect.left {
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
        let w = (self.rect.right - self.rect.left).max(1);
        let h = (self.rect.bottom - self.rect.top).max(1);
        let sc = |px: i32| (px * dpi as i32) / 96;

        unsafe {
            let mem = CreateCompatibleDC(Some(hdc));
            let bmp = CreateCompatibleBitmap(hdc, w, h);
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

            // Left 1px splitter hairline divider.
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
                let mut msg: Vec<u16> = "选择文件以预览内容 (Alt+P 关闭预览窗格)"
                    .encode_utf16()
                    .collect();
                let _ = DrawTextW(
                    mem,
                    &mut msg,
                    &mut trc,
                    DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
                );
                let _ = SelectObject(mem, old_f);
                let _ = BitBlt(hdc, self.rect.left, self.rect.top, w, h, Some(mem), 0, 0, SRCCOPY);
                let _ = SelectObject(mem, old_bmp);
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(mem);
                return;
            };

            // Metadata header section (top 86px).
            let hdr_h = sc(86);
            let old_f = SelectObject(mem, font_bold.into());
            SetTextColor(mem, palette.text_fg);
            let mut name_rc = RECT {
                left: sc(14),
                top: sc(10),
                right: w - sc(14),
                bottom: sc(32),
            };
            let mut nw: Vec<u16> = row.name.encode_utf16().collect();
            let _ = DrawTextW(
                mem,
                &mut nw,
                &mut name_rc,
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            let _ = SelectObject(mem, font_small.into());
            SetTextColor(mem, palette.muted_fg);
            let meta_line1 = format!(
                "{}  ·  修改 {}  ·  属性 {}",
                if row.is_dir {
                    format!("文件夹 ({})", format_bytes(row.size))
                } else {
                    format_bytes(row.size)
                },
                format_filetime(row.mtime, 8 * 3600),
                format_attributes(row.file_attributes)
            );
            let mut m1_rc = RECT {
                left: sc(14),
                top: sc(36),
                right: w - sc(14),
                bottom: sc(56),
            };
            let mut m1w: Vec<u16> = meta_line1.encode_utf16().collect();
            let _ = DrawTextW(
                mem,
                &mut m1w,
                &mut m1_rc,
                DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS | DT_NOPREFIX,
            );

            let mut path_rc = RECT {
                left: sc(14),
                top: sc(58),
                right: w - sc(14),
                bottom: sc(78),
            };
            let mut pw: Vec<u16> = row.parent_path.encode_utf16().collect();
            let _ = DrawTextW(
                mem,
                &mut pw,
                &mut path_rc,
                DT_LEFT | DT_SINGLELINE | DT_PATH_ELLIPSIS | DT_NOPREFIX,
            );

            let div_pen = CreatePen(PS_SOLID, 1, palette.divider);
            let op2 = SelectObject(mem, div_pen.into());
            let _ = MoveToEx(mem, 1, hdr_h, None);
            let _ = LineTo(mem, w, hdr_h);
            let _ = SelectObject(mem, op2);
            let _ = DeleteObject(div_pen.into());

            // Body section below metadata header.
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
                    let mut tw: Vec<u16> = text.encode_utf16().collect();
                    let _ = DrawTextW(
                        mem,
                        &mut tw,
                        &mut trc,
                        DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
                    );
                }
                PreviewContent::ImageOrMeta => {
                    let thumb_rc = RECT {
                        left: body_rc.left,
                        top: body_rc.top,
                        right: body_rc.right,
                        bottom: (body_rc.top + sc(300)).min(body_rc.bottom - sc(48)),
                    };
                    if thumb_rc.bottom > thumb_rc.top + 32
                        && let Some(tbmp) = thumbs.get_or_request(&row.full_path, 320)
                    {
                        draw_bitmap_fit(mem, tbmp, thumb_rc);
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
                        format_filetime(row.ctime, 8 * 3600),
                        row.full_path
                    );
                    let mut iw: Vec<u16> = info.encode_utf16().collect();
                    let _ = DrawTextW(
                        mem,
                        &mut iw,
                        &mut info_rc,
                        DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
                    );
                }
                PreviewContent::ShellCom | PreviewContent::Empty => {}
            }

            let _ = SelectObject(mem, old_f);
            // When COM IPreviewHandler owns the lower area, only blit our top metadata header!
            let blit_h = if matches!(self.content, PreviewContent::ShellCom) {
                hdr_h + 1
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
        self.unload_handler();
        unsafe {
            if !self.mono_font.is_invalid() {
                let _ = DeleteObject(self.mono_font.into());
            }
        }
    }
}

fn try_load_shell_preview_handler(
    parent_hwnd: HWND,
    full_path: &str,
    ext_no_dot: &str,
    rc: RECT,
) -> Option<IPreviewHandler> {
    let clsid_str = lookup_preview_handler_clsid(ext_no_dot)?;
    let clsid_w = to_wide_null(&clsid_str);
    let path_w = to_wide_null(full_path);

    unsafe {
        let clsid = CLSIDFromString(PCWSTR(clsid_w.as_ptr())).ok()?;
        let handler: IPreviewHandler =
            CoCreateInstance(&clsid, None, CLSCTX_LOCAL_SERVER | CLSCTX_INPROC_SERVER).ok()?;
        let init_file: IInitializeWithFile = handler.cast().ok()?;
        init_file
            .Initialize(PCWSTR(path_w.as_ptr()), STGM_READ.0)
            .ok()?;
        handler.SetWindow(parent_hwnd, &rc).ok()?;
        handler.DoPreview().ok()?;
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

fn read_utf8_preview(path: &str) -> Option<String> {
    let mut f = File::open(Path::new(path)).ok()?;
    let mut buf = vec![0u8; MAX_TEXT_PREVIEW_BYTES];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    // Reject obvious binary files containing NUL bytes.
    if buf.contains(&0) {
        return None;
    }
    let s = String::from_utf8(buf).ok()?;
    Some(s.replace('\t', "    "))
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
