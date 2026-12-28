//! Win32 notification-area icon, its context menu, and global hotkeys.
//!
//! A message-only-ish hidden window receives the tray callback, `WM_HOTKEY`
//! and the `TaskbarCreated` broadcast; it forwards everything to the tao event
//! loop through an `EventLoopProxy`.

#![cfg(windows)]

use crate::audio::UiSnapshot;
use crate::settings::Hotkeys;
use crate::sys::wide;
use crate::UserEvent;
use std::ffi::c_void;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tao::event_loop::EventLoopProxy;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, MOD_NOREPEAT,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
    GetCursorPos, LoadIconW, LoadImageW, PostMessageW, RegisterClassW, RegisterWindowMessageW,
    SetForegroundWindow, TrackPopupMenuEx, UnregisterClassW, WNDCLASSW, IMAGE_ICON, LR_LOADFROMFILE,
    MF_CHECKED, MF_SEPARATOR, MF_STRING, TPM_RETURNCMD, TPM_RIGHTBUTTON, WM_APP, WM_CONTEXTMENU,
    WM_HOTKEY, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONUP, WM_MOUSEWHEEL, WM_NULL, WM_RBUTTONUP,
};

const WM_TRAY: u32 = WM_APP + 1;
const TRAY_UID: u32 = 1;

const HK_FLYOUT: i32 = 1;
const HK_SETTINGS: i32 = 2;
const HK_VOLUME_UP: i32 = 3;
const HK_VOLUME_DOWN: i32 = 4;
const HK_OPEN_MIXER: i32 = 5;

const CMD_OPEN_FLYOUT: u32 = 1;
const CMD_SETTINGS: u32 = 2;
const CMD_EXIT: u32 = 3;
const CMD_SOUND_SETTINGS: u32 = 4;
const CMD_LEGACY_MIXER: u32 = 5;
const CMD_APPS_VOLUME: u32 = 6;
const CMD_DEVICE_BASE: u32 = 100;

struct DeviceMenu {
    id: String,
    name: String,
    is_default: bool,
}

struct Shared {
    hwnd: isize,
    proxy: EventLoopProxy<UserEvent>,
    devices: Vec<DeviceMenu>,
    locale_ru: bool,
    icon: isize,
    taskbar_created: u32,
    instance: isize,
}

static SHARED: OnceLock<Mutex<Shared>> = OnceLock::new();
static LAST_TRAY_DOWN: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn shared() -> Option<std::sync::MutexGuard<'static, Shared>> {
    SHARED.get().and_then(|m| m.lock().ok())
}

fn notify_data(hwnd: isize, icon: isize, tip: &str) -> NOTIFYICONDATAW {
    let mut data: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    data.hWnd = hwnd as HWND;
    data.uID = TRAY_UID;
    data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = icon as *mut c_void;
    let text: Vec<u16> = tip.encode_utf16().take(127).collect();
    for (slot, ch) in data.szTip.iter_mut().zip(text) {
        *slot = ch;
    }
    data
}

fn add_icon(hwnd: isize, icon: isize, tip: &str) {
    let data = notify_data(hwnd, icon, tip);
    unsafe {
        Shell_NotifyIconW(NIM_ADD, &data);
    }
}

pub fn init(
    proxy: EventLoopProxy<UserEvent>,
    icon_path: Option<&Path>,
    locale_ru: bool,
) -> Result<isize, String> {
    unsafe {
        let instance = GetModuleHandleW(std::ptr::null());
        if instance.is_null() {
            return Err("GetModuleHandleW failed".to_string());
        }
        let class_name = wide("EarTrumpetTrayHost");
        let window_name = wide("EarTrumpetTrayHost");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            window_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            return Err("CreateWindowExW for tray host failed".to_string());
        }

        let icon = match icon_path {
            Some(path) if path.exists() => {
                let path_w = wide(&path.to_string_lossy());
                LoadImageW(
                    instance,
                    path_w.as_ptr(),
                    IMAGE_ICON,
                    32,
                    32,
                    LR_LOADFROMFILE,
                ) as isize
            }
            _ => 0,
        };
        let icon = if icon == 0 {
            LoadIconW(std::ptr::null_mut(), 32512 as *const u16) as isize
        } else {
            icon
        };

        let taskbar_created_msg = wide("TaskbarCreated");
        let taskbar_created = RegisterWindowMessageW(taskbar_created_msg.as_ptr());

        let _ = SHARED.set(Mutex::new(Shared {
            hwnd: hwnd as isize,
            proxy,
            devices: Vec::new(),
            locale_ru,
            icon,
            taskbar_created,
            instance: instance as isize,
        }));
        let _ = LAST_TRAY_DOWN.set(Mutex::new(None));

        add_icon(hwnd as isize, icon, "EarTrumpet+");
        Ok(hwnd as isize)
    }
}

pub fn update(snapshot: &UiSnapshot, locale_ru: bool) {
    let Some(mut state) = shared() else {
        return;
    };
    state.locale_ru = locale_ru;
    state.devices = snapshot
        .devices
        .iter()
        .map(|device| DeviceMenu {
            id: device.id.clone(),
            name: device.name.clone(),
            is_default: device.is_default,
        })
        .collect();

    let tip = match snapshot
        .devices
        .iter()
        .find(|device| device.is_default)
    {
        Some(device) => {
            if locale_ru {
                format!("EarTrumpet+ — {} · {}%", device.name, device.volume)
            } else {
                format!("EarTrumpet+ — {} · {}%", device.name, device.volume)
            }
        }
        None => "EarTrumpet+".to_string(),
    };
    let hwnd = state.hwnd;
    let icon = state.icon;
    let data = notify_data(hwnd, icon, &tip);
    unsafe {
        Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

pub fn remove() {
    if let Some(state) = shared() {
        let data = notify_data(state.hwnd, state.icon, "");
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &data);
        }
    }
}

pub fn destroy() {
    if let Some(state) = shared() {
        unsafe {
            if state.icon != 0 {
                DestroyIcon(state.icon as *mut c_void);
            }
            if state.hwnd != 0 {
                let class_name = wide("EarTrumpetTrayHost");
                UnregisterClassW(class_name.as_ptr(), state.instance as isize as *mut c_void);
            }
        }
    }
}

pub fn register_hotkeys(hotkeys: &Hotkeys) -> Result<(), String> {
    let Some(state) = shared() else {
        return Err("tray not initialized".to_string());
    };
    let hwnd = state.hwnd as HWND;
    let all_ids = [
        HK_FLYOUT,
        HK_SETTINGS,
        HK_VOLUME_UP,
        HK_VOLUME_DOWN,
        HK_OPEN_MIXER,
    ];
    unsafe {
        for id in all_ids {
            UnregisterHotKey(hwnd, id);
        }
        let entries: [(i32, &crate::settings::Hotkey); 5] = [
            (HK_FLYOUT, &hotkeys.open_flyout),
            (HK_OPEN_MIXER, &hotkeys.open_mixer),
            (HK_SETTINGS, &hotkeys.open_settings),
            (HK_VOLUME_UP, &hotkeys.volume_up),
            (HK_VOLUME_DOWN, &hotkeys.volume_down),
        ];
        for (id, hotkey) in entries {
            if !hotkey.is_set() {
                continue;
            }
            let ok = RegisterHotKey(
                hwnd,
                id,
                hotkey.modifiers() | MOD_NOREPEAT,
                hotkey.vk,
            );
            if ok == 0 {
                for other in all_ids {
                    UnregisterHotKey(hwnd, other);
                }
                return Err(hotkey.label());
            }
        }
    }
    Ok(())
}

/// True if the user interacted with the tray icon within `window_ms`. The
/// flyout ignores focus loss caused by the click on the tray itself.
pub fn recent_interaction(window_ms: u64) -> bool {
    LAST_TRAY_DOWN
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|guard| *guard)
        .map_or(false, |at| at.elapsed().as_millis() < window_ms as u128)
}

fn mark_interaction() {
    if let Some(mutex) = LAST_TRAY_DOWN.get() {
        if let Ok(mut guard) = mutex.lock() {
            *guard = Some(Instant::now());
        }
    }
}

fn send_action(action: crate::TrayAction) {
    if let Some(state) = shared() {
        let _ = state.proxy.send_event(UserEvent::Tray(action));
    }
}

unsafe fn show_context_menu(hwnd: HWND) {
    let (devices, locale_ru) = match shared() {
        Some(state) => (
            state
                .devices
                .iter()
                .map(|d| (d.id.clone(), d.name.clone(), d.is_default))
                .collect::<Vec<_>>(),
            state.locale_ru,
        ),
        None => (Vec::new(), true),
    };

    let ru = locale_ru;
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let mut commands: Vec<(u32, Option<String>)> = Vec::new();
    if devices.is_empty() {
        let text = wide(if ru { "Нет устройств воспроизведения" } else { "No playback devices" });
        AppendMenuW(menu, MF_STRING | 0x1, 0, text.as_ptr()); // disabled
    } else {
        for (index, (id, name, is_default)) in devices.iter().enumerate() {
            let flags = MF_STRING | if *is_default { MF_CHECKED } else { 0 };
            let text = wide(&name.replace('&', "&&"));
            let command = CMD_DEVICE_BASE + index as u32;
            commands.push((command, Some(id.clone())));
            AppendMenuW(menu, flags, command as usize, text.as_ptr());
        }
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let items: [(&str, &str, u32); 3] = if ru {
        [
            ("Параметры звука Windows", "sound", CMD_SOUND_SETTINGS),
            ("Микшер громкости", "mixer", CMD_LEGACY_MIXER),
            ("Громкость приложений", "apps", CMD_APPS_VOLUME),
        ]
    } else {
        [
            ("Windows sound settings", "sound", CMD_SOUND_SETTINGS),
            ("Volume mixer", "mixer", CMD_LEGACY_MIXER),
            ("App volume settings", "apps", CMD_APPS_VOLUME),
        ]
    };
    for (label, _, command) in items {
        let text = wide(label);
        AppendMenuW(menu, MF_STRING, command as usize, text.as_ptr());
    }
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    let tail: [(&str, u32); 3] = if ru {
        [
            ("Открыть EarTrumpet+", CMD_OPEN_FLYOUT),
            ("Параметры EarTrumpet+", CMD_SETTINGS),
            ("Выход", CMD_EXIT),
        ]
    } else {
        [
            ("Open EarTrumpet+", CMD_OPEN_FLYOUT),
            ("EarTrumpet+ settings", CMD_SETTINGS),
            ("Exit", CMD_EXIT),
        ]
    };
    for (label, command) in tail {
        let text = wide(label);
        AppendMenuW(menu, MF_STRING, command as usize, text.as_ptr());
    }

    let mut point = POINT { x: 0, y: 0 };
    GetCursorPos(&mut point);
    SetForegroundWindow(hwnd);
    let command = TrackPopupMenuEx(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        point.x,
        point.y,
        hwnd,
        std::ptr::null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);

    if command == 0 {
        return;
    }
    let command = command as u32;
    match command {
        CMD_OPEN_FLYOUT => send_action(crate::TrayAction::ToggleFlyout),
        CMD_SETTINGS => send_action(crate::TrayAction::OpenSettings),
        CMD_EXIT => send_action(crate::TrayAction::Exit),
        CMD_SOUND_SETTINGS => send_action(crate::TrayAction::OpenSoundSettings),
        CMD_LEGACY_MIXER => send_action(crate::TrayAction::OpenLegacyMixer),
        CMD_APPS_VOLUME => send_action(crate::TrayAction::OpenAppsVolume),
        other if other >= CMD_DEVICE_BASE => {
            if let Some((_, Some(device_id))) = commands
                .iter()
                .find(|(cmd, _)| *cmd == other)
            {
                send_action(crate::TrayAction::SetDefaultDevice(device_id.clone()));
            }
        }
        _ => {}
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(state) = shared() {
        if state.taskbar_created != 0 && msg == state.taskbar_created {
            let data = notify_data(state.hwnd, state.icon, "EarTrumpet+");
            Shell_NotifyIconW(NIM_ADD, &data);
            return 1;
        }
    }

    match msg {
        WM_TRAY => {
            let notification = (lparam & 0xFFFF) as u32;
            match notification {
                WM_LBUTTONDOWN | WM_RBUTTONDOWN_PLACEHOLDER => {
                    mark_interaction();
                    0
                }
                WM_LBUTTONUP => {
                    mark_interaction();
                    send_action(crate::TrayAction::ToggleFlyout);
                    0
                }
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    mark_interaction();
                    show_context_menu(hwnd);
                    0
                }
                WM_MBUTTONUP => {
                    mark_interaction();
                    send_action(crate::TrayAction::ToggleMute);
                    0
                }
                WM_MOUSEWHEEL => {
                    let delta = ((wparam >> 16) & 0xFFFF) as i16;
                    let steps = delta / 120;
                    if steps != 0 {
                        send_action(crate::TrayAction::AdjustVolume(steps as i32 * 2));
                    }
                    0
                }
                _ => 0,
            }
        }
        WM_HOTKEY => {
            let id = wparam as u32;
            if let Some(state) = shared() {
                let _ = state.proxy.send_event(UserEvent::Hotkey(id));
            }
            0
        }
        // Second instance asking the first one to show its window.
        msg if msg == WM_APP + 2 => {
            mark_interaction();
            send_action(crate::TrayAction::ToggleFlyout);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// Alias so the match arm above reads clearly; WM_RBUTTONDOWN is not exported
// under every feature set, but its value is stable.
const WM_RBUTTONDOWN_PLACEHOLDER: u32 = 0x0204;
