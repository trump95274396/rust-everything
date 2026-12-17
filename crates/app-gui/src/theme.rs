use windows::Win32::Foundation::{COLORREF, HWND};
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, HBRUSH};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::UI::Controls::SetWindowTheme;
use windows::core::{PCWSTR, w};

#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub dark: bool,
    pub window_bg: COLORREF,
    pub edit_bg: COLORREF,
    pub list_bg: COLORREF,
    pub text_fg: COLORREF,
    pub muted_fg: COLORREF,
    pub accent_fg: COLORREF,
    pub stripe_bg: COLORREF,
}

impl ThemePalette {
    pub fn for_mode(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                window_bg: rgb(25, 26, 29),
                edit_bg: rgb(36, 38, 44),
                list_bg: rgb(25, 26, 29),
                text_fg: rgb(236, 238, 242),
                muted_fg: rgb(156, 163, 175),
                accent_fg: rgb(96, 175, 255),
                stripe_bg: rgb(31, 33, 38),
            }
        } else {
            Self {
                dark: false,
                window_bg: rgb(246, 247, 249),
                edit_bg: rgb(255, 255, 255),
                list_bg: rgb(255, 255, 255),
                text_fg: rgb(24, 24, 27),
                muted_fg: rgb(105, 112, 122),
                accent_fg: rgb(0, 103, 192),
                stripe_bg: rgb(248, 250, 252),
            }
        }
    }
}

pub struct ThemeBrushes {
    pub edit_bg: HBRUSH,
    pub window_bg: HBRUSH,
}

impl ThemeBrushes {
    pub fn new(p: ThemePalette) -> Self {
        // SAFETY: Creates GDI solid brushes owned by `ThemeBrushes` and freed in `Drop`.
        unsafe {
            Self {
                edit_bg: CreateSolidBrush(p.edit_bg),
                window_bg: CreateSolidBrush(p.window_bg),
            }
        }
    }
}

impl Drop for ThemeBrushes {
    fn drop(&mut self) {
        // SAFETY: Releases owned GDI brushes.
        unsafe {
            let _ = DeleteObject(self.edit_bg.into());
            let _ = DeleteObject(self.window_bg.into());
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
            Some(&mut val as *mut u32 as *mut std::ffi::c_void),
            Some(&mut size),
        )
    };
    res.is_ok() && val == 0
}

/// Applies Windows 11 immersive dark title bar and dark Explorer scrollbars/theme to window & controls.
pub fn apply_window_theme(main_hwnd: HWND, listview_hwnd: HWND, dark: bool) {
    let dark_val: u32 = u32::from(dark);
    // SAFETY: Passes 4-byte BOOL value to `DWMWA_USE_IMMERSIVE_DARK_MODE`.
    unsafe {
        let _ = DwmSetWindowAttribute(
            main_hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &dark_val as *const u32 as *const std::ffi::c_void,
            size_of::<u32>() as u32,
        );
        let theme = if dark {
            w!("DarkMode_Explorer")
        } else {
            w!("Explorer")
        };
        let _ = SetWindowTheme(listview_hwnd, theme, PCWSTR::null());
    }
}
