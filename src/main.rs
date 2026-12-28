//! EarTrumpet+ — per-application volume mixer for Windows, reimplemented in
//! Rust and packaged as a DopeHub program module.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#![allow(non_snake_case, non_camel_case_types)]

mod audio;
mod boost;
mod boost_core;
mod settings;
mod sys;
mod tray;

use audio::{Command, UiSnapshot};
use serde_json::{json, Value};
use settings::{Hotkeys, Settings};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Sender};
use std::time::{Duration, Instant};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::windows::WindowExtWindows;
use tao::window::WindowBuilder;
use wry::WebViewBuilder;

const UI_TEMPLATE: &str = include_str!("../ui/index.html");
const APP_TITLE: &str = "EarTrumpet+";

// ---------------------------------------------------------------------------
// Events posted to the tao event loop
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum TrayAction {
    ToggleFlyout,
    OpenSettings,
    Exit,
    ToggleMute,
    AdjustVolume(i32),
    OpenSoundSettings,
    OpenLegacyMixer,
    OpenAppsVolume,
    SetDefaultDevice(String),
}

pub enum UserEvent {
    State(Box<UiSnapshot>),
    Tray(TrayAction),
    Hotkey(u32),
    Toast(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum View {
    Flyout,
    Settings,
    Welcome,
}

impl View {
    fn as_str(self) -> &'static str {
        match self {
            View::Flyout => "flyout",
            View::Settings => "settings",
            View::Welcome => "welcome",
        }
    }

    fn initial_size(self) -> (f32, f32) {
        match self {
            View::Flyout => (360.0, 520.0),
            View::Settings => (880.0, 500.0),
            View::Welcome => (880.0, 580.0),
        }
    }
}

// ---------------------------------------------------------------------------
// Application state
// ---------------------------------------------------------------------------

struct AppState {
    window: tao::window::Window,
    webview: Option<wry::WebView>,
    view: View,
    visible: bool,
    hotkeys: Hotkeys,
    snapshot: Option<UiSnapshot>,
    cmd_tx: Sender<Command>,
    worker: Option<std::thread::JoinHandle<()>>,
    welcome_handled: bool,
    last_shown: Instant,
    locale_ru: bool,
    should_exit: bool,
    shut_down: bool,
    current_size: (f32, f32),
    welcome_gif: String,
}

impl AppState {
    fn send_ui(&self, payload: Value) {
        if let Some(webview) = &self.webview {
            if let Ok(json) = serde_json::to_string(&payload) {
                let _ = webview
                    .evaluate_script(&format!("window.__etEvent && window.__etEvent({json});"));
            }
        }
    }

    fn toast(&self, message: &str) {
        self.send_ui(json!({"type": "toast", "message": message}));
    }

    fn push_state(&self) {
        if let Some(snapshot) = &self.snapshot {
            self.send_ui(json!({
                "type": "state",
                "state": snapshot,
                "locale": if self.locale_ru { "ru" } else { "en" }
            }));
        }
    }

    fn hide_window(&mut self) {
        self.window.set_visible(false);
        self.visible = false;
    }

    /// Clips the window to the same rounded shapes as the original WPF app:
    /// 39px for the flyout, 32px for the settings and welcome windows.
    fn apply_window_region(&self) {
        let scale = self.window.scale_factor();
        let radius = match self.view {
            View::Flyout => 39.0,
            View::Settings | View::Welcome => 32.0,
        };
        sys::set_rounded_region(
            self.window.hwnd(),
            (radius * scale).round() as i32,
        );
    }

    /// Captures and blurs the desktop behind the window so the glass surfaces
    /// show the real wallpaper, like AcrylicBackdropSurface in the C# version.
    fn refresh_backdrop(&self) {
        let scale = self.window.scale_factor();
        if let Some(data) = sys::capture_backdrop_data_url(self.window.hwnd(), scale) {
            self.send_ui(json!({"type": "backdrop", "data": data}));
        }
    }

    fn position_window(&self, logical_width: f32, logical_height: f32) {
        let scale = self.window.scale_factor();
        let width = (logical_width as f64 * scale).ceil() as i32;
        let height = (logical_height as f64 * scale).ceil() as i32;
        let (cursor_x, cursor_y) = sys::cursor_position();
        let work = sys::work_area_at(cursor_x, cursor_y);
        let (x, y) = match self.view {
            View::Flyout => (
                work.right - width - (12.0 * scale) as i32,
                work.bottom - height - (12.0 * scale) as i32,
            ),
            _ => (
                work.left + (work.right - work.left - width) / 2,
                work.top + (work.bottom - work.top - height) / 2,
            ),
        };
        self.window.set_outer_position(PhysicalPosition::new(
            x.max(work.left),
            y.max(work.top),
        ));
    }

    fn show_view(&mut self, view: View) {
        self.view = view;
        let (width, height) = view.initial_size();
        self.send_ui(json!({"type": "view", "view": view.as_str()}));
        let _ = self.window.set_skip_taskbar(view == View::Flyout);
        self.window.set_always_on_top(view == View::Flyout);
        self.window.set_inner_size(LogicalSize::new(width, height));
        self.position_window(width, height);
        self.current_size = (width, height);
        self.apply_window_region();
        self.window.set_visible(true);
        self.window.set_focus();
        self.visible = true;
        self.last_shown = Instant::now();
        self.push_state();
        self.refresh_backdrop();
    }

    fn toggle_flyout(&mut self) {
        if self.visible && self.view == View::Flyout {
            self.hide_window();
        } else {
            self.show_view(View::Flyout);
        }
    }

    fn toggle_settings(&mut self) {
        if self.visible && self.view == View::Settings {
            self.hide_window();
        } else {
            self.show_view(View::Settings);
        }
    }

    fn cycle_device(&self, offset: i32) {
        let Some(snapshot) = &self.snapshot else {
            return;
        };
        if snapshot.devices.len() < 2 {
            return;
        }
        let mut sorted: Vec<&audio::DeviceState> = snapshot.devices.iter().collect();
        sorted.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        let current = sorted
            .iter()
            .position(|device| device.is_default)
            .unwrap_or(0);
        let next = (current as i32 + offset).rem_euclid(sorted.len() as i32) as usize;
        let _ = self.cmd_tx.send(Command::SetDefaultDevice {
            device_id: sorted[next].id.clone(),
        });
    }

    fn apply_hotkeys(&mut self, candidate: Hotkeys, changed: bool, error_prefix: &str) {
        let previous = self.hotkeys.clone();
        match tray::register_hotkeys(&candidate) {
            Ok(()) => {
                self.hotkeys = candidate.clone();
                let _ = self.cmd_tx.send(Command::SetHotkeys {
                    hotkeys: candidate,
                });
                if changed {
                    self.snapshot
                        .as_mut()
                        .map(|snapshot| snapshot.hotkeys = self.hotkeys.clone());
                    self.push_state();
                }
            }
            Err(label) => {
                let _ = tray::register_hotkeys(&previous);
                let message = if label.is_empty() {
                    error_prefix.to_string()
                } else {
                    format!("{error_prefix}: {label}")
                };
                self.toast(&message);
            }
        }
    }

    fn handle_ui_message(&mut self, text: &str) {
        let Ok(message) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let command = message.get("cmd").and_then(Value::as_str).unwrap_or("");
        let ru = self.locale_ru;
        match command {
            "resize" => {
                if !self.visible {
                    return;
                }
                let height = message.get("height").and_then(Value::as_f64).unwrap_or(520.0) as f32;
                let (width, height) = match self.view {
                    View::Flyout => {
                        let (cursor_x, cursor_y) = sys::cursor_position();
                        let work = sys::work_area_at(cursor_x, cursor_y);
                        let scale = self.window.scale_factor();
                        let max_height =
                            (((work.bottom - work.top) as f64 / scale) as f32 - 32.0).max(200.0);
                        (360.0, height.clamp(200.0, max_height.min(680.0)))
                    }
                    View::Settings => (880.0, 500.0),
                    View::Welcome => (880.0, 580.0),
                };
                if (width - self.current_size.0).abs() < 0.5
                    && (height - self.current_size.1).abs() < 0.5
                {
                    return;
                }
                self.window
                    .set_inner_size(LogicalSize::new(width.round(), height.round()));
                self.position_window(width.round(), height.round());
                self.current_size = (width.round(), height.round());
                self.apply_window_region();
                self.refresh_backdrop();
            }
            "drag" => {
                let _ = self.window.drag_window();
            }
            "close" => {
                self.hide_window();
                if self.view == View::Welcome {
                    self.view = View::Flyout;
                }
            }
            "openView" => {
                match message.get("view").and_then(Value::as_str).unwrap_or("") {
                    "settings" => self.show_view(View::Settings),
                    "welcome" => self.show_view(View::Welcome),
                    "flyout" => self.show_view(View::Flyout),
                    _ => {}
                }
            }
            "setDeviceVolume" => {
                let volume = message.get("volume").and_then(Value::as_f64).unwrap_or(0.0);
                let device_id = message
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string());
                let _ = self.cmd_tx.send(Command::SetDeviceVolume {
                    device_id,
                    volume: (volume / 100.0).clamp(0.0, 1.0) as f32,
                });
            }
            "setDeviceMute" => {
                let muted = message.get("muted").and_then(Value::as_bool).unwrap_or(false);
                let device_id = message
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|s| s.to_string());
                let _ = self.cmd_tx.send(Command::SetDeviceMute { device_id, muted });
            }
            "setAppVolume" => {
                let id = message.get("id").and_then(Value::as_str).unwrap_or("");
                let volume = message.get("volume").and_then(Value::as_i64).unwrap_or(100) as i32;
                if !id.is_empty() {
                    let _ = self.cmd_tx.send(Command::SetAppVolume {
                        app_id: id.to_string(),
                        volume,
                    });
                }
            }
            "setAppMute" => {
                let id = message.get("id").and_then(Value::as_str).unwrap_or("");
                let muted = message.get("muted").and_then(Value::as_bool).unwrap_or(false);
                if !id.is_empty() {
                    let _ = self.cmd_tx.send(Command::SetAppMute {
                        app_id: id.to_string(),
                        muted,
                    });
                }
            }
            "previousDevice" => self.cycle_device(-1),
            "nextDevice" => self.cycle_device(1),
            "hideProcess" => {
                let exe = message.get("exe").and_then(Value::as_str).unwrap_or("");
                let name = message.get("name").and_then(Value::as_str).unwrap_or("");
                if !exe.is_empty() {
                    let _ = self.cmd_tx.send(Command::HideProcess {
                        exe: exe.to_string(),
                        name: name.to_string(),
                    });
                }
            }
            "unhideProcess" => {
                let exe = message.get("exe").and_then(Value::as_str).unwrap_or("");
                if !exe.is_empty() {
                    let _ = self.cmd_tx.send(Command::UnhideProcess {
                        exe: exe.to_string(),
                    });
                }
            }
            "setHotkey" => {
                let action = message.get("action").and_then(Value::as_str).unwrap_or("");
                let new_value = message.get("hotkey").cloned().unwrap_or(Value::Null);
                let candidate = if new_value.is_null() {
                    settings::Hotkey::default()
                } else {
                    match serde_json::from_value::<settings::Hotkey>(new_value) {
                        Ok(hotkey) => hotkey,
                        Err(_) => return,
                    }
                };
                let mut hotkeys = self.hotkeys.clone();
                match action {
                    "open_flyout" => hotkeys.open_flyout = candidate,
                    "open_settings" => hotkeys.open_settings = candidate,
                    "volume_up" => hotkeys.volume_up = candidate,
                    "volume_down" => hotkeys.volume_down = candidate,
                    _ => return,
                }
                self.apply_hotkeys(
                    hotkeys,
                    true,
                    if ru {
                        "Не удалось назначить сочетание клавиш"
                    } else {
                        "Could not register the hotkey"
                    },
                );
            }
            "openUrl" => {
                let url = message.get("url").and_then(Value::as_str).unwrap_or("");
                if url.starts_with("https://") || url.starts_with("http://") {
                    sys::open_url(url);
                }
            }
            "dismissWelcome" => {
                self.welcome_handled = true;
                let _ = self.cmd_tx.send(Command::DismissWelcome);
                self.view = View::Flyout;
                self.hide_window();
            }
            "quit" => {
                self.should_exit = true;
            }
            "ready" => {
                self.send_ui(json!({"type": "view", "view": self.view.as_str()}));
                self.push_state();
                if !self.welcome_gif.is_empty() {
                    self.send_ui(json!({
                        "type": "asset",
                        "id": "welcome-gif",
                        "src": self.welcome_gif
                    }));
                }
                if self.visible {
                    self.refresh_backdrop();
                }
            }
            _ => {}
        }
    }

    fn handle_tray(&mut self, action: TrayAction) {
        match action {
            TrayAction::ToggleFlyout => self.toggle_flyout(),
            TrayAction::OpenSettings => self.show_view(View::Settings),
            TrayAction::Exit => {
                self.should_exit = true;
            }
            TrayAction::ToggleMute => {
                let _ = self.cmd_tx.send(Command::ToggleDefaultMute);
            }
            TrayAction::AdjustVolume(delta) => {
                let _ = self
                    .cmd_tx
                    .send(Command::AdjustDefaultVolume { delta_percent: delta });
            }
            TrayAction::OpenSoundSettings => sys::shell_open("ms-settings:sound", None),
            TrayAction::OpenLegacyMixer => sys::shell_open("sndvol.exe", None),
            TrayAction::OpenAppsVolume => {
                sys::shell_open("ms-settings:apps-volume", None)
            }
            TrayAction::SetDefaultDevice(device_id) => {
                let _ = self.cmd_tx.send(Command::SetDefaultDevice { device_id });
            }
        }
    }

    fn handle_hotkey(&mut self, id: u32) {
        match id {
            1 => self.toggle_flyout(),
            5 => self.toggle_flyout(),
            2 => self.toggle_settings(),
            3 => {
                let _ = self
                    .cmd_tx
                    .send(Command::AdjustDefaultVolume { delta_percent: 2 });
            }
            4 => {
                let _ = self
                    .cmd_tx
                    .send(Command::AdjustDefaultVolume { delta_percent: -2 });
            }
            _ => {}
        }
    }

    fn handle_state(&mut self, snapshot: UiSnapshot) {
        let is_first = self.snapshot.is_none();
        tray::update(&snapshot, self.locale_ru);
        self.snapshot = Some(snapshot);
        self.push_state();
        if is_first && !self.welcome_handled {
            self.welcome_handled = true;
            let first_run = self
                .snapshot
                .as_ref()
                .map(|snapshot| snapshot.first_run)
                .unwrap_or(false);
            if first_run {
                let _ = self.cmd_tx.send(Command::DismissWelcome);
                self.show_view(View::Welcome);
            }
        }
    }

    fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        tray::remove();
        tray::destroy();
        if let Some(webview) = self.webview.take() {
            drop(webview);
        }
        let _ = self.cmd_tx.send(Command::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Single instance
// ---------------------------------------------------------------------------

fn acquire_single_instance() -> Option<windows_sys::Win32::Foundation::HANDLE> {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    let name = sys::wide("Local\\EarTrumpetPlusRustSingleInstance");
    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
        if handle.is_null() || GetLastError() == ERROR_ALREADY_EXISTS {
            if !handle.is_null() {
                windows_sys::Win32::Foundation::CloseHandle(handle);
            }
            None
        } else {
            Some(handle)
        }
    }
}

fn notify_existing_instance() {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        FindWindowW, PostMessageW, WM_APP,
    };
    let class_name = sys::wide("EarTrumpetTrayHost");
    unsafe {
        let hwnd = FindWindowW(class_name.as_ptr(), std::ptr::null());
        if !hwnd.is_null() {
            PostMessageW(hwnd, WM_APP + 2, 0, 0);
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

fn main() {
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--dump") {
        let snapshot = audio::dump_snapshot();
        println!(
            "{}",
            serde_json::to_string_pretty(&snapshot).unwrap_or_else(|_| "{}".to_string())
        );
        return;
    }
    if args.iter().any(|a| a == "--version") {
        println!("EarTrumpet+ {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if let Some(index) = args.iter().position(|a| a == "--loopback-selftest") {
        let pid = args
            .get(index + 1)
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or_else(std::process::id);
        audio::loopback_selftest(pid, 3);
        return;
    }

    let Some(_instance) = acquire_single_instance() else {
        notify_existing_instance();
        return;
    };

    let data_dir: PathBuf = settings::data_dir();
    let initial_settings = Settings::load(&data_dir);
    let locale_ru = sys::is_russian_locale();

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let icon_path = locate_icon();
    if let Err(error) = tray::init(proxy.clone(), icon_path.as_deref(), locale_ru) {
        show_error(&format!("EarTrumpet+ could not create the tray icon:\n{error}"));
        return;
    }
    let initial_hotkeys = initial_settings.hotkeys.clone();
    let hotkey_warning = tray::register_hotkeys(&initial_hotkeys).err();

    let window = match WindowBuilder::new()
        .with_title(APP_TITLE)
        .with_inner_size(LogicalSize::new(360.0, 520.0))
        .with_visible(true)
        .with_decorations(false)
        .with_resizable(false)
        .with_always_on_top(true)
        .build(&event_loop)
    {
        Ok(window) => window,
        Err(error) => {
            show_error(&format!("EarTrumpet+ could not create its window:\n{error}"));
            return;
        }
    };

    let ipc_proxy = proxy.clone();
    let mut web_context = wry::WebContext::new(Some(data_dir.join("webview2")));
    let html = build_ui_html();
    let webview_builder = WebViewBuilder::new_with_web_context(&mut web_context)
        .with_html(html)
        .with_ipc_handler(move |request: wry::http::Request<String>| {
            let _ = ipc_proxy.send_event(UserEvent::Toast(format!(
                "__ipc__{}",
                request.body()
            )));
        })
        .with_background_color((18, 18, 24, 255))
        .with_devtools(cfg!(debug_assertions));

    // Development escape hatch for sandboxed test shells where Chromium's own
    // sandbox cannot start (e.g. ETP_WEBVIEW_ARGS="--no-sandbox"). Release
    // builds never read this variable.
    #[cfg(debug_assertions)]
    let webview_builder = match std::env::var("ETP_WEBVIEW_ARGS") {
        Ok(extra) if !extra.trim().is_empty() => {
            use wry::WebViewBuilderExtWindows;
            webview_builder.with_additional_browser_args(format!(
                "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection {}",
                extra.trim()
            ))
        }
        _ => webview_builder,
    };

    let webview = match webview_builder.build(&window) {
        Ok(webview) => webview,
        Err(error) => {
            show_error(&format!(
                "EarTrumpet+ could not create the WebView2 control.\n\
                 Install the Microsoft Edge WebView2 Runtime (it ships with DopeHub) and try again.\n\n{error}"
            ));
            return;
        }
    };
    // The window exists before the WebView is ready (WebView2 needs a visible
    // host while it initialises); hide it until a view is actually requested.
    window.set_visible(false);

    let (cmd_tx, cmd_rx) = channel::<Command>();
    let worker = audio::spawn_worker(data_dir.clone(), cmd_rx, proxy.clone());

    let mut app = AppState {
        window,
        webview: Some(webview),
        view: View::Flyout,
        visible: false,
        hotkeys: initial_hotkeys,
        snapshot: None,
        cmd_tx,
        worker: Some(worker),
        welcome_handled: false,
        last_shown: Instant::now(),
        locale_ru,
        should_exit: false,
        shut_down: false,
        current_size: (360.0, 520.0),
        welcome_gif: asset_data_url("welcome.gif", "image/gif"),
    };
    if let Some(label) = hotkey_warning {
        eprintln!("eartrumpet: could not register hotkey {label}");
    }

    event_loop.run(move |event, _target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => {
                    app.hide_window();
                }
                WindowEvent::Focused(false) => {
                    if app.visible
                        && app.view == View::Flyout
                        && app.last_shown.elapsed() > Duration::from_millis(150)
                        && !tray::recent_interaction(400)
                    {
                        app.hide_window();
                    }
                }
                _ => {}
            },
            Event::UserEvent(event) => match event {
                UserEvent::State(snapshot) => app.handle_state(*snapshot),
                UserEvent::Tray(action) => app.handle_tray(action),
                UserEvent::Hotkey(id) => app.handle_hotkey(id),
                UserEvent::Toast(text) => {
                    if let Some(payload) = text.strip_prefix("__ipc__") {
                        app.handle_ui_message(payload);
                    } else {
                        app.toast(&text);
                    }
                }
            },
            Event::LoopDestroyed => {
                app.shutdown();
            }
            _ => {}
        }

        if app.should_exit && !app.shut_down {
            app.shutdown();
            *control_flow = ControlFlow::Exit;
        }
    });
}

fn locate_asset(name: &str) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("assets").join(name));
            if let Some(parent) = dir.parent() {
                candidates.push(parent.join("assets").join(name));
            }
        }
    }
    candidates.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("assets")
            .join(name),
    );
    candidates.into_iter().find(|path| path.exists())
}

fn locate_icon() -> Option<PathBuf> {
    locate_asset("app.ico")
}

fn asset_data_url(name: &str, mime: &str) -> String {
    match locate_asset(name).and_then(|path| std::fs::read(path).ok()) {
        Some(bytes) => format!(
            "data:{mime};base64,{}",
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)
        ),
        None => String::new(),
    }
}

/// Fills the design tokens and the original EarTrumpet+ artwork (logo, the
/// animated welcome preview) into the embedded HTML shell.
fn build_ui_html() -> String {
    let accent = sys::system_accent_hex();
    let logo = asset_data_url("logo.png", "image/png");
    UI_TEMPLATE
        .replace("__ACCENT__", &accent)
        .replace("__LOGO__", &logo)
}

fn show_error(message: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let text = sys::wide(message);
    let caption = sys::wide(APP_TITLE);
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            caption.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}
