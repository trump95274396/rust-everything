use std::ffi::c_void;
use windows::Win32::Foundation::{COLORREF, HWND, RECT, SIZE};
use windows::Win32::Graphics::Dwm::{
    DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    CreatePen, CreateSolidBrush, DRAW_TEXT_FORMAT, DT_CALCRECT, DeleteObject, DrawTextW,
    GetTextExtentPoint32W, HBRUSH, HDC, HPEN, PS_SOLID,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Controls::SetWindowTheme;
use windows::core::{PCWSTR, w};

/// Cohesive Windows 11 Fluent palette tokens for dark and light modes.
#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub dark: bool,
    pub chrome_bg: COLORREF,
    pub surface_bg: COLORREF,
    pub input_bg: COLORREF,
    pub input_border: COLORREF,
    pub input_focus: COLORREF,
    pub header_bg: COLORREF,
    pub divider: COLORREF,
    pub row_alt: COLORREF,
    pub row_selected: COLORREF,
    pub pill_bg: COLORREF,
    pub pill_hover: COLORREF,
    pub pill_active_bg: COLORREF,
    pub pill_active_fg: COLORREF,
    pub text_fg: COLORREF,
    pub muted_fg: COLORREF,
    pub accent_fg: COLORREF,
    pub match_fg: COLORREF,
    pub status_ok_dot: COLORREF,
}

impl ThemePalette {
    pub fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                chrome_bg: rgb(24, 26, 31), // #181A1F unified titlebar + toolbar + statusbar
                surface_bg: rgb(29, 32, 38), // #1D2026 list canvas
                input_bg: rgb(37, 41, 50),  // #252932 rounded search capsule
                input_border: rgb(53, 59, 72), // #353B48 hairline border
                input_focus: rgb(79, 156, 249), // #4F9CF9 focus accent ring
                header_bg: rgb(26, 29, 35), // #1A1D23 column header bar
                divider: rgb(42, 47, 58),   // #2A2F3A crisp 1px separators
                row_alt: rgb(32, 35, 42),   // #20232A subtle alternating tone
                row_selected: rgb(37, 54, 76), // #25364C Fluent selection fill
                pill_bg: rgb(37, 41, 50),   // #252932 inactive pill
                pill_hover: rgb(47, 53, 66), // #2F3542 hovered pill
                pill_active_bg: rgb(30, 58, 95), // #1E3A5F active toggle pill
                pill_active_fg: rgb(124, 192, 255), // #7CC0FF active pill label
                text_fg: rgb(236, 239, 244), // #ECEFF4 primary crisp off-white
                muted_fg: rgb(142, 151, 168), // #8E97A8 secondary path/size/date
                accent_fg: rgb(91, 164, 255), // #5BA4FF selection bar & sort chevron
                match_fg: rgb(255, 209, 102), // #FFD166 warm gold match highlight
                status_ok_dot: rgb(52, 211, 153), // #34D399 emerald online dot
            }
        } else {
            Self {
                dark: false,
                chrome_bg: rgb(243, 245, 248),      // #F3F5F8
                surface_bg: rgb(255, 255, 255),     // #FFFFFF
                input_bg: rgb(255, 255, 255),       // #FFFFFF
                input_border: rgb(210, 216, 226),   // #D2D8E2
                input_focus: rgb(0, 103, 192),      // #0067C0
                header_bg: rgb(248, 249, 251),      // #F8F9FB
                divider: rgb(228, 232, 238),        // #E4E8EE
                row_alt: rgb(250, 251, 253),        // #FAFBFD
                row_selected: rgb(231, 241, 252),   // #E7F1FC
                pill_bg: rgb(233, 237, 243),        // #E9EDF3
                pill_hover: rgb(221, 227, 236),     // #DDE3EC
                pill_active_bg: rgb(219, 234, 254), // #DBEAFE
                pill_active_fg: rgb(0, 95, 184),    // #005FB8
                text_fg: rgb(24, 24, 27),           // #18181B
                muted_fg: rgb(100, 116, 139),       // #64748B
                accent_fg: rgb(0, 103, 192),        // #0067C0
                match_fg: rgb(180, 83, 9),          // #B45309
                status_ok_dot: rgb(16, 185, 129),   // #10B981
            }
        }
    }
}

/// Pre-created GDI brushes and pens for the active theme palette so hot paint paths perform
/// zero `CreateSolidBrush`/`CreatePen`/`DeleteObject` calls per frame or per row.
pub struct ThemeBrushes {
    pub input_bg: HBRUSH,
    pub chrome_bg: HBRUSH,
    pub surface_bg: HBRUSH,
    pub header_bg: HBRUSH,
    pub row_alt: HBRUSH,
    pub row_selected: HBRUSH,
    pub pill_bg: HBRUSH,
    pub pill_hover: HBRUSH,
    pub pill_active_bg: HBRUSH,
    pub accent_fg: HBRUSH,
    pub status_ok_dot: HBRUSH,
    pub divider_pen: HPEN,
    pub input_border_pen: HPEN,
    pub input_focus_pen: HPEN,
    pub accent_pen: HPEN,
    pub status_dot_pen: HPEN,
}

impl ThemeBrushes {
    pub fn new(p: ThemePalette) -> Self {
        // SAFETY: Creates GDI solid brushes/pens owned by `ThemeBrushes` and freed in `Drop`.
        unsafe {
            Self {
                input_bg: CreateSolidBrush(p.input_bg),
                chrome_bg: CreateSolidBrush(p.chrome_bg),
                surface_bg: CreateSolidBrush(p.surface_bg),
                header_bg: CreateSolidBrush(p.header_bg),
                row_alt: CreateSolidBrush(p.row_alt),
                row_selected: CreateSolidBrush(p.row_selected),
                pill_bg: CreateSolidBrush(p.pill_bg),
                pill_hover: CreateSolidBrush(p.pill_hover),
                pill_active_bg: CreateSolidBrush(p.pill_active_bg),
                accent_fg: CreateSolidBrush(p.accent_fg),
                status_ok_dot: CreateSolidBrush(p.status_ok_dot),
                divider_pen: CreatePen(PS_SOLID, 1, p.divider),
                input_border_pen: CreatePen(PS_SOLID, 1, p.input_border),
                input_focus_pen: CreatePen(PS_SOLID, 2, p.input_focus),
                accent_pen: CreatePen(PS_SOLID, 1, p.accent_fg),
                status_dot_pen: CreatePen(PS_SOLID, 1, p.status_ok_dot),
            }
        }
    }
}

impl Drop for ThemeBrushes {
    fn drop(&mut self) {
        // SAFETY: Releases owned GDI brushes and pens.
        unsafe {
            for b in [
                self.input_bg,
                self.chrome_bg,
                self.surface_bg,
                self.header_bg,
                self.row_alt,
                self.row_selected,
                self.pill_bg,
                self.pill_hover,
                self.pill_active_bg,
                self.accent_fg,
                self.status_ok_dot,
            ] {
                if !b.is_invalid() {
                    let _ = DeleteObject(b.into());
                }
            }
            for pen in [
                self.divider_pen,
                self.input_border_pen,
                self.input_focus_pen,
                self.accent_pen,
                self.status_dot_pen,
            ] {
                if !pen.is_invalid() {
                    let _ = DeleteObject(pen.into());
                }
            }
        }
    }
}

#[inline]
pub const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

/// Detects whether Windows 10/11 Apps Dark Mode is active via HKCU registry.
pub fn detect_system_dark_mode() -> bool {
    let mut val: u32 = 1;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: Reads a single DWORD from HKCU Personalize key.
    let res = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut c_void),
            Some(&mut size),
        )
    };
    res.is_ok() && val == 0
}

/// Applies seamless Windows 11 caption color, rounded corners, and dark Explorer scrollbar theme.
pub fn apply_window_theme(main_hwnd: HWND, listview_hwnd: HWND, palette: ThemePalette) {
    let dark_val: u32 = u32::from(palette.dark);
    let corner = DWMWCP_ROUND;
    let caption_color = palette.chrome_bg.0;
    let text_color = palette.text_fg.0;

    // SAFETY: Sets standard Windows 11 DWM attributes (older Windows safely ignores unsupported IDs).
    unsafe {
        let _ = DwmSetWindowAttribute(
            main_hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            main_hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const c_void,
            size_of_val(&corner) as u32,
        );
        let _ = DwmSetWindowAttribute(
            main_hwnd,
            DWMWA_CAPTION_COLOR,
            &caption_color as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            main_hwnd,
            DWMWA_TEXT_COLOR,
            &text_color as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );

        let theme = if palette.dark {
            w!("DarkMode_Explorer")
        } else {
            w!("Explorer")
        };
        let _ = SetWindowTheme(listview_hwnd, theme, PCWSTR::null());
    }
}

/// Safe wrapper around Win32 `DrawTextW` with a 256-code-unit stack buffer fast path.
///
/// Empty Rust `Vec<u16>` buffers hold a non-null dangling aligned pointer (`0x2`),
/// which `USER32.dll!DrawTextW` dereferences under `DT_END_ELLIPSIS` / `DT_PATH_ELLIPSIS`,
/// causing `0xc0000005` Access Violation. Guarding empty text and degenerate rects prevents it everywhere.
pub unsafe fn draw_text_safe(hdc: HDC, text: &str, rc: &mut RECT, format: DRAW_TEXT_FORMAT) -> i32 {
    let is_calc = (format.0 & DT_CALCRECT.0) != 0;
    if text.is_empty() || (!is_calc && (rc.right <= rc.left || rc.bottom <= rc.top)) {
        return 0;
    }
    let mut stack = [0u16; 256];
    let mut len = 0usize;
    let mut overflow = false;
    for u in text.encode_utf16() {
        if len < stack.len() {
            stack[len] = u;
            len += 1;
        } else {
            overflow = true;
            break;
        }
    }
    if len == 0 {
        return 0;
    }
    if !overflow {
        // SAFETY: `stack[..len]` is guaranteed non-empty and properly aligned.
        return unsafe { DrawTextW(hdc, &mut stack[..len], rc, format) };
    }
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    if wide.is_empty() {
        return 0;
    }
    // SAFETY: `wide` is guaranteed non-empty and properly aligned for `DrawTextW`.
    unsafe { DrawTextW(hdc, &mut wide, rc, format) }
}

/// Measures text extent with a 256-code-unit stack buffer fast path.
pub unsafe fn text_extent_safe(hdc: HDC, text: &str) -> SIZE {
    let mut sz = SIZE::default();
    if text.is_empty() {
        return sz;
    }
    let mut stack = [0u16; 256];
    let mut len = 0usize;
    let mut overflow = false;
    for u in text.encode_utf16() {
        if len < stack.len() {
            stack[len] = u;
            len += 1;
        } else {
            overflow = true;
            break;
        }
    }
    if len == 0 {
        return sz;
    }
    unsafe {
        if !overflow {
            let _ = GetTextExtentPoint32W(hdc, &stack[..len], &mut sz);
        } else {
            let wide: Vec<u16> = text.encode_utf16().collect();
            let _ = GetTextExtentPoint32W(hdc, &wide, &mut sz);
        }
    }
    sz
}
