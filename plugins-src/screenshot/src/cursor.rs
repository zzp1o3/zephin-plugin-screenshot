//! 录屏鼠标指针：读取当前系统光标位图与位置，并把它合成到采样的 RGBA 帧上。
//!
//! xcap 抓屏不包含硬件光标层，这里用 `GetCursorInfo` / `GetIconInfo` 解析 .cur/.ani
//! 的彩色位图与掩码（兼容无 alpha 的旧式光标与单色光标），按光标像素坐标覆盖到帧缓冲。

#[cfg(windows)]
pub struct CursorFrame {
    /// 光标图像左上角的屏幕物理坐标（已减去热点）
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
    /// 预乘前的直通 RGBA
    pub rgba: Vec<u8>,
}

#[cfg(windows)]
fn bitmap_size(hbm: windows::Win32::Graphics::Gdi::HBITMAP) -> Option<(i32, i32)> {
    use windows::Win32::Graphics::Gdi::{BITMAP, GetObjectW, HGDIOBJ};
    if hbm.0.is_null() {
        return None;
    }
    let mut bm = BITMAP::default();
    let n = unsafe {
        GetObjectW(
            HGDIOBJ(hbm.0),
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut core::ffi::c_void),
        )
    };
    if n == 0 || bm.bmWidth <= 0 || bm.bmHeight <= 0 {
        return None;
    }
    Some((bm.bmWidth, bm.bmHeight))
}

/// 把位图读成自上而下的 32bpp BGRA（不保证 alpha 有意义）。
#[cfg(windows)]
fn get_dib_bgra(
    hbm: windows::Win32::Graphics::Gdi::HBITMAP,
    width: i32,
    height: i32,
) -> Option<Vec<u8>> {
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, GetDC, GetDIBits, ReleaseDC,
    };
    if width <= 0 || height <= 0 || width > 512 || height > 512 {
        return None;
    }
    unsafe {
        let hdc = GetDC(None);
        if hdc.0.is_null() {
            return None;
        }
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (width * height * 4) as usize];
        let lines = GetDIBits(
            hdc,
            hbm,
            0,
            height as u32,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        let _ = ReleaseDC(None, hdc);
        if lines == 0 {
            return None;
        }
        Some(buf)
    }
}

#[cfg(windows)]
pub fn capture_cursor() -> Option<CursorFrame> {
    use windows::Win32::Graphics::Gdi::{DeleteObject, HGDIOBJ};
    use windows::Win32::UI::WindowsAndMessaging::{
        CURSOR_SHOWING, CURSORINFO, GetCursorInfo, GetIconInfo, ICONINFO,
    };
    unsafe {
        let mut ci = CURSORINFO {
            cbSize: std::mem::size_of::<CURSORINFO>() as u32,
            ..Default::default()
        };
        if GetCursorInfo(&mut ci).is_err() {
            return None;
        }
        if (ci.flags.0 & CURSOR_SHOWING.0) == 0 || ci.hCursor.0.is_null() {
            return None;
        }
        let mut ii = ICONINFO::default();
        if GetIconInfo(ci.hCursor.into(), &mut ii).is_err() {
            return None;
        }
        let result = build_cursor(&ii, ci.ptScreenPos);
        if !ii.hbmMask.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmMask.0));
        }
        if !ii.hbmColor.0.is_null() {
            let _ = DeleteObject(HGDIOBJ(ii.hbmColor.0));
        }
        result
    }
}

#[cfg(windows)]
unsafe fn build_cursor(
    ii: &windows::Win32::UI::WindowsAndMessaging::ICONINFO,
    pt: windows::Win32::Foundation::POINT,
) -> Option<CursorFrame> {
    let hotspot_x = ii.xHotspot as i32;
    let hotspot_y = ii.yHotspot as i32;
    let mut rgba: Vec<u8>;
    let (w, h);

    if !ii.hbmColor.0.is_null() {
        let (cw, ch) = bitmap_size(ii.hbmColor)?;
        w = cw;
        h = ch;
        let color = get_dib_bgra(ii.hbmColor, w, h)?;
        let has_alpha = color.chunks_exact(4).any(|p| p[3] != 0);
        if has_alpha {
            rgba = vec![0u8; (w * h * 4) as usize];
            for (src, dst) in color.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
                // BGRA -> RGBA
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = src[3];
            }
        } else {
            // 旧式彩色光标：没有 alpha 通道，用 AND 掩码判断透明度（白色=透明）。
            let mask = if !ii.hbmMask.0.is_null() {
                get_dib_bgra(ii.hbmMask, w, h).unwrap_or_default()
            } else {
                Vec::new()
            };
            rgba = vec![0u8; (w * h * 4) as usize];
            for i in 0..(w * h) as usize {
                let transparent = mask
                    .get(i * 4)
                    .map(|&v| v > 127)
                    .unwrap_or(false);
                if transparent {
                    continue;
                }
                let s = &color[i * 4..i * 4 + 4];
                let d = &mut rgba[i * 4..i * 4 + 4];
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            }
        }
    } else if !ii.hbmMask.0.is_null() {
        // 单色光标：掩码位图高度为 2h，上半是 AND 掩码，下半是 XOR 掩码。
        let (mw, mh) = bitmap_size(ii.hbmMask)?;
        if mh < 2 {
            return None;
        }
        w = mw;
        h = mh / 2;
        let mask = get_dib_bgra(ii.hbmMask, w, mh)?;
        rgba = vec![0u8; (w * h * 4) as usize];
        let row = w as usize * 4;
        for y in 0..h as usize {
            for x in 0..w as usize {
                let and = mask.get(y * row + x * 4).copied().unwrap_or(0) > 127;
                let xor = mask
                    .get((y + h as usize) * row + x * 4)
                    .copied()
                    .unwrap_or(0)
                    > 127;
                let d = &mut rgba[(y * w as usize + x) * 4..(y * w as usize + x) * 4 + 4];
                if and && !xor {
                    continue; // 透明
                }
                let v = if xor { 255 } else { 0 };
                d[0] = v;
                d[1] = v;
                d[2] = v;
                d[3] = 255;
            }
        }
    } else {
        return None;
    }

    Some(CursorFrame {
        left: pt.x - hotspot_x,
        top: pt.y - hotspot_y,
        width: w,
        height: h,
        rgba,
    })
}

/// 把光标图像按源覆盖混合到帧缓冲（RGBA，左上角为 `origin_x/origin_y` 的屏幕物理坐标）。
pub fn composite(
    frame: &mut [u8],
    frame_w: u32,
    frame_h: u32,
    cursor: &CursorFrame,
    origin_x: i32,
    origin_y: i32,
) {
    let fw = frame_w as i32;
    let fh = frame_h as i32;
    let bx = cursor.left - origin_x;
    let by = cursor.top - origin_y;
    for cy in 0..cursor.height {
        let fy = by + cy;
        if fy < 0 || fy >= fh {
            continue;
        }
        for cx in 0..cursor.width {
            let fx = bx + cx;
            if fx < 0 || fx >= fw {
                continue;
            }
            let si = ((cy * cursor.width + cx) * 4) as usize;
            let a = cursor.rgba[si + 3];
            if a == 0 {
                continue;
            }
            let di = ((fy * fw + fx) * 4) as usize;
            if di + 3 >= frame.len() {
                continue;
            }
            let sa = a as u32;
            let inv = 255 - sa;
            for c in 0..3 {
                let s = cursor.rgba[si + c] as u32;
                let d = frame[di + c] as u32;
                frame[di + c] = ((s * sa + d * inv + 127) / 255) as u8;
            }
            frame[di + 3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_blends_straight_alpha() {
        let mut frame = vec![0u8, 0, 0, 255, 100, 100, 100, 255];
        let cur = CursorFrame {
            left: 1,
            top: 0,
            width: 1,
            height: 1,
            rgba: vec![255, 0, 0, 255],
        };
        composite(&mut frame, 2, 1, &cur, 0, 0);
        assert_eq!(&frame[4..8], &[255, 0, 0, 255]);
        assert_eq!(&frame[0..4], &[0, 0, 0, 255]);
    }

    #[test]
    fn composite_clips_outside_frame() {
        let mut frame = vec![10u8; 2 * 2 * 4];
        let cur = CursorFrame {
            left: -1,
            top: -1,
            width: 2,
            height: 2,
            rgba: [255u8, 0, 0, 255].repeat(4),
        };
        composite(&mut frame, 2, 2, &cur, 0, 0);
        // 只有右下角 (0,0) 落在画面内
        assert_eq!(&frame[0..4], &[255, 0, 0, 255]);
        assert_eq!(&frame[4..8], &[10, 10, 10, 10]);
    }
}
