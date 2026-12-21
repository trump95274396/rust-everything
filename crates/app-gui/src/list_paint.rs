use crate::constants::{format_filetime_stack, format_size_stack};
use crate::state::AppState;
use crate::theme::{draw_text_safe, text_extent_safe};
use index_engine::{SortColumn, format_attributes};
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, DRAW_TEXT_FORMAT, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_PATH_ELLIPSIS, DT_RIGHT,
    DT_SINGLELINE, DT_VCENTER, FillRect, HDC, HFONT, SRCCOPY, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ILD_TRANSPARENT, ImageList_Draw, ODS_SELECTED};

impl AppState {
    pub fn draw_list_row(&mut self, dis: &DRAWITEMSTRUCT) {
        let row_idx = dis.itemID as usize;
        let rc = dis.rcItem;
        let w = (rc.right - rc.left).max(1);
        let h = (rc.bottom - rc.top).max(1);
        let selected = (dis.itemState.0 & ODS_SELECTED.0) != 0;

        self.sync_col_metrics_cache();
        if !self.gdi.row_strip.ensure(dis.hDC, w, h) {
            return;
        }
        let mem = self.gdi.row_strip.dc;
        let local_rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };

        unsafe {
            let bg_brush = if selected {
                self.gdi.brushes.row_selected
            } else if row_idx.is_multiple_of(2) {
                self.gdi.brushes.surface_bg
            } else {
                self.gdi.brushes.row_alt
            };
            FillRect(mem, &local_rc, bg_brush);

            if selected {
                let bar_w = self.s(3).max(3);
                let bar_pad = self.s(4);
                let bar_rc = RECT {
                    left: self.s(2),
                    top: bar_pad,
                    right: self.s(2) + bar_w,
                    bottom: h - bar_pad,
                };
                FillRect(mem, &bar_rc, self.gdi.brushes.accent_fg);
            }

            SetBkMode(mem, TRANSPARENT);
            let active = self.workspace.active_tab;
            let tz_off = self.utc_offset_secs;
            let sys_il = self.gdi.sys_imagelist;
            let icon_w = self.gdi.sys_icon_w.max(16);
            let icon_h = self.gdi.sys_icon_h.max(16);
            let font_main = self.gdi.font_main;
            let font_bold = self.gdi.font_bold;
            let font_small = self.gdi.font_small;
            let text_fg = self.gdi.palette.text_fg;
            let muted_fg = self.gdi.palette.muted_fg;
            let match_fg = self.gdi.palette.match_fg;
            let dpi = self.chrome.dpi;
            let sc = |px: i32| (px * dpi as i32) / 96;

            let highlight_terms =
                std::mem::take(&mut self.workspace.tabs[active].results.highlight_terms);
            let drawn = self.backend.with_row_view(
                &mut self.workspace.tabs[active].results,
                row_idx,
                &mut self.path_scratch,
                |row| {
                    let icon_idx = self.gdi.icons.icon_for(row.name, row.is_dir);
                    let mut x = 0i32;
                    let mut size_buf = [0u8; 32];
                    let mut time_buf = [0u8; 32];

                    for &col_idx in &self.workspace.cached_col_order {
                        let Some(&col_kind) = self.workspace.visible_columns.get(col_idx) else {
                            continue;
                        };
                        let cw = self
                            .workspace
                            .cached_col_widths
                            .get(col_idx)
                            .copied()
                            .unwrap_or(0);
                        let col_right = x + cw;

                        match col_kind {
                            SortColumn::Name => {
                                if !sys_il.is_invalid() && icon_idx >= 0 {
                                    let icon_y = (h - icon_h).max(0) / 2;
                                    let _ = ImageList_Draw(
                                        sys_il,
                                        icon_idx,
                                        mem,
                                        x + sc(12),
                                        icon_y,
                                        ILD_TRANSPARENT,
                                    );
                                }
                                let text_left = x + sc(12) + icon_w + sc(6);
                                let text_rc = RECT {
                                    left: text_left,
                                    top: 0,
                                    right: (col_right - sc(8)).max(text_left),
                                    bottom: h,
                                };
                                draw_highlighted_name(
                                    mem,
                                    row.name,
                                    &highlight_terms,
                                    text_rc,
                                    font_main,
                                    font_bold,
                                    text_fg,
                                    match_fg,
                                );
                            }
                            SortColumn::Path => {
                                draw_muted_cell(
                                    mem,
                                    font_small,
                                    muted_fg,
                                    row.parent_path,
                                    x + sc(10),
                                    col_right - sc(10),
                                    h,
                                    DT_LEFT | DT_PATH_ELLIPSIS,
                                );
                            }
                            SortColumn::Size => {
                                if !row.is_dir || row.size > 0 {
                                    let txt = format_size_stack(row.size, &mut size_buf);
                                    draw_muted_cell(
                                        mem,
                                        font_small,
                                        muted_fg,
                                        txt,
                                        x + sc(6),
                                        col_right - sc(12),
                                        h,
                                        DT_RIGHT | DT_END_ELLIPSIS,
                                    );
                                }
                            }
                            SortColumn::DateModified => {
                                let txt = format_filetime_stack(row.mtime, tz_off, &mut time_buf);
                                draw_muted_cell(
                                    mem,
                                    font_small,
                                    muted_fg,
                                    txt,
                                    x + sc(10),
                                    col_right - sc(10),
                                    h,
                                    DT_LEFT | DT_END_ELLIPSIS,
                                );
                            }
                            SortColumn::DateCreated => {
                                let txt = format_filetime_stack(row.ctime, tz_off, &mut time_buf);
                                draw_muted_cell(
                                    mem,
                                    font_small,
                                    muted_fg,
                                    txt,
                                    x + sc(10),
                                    col_right - sc(10),
                                    h,
                                    DT_LEFT | DT_END_ELLIPSIS,
                                );
                            }
                            SortColumn::Extension => {
                                draw_muted_cell(
                                    mem,
                                    font_small,
                                    muted_fg,
                                    row.extension,
                                    x + sc(10),
                                    col_right - sc(10),
                                    h,
                                    DT_LEFT | DT_END_ELLIPSIS,
                                );
                            }
                            SortColumn::Attributes => {
                                let txt = format_attributes(row.file_attributes);
                                draw_muted_cell(
                                    mem,
                                    font_small,
                                    muted_fg,
                                    &txt,
                                    x + sc(10),
                                    col_right - sc(10),
                                    h,
                                    DT_LEFT | DT_END_ELLIPSIS,
                                );
                            }
                        }
                        x = col_right;
                    }
                },
            );
            self.workspace.tabs[active].results.highlight_terms = highlight_terms;
            let _ = drawn;
            let _ = BitBlt(dis.hDC, rc.left, rc.top, w, h, Some(mem), 0, 0, SRCCOPY);
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_muted_cell(
    hdc: HDC,
    font: HFONT,
    color: COLORREF,
    text: &str,
    left: i32,
    right: i32,
    h: i32,
    align_flags: DRAW_TEXT_FORMAT,
) {
    if text.is_empty() || right <= left || h <= 0 {
        return;
    }
    unsafe {
        let old_f = SelectObject(hdc, font.into());
        SetTextColor(hdc, color);
        let mut rc = RECT {
            left,
            top: 0,
            right,
            bottom: h,
        };
        let _ = draw_text_safe(
            hdc,
            text,
            &mut rc,
            align_flags | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
        );
        let _ = SelectObject(hdc, old_f);
    }
}

/// Finds the earliest UTF-8-boundary-safe byte span `(start, end)` inside `name` matching any
/// lowercased search term via per-character case folding, avoiding panics and drift for characters
/// whose lowercase expansion changes byte length (such as Turkish `İ` -> `i\u{307}`).
pub fn find_highlight_span_unicode(name: &str, terms: &[String]) -> Option<(usize, usize)> {
    if name.is_empty() || terms.is_empty() {
        return None;
    }
    let mut best: Option<(usize, usize)> = None;

    for (byte_start, _) in name.char_indices() {
        if let Some((bp, _)) = best
            && byte_start >= bp
        {
            break;
        }
        for term in terms {
            if term.is_empty() {
                continue;
            }
            if let Some(byte_end) = match_folded_prefix(name, byte_start, term) {
                best = match best {
                    None => Some((byte_start, byte_end)),
                    Some((bp, _)) if byte_start < bp => Some((byte_start, byte_end)),
                    other => other,
                };
            }
        }
    }
    best
}

fn match_folded_prefix(name: &str, start_byte: usize, lower_term: &str) -> Option<usize> {
    let mut term_chars = lower_term.chars().peekable();
    term_chars.peek()?;

    for (rel_off, ch) in name[start_byte..].char_indices() {
        for lc in ch.to_lowercase() {
            match term_chars.next() {
                Some(tc) if tc == lc => {}
                _ => return None,
            }
            if term_chars.peek().is_none() {
                let end_byte = start_byte + rel_off + ch.len_utf8();
                return Some(end_byte);
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_highlighted_name(
    hdc: HDC,
    name: &str,
    terms: &[String],
    mut rc: RECT,
    font_regular: HFONT,
    font_bold: HFONT,
    normal_fg: COLORREF,
    highlight_fg: COLORREF,
) {
    if name.is_empty() || rc.right <= rc.left || rc.bottom <= rc.top {
        return;
    }
    let match_span = find_highlight_span_unicode(name, terms);

    unsafe {
        let old_f = SelectObject(hdc, font_regular.into());
        let Some((start, end)) = match_span else {
            SetTextColor(hdc, normal_fg);
            let _ = draw_text_safe(
                hdc,
                name,
                &mut rc,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            let _ = SelectObject(hdc, old_f);
            return;
        };

        let segs = [
            (&name[..start], false, 0usize),
            (&name[start..end], true, start),
            (&name[end..], false, end),
        ];
        let mut cur_x = rc.left;
        for (idx, (part, is_hi, byte_off)) in segs.iter().enumerate() {
            if part.is_empty() || cur_x >= rc.right {
                continue;
            }
            let _ = SelectObject(
                hdc,
                if *is_hi {
                    font_bold.into()
                } else {
                    font_regular.into()
                },
            );
            SetTextColor(hdc, if *is_hi { highlight_fg } else { normal_fg });
            let sz = text_extent_safe(hdc, part);
            let has_more = segs[idx + 1..].iter().any(|(p, _, _)| !p.is_empty());
            let avail = rc.right - cur_x;
            let overflows = sz.cx > avail || (has_more && sz.cx >= avail);
            let mut seg_rc = RECT {
                left: cur_x,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            };
            if overflows || !has_more {
                let text_to_draw = if overflows && has_more {
                    &name[*byte_off..]
                } else {
                    *part
                };
                let _ = draw_text_safe(
                    hdc,
                    text_to_draw,
                    &mut seg_rc,
                    DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                );
                break;
            }
            let _ = draw_text_safe(
                hdc,
                part,
                &mut seg_rc,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            cur_x += sz.cx;
        }
        let _ = SelectObject(hdc, old_f);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_find_highlight_span_unicode_ascii_cjk_and_case_expansion() {
        // ASCII case-insensitive match
        assert_eq!(
            find_highlight_span_unicode("MyCargo.toml", &["cargo".into()]),
            Some((2, 7))
        );

        // CJK match
        let cjk = "年度项目规划_2026.docx";
        let span = find_highlight_span_unicode(cjk, &["项目".into()]).unwrap();
        assert_eq!(&cjk[span.0..span.1], "项目");

        // Turkish capital dotted I ('İ' = 2 bytes UTF-8) lowercases to "i\u{307}" (3 bytes UTF-8).
        // Highlighting after 'İ' must return exact original UTF-8 byte offsets without panic or shift!
        let turkish = "İstanbul_report.txt";
        let tspan = find_highlight_span_unicode(turkish, &["report".into()]).unwrap();
        assert_eq!(&turkish[tspan.0..tspan.1], "report");

        let t_head = find_highlight_span_unicode(turkish, &["İ".to_lowercase()]).unwrap();
        assert_eq!(&turkish[t_head.0..t_head.1], "İ");

        // German sharp s ('ß') stays exact boundary
        let german = "Straße_Main.txt";
        let gspan = find_highlight_span_unicode(german, &["main".into()]).unwrap();
        assert_eq!(&german[gspan.0..gspan.1], "Main");

        // Earliest match wins across multiple terms
        assert_eq!(
            find_highlight_span_unicode("alpha_beta.rs", &["beta".into(), "alpha".into()]),
            Some((0, 5))
        );
    }

    #[test]
    fn test_format_size_stack_and_filetime_stack() {
        let mut buf = [0u8; 32];
        assert_eq!(format_size_stack(512, &mut buf), "512 B");
        assert_eq!(format_size_stack(2048, &mut buf), "2.0 KB");
        assert_eq!(format_size_stack(3 * 1024 * 1024, &mut buf), "3.00 MB");
        assert_eq!(format_filetime_stack(0, 0, &mut buf), "");
        assert_eq!(
            format_filetime_stack(116_444_736_000_000_000, 0, &mut buf),
            "1970-01-01 00:00"
        );
    }
}
