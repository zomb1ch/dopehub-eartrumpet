//! Small Win32 helpers: process metadata, application icons (as PNG data URLs),
//! version strings, shell integration and work-area geometry.

#![cfg(windows)]

use base64::Engine;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::Path;
use windows_sys::Win32::Foundation::{CloseHandle, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, SelectObject, BITMAP,
    BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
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
    DestroyIcon, GetCursorPos, GetIconInfo, SystemParametersInfoW, HICON, ICONINFO,
    SPI_GETWORKAREA, SW_SHOWNORMAL,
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

/// Extracts the application icon as a `data:image/png;base64,...` URL, ready
/// to be used in the web UI (which has no access to local files).
pub fn icon_data_url(path: &str) -> Option<String> {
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
        icon_to_png(icon).map(|png| {
            format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(png)
            )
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

fn icon_to_png(icon: HICON) -> Option<Vec<u8>> {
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
                result = Some(encode_png(width as u32, height as u32, &rgba));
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
