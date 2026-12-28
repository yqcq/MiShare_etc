//! Persistent user preferences for the Windows GUI.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionPolicy {
    /// Same-LAN connects immediately; isolated networks idle on BLE and upgrade to
    /// concurrent Wi-Fi Direct on demand (with idle auto-downgrade back to BLE).
    SmartPower,
    /// Same-LAN connects immediately; isolated networks immediately upgrade to
    /// concurrent Wi-Fi Direct in a single BLE handshake.
    PreferDirect,
    /// Always stay on BLE unless the user manually requests LAN/Direct.
    BleOnly,
}

impl Default for ConnectionPolicy {
    fn default() -> Self {
        Self::SmartPower
    }
}

impl ConnectionPolicy {
    pub fn from_index(idx: i32) -> Self {
        match idx {
            1 => Self::PreferDirect,
            2 => Self::BleOnly,
            _ => Self::SmartPower,
        }
    }

    pub fn to_index(self) -> i32 {
        match self {
            Self::SmartPower => 0,
            Self::PreferDirect => 1,
            Self::BleOnly => 2,
        }
    }
}

pub fn idle_timeout_from_index(idx: i32) -> u64 {
    match idx {
        0 => 60,
        1 => 180,
        2 => 300,
        3 => 600,
        _ => 0,
    }
}

pub fn idle_timeout_to_index(secs: u64) -> i32 {
    match secs {
        60 => 0,
        180 => 1,
        300 => 2,
        600 => 3,
        0 => 4,
        _ => 1,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiSettings {
    pub minimize_to_tray: bool,
    pub start_minimized: bool,
    pub auto_clipboard: bool,
    pub always_receive_mishare: bool,
    pub auto_connect: bool,
    pub connection_policy: ConnectionPolicy,
    pub p2p_idle_timeout_secs: u64,
    pub preferred_device_addr: String,
    pub preferred_device_name: String,
    pub hotspot_ssid: String,
    pub device_name: String,
    pub download_dir: String,
}

impl Default for GuiSettings {
    fn default() -> Self {
        Self {
            minimize_to_tray: true,
            start_minimized: false,
            auto_clipboard: true,
            always_receive_mishare: true,
            auto_connect: true,
            connection_policy: ConnectionPolicy::SmartPower,
            p2p_idle_timeout_secs: 180,
            preferred_device_addr: String::new(),
            preferred_device_name: String::new(),
            hotspot_ssid: String::new(),
            device_name: "HyperClix Windows".into(),
            download_dir: default_download_dir().to_string_lossy().into_owned(),
        }
    }
}

pub fn default_download_dir() -> PathBuf {
    if let Ok(profile) = std::env::var("USERPROFILE") {
        return Path::new(&profile).join("Downloads").join("HyperClix");
    }
    PathBuf::from("HyperClix-Downloads")
}

pub fn data_dir() -> PathBuf {
    hyperclix_core::paths::accounts_dir()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn settings_path() -> PathBuf {
    data_dir().join("win-gui-settings.json")
}

pub fn clipboard_cache_dir() -> PathBuf {
    data_dir().join("clipboard-cache")
}

pub fn load() -> GuiSettings {
    let path = settings_path();
    let Ok(bytes) = fs::read(&path) else {
        return GuiSettings::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

pub fn save(settings: &GuiSettings) -> Result<()> {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    let json = serde_json::to_vec_pretty(settings)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json).with_context(|| format!("failed to write {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("failed to replace {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::GuiSettings;

    #[test]
    fn loads_legacy_settings_with_new_defaults() {
        let legacy = r#"{"minimize_to_tray":false,"auto_clipboard":true,"device_name":"My PC"}"#;
        let parsed: GuiSettings = serde_json::from_str(legacy).unwrap();
        assert!(!parsed.minimize_to_tray);
        assert!(parsed.auto_clipboard);
        assert_eq!(parsed.device_name, "My PC");
        assert!(parsed.always_receive_mishare);
        assert!(parsed.auto_connect);
        assert_eq!(parsed.connection_policy, super::ConnectionPolicy::SmartPower);
        assert_eq!(parsed.p2p_idle_timeout_secs, 180);
        assert!(parsed.preferred_device_addr.is_empty());
        assert!(parsed.hotspot_ssid.is_empty());
    }
}
