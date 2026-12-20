use std::ffi::c_void;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject,
};
use windows::Win32::UI::WindowsAndMessaging::{CreateIconIndirect, HICON, ICONINFO};

/// Procedurally renders a crisp anti-aliased `size × size` ARGB modern app icon:
/// a deep cobalt rounded squircle with a luminous magnifying glass lens and warm amber handle.
pub fn create_app_icon(size: i32) -> Option<HICON> {
    let size = size.clamp(16, 256);
    let scale = size as f32 / 32.0;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: -size, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    let mut bits_ptr: *mut c_void = std::ptr::null_mut();
    // SAFETY: Creates a top-down 32-bit BGRA DIB section and writes its pixel buffer directly.
    let color_bmp =
        unsafe { CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) }.ok()?;
    if bits_ptr.is_null() {
        unsafe {
            let _ = DeleteObject(color_bmp.into());
        }
        return None;
    }

    let pixels =
        unsafe { std::slice::from_raw_parts_mut(bits_ptr as *mut u32, (size * size) as usize) };
    let aa_edge = 0.5 / scale.max(0.5);

    for y in 0..size {
        for x in 0..size {
            // Map pixel center back into canonical 32×32 design coordinates.
            let fx = (x as f32 + 0.5) / scale;
            let fy = (y as f32 + 0.5) / scale;

            // Signed distance to rounded squircle (center 16,16, half-extent 13.5, radius 7.0).
            let dx = (fx - 16.0).abs() - 6.5;
            let dy = (fy - 16.0).abs() - 6.5;
            let outside = (dx.max(0.0).hypot(dy.max(0.0))) + dx.max(dy).min(0.0) - 7.5;
            let bg_alpha = (0.5 - outside / aa_edge.max(0.5) * 0.5).clamp(0.0, 1.0);

            if bg_alpha <= 0.0 {
                pixels[(y * size + x) as usize] = 0;
                continue;
            }

            // Deep sapphire-indigo vertical gradient (#2B6EF3 -> #1A3A8A).
            let t = (fy / 32.0).clamp(0.0, 1.0);
            let mut r = 43.0 * (1.0 - t) + 24.0 * t;
            let mut g = 112.0 * (1.0 - t) + 56.0 * t;
            let mut b = 245.0 * (1.0 - t) + 142.0 * t;

            // Subtle inner top highlight rim.
            if outside > -1.3 {
                let rim = ((outside + 1.3) / 1.3).clamp(0.0, 1.0) * 0.22;
                r = r * (1.0 - rim) + 180.0 * rim;
                g = g * (1.0 - rim) + 215.0 * rim;
                b = b * (1.0 - rim) + 255.0 * rim;
            }

            // Magnifying glass handle: diagonal segment from (18.4, 18.4) to (24.2, 24.2), warm amber.
            let hx0 = 18.4f32;
            let hy0 = 18.4f32;
            let hx1 = 24.2f32;
            let hy1 = 24.2f32;
            let vx = hx1 - hx0;
            let vy = hy1 - hy0;
            let proj = (((fx - hx0) * vx + (fy - hy0) * vy) / (vx * vx + vy * vy)).clamp(0.0, 1.0);
            let h_dist = (fx - (hx0 + proj * vx)).hypot(fy - (hy0 + proj * vy)) - 1.85;
            let h_cov = (0.5 - h_dist / aa_edge.max(0.5) * 0.5).clamp(0.0, 1.0);
            if h_cov > 0.0 {
                r = r * (1.0 - h_cov) + 251.0 * h_cov;
                g = g * (1.0 - h_cov) + 176.0 * h_cov;
                b = b * (1.0 - h_cov) + 59.0 * h_cov;
            }

            // Magnifying glass ring: center (14.0, 13.8), radius 5.8, stroke 2.5, crisp white.
            let c_dist = (fx - 14.0).hypot(fy - 13.8);
            let ring_dist = (c_dist - 5.8).abs() - 1.25;
            let ring_cov = (0.5 - ring_dist / aa_edge.max(0.5) * 0.5).clamp(0.0, 1.0);
            if ring_cov > 0.0 {
                r = r * (1.0 - ring_cov) + 248.0 * ring_cov;
                g = g * (1.0 - ring_cov) + 250.0 * ring_cov;
                b = b * (1.0 - ring_cov) + 255.0 * ring_cov;
            } else if c_dist < 4.55 {
                let sheen = 0.16;
                r = r * (1.0 - sheen) + 220.0 * sheen;
                g = g * (1.0 - sheen) + 240.0 * sheen;
                b = b * (1.0 - sheen) + 255.0 * sheen;
            }

            let a = (bg_alpha * 255.0).round() as u32;
            let pr = ((r * bg_alpha).round() as u32).min(255);
            let pg = ((g * bg_alpha).round() as u32).min(255);
            let pb = ((b * bg_alpha).round() as u32).min(255);
            pixels[(y * size + x) as usize] = (a << 24) | (pr << 16) | (pg << 8) | pb;
        }
    }

    // Monochrome empty mask (alpha channel in 32-bit DIB drives transparency).
    let mask_stride_bytes = ((size + 31) / 32) * 4;
    let mask_bits = vec![0u8; (mask_stride_bytes * size) as usize];
    let mask_bmp = unsafe { CreateBitmap(size, size, 1, 1, Some(mask_bits.as_ptr() as *const _)) };

    let ii = ICONINFO {
        fIcon: true.into(),
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask_bmp,
        hbmColor: color_bmp,
    };

    let icon = unsafe { CreateIconIndirect(&ii) }.ok();
    unsafe {
        let _ = DeleteObject(color_bmp.into());
        let _ = DeleteObject(mask_bmp.into());
    }
    icon
}
