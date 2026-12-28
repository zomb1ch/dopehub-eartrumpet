//! Core Audio (WASAPI) integration: devices, sessions, app grouping and the
//! audio worker thread that turns UI commands into Windows audio changes.

#![cfg(windows)]

use crate::boost::BoostManager;
use crate::settings::{Hotkeys, Settings, MAX_BOOST_PERCENT, MIN_BOOST_PERCENT};
use crate::sys;
use crate::UserEvent;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};
use tao::event_loop::EventLoopProxy;
use windows::core::{interface, GUID, HRESULT, Interface, PCWSTR};
use windows::Win32::Foundation::{PROPERTYKEY, S_OK};
use windows::Win32::Media::Audio::Endpoints::{IAudioEndpointVolume, IAudioMeterInformation};
use windows::Win32::Media::Audio::{
    eConsole, eCommunications, eMultimedia, eRender, AudioSessionStateExpired, ERole, IAudioClient,
    IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceCollection,
    IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::{
    PropVariantClear, PropVariantToStringAlloc, PROPVARIANT,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    STGM_READ,
};

pub const SCAN_INTERVAL: Duration = Duration::from_millis(120);

// ---------------------------------------------------------------------------
// Commands from the UI / tray / hotkeys to the audio worker
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub enum Command {
    SetDeviceVolume { device_id: Option<String>, volume: f32 },
    SetDeviceMute { device_id: Option<String>, muted: bool },
    ToggleDefaultMute,
    AdjustDefaultVolume { delta_percent: i32 },
    SetDefaultDevice { device_id: String },
    SetAppVolume { app_id: String, volume: i32 },
    SetAppMute { app_id: String, muted: bool },
    HideProcess { exe: String, name: String },
    UnhideProcess { exe: String },
    SetHotkeys { hotkeys: Hotkeys },
    DismissWelcome,
    Shutdown,
}

// ---------------------------------------------------------------------------
// Snapshot sent to the UI
// ---------------------------------------------------------------------------

#[derive(Serialize, Clone, Debug)]
pub struct DeviceState {
    pub id: String,
    pub name: String,
    pub volume: i32,
    pub muted: bool,
    pub peak: f32,
    pub is_default: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct AppState {
    /// Executable name in lower case, or "system" for Windows sounds.
    pub id: String,
    pub name: String,
    pub exe: String,
    pub icon: Option<String>,
    /// Circular tile background derived from the icon's dominant colour.
    pub icon_bg: Option<String>,
    pub volume: i32,
    pub muted: bool,
    pub peak: f32,
    pub can_boost: bool,
    pub boosted: bool,
    pub is_system: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct ProcessState {
    pub exe: String,
    pub name: String,
    pub icon: Option<String>,
    pub icon_bg: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct UiSnapshot {
    pub devices: Vec<DeviceState>,
    pub default_device_id: Option<String>,
    pub apps: Vec<AppState>,
    pub active_processes: Vec<ProcessState>,
    pub hidden: Vec<ProcessState>,
    pub hotkeys: Hotkeys,
    pub first_run: bool,
    pub version: String,
}

// ---------------------------------------------------------------------------
// Shared COM helpers
// ---------------------------------------------------------------------------

pub unsafe fn create_com<T: windows::core::Interface>(clsid: &GUID) -> windows::core::Result<T> {
    CoCreateInstance(
        clsid,
        None::<&windows::core::IUnknown>,
        CLSCTX_ALL,
    )
}

pub unsafe fn activate<T: windows::core::Interface>(
    device: &IMMDevice,
) -> windows::core::Result<T> {
    device.Activate::<T>(CLSCTX_ALL, None)
}

/// 48 kHz, stereo, 32-bit float IEEE — the format both the render stream and
/// the process-loopback capture stream are opened with.
pub fn wave_format() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 2 * 4,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

pub unsafe fn pwstr_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

/// Copies a CoTaskMem-allocated wide string and frees it.
unsafe fn take_pwstr(ptr: windows::core::PWSTR) -> String {
    let text = pwstr_to_string(ptr.0);
    if !ptr.0.is_null() {
        CoTaskMemFree(Some(ptr.0 as *const c_void));
    }
    text
}

// ---------------------------------------------------------------------------
// Session leaves (one audio session of one process on one output device)
// ---------------------------------------------------------------------------

pub struct Leaf {
    pub device_id: String,
    pub pid: u32,
    /// Lower-case executable name; empty for system sounds.
    pub exe: String,
    pub path: Option<String>,
    pub is_system: bool,
    pub volume: f32,
    pub muted: bool,
    pub peak: f32,
    pub simple: ISimpleAudioVolume,
}

impl Leaf {
    pub fn matches(&self, app_id: &str) -> bool {
        !self.is_system && self.pid > 0 && self.exe == app_id
    }

    pub fn set_raw(&self, volume: f32, muted: bool) {
        unsafe {
            let _ = self.simple.SetMasterVolume(volume.clamp(0.0, 1.0), std::ptr::null());
            let _ = self.simple.SetMute(muted, std::ptr::null());
        }
    }
}

fn collect_leaves(device: &IMMDevice, device_id: &str) -> Vec<Leaf> {
    let mut result = Vec::new();
    let manager: IAudioSessionManager2 = match unsafe { activate(device) } {
        Ok(m) => m,
        Err(_) => return result,
    };
    let enumerator = match unsafe { manager.GetSessionEnumerator() } {
        Ok(e) => e,
        Err(_) => return result,
    };
    let count = unsafe { enumerator.GetCount() }.unwrap_or(0);
    for index in 0..count {
        let control = match unsafe { enumerator.GetSession(index) } {
            Ok(c) => c,
            Err(_) => continue,
        };
        let state = match unsafe { control.GetState() } {
            Ok(s) => s,
            Err(_) => continue,
        };
        if state == AudioSessionStateExpired {
            continue;
        }
        let control2: IAudioSessionControl2 = match control.cast() {
            Ok(c) => c,
            Err(_) => continue,
        };
        let is_system = unsafe { control2.IsSystemSoundsSession() } == S_OK;
        let pid = if is_system {
            0
        } else {
            unsafe { control2.GetProcessId() }.unwrap_or(0)
        };
        // Inactive sessions still exist for apps that played a sound earlier;
        // keeping them matches EarTrumpet's behaviour (session state Active or
        // Inactive both appear while the process is alive).
        if !is_system && pid == 0 {
            continue;
        }
        let simple: ISimpleAudioVolume = match control.cast() {
            Ok(s) => s,
            Err(_) => continue,
        };
        let volume = unsafe { simple.GetMasterVolume() }.unwrap_or(1.0);
        let muted = unsafe { simple.GetMute() }
            .map(|b| b.as_bool())
            .unwrap_or(false);
        let peak = control
            .cast::<IAudioMeterInformation>()
            .ok()
            .and_then(|m| unsafe { m.GetPeakValue().ok() })
            .unwrap_or(0.0);

        let mut exe = String::new();
        let mut path = None;
        if !is_system {
            if let Some(image) = sys::process_image_path(pid) {
                if let Some(name) = std::path::Path::new(&image)
                    .file_name()
                    .map(|n| n.to_string_lossy().to_lowercase())
                {
                    exe = name;
                }
                path = Some(image);
            } else {
                // Some protected processes do not allow reading the image path;
                // they are still useful in the mixer, identified by PID.
                exe = format!("pid-{pid}");
            }
        }
        result.push(Leaf {
            device_id: device_id.to_string(),
            pid,
            exe,
            path,
            is_system,
            volume,
            muted,
            peak,
            simple,
        });
    }
    result
}

fn device_friendly_name(device: &IMMDevice) -> Option<String> {
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        // PKEY_Device_FriendlyName
        let key = PROPERTYKEY {
            fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
            pid: 14,
        };
        let mut prop = store.GetValue(&key).ok()?;
        let result = PropVariantToStringAlloc(&prop)
            .ok()
            .map(|ptr| take_pwstr(ptr))
            .unwrap_or_default();
        let _ = PropVariantClear(&mut prop);
        let result = result.trim().to_string();
        (!result.is_empty()).then_some(result)
    }
}

// ---------------------------------------------------------------------------
// Process loopback activation (VAD\Process_Loopback)
// ---------------------------------------------------------------------------

const ACTIVATION_TYPE_PROCESS_LOOPBACK: i32 = 1;
const PROCESS_LOOPBACK_MODE_INCLUDE_TREE: i32 = 0;

#[repr(C)]
struct AudioClientActivationParams {
    activation_type: i32,
    target_process_id: u32,
    process_loopback_mode: i32,
}

#[repr(C)]
struct PropVariantBlob {
    vt: u16,
    r1: u16,
    r2: u16,
    r3: u16,
    cb_size: u32,
    blob_data: *mut c_void,
}

const IID_IAUDIO_CLIENT: GUID = GUID::from_u128(0x1cb9ad4c_dbfa_4c32_b178_c2f568a703b2);

/// Activates the process-loopback capture stream for `root_pid` (including its
/// child processes). Implemented with a raw COM completion handler so the
/// blocking startup can simply wait on a channel.
pub fn activate_process_loopback(root_pid: u32) -> Result<IAudioClient, String> {
    use std::mem::ManuallyDrop;
    use windows::core::{Interface, IUnknown};
    use windows::Win32::Media::Audio::{
        ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
        IActivateAudioInterfaceCompletionHandler,
    };
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;

    #[repr(C)]
    struct HandlerVtbl {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> HRESULT,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        activate_completed:
            unsafe extern "system" fn(*mut c_void, *mut c_void) -> HRESULT,
    }

    #[repr(C)]
    struct Handler {
        vtbl: *const HandlerVtbl,
        refs: AtomicU32,
        sender: Mutex<Option<std::sync::mpsc::Sender<(i32, Option<IUnknown>)>>>,
    }

    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> HRESULT {
        if out.is_null() {
            return HRESULT(0x8000_4003u32 as i32);
        }
        *out = std::ptr::null_mut();
        let iid = &*iid;
        let unknown = GUID::from_u128(0x00000000_0000_0000_c000_000000000046);
        let agile = GUID::from_u128(0x94ea2b94_e9cc_49e0_c0ff_ee64ca8f5b90);
        let handler_iid = GUID::from_u128(0x41d949ab_9862_444a_80f6_c261334da5eb);
        if *iid == unknown || *iid == agile || *iid == handler_iid {
            let handler = &*(this as *const Handler);
            handler.refs.fetch_add(1, Ordering::Relaxed);
            *out = this;
            S_OK
        } else {
            HRESULT(0x8000_4002u32 as i32) // E_NOINTERFACE
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        let handler = &*(this as *const Handler);
        handler.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        let handler = &*(this as *const Handler);
        let previous = handler.refs.fetch_sub(1, Ordering::AcqRel);
        if previous == 1 {
            drop(Box::from_raw(this as *mut Handler));
            0
        } else {
            previous - 1
        }
    }

    unsafe extern "system" fn activate_completed(
        this: *mut c_void,
        operation: *mut c_void,
    ) -> HRESULT {
        // Take the sender out first so the handler is no longer touched after
        // the final Release below.
        let sender = {
            let handler = &*(this as *const Handler);
            handler.sender.lock().ok().and_then(|mut slot| slot.take())
        };
        let mut hr = HRESULT(0x8000_4005u32 as i32); // E_FAIL
        let mut activated: Option<IUnknown> = None;
        if !operation.is_null() {
            let op = ManuallyDrop::new(IActivateAudioInterfaceAsyncOperation::from_raw(operation));
            if op.GetActivateResult(&mut hr, &mut activated).is_err() {
                hr = HRESULT(0x8000_4005u32 as i32);
            }
        }
        if let Some(sender) = sender {
            let _ = sender.send((hr.0, activated));
        }
        // Drop the owner's reference. The activation API holds its own
        // reference until this callback returns; together these two releases
        // free the handler exactly once.
        release(this);
        S_OK
    }

    let activation = AudioClientActivationParams {
        activation_type: ACTIVATION_TYPE_PROCESS_LOOPBACK,
        target_process_id: root_pid,
        process_loopback_mode: PROCESS_LOOPBACK_MODE_INCLUDE_TREE,
    };
    let mut blob = PropVariantBlob {
        vt: 65, // VT_BLOB
        r1: 0,
        r2: 0,
        r3: 0,
        cb_size: std::mem::size_of::<AudioClientActivationParams>() as u32,
        blob_data: &activation as *const _ as *mut c_void,
    };

    static VTBL: HandlerVtbl = HandlerVtbl {
        query_interface,
        add_ref,
        release,
        activate_completed,
    };

    let (sender, receiver) = std::sync::mpsc::channel::<(i32, Option<IUnknown>)>();
    let handler = Box::into_raw(Box::new(Handler {
        vtbl: &VTBL,
        refs: AtomicU32::new(1),
        sender: Mutex::new(Some(sender)),
    }));

    let device_path = sys::wide("VAD\\Process_Loopback");
    let completion: IActivateAudioInterfaceCompletionHandler =
        unsafe { IActivateAudioInterfaceCompletionHandler::from_raw(handler as *mut c_void) };
    let op_result = unsafe {
        ActivateAudioInterfaceAsync(
            PCWSTR(device_path.as_ptr()),
            &IID_IAUDIO_CLIENT,
            Some((&mut blob as *mut PropVariantBlob).cast::<PROPVARIANT>()),
            &completion,
        )
    };

    let _operation = match op_result {
        Ok(operation) => {
            // Keep our owner reference alive until the completion callback
            // runs. The callback releases it, so the handler cannot be freed
            // while the asynchronous activation still points at it — even if
            // this wait times out. (Releasing the interface here as well as
            // calling Release manually used to free the callback while WASAPI
            // still invoked it, which crashed the process in mmdevapi.dll.)
            std::mem::forget(completion);
            operation
        }
        Err(error) => {
            // The call failed synchronously and took no reference: drop the
            // only reference ourselves.
            drop(completion);
            return Err(format!("ActivateAudioInterfaceAsync: {error}"));
        }
    };

    match receiver.recv_timeout(Duration::from_secs(4)) {
        Ok((hr, activated)) => {
            if hr < 0 {
                return Err(format!(
                    "Process loopback activation failed (0x{:08X})",
                    hr as u32
                ));
            }
            let unknown = activated.ok_or_else(|| "No audio interface returned".to_string())?;
            let client: IAudioClient = unknown
                .cast()
                .map_err(|e| format!("IAudioClient cast failed: {e}"))?;
            Ok(client)
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            Err("Process loopback activation timed out".to_string())
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            Err("Process loopback activation channel closed unexpectedly".to_string())
        }
    }
}

/// Diagnostic helper (`--loopback-selftest`): exercises the asynchronous
/// process-loopback activation (including its failure paths) without starting
/// a capture stream or touching any session volume.
pub fn loopback_selftest(pid: u32, attempts: usize) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    for attempt in 0..attempts {
        match activate_process_loopback(pid) {
            Ok(client) => {
                println!("attempt {attempt}: activation ok");
                drop(client);
            }
            Err(error) => println!("attempt {attempt}: {error}"),
        }
    }
    // Give a late callback time to arrive after the waits have returned; with
    // the old double-Release this used to crash the process here.
    println!("waiting 6s for late callbacks...");
    std::thread::sleep(Duration::from_secs(6));
    println!("selftest done");
    unsafe {
        CoUninitialize();
    }
}

// ---------------------------------------------------------------------------
// PolicyConfig: switching the default output device
// ---------------------------------------------------------------------------

#[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfigWin7 {
    fn Unused1(&self) -> HRESULT;
    fn Unused2(&self) -> HRESULT;
    fn Unused3(&self) -> HRESULT;
    fn Unused4(&self) -> HRESULT;
    fn Unused5(&self) -> HRESULT;
    fn Unused6(&self) -> HRESULT;
    fn Unused7(&self) -> HRESULT;
    fn Unused8(&self) -> HRESULT;
    fn GetPropertyValue(&self) -> HRESULT;
    fn SetPropertyValue(&self) -> HRESULT;
    fn SetDefaultEndpoint(&self, wsz_device_id: PCWSTR, role: ERole) -> HRESULT;
    fn SetEndpointVisibility(&self, wsz_device_id: PCWSTR, visible: i16) -> HRESULT;
}

const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

fn set_default_device(device_id: &str) -> Result<(), String> {
    unsafe {
        let policy: IPolicyConfigWin7 = create_com(&CLSID_POLICY_CONFIG_CLIENT)
            .map_err(|e| format!("PolicyConfig: {e}"))?;
        let wide_id = sys::wide(device_id);
        for role in [eConsole, eMultimedia, eCommunications] {
            let hr = policy.SetDefaultEndpoint(PCWSTR(wide_id.as_ptr()), role);
            if hr.is_err() {
                return Err(format!("SetDefaultEndpoint failed (0x{:08X})", hr.0 as u32));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Audio worker
// ---------------------------------------------------------------------------

struct AppMeta {
    name: String,
    icon: Option<String>,
    icon_bg: Option<String>,
}

struct AppGroup {
    id: String,
    exe: String,
    is_system: bool,
    name: String,
    icon: Option<String>,
    icon_bg: Option<String>,
    can_boost: bool,
    native_volume: f32,
    native_muted: bool,
    peak: f32,
}

struct Worker {
    dir: PathBuf,
    settings: Settings,
    boost: BoostManager,
    meta: HashMap<String, AppMeta>,
    own_pid: u32,
    last_leaves: Vec<Leaf>,
    last_snapshot: Option<UiSnapshot>,
    apply_boost: bool,
}

/// Diagnostic mode (`--dump`): prints the current audio picture as JSON
/// without changing any volume or starting boost pipelines.
pub fn dump_snapshot() -> UiSnapshot {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let dir = crate::settings::data_dir();
    let mut worker = Worker::new(dir);
    worker.apply_boost = false;
    worker.settings.boosts.clear();
    let snapshot = worker.scan();
    unsafe {
        CoUninitialize();
    }
    snapshot
}

impl Worker {
    fn new(dir: PathBuf) -> Self {
        let settings = Settings::load(&dir);
        let boost = BoostManager::new(&settings.boosts);
        Self {
            dir,
            settings,
            boost,
            meta: HashMap::new(),
            own_pid: std::process::id(),
            last_leaves: Vec::new(),
            last_snapshot: None,
            apply_boost: true,
        }
    }

    fn save(&self) {
        if let Err(error) = self.settings.save(&self.dir) {
            eprintln!("eartrumpet: cannot save settings: {error}");
        }
    }

    fn meta_for(&mut self, exe: &str, path: Option<&str>) -> AppMeta {
        if let Some(meta) = self.meta.get(exe) {
            return AppMeta {
                name: meta.name.clone(),
                icon: meta.icon.clone(),
                icon_bg: meta.icon_bg.clone(),
            };
        }
        let name = sys::app_display_name(exe, path);
        let extracted = path.and_then(sys::icon_for_path);
        let (icon, icon_bg) = match extracted {
            Some(icon) => (Some(icon.data_url), Some(icon.circle_bg)),
            None => (None, None),
        };
        let meta = AppMeta {
            name: name.clone(),
            icon: icon.clone(),
            icon_bg: icon_bg.clone(),
        };
        self.meta.insert(exe.to_string(), meta);
        AppMeta { name, icon, icon_bg }
    }

    fn enumerate_leaves(&self) -> Vec<Leaf> {
        let mut leaves = Vec::new();
        unsafe {
            let enumerator: IMMDeviceEnumerator = match create_com(&MMDeviceEnumerator) {
                Ok(e) => e,
                Err(_) => return leaves,
            };
            let collection: IMMDeviceCollection =
                match enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) {
                    Ok(c) => c,
                    Err(_) => return leaves,
                };
            let count = collection.GetCount().unwrap_or(0);
            for index in 0..count {
                if let Ok(device) = collection.Item(index) {
                    if let Ok(id_ptr) = device.GetId() {
                        let id = take_pwstr(id_ptr);
                        leaves.extend(collect_leaves(&device, &id));
                    }
                }
            }
        }
        leaves
    }

    fn scan(&mut self) -> UiSnapshot {
        let (default_id, mut devices, all_leaves) = unsafe {
            let enumerator: IMMDeviceEnumerator = match create_com(&MMDeviceEnumerator) {
                Ok(e) => e,
                Err(_) => return self.fallback_snapshot(),
            };
            let default_id = enumerator
                .GetDefaultAudioEndpoint(eRender, eMultimedia)
                .ok()
                .and_then(|d| d.GetId().ok())
                .map(|p| take_pwstr(p));

            let collection: IMMDeviceCollection =
                match enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) {
                    Ok(c) => c,
                    Err(_) => return self.fallback_snapshot(),
                };
            let count = collection.GetCount().unwrap_or(0);
            let mut devices: Vec<DeviceState> = Vec::new();
            let mut all_leaves: Vec<Leaf> = Vec::new();
            for index in 0..count {
                let device = match collection.Item(index) {
                    Ok(d) => d,
                    Err(_) => continue,
                };
                let id = match device.GetId() {
                    Ok(p) => take_pwstr(p),
                    Err(_) => continue,
                };
                let name = device_friendly_name(&device).unwrap_or_else(|| id.clone());
                let endpoint: Option<IAudioEndpointVolume> = activate(&device).ok();
                let (volume, muted) = match &endpoint {
                    Some(ep) => {
                        let v = ep.GetMasterVolumeLevelScalar().unwrap_or(1.0);
                        let m = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                        (v, m)
                    }
                    None => (1.0, false),
                };
                let peak = activate::<IAudioMeterInformation>(&device)
                    .ok()
                    .and_then(|m| m.GetPeakValue().ok())
                    .unwrap_or(0.0);
                let is_default = default_id.as_deref() == Some(id.as_str());
                devices.push(DeviceState {
                    id: id.clone(),
                    name,
                    volume: (volume.clamp(0.0, 1.0) * 100.0).round() as i32,
                    muted,
                    peak: peak.clamp(0.0, 1.0),
                    is_default,
                });
                all_leaves.extend(collect_leaves(&device, &id));
            }
            (default_id, devices, all_leaves)
        };

        devices.sort_by(|a, b| {
            b.is_default
                .cmp(&a.is_default)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        // Make sure the default device is first even if the enumerator did not
        // mark it (for example when no default endpoint exists).
        if let Some(id) = &default_id {
            if !devices.iter().any(|d| d.is_default && &d.id == id) {
                if let Some(d) = devices.iter_mut().find(|d| &d.id == id) {
                    d.is_default = true;
                }
            }
        }

        if self.apply_boost {
            self.boost.update(&all_leaves, &self.settings, self.own_pid);
        }

        // Group sessions of the default output by application.
        let mut groups: BTreeMap<String, AppGroup> = BTreeMap::new();
        for leaf in &all_leaves {
            if Some(leaf.device_id.as_str()) != default_id.as_deref() {
                continue;
            }
            if leaf.is_system {
                let entry = groups.entry("system".to_string()).or_insert_with(|| AppGroup {
                    id: "system".to_string(),
                    exe: String::new(),
                    is_system: true,
                    name: "System sounds".to_string(),
                    icon: None,
                    icon_bg: None,
                    can_boost: false,
                    native_volume: leaf.volume,
                    native_muted: leaf.muted,
                    peak: 0.0,
                });
                entry.peak = entry.peak.max(leaf.peak);
                continue;
            }
            if leaf.pid == self.own_pid {
                continue;
            }
            let app_id = leaf.exe.clone();
            if app_id.is_empty() || self.settings.is_hidden(&app_id) {
                continue;
            }
            let meta = self.meta_for(&app_id, leaf.path.as_deref());
            let entry = groups.entry(app_id.clone()).or_insert_with(|| AppGroup {
                id: app_id.clone(),
                exe: app_id.clone(),
                is_system: false,
                name: meta.name,
                icon: meta.icon,
                icon_bg: meta.icon_bg,
                can_boost: !app_id.starts_with("pid-"),
                native_volume: leaf.volume,
                native_muted: leaf.muted,
                peak: 0.0,
            });
            entry.peak = entry.peak.max(leaf.peak);
        }

        let mut apps: Vec<AppState> = groups
            .into_values()
            .map(|g| {
                let native_volume = g.native_volume.clamp(0.0, 1.0);
                if g.can_boost {
                    let boost_percent = self.settings.boost_percent(&g.id);
                    if boost_percent > MIN_BOOST_PERCENT {
                        let muted = self
                            .boost
                            .virtual_muted(&g.id)
                            .unwrap_or(g.native_muted);
                        let peak = if muted {
                            0.0
                        } else {
                            self.boost.output_peak(&g.id).clamp(0.0, 1.0)
                        };
                        return AppState {
                            id: g.id,
                            name: g.name,
                            exe: g.exe,
                            icon: g.icon,
                            icon_bg: g.icon_bg,
                            volume: boost_percent.clamp(MIN_BOOST_PERCENT, MAX_BOOST_PERCENT),
                            muted,
                            peak,
                            can_boost: true,
                            boosted: true,
                            is_system: false,
                        };
                    }
                }
                let muted = g.native_muted;
                let peak = if muted {
                    0.0
                } else {
                    (g.peak * native_volume).clamp(0.0, 1.0)
                };
                AppState {
                    id: g.id,
                    name: g.name,
                    exe: g.exe,
                    icon: g.icon,
                    icon_bg: g.icon_bg,
                    volume: (native_volume * 100.0).round() as i32,
                    muted,
                    peak,
                    can_boost: g.can_boost,
                    boosted: false,
                    is_system: g.is_system,
                }
            })
            .collect();

        apps.sort_by(|a, b| {
            a.is_system
                .cmp(&b.is_system)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        // Metadata for every running process (all outputs), including hidden
        // ones so the settings page can show their real icons.
        let mut process_map: BTreeMap<String, ProcessState> = BTreeMap::new();
        for leaf in &all_leaves {
            if leaf.is_system
                || leaf.pid == 0
                || leaf.pid == self.own_pid
                || leaf.exe.is_empty()
                || leaf.exe.starts_with("pid-")
                || process_map.contains_key(&leaf.exe)
            {
                continue;
            }
            let meta = self.meta_for(&leaf.exe, leaf.path.as_deref());
            process_map.insert(
                leaf.exe.clone(),
                ProcessState {
                    exe: leaf.exe.clone(),
                    name: meta.name,
                    icon: meta.icon,
                    icon_bg: meta.icon_bg,
                },
            );
        }
        let mut active_processes: Vec<ProcessState> = process_map
            .values()
            .filter(|process| !self.settings.is_hidden(&process.exe))
            .cloned()
            .collect();
        active_processes.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

        let mut hidden_processes: Vec<ProcessState> = self
            .settings
            .hidden_processes
            .iter()
            .map(|hidden| match process_map.get(&hidden.exe.to_ascii_lowercase()) {
                Some(running) => running.clone(),
                None => ProcessState {
                    exe: hidden.exe.clone(),
                    name: hidden.name.clone(),
                    icon: None,
                    icon_bg: None,
                },
            })
            .collect();
        hidden_processes.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

        let snapshot = UiSnapshot {
            devices,
            default_device_id: default_id,
            apps,
            active_processes,
            hidden: hidden_processes,
            hotkeys: self.settings.hotkeys.clone(),
            first_run: !self.settings.has_shown_first_run,
            version: env!("CARGO_PKG_VERSION").to_string(),
        };
        self.last_leaves = all_leaves;
        self.last_snapshot = Some(snapshot.clone());
        snapshot
    }

    fn fallback_snapshot(&self) -> UiSnapshot {
        match &self.last_snapshot {
            Some(snapshot) => snapshot.clone(),
            None => UiSnapshot {
                devices: Vec::new(),
                default_device_id: None,
                apps: Vec::new(),
                active_processes: Vec::new(),
                hidden: self
                    .settings
                    .hidden_processes
                    .iter()
                    .map(|hidden| ProcessState {
                        exe: hidden.exe.clone(),
                        name: hidden.name.clone(),
                        icon: None,
                        icon_bg: None,
                    })
                    .collect(),
                hotkeys: self.settings.hotkeys.clone(),
                first_run: !self.settings.has_shown_first_run,
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
        }
    }

    fn ensure_leaves(&mut self) {
        if self.last_leaves.is_empty() {
            self.last_leaves = self.enumerate_leaves();
        }
    }

    fn with_endpoint(&self, device_id: Option<String>) -> Option<IAudioEndpointVolume> {
        unsafe {
            let enumerator: IMMDeviceEnumerator = create_com(&MMDeviceEnumerator).ok()?;
            let device = match device_id {
                Some(id) => {
                    let wide_id = sys::wide(&id);
                    enumerator.GetDevice(PCWSTR(wide_id.as_ptr())).ok()?
                }
                None => enumerator
                    .GetDefaultAudioEndpoint(eRender, eMultimedia)
                    .ok()?,
            };
            activate(&device).ok()
        }
    }

    fn set_app_sessions(&mut self, app_id: &str, volume: f32, muted: bool, unmute_if_loud: bool) {
        self.ensure_leaves();
        let system = app_id == "system";
        for leaf in &self.last_leaves {
            let matches = if system {
                leaf.is_system
            } else {
                leaf.matches(app_id)
            };
            if !matches {
                continue;
            }
            let final_muted = if unmute_if_loud && volume > 0.0 {
                false
            } else {
                muted
            };
            unsafe {
                let _ = leaf.simple.SetMasterVolume(volume.clamp(0.0, 1.0), std::ptr::null());
                let _ = leaf.simple.SetMute(final_muted, std::ptr::null());
            }
        }
    }

    fn handle(&mut self, command: Command) -> bool {
        match command {
            Command::SetDeviceVolume { device_id, volume } => {
                if let Some(endpoint) = self.with_endpoint(device_id) {
                    unsafe {
                        let _ = endpoint.SetMasterVolumeLevelScalar(volume.clamp(0.0, 1.0), std::ptr::null());
                    }
                }
            }
            Command::SetDeviceMute { device_id, muted } => {
                if let Some(endpoint) = self.with_endpoint(device_id) {
                    unsafe {
                        let _ = endpoint.SetMute(muted, std::ptr::null());
                    }
                }
            }
            Command::ToggleDefaultMute => {
                if let Some(endpoint) = self.with_endpoint(None) {
                    unsafe {
                        let muted = endpoint.GetMute().map(|b| b.as_bool()).unwrap_or(false);
                        let _ = endpoint.SetMute(!muted, std::ptr::null());
                    }
                }
            }
            Command::AdjustDefaultVolume { delta_percent } => {
                if let Some(endpoint) = self.with_endpoint(None) {
                    unsafe {
                        let current = endpoint.GetMasterVolumeLevelScalar().unwrap_or(1.0);
                        let next = (current + delta_percent as f32 / 100.0).clamp(0.0, 1.0);
                        let _ = endpoint.SetMasterVolumeLevelScalar(next, std::ptr::null());
                        if delta_percent > 0 && endpoint.GetMute().map(|b| b.as_bool()).unwrap_or(false) {
                            let _ = endpoint.SetMute(false, std::ptr::null());
                        }
                    }
                }
            }
            Command::SetDefaultDevice { device_id } => {
                if let Err(error) = set_default_device(&device_id) {
                    eprintln!("eartrumpet: {error}");
                }
            }
            Command::SetAppVolume { app_id, volume } => {
                let app_id = app_id.trim().to_ascii_lowercase();
                if app_id.is_empty() {
                    return false;
                }
                let volume = volume.clamp(0, MAX_BOOST_PERCENT);
                if app_id == "system" {
                    self.set_app_sessions(&app_id, volume as f32 / 100.0, false, true);
                } else if volume > MIN_BOOST_PERCENT {
                    self.settings.set_boost(&app_id, volume);
                    self.save();
                    self.boost.set_virtual_muted(&app_id, false);
                } else {
                    if self.settings.boost_percent(&app_id) > MIN_BOOST_PERCENT {
                        self.settings.set_boost(&app_id, MIN_BOOST_PERCENT);
                        self.save();
                        // Restore the original sessions and stop pipelines first.
                        self.ensure_leaves();
                        let leaves = std::mem::take(&mut self.last_leaves);
                        self.boost.update(&leaves, &self.settings, self.own_pid);
                        self.last_leaves = leaves;
                    }
                    self.set_app_sessions(&app_id, volume as f32 / 100.0, false, volume > 0);
                }
            }
            Command::SetAppMute { app_id, muted } => {
                let app_id = app_id.trim().to_ascii_lowercase();
                if app_id.is_empty() {
                    return false;
                }
                if app_id == "system" {
                    // Only touch mute for system sounds; the volume stays as is.
                    self.ensure_leaves();
                    for leaf in &self.last_leaves {
                        if leaf.is_system {
                            unsafe {
                                let _ = leaf.simple.SetMute(muted, std::ptr::null());
                            }
                        }
                    }
                } else if self.settings.boost_percent(&app_id) > MIN_BOOST_PERCENT {
                    self.boost.set_virtual_muted(&app_id, muted);
                } else {
                    self.ensure_leaves();
                    for leaf in &self.last_leaves {
                        if leaf.matches(&app_id) {
                            unsafe {
                                let _ = leaf.simple.SetMute(muted, std::ptr::null());
                            }
                        }
                    }
                }
            }
            Command::HideProcess { exe, name } => {
                if self.settings.hide(&exe, &name) {
                    self.save();
                }
            }
            Command::UnhideProcess { exe } => {
                if self.settings.unhide(&exe) {
                    self.save();
                }
            }
            Command::SetHotkeys { hotkeys } => {
                self.settings.hotkeys = hotkeys;
                self.save();
            }
            Command::DismissWelcome => {
                if !self.settings.has_shown_first_run {
                    self.settings.has_shown_first_run = true;
                    self.save();
                }
            }
            Command::Shutdown => return true,
        }
        false
    }

    fn restore_all(&mut self) {
        let leaves = self.enumerate_leaves();
        self.boost.shutdown(&leaves);
    }
}

pub fn spawn_worker(
    dir: PathBuf,
    receiver: Receiver<Command>,
    proxy: EventLoopProxy<UserEvent>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("eartrumpet-audio".to_string())
        .spawn(move || {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            }
            let mut worker = Worker::new(dir);
            let mut next_scan = Instant::now();
            loop {
                let timeout = next_scan.saturating_duration_since(Instant::now());
                match receiver.recv_timeout(timeout) {
                    Ok(command) => {
                        let shutdown = worker.handle(command);
                        if shutdown {
                            break;
                        }
                        let snapshot = worker.scan();
                        let _ = proxy.send_event(UserEvent::State(Box::new(snapshot)));
                        next_scan = Instant::now() + SCAN_INTERVAL;
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        let snapshot = worker.scan();
                        let _ = proxy.send_event(UserEvent::State(Box::new(snapshot)));
                        next_scan = Instant::now() + SCAN_INTERVAL;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            worker.restore_all();
            unsafe {
                CoUninitialize();
            }
        })
        .expect("failed to spawn the audio worker thread")
}
