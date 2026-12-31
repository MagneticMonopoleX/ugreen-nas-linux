//! Configuration persistence and path resolution for UGREEN NAS Tauri client.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub nas_url: String,
    pub saved_urls: Vec<String>,
    pub verify_tls: bool,
    pub language: String,
    pub zoom_factor: f64,
    pub player_backend: String,
    pub custom_player_cmd: String,
    pub mpv_source: String,
    pub bundled_mpv_config: String,
    pub hdr_enabled: bool,
    pub hwdec: String,
    pub extra_mpv_args: Vec<String>,
    pub syncthing_enabled: bool,
    pub syncthing_port: u16,
    pub syncthing_bin: String,
    pub minimize_to_tray: bool,
    pub start_minimized: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            nas_url: String::new(),
            saved_urls: Vec::new(),
            verify_tls: false,
            language: "en-US".to_string(),
            zoom_factor: 1.0,
            player_backend: "mpv".to_string(),
            custom_player_cmd: String::new(),
            mpv_source: "path_fallback".to_string(),
            bundled_mpv_config: String::new(),
            hdr_enabled: true,
            hwdec: "auto-safe".to_string(),
            extra_mpv_args: Vec::new(),
            syncthing_enabled: true,
            syncthing_port: 8395,
            syncthing_bin: String::new(),
            minimize_to_tray: true,
            start_minimized: false,
        }
    }
}

impl AppConfig {
    pub fn add_saved_url(&mut self, url: &str) {
        let normalized = normalize_nas_url(url);
        if normalized.is_empty() {
            return;
        }
        self.nas_url = normalized.clone();
        self.saved_urls.retain(|u| u != &normalized);
        self.saved_urls.insert(0, normalized);
        self.saved_urls.truncate(10);
    }
}

pub fn config_dir() -> PathBuf {
    let base = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    let primary = base.join("ugreen-nas-linux");
    if primary.exists() {
        return primary;
    }
    let legacy = base.join("ugreen-nas-tauri");
    if legacy.exists() {
        return legacy;
    }
    primary
}

pub fn app_data_dir() -> PathBuf {
    let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
    let primary = base.join("ugreen-nas-linux");
    if primary.exists() {
        return primary;
    }
    let legacy = base.join("ugreen-nas-tauri");
    if legacy.exists() {
        return legacy;
    }
    primary
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

pub fn frontend_cache_dir() -> PathBuf {
    if let Ok(custom) = std::env::var("UGREEN_FRONTEND_DIR") {
        let p = PathBuf::from(custom);
        if !p.as_os_str().is_empty() {
            return p;
        }
    }
    app_data_dir().join("frontend")
}

pub fn syncthing_root_dir() -> PathBuf {
    config_dir().join("syncthing")
}

pub fn normalize_nas_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains("://") {
        trimmed.to_string()
    } else if trimmed.contains(":9443") || trimmed.contains(":8443") || trimmed.contains(":443") {
        format!("https://{trimmed}")
    } else {
        format!("http://{trimmed}")
    }
}

pub fn load_config_from(path: &Path) -> AppConfig {
    let Ok(bytes) = fs::read_to_string(path) else {
        return AppConfig::default();
    };
    serde_json::from_str(&bytes).unwrap_or_default()
}

pub fn load_config() -> AppConfig {
    load_config_from(&config_file())
}

pub fn save_config_to(cfg: &AppConfig, path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    let json = serde_json::to_string_pretty(cfg).unwrap_or_else(|_| "{}".to_string());
    fs::write(&tmp, format!("{json}\n"))?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn save_config(cfg: &AppConfig) -> std::io::Result<()> {
    save_config_to(cfg, &config_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_nas_url() {
        assert_eq!(normalize_nas_url("syj.duckdns.org:9443/"), "https://syj.duckdns.org:9443");
        assert_eq!(normalize_nas_url("nas.example.com:8443"), "https://nas.example.com:8443");
        assert_eq!(normalize_nas_url("192.168.1.50:9999"), "http://192.168.1.50:9999");
        assert_eq!(normalize_nas_url("https://nas.local:9443/"), "https://nas.local:9443");
        assert_eq!(normalize_nas_url(""), "");
    }

    #[test]
    fn test_config_roundtrip() {
        let dir = std::env::temp_dir().join(format!("ugreen_cfg_{}", uuid::Uuid::new_v4()));
        let path = dir.join("config.json");
        let mut cfg = AppConfig::default();
        cfg.add_saved_url("https://nas.example.com:9443/");
        cfg.hdr_enabled = false;
        save_config_to(&cfg, &path).unwrap();

        let loaded = load_config_from(&path);
        assert_eq!(loaded.nas_url, "https://nas.example.com:9443");
        assert_eq!(loaded.saved_urls, vec!["https://nas.example.com:9443"]);
        assert!(!loaded.hdr_enabled);
        let _ = fs::remove_dir_all(dir);
    }
}
