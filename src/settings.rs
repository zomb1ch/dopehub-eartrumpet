//! Persistent settings for EarTrumpet+ (stored in the module data directory).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const MIN_BOOST_PERCENT: i32 = 100;
pub const MAX_BOOST_PERCENT: i32 = 500;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(default)]
pub struct Hotkey {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub win: bool,
    /// Win32 virtual-key code. Zero means "not assigned".
    pub vk: u32,
}

impl Hotkey {
    pub fn is_set(&self) -> bool {
        self.vk != 0
    }

    pub fn modifiers(&self) -> u32 {
        let mut m = 0u32;
        if self.alt {
            m |= 0x0001;
        }
        if self.ctrl {
            m |= 0x0002;
        }
        if self.shift {
            m |= 0x0004;
        }
        if self.win {
            m |= 0x0008;
        }
        m
    }

    pub fn label(&self) -> String {
        if !self.is_set() {
            return String::new();
        }
        let mut parts: Vec<String> = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".into());
        }
        if self.alt {
            parts.push("Alt".into());
        }
        if self.shift {
            parts.push("Shift".into());
        }
        if self.win {
            parts.push("Win".into());
        }
        parts.push(vk_name(self.vk));
        parts.join(" + ")
    }
}

pub fn vk_name(vk: u32) -> String {
    match vk {
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0D => "Enter".into(),
        0x13 => "Pause".into(),
        0x14 => "CapsLock".into(),
        0x1B => "Esc".into(),
        0x20 => "Space".into(),
        0x21 => "PageUp".into(),
        0x22 => "PageDown".into(),
        0x23 => "End".into(),
        0x24 => "Home".into(),
        0x25 => "←".into(),
        0x26 => "↑".into(),
        0x27 => "→".into(),
        0x28 => "↓".into(),
        0x2C => "PrintScreen".into(),
        0x2D => "Insert".into(),
        0x2E => "Delete".into(),
        0x5B => "Win".into(),
        0x5C => "RWin".into(),
        0x5D => "Menu".into(),
        0x6A => "Num *".into(),
        0x6B => "Num +".into(),
        0x6D => "Num -".into(),
        0x6E => "Num .".into(),
        0x6F => "Num /".into(),
        0xBA => ";".into(),
        0xBB => "=".into(),
        0xBC => ",".into(),
        0xBD => "-".into(),
        0xBE => ".".into(),
        0xBF => "/".into(),
        0xC0 => "`".into(),
        0xDB => "[".into(),
        0xDC => "\\".into(),
        0xDD => "]".into(),
        0xDE => "'".into(),
        0x90 => "NumLock".into(),
        0x91 => "ScrollLock".into(),
        0xA0 => "LShift".into(),
        0xA1 => "RShift".into(),
        0xA2 => "LCtrl".into(),
        0xA3 => "RCtrl".into(),
        0xA4 => "LAlt".into(),
        0xA5 => "RAlt".into(),
        v if (0x30..=0x39).contains(&v) => ((v as u8) as char).to_string(),
        v if (0x41..=0x5A).contains(&v) => ((v as u8) as char).to_string(),
        v if (0x60..=0x69).contains(&v) => format!("Num {}", v - 0x60),
        v if (0x70..=0x87).contains(&v) => format!("F{}", v - 0x6F),
        other => format!("VK {other:02X}"),
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
#[serde(default)]
pub struct Hotkeys {
    pub open_flyout: Hotkey,
    pub open_mixer: Hotkey,
    pub open_settings: Hotkey,
    pub volume_up: Hotkey,
    pub volume_down: Hotkey,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Default)]
pub struct HiddenProcess {
    pub exe: String,
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct Settings {
    pub hidden_processes: Vec<HiddenProcess>,
    pub boosts: BTreeMap<String, i32>,
    pub hotkeys: Hotkeys,
    pub has_shown_first_run: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hidden_processes: Vec::new(),
            boosts: BTreeMap::new(),
            hotkeys: Hotkeys::default(),
            has_shown_first_run: false,
        }
    }
}

impl Settings {
    pub fn load(dir: &Path) -> Self {
        let path = dir.join("settings.json");
        match fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str::<Settings>(&text).unwrap_or_default(),
            Err(_) => Settings::default(),
        }
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        fs::create_dir_all(dir)?;
        let path = dir.join("settings.json");
        let tmp = dir.join("settings.json.tmp");
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        fs::write(&tmp, text)?;
        // Atomic replace on Windows: rename over an existing file can fail, so
        // fall back to copy + remove.
        if fs::rename(&tmp, &path).is_err() {
            fs::copy(&tmp, &path)?;
            let _ = fs::remove_file(&tmp);
        }
        Ok(())
    }

    pub fn is_hidden(&self, exe: &str) -> bool {
        self.hidden_processes
            .iter()
            .any(|p| p.exe.eq_ignore_ascii_case(exe))
    }

    pub fn hide(&mut self, exe: &str, name: &str) -> bool {
        let exe = exe.trim();
        if exe.is_empty() || self.is_hidden(exe) {
            return false;
        }
        let name = if name.trim().is_empty() { exe } else { name.trim() };
        self.hidden_processes.push(HiddenProcess {
            exe: exe.to_string(),
            name: name.to_string(),
        });
        true
    }

    pub fn unhide(&mut self, exe: &str) -> bool {
        let before = self.hidden_processes.len();
        self.hidden_processes
            .retain(|p| !p.exe.eq_ignore_ascii_case(exe.trim()));
        self.hidden_processes.len() != before
    }

    pub fn boost_percent(&self, app_id: &str) -> i32 {
        self.boosts
            .get(&app_id.to_ascii_lowercase())
            .copied()
            .unwrap_or(MIN_BOOST_PERCENT)
            .clamp(MIN_BOOST_PERCENT, MAX_BOOST_PERCENT)
    }

    pub fn set_boost(&mut self, app_id: &str, percent: i32) -> i32 {
        let key = app_id.trim().to_ascii_lowercase();
        let percent = percent.clamp(MIN_BOOST_PERCENT, MAX_BOOST_PERCENT);
        if percent <= MIN_BOOST_PERCENT {
            self.boosts.remove(&key);
        } else {
            self.boosts.insert(key, percent);
        }
        percent
    }
}

/// Directory where the module keeps its data. DopeHub passes DOPE_HUB_DATA_DIR
/// and keeps that folder across updates; when the program is started directly
/// it falls back to the folder next to the executable (portable mode).
pub fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("DOPE_HUB_DATA_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_label_is_human_readable() {
        let hk = Hotkey {
            ctrl: true,
            alt: true,
            shift: false,
            win: false,
            vk: 0x41,
        };
        assert_eq!(hk.label(), "Ctrl + Alt + A");
        assert_eq!(Hotkey::default().label(), "");
        assert_eq!(
            Hotkey {
                vk: 0x7B,
                ..Default::default()
            }
            .label(),
            "F12"
        );
    }

    #[test]
    fn hidden_processes_are_case_insensitive() {
        let mut s = Settings::default();
        assert!(s.hide("Chrome.exe", "Google Chrome"));
        assert!(!s.hide("chrome.exe", "dupe"));
        assert!(s.is_hidden("CHROME.EXE"));
        assert!(s.unhide("chrome.exe"));
        assert!(!s.is_hidden("chrome.exe"));
        assert!(!s.unhide("chrome.exe"));
    }

    #[test]
    fn boost_is_clamped_and_removed_at_100() {
        let mut s = Settings::default();
        assert_eq!(s.set_boost("Spotify.exe", 900), 500);
        assert_eq!(s.boost_percent("spotify.exe"), 500);
        assert_eq!(s.set_boost("Spotify.exe", 250), 250);
        assert_eq!(s.boost_percent("SPOTIFY.EXE"), 250);
        assert_eq!(s.set_boost("spotify.exe", 100), 100);
        assert_eq!(s.boost_percent("spotify.exe"), 100);
        assert!(s.boosts.is_empty());
    }

    #[test]
    fn settings_roundtrip() {
        let dir = std::env::temp_dir().join(format!("etp-settings-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let mut s = Settings::default();
        s.hide("game.exe", "Game");
        s.set_boost("game.exe", 300);
        s.hotkeys.open_flyout = Hotkey {
            ctrl: true,
            shift: true,
            vk: 0x4B,
            ..Default::default()
        };
        s.has_shown_first_run = true;
        s.save(&dir).unwrap();
        let loaded = Settings::load(&dir);
        assert_eq!(loaded.hidden_processes, s.hidden_processes);
        assert_eq!(loaded.boost_percent("game.exe"), 300);
        assert_eq!(loaded.hotkeys.open_flyout.label(), "Ctrl + Shift + K");
        assert!(loaded.has_shown_first_run);
        let _ = fs::remove_dir_all(&dir);
    }
}
