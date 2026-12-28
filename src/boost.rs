//! Per-application sound boost (up to 500%).
//!
//! Windows has no native per-app gain above 100%. Like the C# EarTrumpet+,
//! each boosted application's process tree is captured with WASAPI process
//! loopback, amplified with a limiter in software and rendered back to the
//! same output device, while the original sessions are attenuated to -48 dB.

#![cfg(windows)]

use crate::audio::{activate, activate_process_loopback, create_com, wave_format, Leaf};
use crate::boost_core::*;
use crate::settings::{Settings, MIN_BOOST_PERCENT};
use crate::sys;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{
    IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForMultipleObjects};

// ---------------------------------------------------------------------------
// Pipeline
// ---------------------------------------------------------------------------

struct OwnedEvent(*mut c_void);

impl OwnedEvent {
    fn new() -> Result<Self, String> {
        let handle = unsafe { CreateEventW(std::ptr::null_mut(), 0, 0, std::ptr::null_mut()) };
        if handle.is_null() {
            Err("CreateEventW failed".to_string())
        } else {
            Ok(Self(handle))
        }
    }

    fn raw(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub struct BoostPipeline {
    control: Arc<SharedControl>,
    stop: Arc<AtomicBool>,
    fault: Arc<Mutex<Option<String>>>,
    join: Option<JoinHandle<()>>,
}

impl BoostPipeline {
    pub fn start(root_pid: u32, device_id: String, initial_gain: f32) -> Result<Self, String> {
        let control = Arc::new(SharedControl::default());
        control.set_target_gain(initial_gain);
        let stop = Arc::new(AtomicBool::new(false));
        let fault: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let (sender, receiver) = mpsc::channel::<Result<(), String>>();

        let thread_control = control.clone();
        let thread_stop = stop.clone();
        let thread_fault = fault.clone();
        let device = device_id;
        let join = std::thread::Builder::new()
            .name("etp-boost-pipeline".to_string())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }
                let mut announced = false;
                let result = run_pipeline(
                    root_pid,
                    &device,
                    &thread_control,
                    &thread_stop,
                    &mut announced,
                    &sender,
                );
                if let Err(error) = result {
                    if announced {
                        if let Ok(mut slot) = thread_fault.lock() {
                            if slot.is_none() {
                                *slot = Some(error);
                            }
                        }
                    } else {
                        let _ = sender.send(Err(error));
                    }
                }
                unsafe {
                    CoUninitialize();
                }
            })
            .map_err(|e| format!("spawn boost pipeline: {e}"))?;

        match receiver.recv_timeout(Duration::from_secs(6)) {
            Ok(Ok(())) => Ok(Self {
                control,
                stop,
                fault,
                join: Some(join),
            }),
            Ok(Err(error)) => {
                stop.store(true, Ordering::Relaxed);
                let _ = join.join();
                Err(error)
            }
            Err(_) => {
                stop.store(true, Ordering::Relaxed);
                Err("Audio boost pipeline did not start in time".to_string())
            }
        }
    }

    pub fn set_target_gain(&self, gain: f32) {
        self.control.set_target_gain(gain);
    }

    pub fn output_peak(&self) -> f32 {
        self.control.output_peak()
    }

    pub fn fault_message(&self) -> Option<String> {
        self.fault.lock().ok().and_then(|slot| slot.clone())
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for BoostPipeline {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn run_pipeline(
    root_pid: u32,
    device_id: &str,
    control: &SharedControl,
    stop: &AtomicBool,
    announced: &mut bool,
    startup: &mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            create_com(&MMDeviceEnumerator).map_err(|e| format!("enumerator: {e}"))?;
        let wide_id = sys::wide(device_id);
        let device: IMMDevice = enumerator
            .GetDevice(PCWSTR(wide_id.as_ptr()))
            .map_err(|e| format!("GetDevice: {e}"))?;

        let render_client: IAudioClient =
            activate(&device).map_err(|e| format!("render Activate: {e}"))?;
        let render_format = wave_format();
        let render_flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK
            | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
            | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        let mut hr = render_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            render_flags,
            RENDER_BUFFER_MILLISECONDS * 10_000,
            0,
            &render_format,
            None,
        );
        if hr.is_err() {
            // Some drivers reject the conversion flags when the client format
            // already matches the mix format.
            hr = render_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                RENDER_BUFFER_MILLISECONDS * 10_000,
                0,
                &render_format,
                None,
            );
        }
        hr.map_err(|e| format!("Render Initialize: {e}"))?;

        let render_frames = render_client
            .GetBufferSize()
            .map_err(|e| format!("Render GetBufferSize: {e}"))?;
        let render: IAudioRenderClient = render_client
            .GetService()
            .map_err(|e| format!("Render GetService: {e}"))?;
        let render_event = OwnedEvent::new()?;
        render_client
            .SetEventHandle(windows::Win32::Foundation::HANDLE(render_event.raw()))
            .map_err(|e| format!("Render SetEventHandle: {e}"))?;

        let capture_client = activate_process_loopback(root_pid)?;
        let capture_format = wave_format();
        let capture_flags = AUDCLNT_STREAMFLAGS_LOOPBACK | render_flags;
        let mut hr = capture_client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            capture_flags,
            0,
            0,
            &capture_format,
            None,
        );
        if hr.is_err() {
            hr = capture_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                capture_flags,
                200 * 10_000,
                0,
                &capture_format,
                None,
            );
        }
        hr.map_err(|e| format!("Capture Initialize: {e}"))?;

        let capture: IAudioCaptureClient = capture_client
            .GetService()
            .map_err(|e| format!("Capture GetService: {e}"))?;
        let capture_event = OwnedEvent::new()?;
        capture_client
            .SetEventHandle(windows::Win32::Foundation::HANDLE(capture_event.raw()))
            .map_err(|e| format!("Capture SetEventHandle: {e}"))?;

        capture_client
            .Start()
            .map_err(|e| format!("Capture Start: {e}"))?;
        if let Err(error) = render_client.Start() {
            let _ = capture_client.Stop();
            return Err(format!("Render Start: {error}"));
        }

        let _ = startup.send(Ok(()));
        *announced = true;

        let mut processor = BoostProcessor::new(SAMPLE_RATE);
        let mut queue = FloatQueue::new((SAMPLE_RATE as usize) * CHANNELS / 2);
        let max_frames = max_queue_frames();
        let mut render_buffer: Vec<f32> = vec![0.0; render_frames as usize * CHANNELS];
        let handles = [capture_event.raw(), render_event.raw()];

        let mut result = Ok(());
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let signaled = WaitForMultipleObjects(2, handles.as_ptr(), 0, 50);
            if signaled == WAIT_TIMEOUT {
                continue;
            }
            if signaled == WAIT_OBJECT_0 {
                loop {
                    let next = match capture.GetNextPacketSize() {
                        Ok(next) => next,
                        Err(error) => {
                            result = Err(format!("Capture GetNextPacketSize: {error}"));
                            break;
                        }
                    };
                    if next == 0 {
                        break;
                    }
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut frames: u32 = 0;
                    let mut flags: u32 = 0;
                    if let Err(error) = capture.GetBuffer(
                        &mut data,
                        &mut frames,
                        &mut flags,
                        None,
                        None,
                    ) {
                        result = Err(format!("Capture GetBuffer: {error}"));
                        break;
                    }
                    let sample_count = frames as usize * CHANNELS;
                    let mut packet = vec![0f32; sample_count];
                    if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) == 0 && !data.is_null() {
                        std::ptr::copy_nonoverlapping(
                            data as *const f32,
                            packet.as_mut_ptr(),
                            sample_count,
                        );
                    }
                    if let Err(error) = capture.ReleaseBuffer(frames) {
                        result = Err(format!("Capture ReleaseBuffer: {error}"));
                        break;
                    }
                    processor.process(&mut packet, control);
                    queue.write(&packet);
                    queue.trim_to_frames(max_frames);
                }
            } else if signaled == WAIT_OBJECT_0 + 1 {
                let padding = match render_client.GetCurrentPadding() {
                    Ok(padding) => padding,
                    Err(error) => {
                        result = Err(format!("Render GetCurrentPadding: {error}"));
                        break;
                    }
                };
                let frames_to_write = render_frames.saturating_sub(padding);
                if frames_to_write == 0 {
                    continue;
                }
                let sample_count = frames_to_write as usize * CHANNELS;
                if render_buffer.len() < sample_count {
                    render_buffer.resize(sample_count, 0.0);
                }
                let read = queue.read(&mut render_buffer[..sample_count]);
                if read < sample_count {
                    render_buffer[read..sample_count].fill(0.0);
                }
                let destination = match render.GetBuffer(frames_to_write) {
                    Ok(destination) => destination,
                    Err(error) => {
                        result = Err(format!("Render GetBuffer: {error}"));
                        break;
                    }
                };
                std::ptr::copy_nonoverlapping(
                    render_buffer.as_ptr(),
                    destination as *mut f32,
                    sample_count,
                );
                if let Err(error) = render.ReleaseBuffer(frames_to_write, 0) {
                    result = Err(format!("Render ReleaseBuffer: {error}"));
                    break;
                }
            }
            if result.is_err() {
                break;
            }
        }

        let _ = capture_client.Stop();
        let _ = render_client.Stop();
        result
    }
}

// ---------------------------------------------------------------------------
// Manager
// ---------------------------------------------------------------------------

struct BoostState {
    initialized: bool,
    restore_volume: f32,
    virtual_muted: bool,
    loaded_from_settings: bool,
    faulted: bool,
    retry_after: Option<Instant>,
    last_seen: Option<Instant>,
    pipelines: HashMap<String, BoostPipeline>,
}

impl BoostState {
    fn new(loaded_from_settings: bool) -> Self {
        Self {
            initialized: false,
            restore_volume: 1.0,
            virtual_muted: false,
            loaded_from_settings,
            faulted: false,
            retry_after: None,
            last_seen: None,
            pipelines: HashMap::new(),
        }
    }
}

pub struct BoostManager {
    states: HashMap<String, BoostState>,
    pending_loaded: HashSet<String>,
    pending_mutes: HashMap<String, bool>,
}

impl BoostManager {
    pub fn new(initial_boosts: &BTreeMap<String, i32>) -> Self {
        let pending_loaded = initial_boosts
            .iter()
            .filter(|(_, percent)| **percent > MIN_BOOST_PERCENT)
            .map(|(id, _)| id.to_ascii_lowercase())
            .collect();
        Self {
            states: HashMap::new(),
            pending_loaded,
            pending_mutes: HashMap::new(),
        }
    }

    pub fn virtual_muted(&self, app_id: &str) -> Option<bool> {
        let state = self.states.get(&app_id.to_ascii_lowercase())?;
        if state.initialized {
            Some(state.virtual_muted)
        } else {
            None
        }
    }

    pub fn set_virtual_muted(&mut self, app_id: &str, muted: bool) {
        let key = app_id.to_ascii_lowercase();
        if let Some(state) = self.states.get_mut(&key) {
            state.virtual_muted = muted;
        } else {
            self.pending_mutes.insert(key, muted);
        }
    }

    pub fn output_peak(&self, app_id: &str) -> f32 {
        let Some(state) = self.states.get(&app_id.to_ascii_lowercase()) else {
            return 0.0;
        };
        state
            .pipelines
            .values()
            .map(|pipeline| pipeline.output_peak())
            .fold(0.0f32, f32::max)
    }

    pub fn update(&mut self, leaves: &[Leaf], settings: &Settings, own_pid: u32) {
        let now = Instant::now();

        // Create states for boosts configured in settings.
        for (app_id, percent) in &settings.boosts {
            let key = app_id.to_ascii_lowercase();
            if *percent > MIN_BOOST_PERCENT && !self.states.contains_key(&key) {
                let loaded = self.pending_loaded.remove(&key);
                self.states.insert(key, BoostState::new(loaded));
            }
        }

        // Remove boosts that were turned off.
        let stale: Vec<String> = self
            .states
            .keys()
            .filter(|id| settings.boost_percent(id) <= MIN_BOOST_PERCENT)
            .cloned()
            .collect();
        for id in stale {
            if let Some(mut state) = self.states.remove(&id) {
                state.pipelines.clear();
                if state.initialized {
                    let matches: Vec<&Leaf> =
                        leaves.iter().filter(|leaf| leaf.matches(&id)).collect();
                    restore_state(&state, &matches);
                }
            }
        }

        if self.states.is_empty() {
            return;
        }

        // Never leave our own sessions attenuated while a pipeline is active.
        if self
            .states
            .values()
            .any(|state| !state.pipelines.is_empty())
        {
            for leaf in leaves.iter().filter(|leaf| leaf.pid == own_pid) {
                leaf.set_raw(1.0, false);
            }
        }

        let mut parents: Option<HashMap<u32, u32>> = None;
        let ids: Vec<String> = self.states.keys().cloned().collect();

        for id in ids {
            let boost_percent = settings.boost_percent(&id);
            if boost_percent <= MIN_BOOST_PERCENT {
                continue;
            }
            let Some(state) = self.states.get_mut(&id) else {
                continue;
            };
            let matches: Vec<&Leaf> = leaves.iter().filter(|leaf| leaf.matches(&id)).collect();
            if matches.is_empty() {
                state.pipelines.clear();
                if state.initialized
                    && state
                        .last_seen
                        .map_or(true, |seen| now.duration_since(seen) > Duration::from_millis(1500))
                {
                    state.initialized = false;
                }
                continue;
            }
            state.last_seen = Some(now);

            if !state.initialized {
                let first = matches[0];
                let raw_volume = first.volume;
                let raw_muted = first.muted;
                if state.loaded_from_settings
                    && (raw_volume - SESSION_ATTENUATION).abs() <= 0.0001
                    && !raw_muted
                {
                    // Recover from an earlier process that stopped while the
                    // source session was attenuated.
                    state.restore_volume = 1.0;
                } else {
                    state.restore_volume = raw_volume.clamp(0.0, 1.0);
                }
                state.virtual_muted = raw_muted;
                if let Some(pending) = self.pending_mutes.remove(&id) {
                    state.virtual_muted = pending;
                }
                state.initialized = true;
                state.loaded_from_settings = false;
            }

            if state.faulted {
                if state.retry_after.map_or(false, |after| now < after) {
                    state.pipelines.clear();
                    restore_state(state, &matches);
                    continue;
                }
                state.faulted = false;
            }

            if let Some(message) = state
                .pipelines
                .values()
                .find_map(|pipeline| pipeline.fault_message())
            {
                handle_failure(state, &matches, &message, now);
                continue;
            }

            // Root targets: merge matched processes that are parent/child of
            // each other so only one capture pipeline covers the tree.
            let pid_set: HashSet<u32> = matches.iter().map(|leaf| leaf.pid).collect();
            if parents.is_none() && pid_set.len() > 1 {
                parents = Some(sys::process_parent_map());
            }
            let mut desired: HashMap<String, (String, u32)> = HashMap::new();
            for leaf in &matches {
                let mut root = leaf.pid;
                if let Some(map) = &parents {
                    let mut current = leaf.pid;
                    for _ in 0..64 {
                        match map.get(&current) {
                            Some(&parent)
                                if parent > 0 && parent != current && pid_set.contains(&parent) =>
                            {
                                root = parent;
                                current = parent;
                            }
                            _ => break,
                        }
                    }
                }
                let key = format!("{}|{}", leaf.device_id, root);
                desired
                    .entry(key)
                    .or_insert_with(|| (leaf.device_id.clone(), root));
            }

            // Keep the original Windows streams almost silent while the
            // processed copy is audible.
            for leaf in &matches {
                leaf.set_raw(SESSION_ATTENUATION, false);
            }

            let obsolete: Vec<String> = state
                .pipelines
                .keys()
                .filter(|key| !desired.contains_key(*key))
                .cloned()
                .collect();
            for key in obsolete {
                state.pipelines.remove(&key);
            }

            let gain = if state.virtual_muted {
                0.0
            } else {
                RECOVERY_GAIN * (boost_percent as f32 / 100.0)
            };
            let mut failure: Option<String> = None;
            for (key, (device_id, root_pid)) in &desired {
                if !state.pipelines.contains_key(key) {
                    match BoostPipeline::start(*root_pid, device_id.clone(), gain) {
                        Ok(pipeline) => {
                            state.pipelines.insert(key.clone(), pipeline);
                        }
                        Err(error) => {
                            failure = Some(error);
                            break;
                        }
                    }
                }
            }
            if let Some(message) = failure {
                handle_failure(state, &matches, &message, now);
                continue;
            }
            for pipeline in state.pipelines.values() {
                pipeline.set_target_gain(gain);
            }
        }
    }

    /// Stops every pipeline and restores the original session volumes.
    pub fn shutdown(&mut self, leaves: &[Leaf]) {
        for (id, mut state) in self.states.drain() {
            state.pipelines.clear();
            if state.initialized {
                let matches: Vec<&Leaf> = leaves.iter().filter(|leaf| leaf.matches(&id)).collect();
                restore_state(&state, &matches);
            }
        }
        self.pending_mutes.clear();
    }
}

fn restore_state(state: &BoostState, matches: &[&Leaf]) {
    let volume = state.restore_volume.clamp(0.0, 1.0);
    for leaf in matches {
        leaf.set_raw(volume, state.virtual_muted);
    }
}

fn handle_failure(state: &mut BoostState, matches: &[&Leaf], message: &str, now: Instant) {
    eprintln!("eartrumpet: boost pipeline failure: {message}");
    state.pipelines.clear();
    state.faulted = true;
    state.retry_after = Some(now + Duration::from_secs(2));
    restore_state(state, matches);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manager_starts_with_no_states() {
        let boosts = BTreeMap::new();
        let manager = BoostManager::new(&boosts);
        assert!(!manager.pending_loaded.contains("chrome.exe"));
        assert_eq!(manager.virtual_muted("chrome.exe"), None);
        assert_eq!(manager.output_peak("chrome.exe"), 0.0);
    }

    #[test]
    fn pending_boosts_are_remembered_for_recovery() {
        let mut boosts = BTreeMap::new();
        boosts.insert("chrome.exe".to_string(), 250);
        let manager = BoostManager::new(&boosts);
        assert!(manager.pending_loaded.contains("chrome.exe"));
        assert!(manager.pending_loaded.len() == 1);
    }
}
