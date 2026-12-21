use crate::constants::{PillAction, col_spec, format_thousands, rects_intersect};
use crate::preview::PreviewPane;
use crate::state::AppState;
use crate::theme::{draw_text_safe, text_extent_safe};
use index_engine::{SortColumn, SortOrder};
use std::cell::RefCell;
use windows::Win32::Foundation::{LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BitBlt, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE, DT_VCENTER,
    Ellipse, FillRect, HDC, LineTo, MoveToEx, RoundRect, SRCCOPY, SelectObject, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::UI::Controls::{
    CDDS_ITEMPREPAINT, CDDS_POSTPAINT, CDDS_PREPAINT, CDRF_NOTIFYITEMDRAW, CDRF_NOTIFYPOSTPAINT,
    CDRF_SKIPDEFAULT, LVM_GETCOLUMNWIDTH, NMCUSTOMDRAW,
};
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, SendMessageW};

impl AppState {
    pub fn paint_all(
        &mut self,
        hdc: HDC,
        client: RECT,
        paint_rc: RECT,
        preview_cell: &RefCell<PreviewPane>,
    ) {
        self.paint_chrome(hdc, client, paint_rc);

        if self.thumb_mode && rects_intersect(&paint_rc, &self.chrome.list_area_rect) {
            let area = self.chrome.list_area_rect;
            let dpi = self.chrome.dpi;
            let palette = self.gdi.palette;
            let font_small = self.gdi.font_small;
            let sys_il = self.gdi.sys_imagelist;
            let active = self.workspace.active_tab;
            let tab = &mut self.workspace.tabs[active];
            tab.thumb_grid.paint(
                hdc,
                area,
                dpi,
                palette,
                font_small,
                &self.backend,
                &mut tab.results,
                &self.thumbs,
                &mut self.gdi.icons,
                sys_il,
            );
        }

        if self.chrome.preview_visible {
            if rects_intersect(&paint_rc, &self.chrome.splitter_rect) {
                unsafe {
                    FillRect(hdc, &self.chrome.splitter_rect, self.gdi.brushes.chrome_bg);
                }
            }
            if rects_intersect(&paint_rc, &self.chrome.preview_rect)
                && let Ok(pv) = preview_cell.try_borrow()
            {
                pv.paint(
                    hdc,
                    self.gdi.palette,
                    self.gdi.font_bold,
                    self.gdi.font_small,
                    &self.thumbs,
                    self.chrome.dpi,
                );
            }
        }
    }

    pub fn paint_chrome(&mut self, hdc: HDC, client: RECT, paint_rc: RECT) {
        let w = client.right.max(1);
        let top_h = self.chrome.top_chrome_bottom.max(1);
        let top_rc = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: top_h,
        };
        let status_h = (self.chrome.status_rect.bottom - self.chrome.status_rect.top).max(1);

        if rects_intersect(&paint_rc, &top_rc) && self.gdi.top_strip.ensure(hdc, w, top_h) {
            if self.gdi.top_strip.dirty {
                self.render_top_strip(w, top_h);
                self.gdi.top_strip.dirty = false;
            }
            unsafe {
                let _ = BitBlt(hdc, 0, 0, w, top_h, Some(self.gdi.top_strip.dc), 0, 0, SRCCOPY);
            }
        }

        if rects_intersect(&paint_rc, &self.chrome.status_rect)
            && self.gdi.status_strip.ensure(hdc, w, status_h)
        {
            if self.gdi.status_strip.dirty {
                self.render_status_strip(w, status_h);
                self.gdi.status_strip.dirty = false;
            }
            unsafe {
                let _ = BitBlt(
                    hdc,
                    0,
                    self.chrome.status_rect.top,
                    w,
                    status_h,
                    Some(self.gdi.status_strip.dc),
                    0,
                    0,
                    SRCCOPY,
                );
            }
        }
    }

    fn render_top_strip(&self, w: i32, top_h: i32) {
        let mem_dc = self.gdi.top_strip.dc;
        unsafe {
            let full = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: top_h,
            };
            FillRect(mem_dc, &full, self.gdi.brushes.chrome_bg);

            let cap_pen = if self.search_focused {
                self.gdi.brushes.input_focus_pen
            } else {
                self.gdi.brushes.input_border_pen
            };
            let old_pen = SelectObject(mem_dc, cap_pen.into());
            let old_br = SelectObject(mem_dc, self.gdi.brushes.input_bg.into());
            let radius = self.s(12);
            let _ = RoundRect(
                mem_dc,
                self.chrome.search_capsule_rect.left,
                self.chrome.search_capsule_rect.top,
                self.chrome.search_capsule_rect.right,
                self.chrome.search_capsule_rect.bottom,
                radius,
                radius,
            );
            let _ = SelectObject(mem_dc, old_br);
            let _ = SelectObject(mem_dc, old_pen);

            // Vector magnifying glass icon inside search capsule.
            let icon_pen = if self.search_focused {
                self.gdi.brushes.accent_pen
            } else {
                self.gdi.brushes.divider_pen
            };
            let old_ip = SelectObject(mem_dc, icon_pen.into());
            let old_ib = SelectObject(mem_dc, self.gdi.brushes.input_bg.into());
            let cx = self.chrome.search_capsule_rect.left + self.s(17);
            let cy = (self.chrome.search_capsule_rect.top + self.chrome.search_capsule_rect.bottom)
                / 2
                - self.s(1);
            let r = self.s(5);
            let _ = Ellipse(mem_dc, cx - r, cy - r, cx + r, cy + r);
            let _ = MoveToEx(mem_dc, cx + self.s(4), cy + self.s(4), None);
            let _ = LineTo(mem_dc, cx + self.s(8), cy + self.s(8));
            let _ = SelectObject(mem_dc, old_ib);
            let _ = SelectObject(mem_dc, old_ip);

            SetBkMode(mem_dc, TRANSPARENT);
            let old_f = SelectObject(mem_dc, self.gdi.font_small.into());

            if !self.tab().raw_query.is_empty() {
                SetTextColor(
                    mem_dc,
                    if self.chrome.hovered_pill == Some(PillAction::ClearSearch) {
                        self.gdi.palette.text_fg
                    } else {
                        self.gdi.palette.muted_fg
                    },
                );
                let mut crc = self.chrome.clear_btn_rect;
                let _ = draw_text_safe(
                    mem_dc,
                    "×",
                    &mut crc,
                    DT_SINGLELINE | DT_VCENTER | DT_CENTER,
                );
            }
            SetTextColor(
                mem_dc,
                if self.chrome.hovered_pill == Some(PillAction::History) {
                    self.gdi.palette.text_fg
                } else {
                    self.gdi.palette.muted_fg
                },
            );
            let mut hrc = self.chrome.history_btn_rect;
            let _ = draw_text_safe(
                mem_dc,
                "▾",
                &mut hrc,
                DT_SINGLELINE | DT_VCENTER | DT_CENTER,
            );

            let pr = self.s(10);
            for pill in &self.chrome.pills {
                if matches!(pill.action, PillAction::TabClose(_)) {
                    SetTextColor(
                        mem_dc,
                        if self.chrome.hovered_pill == Some(pill.action) {
                            self.gdi.palette.text_fg
                        } else {
                            self.gdi.palette.muted_fg
                        },
                    );
                    let mut trc = pill.rect;
                    let _ = draw_text_safe(
                        mem_dc,
                        &pill.label,
                        &mut trc,
                        DT_SINGLELINE | DT_VCENTER | DT_CENTER,
                    );
                    continue;
                }

                let active = self.is_pill_active(pill.action);
                let hovered = self.chrome.hovered_pill == Some(pill.action);
                let p_br = if active {
                    self.gdi.brushes.pill_active_bg
                } else if hovered {
                    self.gdi.brushes.pill_hover
                } else {
                    self.gdi.brushes.pill_bg
                };
                let p_pen = if active {
                    self.gdi.brushes.accent_pen
                } else {
                    self.gdi.brushes.divider_pen
                };
                let fg = if active {
                    self.gdi.palette.pill_active_fg
                } else if hovered {
                    self.gdi.palette.text_fg
                } else {
                    self.gdi.palette.muted_fg
                };

                let op = SelectObject(mem_dc, p_pen.into());
                let ob = SelectObject(mem_dc, p_br.into());
                let _ = RoundRect(
                    mem_dc,
                    pill.rect.left,
                    pill.rect.top,
                    pill.rect.right,
                    pill.rect.bottom,
                    pr,
                    pr,
                );
                let _ = SelectObject(mem_dc, ob);
                let _ = SelectObject(mem_dc, op);

                SetTextColor(mem_dc, fg);
                let mut trc = if matches!(pill.action, PillAction::Tab(_)) {
                    RECT {
                        left: pill.rect.left + self.s(8),
                        top: pill.rect.top,
                        right: pill.rect.right - self.s(22),
                        bottom: pill.rect.bottom,
                    }
                } else {
                    pill.rect
                };
                let flags = if matches!(pill.action, PillAction::Tab(_)) {
                    DT_SINGLELINE | DT_VCENTER | DT_LEFT | DT_END_ELLIPSIS | DT_NOPREFIX
                } else {
                    DT_SINGLELINE | DT_VCENTER | DT_CENTER | DT_NOPREFIX
                };
                let _ = draw_text_safe(mem_dc, &pill.label, &mut trc, flags);
            }

            let op = SelectObject(mem_dc, self.gdi.brushes.divider_pen.into());
            let _ = MoveToEx(mem_dc, 0, top_h - 1, None);
            let _ = LineTo(mem_dc, w, top_h - 1);
            let _ = SelectObject(mem_dc, op);
            let _ = SelectObject(mem_dc, old_f);
        }
    }

    fn render_status_strip(&self, w: i32, status_h: i32) {
        let mem_dc = self.gdi.status_strip.dc;
        unsafe {
            let full = RECT {
                left: 0,
                top: 0,
                right: w,
                bottom: status_h,
            };
            FillRect(mem_dc, &full, self.gdi.brushes.chrome_bg);
            let op = SelectObject(mem_dc, self.gdi.brushes.divider_pen.into());
            let _ = MoveToEx(mem_dc, 0, 0, None);
            let _ = LineTo(mem_dc, w, 0);
            let _ = SelectObject(mem_dc, op);

            SetBkMode(mem_dc, TRANSPARENT);
            let old_f = SelectObject(mem_dc, self.gdi.font_small.into());

            let right_str = format!("{}    ·    Ctrl+Alt+F", self.backend.mode_info().label());
            let sz = text_extent_safe(mem_dc, &right_str);
            let mut right_rc = RECT {
                left: (w - self.s(14) - sz.cx).max(w / 2),
                top: 1,
                right: w - self.s(14),
                bottom: status_h,
            };

            let dot_r = self.s(3).max(3);
            let dot_cx = right_rc.left - self.s(10);
            let dot_cy = status_h / 2;

            let tab = self.tab();
            let total_idx = self
                .backend
                .total_indexed_entries()
                .max(tab.results.total_matches);
            let sel_count = self.selected_count();
            let sel_prefix = if sel_count > 0 {
                format!("已选 {} 项    ·    ", format_thousands(sel_count))
            } else {
                String::new()
            };
            let left_str = if tab.results.total_matches == total_idx {
                format!(
                    "{}{} 个对象    ·    {:.2} ms",
                    sel_prefix,
                    format_thousands(total_idx),
                    tab.results.elapsed_us as f64 / 1000.0
                )
            } else {
                format!(
                    "{}{} / {} 个对象    ·    {:.2} ms",
                    sel_prefix,
                    format_thousands(tab.results.total_matches),
                    format_thousands(total_idx),
                    tab.results.elapsed_us as f64 / 1000.0
                )
            };

            SetTextColor(mem_dc, self.gdi.palette.muted_fg);
            let mut left_rc = RECT {
                left: self.s(14),
                top: 1,
                right: (dot_cx - dot_r - self.s(12)).max(self.s(14)),
                bottom: status_h,
            };
            let _ = draw_text_safe(
                mem_dc,
                &left_str,
                &mut left_rc,
                DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            let _ = draw_text_safe(
                mem_dc,
                &right_str,
                &mut right_rc,
                DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );

            let odp = SelectObject(mem_dc, self.gdi.brushes.status_dot_pen.into());
            let odb = SelectObject(mem_dc, self.gdi.brushes.status_ok_dot.into());
            let _ = Ellipse(
                mem_dc,
                dot_cx - dot_r,
                dot_cy - dot_r,
                dot_cx + dot_r,
                dot_cy + dot_r,
            );
            let _ = SelectObject(mem_dc, odb);
            let _ = SelectObject(mem_dc, odp);
            let _ = SelectObject(mem_dc, old_f);
        }
    }

    pub fn draw_header_custom(&self, nmcd: &NMCUSTOMDRAW) -> LRESULT {
        let hdc = nmcd.hdc;
        let col_count = self.workspace.visible_columns.len();
        unsafe {
            if nmcd.dwDrawStage == CDDS_PREPAINT {
                let mut hdr_rc = RECT::default();
                let _ = GetClientRect(self.header_hwnd, &mut hdr_rc);
                FillRect(hdc, &hdr_rc, self.gdi.brushes.header_bg);
                let op = SelectObject(hdc, self.gdi.brushes.divider_pen.into());
                let _ = MoveToEx(hdc, 0, hdr_rc.bottom - 1, None);
                let _ = LineTo(hdc, hdr_rc.right, hdr_rc.bottom - 1);
                let _ = SelectObject(hdc, op);
                return LRESULT((CDRF_NOTIFYITEMDRAW | CDRF_NOTIFYPOSTPAINT) as isize);
            }

            if nmcd.dwDrawStage == CDDS_POSTPAINT {
                let mut hdr_rc = RECT::default();
                let _ = GetClientRect(self.header_hwnd, &mut hdr_rc);
                let total_cols_w: i32 = (0..col_count)
                    .map(|c| {
                        SendMessageW(self.list_hwnd, LVM_GETCOLUMNWIDTH, Some(WPARAM(c)), None).0
                            as i32
                    })
                    .sum();
                if total_cols_w < hdr_rc.right {
                    let tail = RECT {
                        left: total_cols_w,
                        top: hdr_rc.top,
                        right: hdr_rc.right,
                        bottom: hdr_rc.bottom,
                    };
                    FillRect(hdc, &tail, self.gdi.brushes.header_bg);
                    let op = SelectObject(hdc, self.gdi.brushes.divider_pen.into());
                    let _ = MoveToEx(hdc, tail.left, tail.bottom - 1, None);
                    let _ = LineTo(hdc, tail.right, tail.bottom - 1);
                    let _ = SelectObject(hdc, op);
                }
                return LRESULT(0);
            }

            if nmcd.dwDrawStage == CDDS_ITEMPREPAINT {
                let col_idx = nmcd.dwItemSpec;
                let rc = nmcd.rc;
                let mut hdr_rc = RECT::default();
                let _ = GetClientRect(self.header_hwnd, &mut hdr_rc);
                let visual_last = if !self.workspace.cached_col_order.is_empty() {
                    self.workspace.cached_col_order.last().copied()
                } else {
                    col_count.checked_sub(1)
                };
                let is_last = visual_last == Some(col_idx);
                let fill_rc = if is_last {
                    RECT {
                        right: hdr_rc.right.max(rc.right),
                        ..rc
                    }
                } else {
                    rc
                };
                FillRect(hdc, &fill_rc, self.gdi.brushes.header_bg);

                let op = SelectObject(hdc, self.gdi.brushes.divider_pen.into());
                let _ = MoveToEx(hdc, fill_rc.left, fill_rc.bottom - 1, None);
                let _ = LineTo(hdc, fill_rc.right, fill_rc.bottom - 1);
                if !is_last {
                    let _ = MoveToEx(hdc, rc.right - 1, rc.top + self.s(6), None);
                    let _ = LineTo(hdc, rc.right - 1, rc.bottom - self.s(6));
                }
                let _ = SelectObject(hdc, op);

                let col_kind = self
                    .workspace
                    .visible_columns
                    .get(col_idx)
                    .copied()
                    .unwrap_or(SortColumn::Name);
                let (base_title, _, _) = col_spec(col_kind);
                let tab = self.tab();
                let is_sorted = col_kind == tab.sort_col;
                let label = if is_sorted {
                    let arrow = if tab.sort_order == SortOrder::Asc {
                        "▲"
                    } else {
                        "▼"
                    };
                    format!("{base_title}  {arrow}")
                } else {
                    base_title.to_string()
                };

                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(
                    hdc,
                    if is_sorted {
                        self.gdi.palette.accent_fg
                    } else {
                        self.gdi.palette.muted_fg
                    },
                );
                let old_f = SelectObject(hdc, self.gdi.font_small.into());
                let mut text_rc = RECT {
                    left: rc.left + self.s(12),
                    top: rc.top,
                    right: (rc.right - self.s(12)).max(rc.left + self.s(12)),
                    bottom: rc.bottom - 1,
                };
                let align = if col_kind == SortColumn::Size {
                    DT_RIGHT
                } else {
                    DT_LEFT
                };
                let _ = draw_text_safe(
                    hdc,
                    &label,
                    &mut text_rc,
                    align | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                );
                let _ = SelectObject(hdc, old_f);
                return LRESULT(CDRF_SKIPDEFAULT as isize);
            }
        }
        LRESULT(0)
    }
}
