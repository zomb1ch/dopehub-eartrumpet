//! Small Win32 helpers: process metadata, application icons (as PNG data URLs),
//! version strings, shell integration and work-area geometry.

#![cfg(windows)]

use base64::Engine;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;
use windows_sys::Win32::Foundation::{CloseHandle, HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleBitmap, CreateCompatibleDC, CreateRoundRectRgn, DeleteDC, DeleteObject, GetDC,
    GetDIBits, GetObjectW, ReleaseDC, SelectObject, SetStretchBltMode, SetWindowRgn, StretchBlt, BITMAP,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, COLORONCOLOR, DIB_RGB_COLORS, HGDIOBJ, SRCCOPY,
};
use windows_sys::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows_sys::Win32::UI::Shell::{SHDefExtractIconW, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetCursorPos, GetIconInfo, GetWindowRect, SetWindowDisplayAffinity,
    SystemParametersInfoW, HICON, ICONINFO, SPI_GETWORKAREA, SW_SHOWNORMAL,
};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// `OpenProcess` + `QueryFullProcessImageNameW`.
pub fn process_image_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(handle);
        if ok == 0 || len == 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

#[cfg(test)]
pub fn exe_name_from_pid(pid: u32) -> Option<String> {
    process_image_path(pid).and_then(|p| {
        Path::new(&p)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    })
}

/// Friendly name shown in the mixer: file description, then file stem, then
/// the executable name.
pub fn app_display_name(exe_name: &str, path: Option<&str>) -> String {
    if let Some(description) = path.and_then(file_description).filter(|d| !d.trim().is_empty()) {
        return description;
    }
    Path::new(exe_name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| exe_name.to_string())
}

pub fn file_description(path: &str) -> Option<String> {
    let path_w = wide(path);
    unsafe {
        let mut dummy = 0u32;
        let size = GetFileVersionInfoSizeW(path_w.as_ptr(), &mut dummy);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        if GetFileVersionInfoW(path_w.as_ptr(), 0, size, data.as_mut_ptr() as *mut c_void) == 0 {
            return None;
        }

        let mut translations: Vec<(u16, u16)> = Vec::new();
        let key = wide("\\VarFileInfo\\Translation");
        let mut ptr: *mut c_void = std::ptr::null_mut();
        let mut len: u32 = 0;
        if VerQueryValueW(
            data.as_ptr() as *const c_void,
            key.as_ptr(),
            &mut ptr,
            &mut len,
        ) != 0
            && len >= 4
            && !ptr.is_null()
        {
            let count = (len / 4) as usize;
            let pairs = std::slice::from_raw_parts(ptr as *const u16, count * 2);
            for pair in pairs.chunks_exact(2) {
                translations.push((pair[0], pair[1]));
            }
        }
        if translations.is_empty() {
            translations.push((0x0409, 0x04b0));
        }

        for (lang, codepage) in translations {
            let sub = format!(
                "\\StringFileInfo\\{lang:04x}{codepage:04x}\\FileDescription"
            );
            let sub_w = wide(&sub);
            let mut value_ptr: *mut c_void = std::ptr::null_mut();
            let mut value_len: u32 = 0;
            if VerQueryValueW(
                data.as_ptr() as *const c_void,
                sub_w.as_ptr(),
                &mut value_ptr,
                &mut value_len,
            ) != 0
                && !value_ptr.is_null()
                && value_len > 0
            {
                let slice = std::slice::from_raw_parts(value_ptr as *const u16, value_len as usize);
                let text = String::from_utf16_lossy(slice);
                let text = text.trim_end_matches('\0').trim().to_string();
                if !text.is_empty() {
                    return Some(text);
                }
            }
        }
    }
    None
}

/// An application icon in the two forms the original EarTrumpet+ interface
/// uses: a square PNG for the circular tile, and the tile background colour
/// derived from the icon's dominant colour (adjusted like AppIconView does).
pub struct ExtractedIcon {
    pub data_url: String,
    pub circle_bg: String,
}

/// Extracts the application icon ready for the web UI (which has no access to
/// local files). Transparent padding is cropped so the artwork fills the
/// circular tile, matching the original WPF control.
pub fn icon_for_path(path: &str) -> Option<ExtractedIcon> {
    let path_w = wide(path);
    let mut large: HICON = std::ptr::null_mut();
    let mut small: HICON = std::ptr::null_mut();
    let hr = unsafe { SHDefExtractIconW(path_w.as_ptr(), 0, 0, &mut large, &mut small, 32) };
    if hr < 0 {
        if !small.is_null() {
            unsafe { DestroyIcon(small) };
        }
        if !large.is_null() {
            unsafe { DestroyIcon(large) };
        }
        return None;
    }
    let icon = if !large.is_null() { large } else { small };
    let result = if icon.is_null() {
        None
    } else {
        icon_to_png(icon).map(|(png, circle_bg)| ExtractedIcon {
            data_url: format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(png)
            ),
            circle_bg,
        })
    };
    unsafe {
        if !large.is_null() {
            DestroyIcon(large);
        }
        if !small.is_null() {
            DestroyIcon(small);
        }
    }
    result
}

fn icon_to_png(icon: HICON) -> Option<(Vec<u8>, String)> {
    unsafe {
        let mut info: ICONINFO = std::mem::zeroed();
        if GetIconInfo(icon, &mut info) == 0 {
            return None;
        }
        if info.hbmColor.is_null() {
            if !info.hbmMask.is_null() {
                DeleteObject(info.hbmMask as HGDIOBJ);
            }
            return None;
        }

        let mut bitmap: BITMAP = std::mem::zeroed();
        if GetObjectW(
            info.hbmColor,
            std::mem::size_of::<BITMAP>() as i32,
            &mut bitmap as *mut BITMAP as *mut c_void,
        ) == 0
            || bitmap.bmWidth <= 0
            || bitmap.bmHeight <= 0
        {
            DeleteObject(info.hbmColor as HGDIOBJ);
            if !info.hbmMask.is_null() {
                DeleteObject(info.hbmMask as HGDIOBJ);
            }
            return None;
        }
        let width = bitmap.bmWidth;
        let height = bitmap.bmHeight;
        let dc = CreateCompatibleDC(std::ptr::null_mut());
        let mut result = None;
        if !dc.is_null() {
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                biSizeImage: 0,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            };
            let mut pixels = vec![0u8; (width as usize) * (height as usize) * 4];
            let old = SelectObject(dc, info.hbmColor as HGDIOBJ);
            let lines = GetDIBits(
                dc,
                info.hbmColor,
                0,
                height as u32,
                pixels.as_mut_ptr() as *mut c_void,
                &mut bmi,
                DIB_RGB_COLORS,
            );
            if old != std::ptr::null_mut() {
                SelectObject(dc, old);
            }
            if lines != 0 {
                // 32-bit DIB is BGRA with premultiplied alpha; PNG wants straight RGBA.
                let has_alpha = pixels.chunks_exact(4).any(|p| p[3] != 0);
                let mut rgba = vec![0u8; pixels.len()];
                for (i, px) in pixels.chunks_exact(4).enumerate() {
                    let (b, g, r, a) = (px[0] as u32, px[1] as u32, px[2] as u32, px[3] as u32);
                    let (r, g, b) = if has_alpha && a > 0 && a < 255 {
                        (
                            ((r * 255 + a / 2) / a).min(255),
                            ((g * 255 + a / 2) / a).min(255),
                            ((b * 255 + a / 2) / a).min(255),
                        )
                    } else if !has_alpha {
                        (r, g, b)
                    } else {
                        (r, g, b)
                    };
                    let a = if has_alpha { a } else { 255 };
                    rgba[i * 4] = r as u8;
                    rgba[i * 4 + 1] = g as u8;
                    rgba[i * 4 + 2] = b as u8;
                    rgba[i * 4 + 3] = a as u8;
                }
                let circle_bg = circle_color(&rgba);
                let (cropped, cw, ch) = crop_to_content(&rgba, width as u32, height as u32);
                result = Some((
                    encode_png(cw, ch, &cropped),
                    circle_bg,
                ));
            }
            DeleteDC(dc);
        }
        DeleteObject(info.hbmColor as HGDIOBJ);
        if !info.hbmMask.is_null() {
            DeleteObject(info.hbmMask as HGDIOBJ);
        }
        result
    }
}

/// Average colour of the opaque pixels, adjusted with the same rules as the
/// original AppIconView.GetCircleColor.
fn circle_color(rgba: &[u8]) -> String {
    let total = rgba.len() / 4;
    if total == 0 {
        return "#0078D7".to_string();
    }
    let mut covered = 0usize;
    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    let mut sum_a = 0u64;
    for px in rgba.chunks_exact(4) {
        let a = px[3] as u64;
        if a > 24 {
            covered += 1;
            sum_r += px[0] as u64 * a;
            sum_g += px[1] as u64 * a;
            sum_b += px[2] as u64 * a;
            sum_a += a;
        }
    }
    if sum_a == 0 {
        return "#0078D7".to_string();
    }
    let r = (sum_r / sum_a) as f64;
    let g = (sum_g / sum_a) as f64;
    let b = (sum_b / sum_a) as f64;
    let coverage = covered as f64 / total as f64;
    let luminance = (0.2126 * r + 0.7152 * g + 0.0722 * b) / 255.0;
    let (mut out_r, mut out_g, mut out_b) = (r, g, b);
    if coverage < 0.9 {
        let (target, amount) = if luminance > 0.78 {
            ((0.0, 0.0, 0.0), 0.28)
        } else if luminance < 0.18 {
            ((255.0, 255.0, 255.0), 0.28)
        } else if luminance > 0.5 {
            ((0.0, 0.0, 0.0), 0.12)
        } else {
            ((255.0, 255.0, 255.0), 0.12)
        };
        out_r = r + (target.0 - r) * amount;
        out_g = g + (target.1 - g) * amount;
        out_b = b + (target.2 - b) * amount;
    }
    format!(
        "#{:02X}{:02X}{:02X}",
        out_r.round().clamp(0.0, 255.0) as u8,
        out_g.round().clamp(0.0, 255.0) as u8,
        out_b.round().clamp(0.0, 255.0) as u8
    )
}

/// Crops fully transparent padding around the artwork.
fn crop_to_content(rgba: &[u8], width: u32, height: u32) -> (Vec<u8>, u32, u32) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || rgba.len() < w * h * 4 {
        return (rgba.to_vec(), width, height);
    }
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (w, h, 0usize, 0usize);
    let mut found = false;
    for y in 0..h {
        for x in 0..w {
            if rgba[(y * w + x) * 4 + 3] > 8 {
                found = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if !found || (min_x == 0 && min_y == 0 && max_x + 1 == w && max_y + 1 == h) {
        return (rgba.to_vec(), width, height);
    }
    let cw = max_x - min_x + 1;
    let ch = max_y - min_y + 1;
    let mut out = vec![0u8; cw * ch * 4];
    for y in 0..ch {
        let src = ((min_y + y) * w + min_x) * 4;
        out[y * cw * 4..(y + 1) * cw * 4].copy_from_slice(&rgba[src..src + cw * 4]);
    }
    (out, cw as u32, ch as u32)
}

/// Minimal PNG encoder using stored (uncompressed) deflate blocks. Icons are
/// tiny, so this avoids pulling a compression crate into the module.
fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let row = (width as usize) * 4;
    let mut raw = Vec::with_capacity((row + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0u8); // filter: None
        raw.extend_from_slice(&rgba[y * row..(y + 1) * row]);
    }

    let mut zlib = vec![0x78u8, 0x01u8];
    let mut pos = 0usize;
    while pos < raw.len() {
        let chunk = (raw.len() - pos).min(65_535);
        let last = pos + chunk == raw.len();
        zlib.push(if last { 1 } else { 0 });
        zlib.extend_from_slice(&(chunk as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(chunk as u16)).to_le_bytes());
        zlib.extend_from_slice(&raw[pos..pos + chunk]);
        pos += chunk;
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8-bit RGBA
    push_chunk(&mut out, b"IHDR", &ihdr);
    push_chunk(&mut out, b"IDAT", &zlib);
    push_chunk(&mut out, b"IEND", &[]);
    out
}

fn push_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                0xedb8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for &byte in data {
        a = (a + byte as u32) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

/// Windows system accent colour (`SystemAccent` in EarTrumpet terms), read
/// from the same DWM registry value the shell uses. Stored as 0xAABBGGRR.
pub fn system_accent_hex() -> String {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let key = wide("Software\\Microsoft\\Windows\\DWM");
    let value_name = wide("AccentColor");
    let mut value: u32 = 0;
    let mut size: u32 = 4;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value_name.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut value as *mut u32 as *mut c_void,
            &mut size,
        )
    };
    if status == 0 && value != 0 {
        let r = value & 0xff;
        let g = (value >> 8) & 0xff;
        let b = (value >> 16) & 0xff;
        format!("#{r:02X}{g:02X}{b:02X}")
    } else {
        "#0078D7".to_string()
    }
}

/// Clips the window to a rounded rectangle. The original EarTrumpet+ uses
/// layered windows with a 39px (flyout) or 32px (settings, welcome) clip; a
/// window region gives the same shape without relying on transparency.
pub fn set_rounded_region(hwnd: isize, radius: i32) {
    if hwnd == 0 {
        return;
    }
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        if GetWindowRect(hwnd as HWND, &mut rect) == 0 {
            return;
        }
    }
    let width = rect.right - rect.left;
    let height = rect.bottom - rect.top;
    if width <= 0 || height <= 0 {
        return;
    }
    let radius = radius.max(0).min(width / 2).min(height / 2);
    unsafe {
        let region = CreateRoundRectRgn(0, 0, width + 1, height + 1, radius * 2, radius * 2);
        if region.is_null() {
            return;
        }
        let ok = SetWindowRgn(hwnd as HWND, region, 1);
        if ok == 0 {
            DeleteObject(region as HGDIOBJ);
        }
    }
}

/// Blurs the desktop behind the window (downsampled 4x) and returns it as a
/// PNG data URL. This is the Rust equivalent of AcrylicBackdropSurface: the
/// window is excluded from the capture for the duration of the GDI call, the
/// desktop behind it is captured, blurred and tinted by the UI.
pub fn capture_backdrop_data_url(hwnd: isize, scale: f64) -> Option<String> {
    const WDA_EXCLUDEFROMCAPTURE: u32 = 0x0000_0011;
    const WDA_NONE: u32 = 0;
    const DOWNSAMPLE: i32 = 4;

    unsafe {
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        if GetWindowRect(hwnd as HWND, &mut rect) == 0 {
            return None;
        }
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        if width < 8 || height < 8 {
            return None;
        }
        let small_w = ((width + DOWNSAMPLE - 1) / DOWNSAMPLE).max(1);
        let small_h = ((height + DOWNSAMPLE - 1) / DOWNSAMPLE).max(1);
        let blur_radius = (((18.0 * scale) / DOWNSAMPLE as f64).round() as i32).max(2) as usize;

        let excluded = SetWindowDisplayAffinity(hwnd as HWND, WDA_EXCLUDEFROMCAPTURE) != 0;
        if !excluded {
            // Without capture exclusion the screenshot would contain the
            // window itself. Fall back to the solid theme colour instead.
            return None;
        }
        let result = (|| -> Option<String> {
            let screen_dc = GetDC(std::ptr::null_mut());
            if screen_dc.is_null() {
                return None;
            }
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_null() {
                ReleaseDC(std::ptr::null_mut(), screen_dc);
                return None;
            }
            let bitmap = CreateCompatibleBitmap(screen_dc, small_w, small_h);
            if bitmap.is_null() {
                DeleteDC(mem_dc);
                ReleaseDC(std::ptr::null_mut(), screen_dc);
                return None;
            }
            let old = SelectObject(mem_dc, bitmap as HGDIOBJ);
            SetStretchBltMode(mem_dc, COLORONCOLOR);
            let blt = StretchBlt(
                mem_dc,
                0,
                0,
                small_w,
                small_h,
                screen_dc,
                rect.left,
                rect.top,
                width,
                height,
                SRCCOPY,
            );
            SelectObject(mem_dc, old);

            let mut data_url = None;
            if blt != 0 {
                let mut bmi: BITMAPINFO = std::mem::zeroed();
                bmi.bmiHeader = BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: small_w,
                    biHeight: -small_h,
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                };
                let mut pixels = vec![0u8; (small_w * small_h * 4) as usize];
                let lines = GetDIBits(
                    mem_dc,
                    bitmap,
                    0,
                    small_h as u32,
                    pixels.as_mut_ptr() as *mut c_void,
                    &mut bmi,
                    DIB_RGB_COLORS,
                );
                if lines != 0 {
                    let mut rgba = vec![0u8; pixels.len()];
                    for (index, px) in pixels.chunks_exact(4).enumerate() {
                        rgba[index * 4] = px[2];
                        rgba[index * 4 + 1] = px[1];
                        rgba[index * 4 + 2] = px[0];
                        rgba[index * 4 + 3] = 255;
                    }
                    box_blur_rgba(&mut rgba, small_w as usize, small_h as usize, blur_radius);
                    let png = encode_png(small_w as u32, small_h as u32, &rgba);
                    data_url = Some(format!(
                        "data:image/png;base64,{}",
                        base64::engine::general_purpose::STANDARD.encode(png)
                    ));
                }
            }
            DeleteObject(bitmap as HGDIOBJ);
            DeleteDC(mem_dc);
            ReleaseDC(std::ptr::null_mut(), screen_dc);
            data_url
        })();

        if excluded {
            SetWindowDisplayAffinity(hwnd as HWND, WDA_NONE);
        }
        result
    }
}

fn box_blur_rgba(buffer: &mut [u8], width: usize, height: usize, radius: usize) {
    if radius == 0 || width == 0 || height == 0 {
        return;
    }
    let mut horizontal = vec![0u8; buffer.len()];
    let r = radius as i32;
    for y in 0..height {
        for x in 0..width {
            let mut sum = [0u32; 3];
            let mut count = 0u32;
            for dx in -r..=r {
                let nx = (x as i32 + dx).clamp(0, width as i32 - 1) as usize;
                let index = (y * width + nx) * 4;
                for c in 0..3 {
                    sum[c] += buffer[index + c] as u32;
                }
                count += 1;
            }
            let out = (y * width + x) * 4;
            for c in 0..3 {
                horizontal[out + c] = (sum[c] / count) as u8;
            }
            horizontal[out + 3] = 255;
        }
    }
    for y in 0..height {
        for x in 0..width {
            let mut sum = [0u32; 3];
            let mut count = 0u32;
            for dy in -r..=r {
                let ny = (y as i32 + dy).clamp(0, height as i32 - 1) as usize;
                let index = (ny * width + x) * 4;
                for c in 0..3 {
                    sum[c] += horizontal[index + c] as u32;
                }
                count += 1;
            }
            let out = (y * width + x) * 4;
            for c in 0..3 {
                buffer[out + c] = (sum[c] / count) as u8;
            }
            buffer[out + 3] = 255;
        }
    }
}

pub fn process_parent_map() -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot.is_null() || snapshot == -1isize as _ {
            return map;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32ProcessID != 0 {
                    map.insert(entry.th32ProcessID, entry.th32ParentProcessID);
                }
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
    }
    map
}

pub fn is_russian_locale() -> bool {
    unsafe {
        let lang = windows_sys::Win32::Globalization::GetUserDefaultUILanguage();
        (lang & 0x3ff) == 0x419
    }
}

pub fn work_area() -> RECT {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            &mut rect as *mut RECT as *mut c_void,
            0,
        );
    }
    rect
}

/// Work area of the monitor nearest to the given physical point.
pub fn work_area_at(x: i32, y: i32) -> RECT {
    use windows_sys::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    unsafe {
        let monitor = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if !monitor.is_null() && GetMonitorInfoW(monitor, &mut info) != 0 {
            info.rcWork
        } else {
            work_area()
        }
    }
}

pub fn cursor_position() -> (i32, i32) {
    let mut point = POINT { x: 0, y: 0 };
    unsafe {
        GetCursorPos(&mut point);
    }
    (point.x, point.y)
}

pub fn shell_open(target: &str, args: Option<&str>) {
    let verb = wide("open");
    let file = wide(target);
    let params = args.map(wide);
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            params.as_ref().map(|p| p.as_ptr()).unwrap_or(std::ptr::null()),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

pub fn open_url(url: &str) {
    shell_open(url, None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_is_nul_terminated() {
        let w = wide("abc");
        assert_eq!(w, vec![97, 98, 99, 0]);
    }

    #[test]
    fn current_process_has_exe_name() {
        let pid = std::process::id();
        let name = exe_name_from_pid(pid).expect("own process name");
        assert!(name.to_lowercase().ends_with(".exe"));
        assert!(process_image_path(pid).is_some());
    }

    #[test]
    fn png_encoding_has_valid_signature_and_chunks() {
        let rgba = vec![255u8; 4 * 4 * 4];
        let png = encode_png(4, 4, &rgba);
        assert_eq!(&png[..8], &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        assert!(png.windows(4).any(|w| w == b"IHDR"));
        assert!(png.windows(4).any(|w| w == b"IDAT"));
        assert!(png.windows(4).any(|w| w == b"IEND"));
    }
}
