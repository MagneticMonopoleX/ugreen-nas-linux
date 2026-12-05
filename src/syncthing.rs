//! Native Linux Syncthing daemon supervisor matching UGREEN Sync & Backup protocol.

use crate::config::{app_data_dir, syncthing_root_dir, AppConfig};
use flate2::read::GzDecoder;
use md5::{Digest, Md5};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

#[cfg(has_embedded_syncthing)]
static EMBEDDED_SYNCTHING_GZ: &[u8] = include_bytes!("../resources/bin/syncthing.gz");

pub fn compute_ugreen_syncthing_api_key(uid: &str, device_sn: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(format!("{uid}{device_sn}UGREEN_Nas_Pro").as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    hex.chars().take(16).collect()
}

pub fn bundled_syncthing_path() -> PathBuf {
    app_data_dir().join("bin").join("syncthing")
}

#[cfg(has_embedded_syncthing)]
pub fn ensure_embedded_syncthing() -> Option<PathBuf> {
    let dest = bundled_syncthing_path();
    let marker = dest.with_extension("gz_len");
    let expected_marker = format!("{}", EMBEDDED_SYNCTHING_GZ.len());

    if let Ok(meta) = fs::metadata(&dest) {
        if meta.is_file() && (meta.permissions().mode() & 0o111) != 0 {
            if fs::read_to_string(&marker).ok().as_deref() == Some(expected_marker.as_str()) {
                return Some(dest);
            }
        }
    }

    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).ok()?;
    }

    let mut dec = GzDecoder::new(EMBEDDED_SYNCTHING_GZ);
    let mut plain = Vec::with_capacity(EMBEDDED_SYNCTHING_GZ.len() * 2);
    dec.read_to_end(&mut plain).ok()?;

    let tmp = dest.with_extension(format!("tmp.{}", uuid::Uuid::new_v4().simple()));
    fs::write(&tmp, &plain).ok()?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).ok()?;
    fs::rename(&tmp, &dest).ok()?;
    let _ = fs::write(&marker, expected_marker);
    Some(dest)
}

#[cfg(not(has_embedded_syncthing))]
pub fn ensure_embedded_syncthing() -> Option<PathBuf> {
    None
}

fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

pub fn find_syncthing_binary(configured: &str) -> Option<PathBuf> {
    if !configured.trim().is_empty() {
        let p = PathBuf::from(configured.trim());
        if is_executable(&p) {
            return Some(p);
        }
    }
    if let Some(embedded) = ensure_embedded_syncthing() {
        return Some(embedded);
    }

    let mut candidates = Vec::new();
    candidates.push(bundled_syncthing_path());
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            candidates.push(dir.join("syncthing"));
        }
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local/bin/syncthing"));
    }
    candidates.push(PathBuf::from("/usr/bin/syncthing"));

    candidates.into_iter().find(|cand| is_executable(cand))
}

fn is_port_open(port: u16) -> bool {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok()
}

pub fn patch_syncthing_config_xml(home_dir: &Path, api_key: &str, gui_addr: &str) {
    let cfg_path = home_dir.join("config.xml");
    let Ok(mut xml) = fs::read_to_string(&cfg_path) else {
        return;
    };
    if let (Some(s), Some(e)) = (xml.find("<address>"), xml.find("</address>")) {
        if s < e {
            xml.replace_range(s + 9..e, gui_addr);
        }
    }
    if let (Some(s), Some(e)) = (xml.find("<apikey>"), xml.find("</apikey>")) {
        if s < e {
            xml.replace_range(s + 8..e, api_key);
        }
    } else if let Some(gui_end) = xml.find("</gui>") {
        xml.insert_str(gui_end, &format!("    <apikey>{api_key}</apikey>\n    "));
    }
    let _ = fs::write(&cfg_path, xml);
}

pub fn ensure_nogui_assets_dir() -> Option<PathBuf> {
    let root = app_data_dir().join("st_nogui");
    let default_theme = root.join("default");
    fs::create_dir_all(&default_theme).ok()?;
    let stub = default_theme.join("index.html");
    if !stub.exists() {
        let _ = fs::write(&stub, b"Syncthing REST API only");
    }
    Some(root)
}

pub struct SyncthingManager {
    pub port: u16,
    pub configured_bin: String,
    pub enabled: bool,
    child: Mutex<Option<(PathBuf, Child)>>,
}

impl SyncthingManager {
    pub fn new(cfg: &AppConfig) -> Self {
        Self {
            port: if cfg.syncthing_port == 0 { 8395 } else { cfg.syncthing_port },
            configured_bin: cfg.syncthing_bin.clone(),
            enabled: cfg.syncthing_enabled,
            child: Mutex::new(None),
        }
    }

    pub fn is_running(&self) -> bool {
        if let Ok(mut guard) = self.child.lock() {
            if let Some((_, ref mut child)) = *guard {
                if let Ok(None) = child.try_wait() {
                    return true;
                }
            }
        }
        is_port_open(self.port)
    }

    pub fn start(&self, uid_sn: &str) -> Value {
        if !self.enabled {
            return json!({"ok": false, "reason": "disabled"});
        }
        let Some(binary) = find_syncthing_binary(&self.configured_bin) else {
            return json!({
                "ok": false,
                "reason": "missing_binary",
                "message": "Syncthing binary not bundled or installed. Run scripts/fetch-syncthing.sh or install syncthing."
            });
        };

        let seed = if uid_sn.is_empty() { "default" } else { uid_sn };
        let api_key = compute_ugreen_syncthing_api_key(seed, "");
        let home_dir = syncthing_root_dir().join(seed);
        let _ = fs::create_dir_all(&home_dir);
        let gui_addr = format!("127.0.0.1:{}", self.port);

        let mut guard = self.child.lock().unwrap();
        if let Some((ref cur_home, ref mut proc)) = *guard {
            if matches!(proc.try_wait(), Ok(None)) && cur_home == &home_dir {
                return json!({"ok": true, "pid": proc.id(), "port": self.port, "api_key": api_key});
            }
            let _ = proc.kill();
            let _ = proc.wait();
            *guard = None;
        }

        if is_port_open(self.port) {
            return json!({"ok": true, "external": true, "port": self.port, "api_key": api_key});
        }

        if !home_dir.join("config.xml").exists() {
            let _ = Command::new(&binary)
                .args(["generate", &format!("--home={}", home_dir.display())])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        patch_syncthing_config_xml(&home_dir, &api_key, &gui_addr);

        let log_stdout = OpenOptions::new()
            .create(true)
            .append(true)
            .open(home_dir.join("syncthing.log"))
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());

        let log_stderr = OpenOptions::new()
            .create(true)
            .append(true)
            .open(home_dir.join("syncthing.log"))
            .map(Stdio::from)
            .unwrap_or_else(|_| Stdio::null());

        let mut args = vec![
            "serve".to_string(),
            "--no-browser".to_string(),
            "--no-upgrade".to_string(),
            "--no-port-probing".to_string(),
            format!("--home={}", home_dir.display()),
            format!("--gui-address=http://{gui_addr}"),
            format!("--gui-apikey={api_key}"),
            "--allow-newer-config".to_string(),
        ];
        if let Some(nogui_dir) = ensure_nogui_assets_dir() {
            args.push(format!("--debug-gui-assets-dir={}", nogui_dir.display()));
        }

        match Command::new(&binary)
            .args(&args)
            .stdout(log_stdout)
            .stderr(log_stderr)
            .spawn()
        {
            Ok(child) => {
                let pid = child.id();
                *guard = Some((home_dir, child));
                json!({"ok": true, "pid": pid, "port": self.port, "api_key": api_key})
            }
            Err(err) => json!({"ok": false, "reason": "spawn_error", "message": err.to_string()}),
        }
    }

    pub fn stop(&self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some((_, mut proc)) = guard.take() {
                let _ = proc.kill();
                let _ = proc.wait();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deterministic_api_key() {
        let key = compute_ugreen_syncthing_api_key("1000", "DEMO000000000001");
        assert_eq!(key.len(), 16);
        assert_eq!(key, compute_ugreen_syncthing_api_key("1000", "DEMO000000000001"));
    }

    #[test]
    fn test_patch_config_xml() {
        let dir = std::env::temp_dir().join(format!("ugreen_st_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config.xml");
        fs::write(&cfg, "<configuration><gui><address>127.0.0.1:8384</address><apikey>old</apikey></gui></configuration>").unwrap();
        patch_syncthing_config_xml(&dir, "abcd1234abcd1234", "127.0.0.1:8395");
        let updated = fs::read_to_string(&cfg).unwrap();
        assert!(updated.contains("<address>127.0.0.1:8395</address>"));
        assert!(updated.contains("<apikey>abcd1234abcd1234</apikey>"));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn test_nogui_assets_stub_created() {
        let dir = ensure_nogui_assets_dir().expect("nogui dir should create");
        let stub = dir.join("default").join("index.html");
        assert!(stub.is_file());
        let body = fs::read_to_string(stub).unwrap();
        assert!(!body.contains("<script"));
    }

    #[cfg(has_embedded_syncthing)]
    #[test]
    fn test_embedded_syncthing_extracts_and_runs() {
        let bin = find_syncthing_binary("").expect("embedded syncthing should extract");
        assert!(bin.is_file());
        let out = Command::new(&bin).arg("--version").output().unwrap();
        assert!(out.status.success());
        let ver = String::from_utf8_lossy(&out.stdout);
        assert!(ver.contains("syncthing"), "unexpected --version: {ver}");
    }
}
