//! 系统图像剪贴板辅助，供无 `unsafe` 权限的宿主（如 Rune）复制网页截图。

use std::io;

/// 将渲染好的视口图像写入系统剪贴板（同时提供 PNG 与 DIB 位图以兼容各类粘贴目标）。
pub fn write_clipboard_image(png: &[u8], width: u32, height: u32, rgba: &[u8]) -> io::Result<()> {
    if png.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Empty PNG image",
        ));
    }
    let dib = encode_dib(width, height, rgba)?;
    write_platform_clipboard(png, &dib)
}

/// 将预乘 RGBA 像素缓冲编码为 32 位自底向上 `BITMAPINFOHEADER` + BGRA DIB 数据。
fn encode_dib(width: u32, height: u32, rgba: &[u8]) -> io::Result<Vec<u8>> {
    const HEADER_SIZE: usize = 40;
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .filter(|&n| n > 0)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid image dimensions"))?;
    let expected = pixel_count
        .checked_mul(4)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Image byte size overflow"))?;
    if rgba.len() != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "RGBA buffer length mismatch",
        ));
    }
    let image_bytes = u32::try_from(expected)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Image too large for DIB"))?;
    let width_i32 = i32::try_from(width)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Image width overflow"))?;
    let height_i32 = i32::try_from(height)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Image height overflow"))?;

    let mut out = Vec::with_capacity(HEADER_SIZE + expected);
    out.extend_from_slice(&(HEADER_SIZE as u32).to_le_bytes()); // biSize
    out.extend_from_slice(&width_i32.to_le_bytes()); // biWidth
    out.extend_from_slice(&height_i32.to_le_bytes()); // biHeight (positive = bottom-up)
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&image_bytes.to_le_bytes()); // biSizeImage
    out.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    out.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    let row_bytes = (width as usize) * 4;
    for y in (0..height as usize).rev() {
        let row = &rgba[y * row_bytes..(y + 1) * row_bytes];
        let (pixels, _) = row.as_chunks::<4>();
        for &[r, g, b, a] in pixels {
            let (r, g, b) = unpremultiply(r, g, b, a);
            out.extend_from_slice(&[b, g, r, a]);
        }
    }
    Ok(out)
}

fn unpremultiply(r: u8, g: u8, b: u8, a: u8) -> (u8, u8, u8) {
    match a {
        0 => (0, 0, 0),
        255 => (r, g, b),
        alpha => {
            let denom = u16::from(alpha);
            let half = denom / 2;
            let scale = |c: u8| ((u16::from(c) * 255 + half) / denom).min(255) as u8;
            (scale(r), scale(g), scale(b))
        }
    }
}

#[cfg(windows)]
fn write_platform_clipboard(png: &[u8], dib: &[u8]) -> io::Result<()> {
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::thread;
    use std::time::Duration;

    const CF_DIB: u32 = 8;
    const GMEM_MOVEABLE: u32 = 0x0002;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut c_void) -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(format: u32, mem: *mut c_void) -> *mut c_void;
        fn CloseClipboard() -> i32;
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(flags: u32, bytes: usize) -> *mut c_void;
        fn GlobalLock(mem: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(mem: *mut c_void) -> i32;
        fn GlobalFree(mem: *mut c_void) -> *mut c_void;
    }

    fn set_bytes(format: u32, bytes: &[u8]) -> io::Result<()> {
        // SAFETY: `GlobalAlloc` allocates a moveable global memory block of `bytes.len()` bytes;
        // we lock it, copy `bytes`, unlock it, and transfer ownership to Windows via
        // `SetClipboardData`, freeing it on any failure path.
        unsafe {
            let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let ptr = GlobalLock(handle);
            if ptr.is_null() {
                let err = io::Error::last_os_error();
                GlobalFree(handle);
                return Err(err);
            }
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
            GlobalUnlock(handle);
            if SetClipboardData(format, handle).is_null() {
                let err = io::Error::last_os_error();
                GlobalFree(handle);
                return Err(err);
            }
            Ok(())
        }
    }

    let mut opened = false;
    for attempt in 0..5 {
        // SAFETY: Passing NULL associates the open clipboard with the current task.
        if unsafe { OpenClipboard(null_mut()) } != 0 {
            opened = true;
            break;
        }
        if attempt < 4 {
            thread::sleep(Duration::from_millis(5));
        }
    }
    if !opened {
        return Err(io::Error::last_os_error());
    }

    struct ClipboardGuard;
    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            // SAFETY: Matches the successful `OpenClipboard` above.
            unsafe {
                CloseClipboard();
            }
        }
    }
    let _guard = ClipboardGuard;

    // SAFETY: Clipboard is currently open by this thread.
    if unsafe { EmptyClipboard() } == 0 {
        return Err(io::Error::last_os_error());
    }

    // 注册标准 `"PNG"` 剪贴板格式并写入无损 PNG；同时提供 `CF_DIB` 兼容传统应用。
    let png_name: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];
    // SAFETY: `png_name` is a valid NUL-terminated UTF-16 string.
    let png_format = unsafe { RegisterClipboardFormatW(png_name.as_ptr()) };
    if png_format != 0 {
        set_bytes(png_format, png)?;
    }
    set_bytes(CF_DIB, dib)?;
    Ok(())
}

#[cfg(not(windows))]
fn write_platform_clipboard(_png: &[u8], _dib: &[u8]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Image clipboard is not supported on this platform",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_dib_writes_bottom_up_bgra_with_valid_header() {
        // 2x2 image: top row [red, green], bottom row [blue, half-white premultiplied]
        let rgba = [
            255, 0, 0, 255, // (0, 0) red
            0, 255, 0, 255, // (1, 0) green
            0, 0, 255, 255, // (0, 1) blue
            64, 64, 64, 128, // (1, 1) premultiplied gray
        ];
        let dib = encode_dib(2, 2, &rgba).expect("valid dib");
        assert_eq!(dib.len(), 40 + 16);
        assert_eq!(u32::from_le_bytes(dib[0..4].try_into().expect("size")), 40);
        assert_eq!(i32::from_le_bytes(dib[4..8].try_into().expect("w")), 2);
        assert_eq!(i32::from_le_bytes(dib[8..12].try_into().expect("h")), 2);
        assert_eq!(u16::from_le_bytes(dib[14..16].try_into().expect("bpp")), 32);
        // Bottom row comes first in bottom-up DIB: (0,1)=blue -> BGRA [255,0,0,255]
        assert_eq!(&dib[40..44], &[255, 0, 0, 255]);
        // (1,1)=unpremultiplied gray (~128)
        assert_eq!(&dib[44..48], &[128, 128, 128, 128]);
        // Top row comes second: (0,0)=red -> BGRA [0,0,255,255], (1,0)=green -> [0,255,0,255]
        assert_eq!(&dib[48..52], &[0, 0, 255, 255]);
        assert_eq!(&dib[52..56], &[0, 255, 0, 255]);
    }

    #[test]
    fn encode_dib_rejects_mismatched_dimensions() {
        assert!(encode_dib(0, 2, &[]).is_err());
        assert!(encode_dib(2, 2, &[0; 12]).is_err());
    }
}
