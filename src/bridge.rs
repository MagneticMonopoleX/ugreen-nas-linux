//! DesktopBridge handling mainProcess, ipcRenderer, fs, shell, dialog, CloudWindow, and video/sync actions.

use crate::config::{config_dir, frontend_cache_dir, normalize_nas_url, save_config, AppConfig};
use crate::discovery::{discover_lan_nas, resolve_local_hostname, wake_on_lan};
use crate::player::NativeVideoPlayer;
use crate::syncthing::SyncthingManager;
use crate::transport::TransferManager;
use base64::Engine as _;
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

#[derive(Clone)]
pub struct DesktopBridge {
    pub cfg: Arc<Mutex<AppConfig>>,
    pub upstream_url: Arc<Mutex<String>>,
    pub proxy_base_url: Arc<Mutex<String>>,
    pub event_tx: tokio::sync::broadcast::Sender<(String, Value)>,
    pub transfer_progress_tx: tokio::sync::broadcast::Sender<(String, u64)>,
    pub transfers: TransferManager,
    pub player: Arc<NativeVideoPlayer>,
    pub syncthing: Arc<SyncthingManager>,
    pub app_handle: Arc<Mutex<Option<AppHandle>>>,
}

impl DesktopBridge {
    pub fn new(
        cfg: Arc<Mutex<AppConfig>>,
        upstream_url: Arc<Mutex<String>>,
        proxy_base_url: Arc<Mutex<String>>,
        event_tx: tokio::sync::broadcast::Sender<(String, Value)>,
        transfer_progress_tx: tokio::sync::broadcast::Sender<(String, u64)>,
    ) -> Self {
        let transfers = TransferManager::new(transfer_progress_tx.clone(), Arc::clone(&upstream_url));
        let player = Arc::new(NativeVideoPlayer::new(
            Arc::clone(&cfg),
            Arc::clone(&proxy_base_url),
            event_tx.clone(),
        ));
        let syncthing = Arc::new(SyncthingManager::new(&cfg.lock().unwrap()));
        Self {
            cfg,
            upstream_url,
            proxy_base_url,
            event_tx,
            transfer_progress_tx,
            transfers,
            player,
            syncthing,
            app_handle: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_app_handle(&self, handle: AppHandle) {
        *self.app_handle.lock().unwrap() = Some(handle);
    }

    pub fn shutdown(&self) {
        self.player.close();
        self.syncthing.stop();
    }

    pub fn handle_sync(&self, channel: &str, args: &[Value]) -> Value {
        if channel == "system" {
            let action = args.first().and_then(|v| v.as_str()).unwrap_or("");
            if action == "getUpstreamUrl" {
                return json!(self.upstream_url.lock().unwrap().clone());
            }
            if action == "getSyncthingPort" {
                return json!(self.syncthing.port);
            }
            let cfg = self.cfg.lock().unwrap();
            return match action {
                "getInstallerLang" => json!(cfg.language),
                "getLocalWinZoom" => json!(cfg.zoom_factor),
                "getUGOState" => json!(false),
                "getClientLogUploadState" => json!({"uploading": false, "progress": 0, "status": "idle"}),
                "getPcSyncTasks" => json!([]),
                _ => Value::Null,
            };
        }

        if channel == "ugos:cloud-window:request" {
            let req = args.first().cloned().unwrap_or(Value::Null);
            if req.get("type").and_then(|v| v.as_str()) == Some("identity") {
                return json!({
                    "ok": true,
                    "value": {
                        "protocolVersion": 1,
                        "role": req.get("role").and_then(|v| v.as_str()).unwrap_or("host"),
                        "name": req.get("name").and_then(|v| v.as_str()).unwrap_or("proLauncher"),
                        "instanceId": req.get("instanceId").and_then(|v| v.as_str()).unwrap_or("linux-main"),
                    }
                });
            }
            return json!({"ok": true, "value": null});
        }

        Value::Null
    }

    pub async fn handle_async(&self, channel: &str, args: &[Value]) -> Value {
        match channel {
            "system" => {
                let action = args.first().and_then(|v| v.as_str()).unwrap_or("");
                let payload = args.get(1).cloned().unwrap_or(Value::Null);
                self.handle_system_async(action, payload).await
            }
            "dialog:showOpenDialog" => {
                let opts = args.first().cloned().unwrap_or(Value::Null);
                open_native_dialog(opts).await
            }
            "mdns:resolveLocalHostname" => {
                let host = args.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
                let ips = tokio::task::spawn_blocking(move || resolve_local_hostname(&host))
                    .await
                    .unwrap_or_default();
                match ips.into_iter().next() {
                    Some(ip) => json!(ip),
                    None => Value::Null,
                }
            }
            "broadcastRequest" => {
                let req = args.first().cloned().unwrap_or(Value::Null);
                let sn = req.get("sn").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let mac = req.get("mac").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let found = discover_lan_nas().await;
                let items: Vec<Value> = found
                    .into_iter()
                    .map(|d| {
                        json!({
                            "url": d.url,
                            "ip": d.host,
                            "host": d.host,
                            "port": d.port,
                            "protocol": d.scheme,
                            "sn": if sn.is_empty() { format!("{}-{}", d.host, d.port) } else { sn.clone() },
                            "mac": mac,
                            "model": d.name,
                            "name": d.name,
                            "active": 1,
                            "isUpgrader": false,
                            "isUsbUpgrader": false,
                            "interface": ""
                        })
                    })
                    .collect();
                if sn.is_empty() && mac.is_empty() {
                    json!(items)
                } else {
                    items.into_iter().next().unwrap_or(Value::Null)
                }
            }
            "broadcastWol" => {
                let mac = args.first().and_then(|v| v.as_str()).unwrap_or("");
                json!(wake_on_lan(mac))
            }
            "getRandomPort" => {
                let port = TcpListener::bind("127.0.0.1:0")
                    .ok()
                    .and_then(|l| l.local_addr().ok())
                    .map(|a| a.port())
                    .unwrap_or(0);
                json!(port)
            }
            "getSystemInfo" => {
                let hostname = fs::read_to_string("/etc/hostname")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|_| "linux-host".to_string());
                let home = dirs::home_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|| "/home".to_string());
                json!({
                    "platform": "win32",
                    "realPlatform": "linux",
                    "osVersion": "6.0.0",
                    "arch": std::env::consts::ARCH,
                    "hostname": hostname,
                    "computerName": hostname,
                    "homedir": home,
                })
            }
            "getHomeDir" => {
                json!(dirs::home_dir()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_else(|| "/home".to_string()))
            }
            "ugos:cloud-window:request" => {
                let req = args.first().cloned().unwrap_or(Value::Null);
                self.handle_cloud_window(req)
            }
            "task-center-channel" => {
                let req = args.first().cloned().unwrap_or(Value::Null);
                let ev = req.get("event").and_then(|v| v.as_str()).unwrap_or("");
                if ev == "checkDiskSpace" {
                    let target = req.get("args").and_then(|v| v.as_str()).unwrap_or("/");
                    let check_path = if Path::new(target).exists() {
                        target.to_string()
                    } else {
                        Path::new(target)
                            .parent()
                            .filter(|p| p.exists())
                            .map(|p| p.to_string_lossy().to_string())
                            .unwrap_or_else(|| "/".to_string())
                    };
                    let free_bytes = Command::new("df")
                        .args(["-B1", "--output=avail", &check_path])
                        .output()
                        .ok()
                        .and_then(|o| String::from_utf8(o.stdout).ok())
                        .and_then(|s| s.lines().last().and_then(|l| l.trim().parse::<u64>().ok()))
                        .or_else(|| {
                            Command::new("df")
                                .args(["-kP", &check_path])
                                .output()
                                .ok()
                                .and_then(|o| String::from_utf8(o.stdout).ok())
                                .and_then(|s| {
                                    s.lines()
                                        .nth(1)
                                        .and_then(|l| l.split_whitespace().nth(3))
                                        .and_then(|v| v.parse::<u64>().ok())
                                        .map(|kb| kb.saturating_mul(1024))
                                })
                        });
                    if let Some(free) = free_bytes {
                        return json!({"ok": true, "data": {"free": free}});
                    }
                    return json!({"ok": false, "msg": "checkDiskSpace failed"});
                }
                json!({"ok": true})
            }
            _ => Value::Null,
        }
    }

    async fn handle_system_async(&self, action: &str, payload: Value) -> Value {
        match action {
            "videoPlayer" => {
                let data = if let Some(s) = payload.as_str() {
                    serde_json::from_str::<Value>(s).unwrap_or(Value::Null)
                } else {
                    payload
                };
                self.player.play_payload(data).await
            }
            "openVideoPlayer" => json!(self.player.is_playing()),
            "closeVideoPlayer" => {
                self.player.close();
                json!(true)
            }
            "nasProxy" | "hostChange" => {
                if let Some(raw) = payload.as_str() {
                    let target = normalize_nas_url(raw);
                    if !target.is_empty() {
                        *self.upstream_url.lock().unwrap() = target.clone();
                        let mut cfg = self.cfg.lock().unwrap();
                        cfg.add_saved_url(&target);
                        let _ = save_config(&cfg);
                    }
                }
                json!(true)
            }
            "setLanguage" => {
                if let Some(lang) = payload.as_str() {
                    let mut cfg = self.cfg.lock().unwrap();
                    cfg.language = lang.to_string();
                    let _ = save_config(&cfg);
                }
                json!(true)
            }
            "syncSpace" => {
                let act = payload.get("action").and_then(|v| v.as_str()).unwrap_or("");
                if act == "open" {
                    let uid_sn = payload
                        .get("key")
                        .or_else(|| payload.get("params").and_then(|p| p.get("uidSnStr")))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    return self.syncthing.start(uid_sn);
                }
                if act == "close" {
                    self.syncthing.stop();
                    return json!({"ok": true});
                }
                json!({"ok": true, "running": self.syncthing.is_running()})
            }
            "windowAction" => {
                let act = payload.get("action").and_then(|v| v.as_str()).unwrap_or("");
                if act == "move" {
                    let phase = payload
                        .get("value")
                        .and_then(|v| v.get("type"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("dragStart");
                    if phase != "dragEnd" {
                        self.perform_window_action("move");
                    }
                } else {
                    self.perform_window_action(act);
                }
                json!(true)
            }
            "hideWindow" => {
                self.perform_window_action("hide");
                json!(true)
            }
            "openNewWindow" => self.open_subwindow(payload),
            "closeAllSubWindows" | "closeOfficeWindow" => {
                self.close_subwindows();
                json!(true)
            }
            "openLogPath" => {
                let dir = config_dir();
                let _ = fs::create_dir_all(&dir);
                let _ = Command::new("xdg-open")
                    .arg(dir)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                json!(true)
            }
            "cleanCache" => {
                let _ = fs::remove_dir_all(frontend_cache_dir());
                json!(true)
            }
            "reloadMainWin" => {
                if let Some(ref handle) = *self.app_handle.lock().unwrap() {
                    if let Some(win) = handle.get_webview_window("main") {
                        let base = self.proxy_base_url.lock().unwrap().clone();
                        let _ = win.eval(&format!("window.location.href='{base}/desktop/?os=ugospro';"));
                    }
                }
                json!(true)
            }
            "getUgAgentType" => json!("direct"),
            "setAutoStart" => {
                let enabled = payload.as_bool().unwrap_or(false);
                let minimized = self.cfg.lock().unwrap().start_minimized;
                let _ = set_autostart_enabled(enabled, minimized);
                json!(true)
            }
            "openSettings" => {
                if let Some(ref handle) = *self.app_handle.lock().unwrap() {
                    Self::open_settings_window(handle);
                }
                json!(true)
            }
            "download" => {
                let bridge = self.clone();
                tokio::spawn(async move {
                    let _ = bridge.download_url_direct(payload).await;
                });
                json!(true)
            }
            _ => json!(true),
        }
    }

    /// Opens or focuses the standalone native Settings window (`index.html?mode=settings`).
    pub fn open_settings_window(handle: &AppHandle) {
        if let Some(win) = handle.get_webview_window("settings") {
            let _ = win.show();
            let _ = win.unminimize();
            let _ = win.set_focus();
            return;
        }
        let _ = WebviewWindowBuilder::new(
            handle,
            "settings",
            WebviewUrl::App("index.html?mode=settings".into()),
        )
        .title("UGREEN NAS — Settings")
        .inner_size(900.0, 520.0)
        .min_inner_size(760.0, 480.0)
        .resizable(true)
        .decorations(false)
        .center()
        .build();
    }

    fn perform_window_action(&self, action: &str) {
        let Some(ref handle) = *self.app_handle.lock().unwrap() else {
            return;
        };
        let Some(win) = handle.get_webview_window("main") else {
            return;
        };
        match action {
            "move" => {
                let _ = win.start_dragging();
            }
            "mini" | "minimize" => {
                let _ = win.minimize();
            }
            "zoom" | "maximize" | "restore" => {
                if win.is_maximized().unwrap_or(false) {
                    let _ = win.unmaximize();
                } else {
                    let _ = win.maximize();
                }
            }
            "unmaximize" => {
                let _ = win.unmaximize();
            }
            "hide" => {
                let _ = win.hide();
            }
            "show" | "focus" => {
                let _ = win.show();
                let _ = win.set_focus();
            }
            "center" => {
                let _ = win.center();
            }
            "close" => {
                let _ = win.close();
            }
            _ => {}
        }
    }

    fn open_subwindow(&self, payload: Value) -> Value {
        let Some(ref handle) = *self.app_handle.lock().unwrap() else {
            return json!({"ok": false});
        };
        let raw_url = payload
            .get("url")
            .or_else(|| payload.get("path"))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if raw_url == "/client-setting" || raw_url.ends_with("/client-setting") {
            Self::open_settings_window(handle);
            return json!({"ok": true});
        }
        let proxy_base = self.proxy_base_url.lock().unwrap().clone();
        let upstream_base = self.upstream_url.lock().unwrap().clone();
        let mut full_url = if raw_url.starts_with("http://") || raw_url.starts_with("https://") {
            raw_url.to_string()
        } else {
            format!("{}/{}", proxy_base.trim_end_matches('/'), raw_url.trim_start_matches('/'))
        };
        if let (Ok(u), Ok(up)) = (url::Url::parse(&full_url), url::Url::parse(&upstream_base)) {
            if u.origin() == up.origin() {
                let pq = match u.query() {
                    Some(q) => format!("{}?{}", u.path(), q),
                    None => u.path().to_string(),
                };
                full_url = format!("{}{}", proxy_base.trim_end_matches('/'), pq);
            }
        }
        let title = payload
            .get("titleName")
            .or_else(|| payload.get("title"))
            .and_then(|v| v.as_str())
            .unwrap_or("UGREEN NAS App");
        let decorated = payload.get("frame").and_then(|v| v.as_bool()).unwrap_or(true);
        let label = format!("sub-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);

        if let Ok(parsed) = full_url.parse() {
            let _ = WebviewWindowBuilder::new(handle, label, WebviewUrl::External(parsed))
                .title(title)
                .inner_size(1120.0, 760.0)
                .decorations(decorated)
                .on_new_window(|url, _features| {
                    DesktopBridge::handle_shell("openExternal", url.as_str());
                    tauri::webview::NewWindowResponse::Deny
                })
                .on_download(Self::handle_webview_download)
                .initialization_script_for_all_frames(include_str!("preload.js"))
                .build();
        }
        json!({"ok": true})
    }

    fn close_subwindows(&self) {
        let Some(ref handle) = *self.app_handle.lock().unwrap() else {
            return;
        };
        for (label, win) in handle.webview_windows() {
            if label.starts_with("sub-") {
                let _ = win.close();
            }
        }
    }

    fn handle_cloud_window(&self, req: Value) -> Value {
        let rtype = req.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if rtype == "identity" {
            let is_host = req.get("isHost").and_then(|v| v.as_bool()).unwrap_or(false);
            let (role, default_name, default_id) = if is_host {
                ("host", "proLauncher", "linux-main")
            } else {
                ("window", "cloudWindow", "win-1")
            };
            return json!({
                "ok": true,
                "value": {
                    "protocolVersion": 1,
                    "role": role,
                    "name": req.get("name").and_then(|v| v.as_str()).unwrap_or(default_name),
                    "instanceId": req.get("instanceId").and_then(|v| v.as_str()).unwrap_or(default_id),
                }
            });
        }
        if rtype == "create" || rtype == "open" {
            return self.open_subwindow(req);
        }
        self.perform_window_action(rtype);
        json!({"ok": true, "value": true})
    }

    pub fn handle_shell(action: &str, target: &str) -> Value {
        match action {
            "openExternal" | "openPath" => {
                let _ = Command::new("xdg-open")
                    .arg(target)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                json!("")
            }
            "showItemInFolder" => {
                let folder = Path::new(target)
                    .parent()
                    .unwrap_or_else(|| Path::new("/"))
                    .to_path_buf();
                let _ = Command::new("xdg-open")
                    .arg(folder)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn();
                json!(true)
            }
            "trashItem" => {
                let ok = Command::new("gio")
                    .args(["trash", target])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false);
                json!(ok)
            }
            _ => Value::Null,
        }
    }

    pub fn handle_fs(op: &str, req: &Value) -> Value {
        let normalize_posix = |raw: &str| -> std::path::PathBuf {
            let p = Path::new(raw);
            if raw.starts_with('/') && !p.exists() && raw.contains('\\') {
                if let Some((prefix, _)) = raw.split_once('\\') {
                    if Path::new(prefix).exists() {
                        return std::path::PathBuf::from(raw.replace('\\', "/"));
                    }
                }
            }
            p.to_path_buf()
        };

        let path_str = req.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let path_buf = normalize_posix(path_str);
        let path = path_buf.as_path();
        match op {
            "existsSync" => json!({"ok": true, "value": path.exists()}),
            "isFile" => json!({"ok": true, "value": path.is_file()}),
            "isDirectory" => json!({"ok": true, "value": path.is_dir()}),
            "stat" => match fs::metadata(path) {
                Ok(meta) => {
                    let mtime_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs_f64() * 1000.0)
                        .unwrap_or(0.0);
                    let ctime_ms = meta
                        .created()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs_f64() * 1000.0)
                        .unwrap_or(mtime_ms);
                    json!({
                        "ok": true,
                        "value": {
                            "size": meta.len(),
                            "mtimeMs": mtime_ms,
                            "ctimeMs": ctime_ms,
                            "atimeMs": mtime_ms,
                            "isFile": meta.is_file(),
                            "isDirectory": meta.is_dir(),
                        }
                    })
                }
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            },
            "readFile" => match fs::read(path) {
                Ok(bytes) => json!({"ok": true, "base64": base64::engine::general_purpose::STANDARD.encode(bytes)}),
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            },
            "writeFile" => {
                let bytes_res: Result<Vec<u8>, String> = if let Some(b64) = req.get("base64").and_then(|v| v.as_str()) {
                    base64::engine::general_purpose::STANDARD
                        .decode(b64)
                        .map_err(|e| e.to_string())
                } else {
                    Ok(req
                        .get("content")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .as_bytes()
                        .to_vec())
                };
                match bytes_res.and_then(|data| fs::write(path, data).map_err(|e| e.to_string())) {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "error": e}),
                }
            }
            "readChunk" => {
                let start = req.get("start").and_then(|v| v.as_u64()).unwrap_or(0);
                let len = req.get("length").and_then(|v| v.as_u64()).unwrap_or(65536).min(4 * 1024 * 1024) as usize;
                match File::open(path).and_then(|mut f| {
                    f.seek(SeekFrom::Start(start))?;
                    let mut buf = vec![0u8; len];
                    let n = f.read(&mut buf)?;
                    buf.truncate(n);
                    Ok(buf)
                }) {
                    Ok(bytes) => json!({"ok": true, "base64": base64::engine::general_purpose::STANDARD.encode(bytes)}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
            "access" => {
                let mode = req.get("mode").and_then(|v| v.as_u64()).unwrap_or(4);
                let ok = match fs::metadata(path) {
                    Ok(meta) => {
                        let readable = if meta.is_dir() {
                            fs::read_dir(path).is_ok()
                        } else {
                            File::open(path).is_ok()
                        };
                        let writable = (mode & 2) == 0 || !meta.permissions().readonly();
                        readable && writable
                    }
                    Err(_) => false,
                };
                if ok {
                    json!({"ok": true})
                } else {
                    json!({"ok": false, "error": "EACCES"})
                }
            }
            "readdir" => match fs::read_dir(path) {
                Ok(entries) => {
                    let mut names: Vec<String> = entries
                        .flatten()
                        .filter_map(|e| e.file_name().into_string().ok())
                        .collect();
                    names.sort();
                    json!({"ok": true, "value": names})
                }
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            },
            "mkdir" => {
                let recursive = req.get("recursive").and_then(|v| v.as_bool()).unwrap_or(true);
                let res = if recursive {
                    fs::create_dir_all(path)
                } else {
                    fs::create_dir(path)
                };
                match res {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
            "rm" => {
                let recursive = req.get("recursive").and_then(|v| v.as_bool()).unwrap_or(false);
                let res = if !path.exists() {
                    Ok(())
                } else if path.is_dir() {
                    if recursive {
                        fs::remove_dir_all(path)
                    } else {
                        fs::remove_dir(path)
                    }
                } else {
                    fs::remove_file(path)
                };
                match res {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
            "rmdir" => {
                let recursive = req.get("recursive").and_then(|v| v.as_bool()).unwrap_or(false);
                let res = if recursive {
                    fs::remove_dir_all(path)
                } else {
                    fs::remove_dir(path)
                };
                match res {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
            "unlink" => match fs::remove_file(path) {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            },
            "rename" => {
                let new_str = req.get("newPath").and_then(|v| v.as_str()).unwrap_or("");
                let new_buf = normalize_posix(new_str);
                match fs::rename(path, new_buf) {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => {
                        let msg = if e.raw_os_error() == Some(36) {
                            format!("ENAMETOOLONG: {e}")
                        } else {
                            e.to_string()
                        };
                        json!({"ok": false, "error": msg})
                    }
                }
            }
            "chmod" => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let mode = req.get("mode").and_then(|v| v.as_u64()).unwrap_or(0o755) as u32;
                    match fs::set_permissions(path, fs::Permissions::from_mode(mode)) {
                        Ok(()) => json!({"ok": true}),
                        Err(e) => json!({"ok": false, "error": e.to_string()}),
                    }
                }
                #[cfg(not(unix))]
                json!({"ok": true})
            }
            "truncate" => {
                let len = req.get("len").and_then(|v| v.as_u64()).unwrap_or(0);
                match OpenOptions::new().write(true).open(path).and_then(|f| f.set_len(len)) {
                    Ok(()) => json!({"ok": true}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
            "readlink" => match fs::read_link(path) {
                Ok(target) => json!({"ok": true, "value": target.to_string_lossy().to_string()}),
                Err(e) => json!({"ok": false, "error": e.to_string()}),
            },
            "utimes" => {
                let mtime_secs = req
                    .get("mtime")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0)
                    .max(0.0);
                let target_time = UNIX_EPOCH + Duration::from_secs_f64(mtime_secs);
                match OpenOptions::new().write(true).open(path) {
                    Ok(file) => match file.set_modified(target_time) {
                        Ok(()) => json!({"ok": true}),
                        Err(e) => json!({"ok": false, "error": e.to_string()}),
                    },
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
            _ => json!({"ok": false, "error": format!("Unsupported fs op: {op}")}),
        }
    }

    /// Handles browser `<a download>` / `blob:` downloads across main and sub-windows.
    pub fn handle_webview_download(
        _webview: tauri::Webview,
        event: tauri::webview::DownloadEvent,
    ) -> bool {
        match event {
            tauri::webview::DownloadEvent::Requested { url, destination } => {
                let raw_name = destination
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        url.path_segments()
                            .and_then(|mut segs| segs.next_back())
                            .filter(|s| !s.is_empty())
                            .map(|s| urlencoding::decode(s).unwrap_or_else(|_| s.into()).into_owned())
                    })
                    .unwrap_or_else(|| "download.bin".to_string());

                let dir = if destination.is_absolute()
                    && destination
                        .parent()
                        .map(|p| p != Path::new("/tmp"))
                        .unwrap_or(false)
                {
                    destination
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(default_download_dir)
                } else {
                    default_download_dir()
                };
                let _ = fs::create_dir_all(&dir);
                *destination = unique_dest_path(&dir, &raw_name);
                true
            }
            tauri::webview::DownloadEvent::Finished { url: _, path: _, success } => {
                if !success {
                    eprintln!("[ugreen-download] webview download failed");
                }
                true
            }
            _ => true,
        }
    }

    /// Executes `AppCapacity.downloadUrl` (`system` `"download"` IPC) to save exports cleanly to disk.
    pub async fn download_url_direct(&self, payload: Value) -> Value {
        let obj = if let Some(s) = payload.as_str() {
            serde_json::from_str::<Value>(s).unwrap_or(Value::Null)
        } else {
            payload
        };

        let raw_url = obj.get("url").and_then(|v| v.as_str()).unwrap_or("");
        if raw_url.is_empty() {
            return json!({"ok": false, "error": "Missing download url"});
        }

        let upstream = self.upstream_url.lock().unwrap().clone();
        let target_url = if raw_url.starts_with('/') && !upstream.is_empty() {
            format!("{}{}", upstream.trim_end_matches('/'), raw_url)
        } else {
            crate::transport::resolve_transfer_url(raw_url, &upstream)
        };

        let dir_str = obj.get("path").and_then(|v| v.as_str()).unwrap_or("");
        let dir = if !dir_str.is_empty() {
            PathBuf::from(dir_str)
        } else {
            default_download_dir()
        };
        if let Err(e) = fs::create_dir_all(&dir) {
            return json!({"ok": false, "error": e.to_string()});
        }

        let client = match reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
        {
            Ok(c) => c,
            Err(e) => return json!({"ok": false, "error": e.to_string()}),
        };

        let mut req = client.get(&target_url);
        if let Some(cookie) = obj.get("cookie").and_then(|v| v.as_str()) {
            if !cookie.is_empty() {
                req = req.header(reqwest::header::COOKIE, cookie);
            }
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[ugreen-download] export request failed: {e}");
                let _ = self.event_tx.send((
                    "system".to_string(),
                    json!({"action": "downloadTask", "data": {"state": "interrupted", "url": raw_url, "error": e.to_string()}}),
                ));
                return json!({"ok": false, "error": e.to_string()});
            }
        };

        let status = resp.status();
        if !status.is_success() {
            let msg = format!("HTTP {}", status.as_u16());
            eprintln!("[ugreen-download] export failed: {msg}");
            let _ = self.event_tx.send((
                "system".to_string(),
                json!({"action": "downloadTask", "data": {"state": "interrupted", "url": raw_url, "error": msg}}),
            ));
            return json!({"ok": false, "error": msg});
        }

        let explicit_name = obj
            .get("filename")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());

        let cd_name = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_disposition_filename);

        let url_name = url::Url::parse(&target_url)
            .ok()
            .and_then(|u| {
                u.path_segments()
                    .and_then(|mut s| s.next_back())
                    .filter(|seg| !seg.is_empty())
                    .map(|seg| urlencoding::decode(seg).unwrap_or_else(|_| seg.into()).into_owned())
            });

        let raw_name = explicit_name
            .or(cd_name)
            .or(url_name)
            .unwrap_or_else(|| "export.bin".to_string());
        let dest_path = unique_dest_path(&dir, &raw_name);

        let mut resp = resp;
        let mut first_chunk = true;
        let is_json_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_ascii_lowercase().contains("application/json"))
            .unwrap_or(false);
        let has_cd = resp
            .headers()
            .contains_key(reqwest::header::CONTENT_DISPOSITION);

        let mut out_file: Option<File> = None;
        while let Ok(Some(chunk)) = resp.chunk().await {
            if first_chunk {
                first_chunk = false;
                if is_json_type && !has_cd && chunk.len() <= 8192 {
                    if let Ok(v) = serde_json::from_slice::<Value>(&chunk) {
                        if let Some(code) = v.get("code").and_then(|c| c.as_i64()) {
                            if code != 200 {
                                let msg = v.get("msg").and_then(|m| m.as_str()).unwrap_or("API error");
                                eprintln!("[ugreen-download] export API error code={code} msg={msg}");
                                let _ = self.event_tx.send((
                                    "system".to_string(),
                                    json!({"action": "downloadTask", "data": {"state": "interrupted", "url": raw_url, "error": msg}}),
                                ));
                                return json!({"ok": false, "error": msg});
                            }
                        }
                    }
                }
                match File::create(&dest_path) {
                    Ok(f) => out_file = Some(f),
                    Err(e) => return json!({"ok": false, "error": e.to_string()}),
                }
            }
            if let Some(ref mut f) = out_file {
                if let Err(e) = f.write_all(&chunk) {
                    return json!({"ok": false, "error": e.to_string()});
                }
            }
        }

        if out_file.is_none() {
            if let Err(e) = File::create(&dest_path) {
                return json!({"ok": false, "error": e.to_string()});
            }
        }

        let saved = dest_path.to_string_lossy().to_string();
        let _ = self.event_tx.send((
            "system".to_string(),
            json!({"action": "downloadTask", "data": {"state": "completed", "url": raw_url, "savePath": saved}}),
        ));
        json!({"ok": true, "path": saved})
    }
}

fn default_download_dir() -> PathBuf {
    dirs::download_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir)
}

fn sanitize_filename(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| if c == '/' || c == '\\' || c == '\0' { '_' } else { c })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "download.bin".to_string()
    } else {
        cleaned
    }
}

fn unique_dest_path(dir: &Path, filename: &str) -> PathBuf {
    let clean = sanitize_filename(filename);
    let candidate = dir.join(&clean);
    if !candidate.exists() {
        return candidate;
    }
    let p = Path::new(&clean);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(&clean);
    let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
    for i in 1..10_000 {
        let next_name = if ext.is_empty() {
            format!("{stem} ({i})")
        } else {
            format!("{stem} ({i}).{ext}")
        };
        let next_path = dir.join(next_name);
        if !next_path.exists() {
            return next_path;
        }
    }
    dir.join(format!("{}_{}", uuid::Uuid::new_v4().simple(), clean))
}

fn parse_content_disposition_filename(header: &str) -> Option<String> {
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some(rest) = trimmed.strip_prefix("filename*=") {
            let val = rest.trim().trim_matches('"');
            let encoded = val.split("''").nth(1).unwrap_or(val);
            if let Ok(decoded) = urlencoding::decode(encoded) {
                let s = decoded.trim();
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
    }
    for part in header.split(';') {
        let trimmed = part.trim();
        if let Some(rest) = trimmed.strip_prefix("filename=") {
            let val = rest.trim().trim_matches('"');
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn autostart_desktop_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("autostart")
        .join("ugreen-nas-linux.desktop")
}

fn legacy_autostart_desktop_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("autostart")
        .join("ugreen-nas-tauri.desktop")
}

pub fn is_autostart_enabled() -> bool {
    autostart_desktop_path().is_file() || legacy_autostart_desktop_path().is_file()
}

pub fn format_autostart_desktop_entry(exe: &str, minimized: bool) -> String {
    let quoted_exe = if exe.contains(' ') {
        format!("\"{exe}\"")
    } else {
        exe.to_string()
    };
    let exec_line = if minimized {
        format!("{quoted_exe} --minimized")
    } else {
        quoted_exe
    };
    format!(
        "[Desktop Entry]\nType=Application\nName=UGREEN NAS Linux\nExec={exec_line}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
    )
}

pub fn set_autostart_enabled(enabled: bool, minimized: bool) -> Result<(), String> {
    let path = autostart_desktop_path();
    let legacy = legacy_autostart_desktop_path();
    if legacy.exists() {
        let _ = fs::remove_file(&legacy);
    }
    if !enabled {
        if path.exists() {
            fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "ugreen-nas-linux".to_string());
    let content = format_autostart_desktop_entry(&exe, minimized);
    fs::write(&path, content).map_err(|e| e.to_string())
}

async fn open_native_dialog(opts: Value) -> Value {
    tokio::task::spawn_blocking(move || {
        let props: Vec<&str> = opts
            .get("properties")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|x| x.as_str()).collect())
            .unwrap_or_default();
        let multi = props.contains(&"multiSelections");
        let want_dir = props.contains(&"openDirectory");
        let title = opts.get("title").and_then(|v| v.as_str()).unwrap_or("Select");

        let mut dlg = rfd::FileDialog::new().set_title(title);
        if let Some(def_path) = opts.get("defaultPath").and_then(|v| v.as_str()) {
            let p = Path::new(def_path);
            if p.exists() {
                dlg = dlg.set_directory(p);
            }
        }

        if want_dir {
            if let Some(dir) = dlg.pick_folder() {
                return json!({"canceled": false, "filePaths": [dir.to_string_lossy()]});
            }
            return json!({"canceled": true, "filePaths": []});
        }

        if multi {
            if let Some(files) = dlg.pick_files() {
                let paths: Vec<String> = files.into_iter().map(|p| p.to_string_lossy().to_string()).collect();
                return json!({"canceled": false, "filePaths": paths});
            }
            return json!({"canceled": true, "filePaths": []});
        }

        if let Some(file) = dlg.pick_file() {
            return json!({"canceled": false, "filePaths": [file.to_string_lossy()]});
        }
        json!({"canceled": true, "filePaths": []})
    })
    .await
    .unwrap_or_else(|_| json!({"canceled": true, "filePaths": []}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn test_unique_dest_path_and_cd_filename() {
        assert_eq!(
            parse_content_disposition_filename(r#"attachment; filename="sys_logs.zip""#).as_deref(),
            Some("sys_logs.zip")
        );
        assert_eq!(
            parse_content_disposition_filename("attachment; filename*=UTF-8''nas%20log.tar.gz")
                .as_deref(),
            Some("nas log.tar.gz")
        );

        let dir = std::env::temp_dir().join(format!("ugreen_cd_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p1 = unique_dest_path(&dir, "log.zip");
        assert_eq!(p1.file_name().unwrap().to_str().unwrap(), "log.zip");
        fs::write(&p1, b"1").unwrap();
        let p2 = unique_dest_path(&dir, "log.zip");
        assert_eq!(p2.file_name().unwrap().to_str().unwrap(), "log (1).zip");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_system_download_url_writes_file() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf).await;
            let payload = b"LOG_ARCHIVE_BYTES";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Disposition: attachment; filename=\"exported.zip\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.write_all(payload).await.unwrap();
        });

        let out_dir = std::env::temp_dir().join(format!("ugreen_export_dir_{}", std::process::id()));
        let _ = fs::remove_dir_all(&out_dir);
        let (ev_tx, mut ev_rx) = tokio::sync::broadcast::channel(16);
        let (pr_tx, _) = tokio::sync::broadcast::channel(16);
        let bridge = DesktopBridge::new(
            Arc::new(Mutex::new(AppConfig::default())),
            Arc::new(Mutex::new(format!("http://{addr}"))),
            Arc::new(Mutex::new(String::new())),
            ev_tx,
            pr_tx,
        );

        let res = bridge
            .download_url_direct(json!({
                "url": "/ugreen/v1/log/export?token=abc",
                "path": out_dir.to_string_lossy().to_string(),
            }))
            .await;

        assert_eq!(res["ok"], true);
        let saved = PathBuf::from(res["path"].as_str().unwrap());
        assert_eq!(saved.file_name().unwrap().to_str().unwrap(), "exported.zip");
        assert_eq!(fs::read(&saved).unwrap(), b"LOG_ARCHIVE_BYTES");

        let (ch, ev) = ev_rx.try_recv().unwrap();
        assert_eq!(ch, "system");
        assert_eq!(ev["action"], "downloadTask");
        assert_eq!(ev["data"]["state"], "completed");
        let _ = fs::remove_dir_all(&out_dir);
    }

    #[test]
    fn test_format_autostart_desktop_entry() {
        let normal = format_autostart_desktop_entry("/usr/bin/ugreen-nas-linux", false);
        assert!(normal.contains("Exec=/usr/bin/ugreen-nas-linux\n"));
        assert!(!normal.contains("--minimized"));

        let mini = format_autostart_desktop_entry("/home/user/my app/ugreen-nas-linux", true);
        assert!(mini.contains("Exec=\"/home/user/my app/ugreen-nas-linux\" --minimized\n"));
        assert!(mini.contains("X-GNOME-Autostart-enabled=true"));
    }

    #[test]
    fn test_handle_cloud_window_identity_role() {
        let (ev_tx, _) = tokio::sync::broadcast::channel(16);
        let (pr_tx, _) = tokio::sync::broadcast::channel(16);
        let bridge = DesktopBridge::new(
            Arc::new(Mutex::new(AppConfig::default())),
            Arc::new(Mutex::new(String::new())),
            Arc::new(Mutex::new(String::new())),
            ev_tx,
            pr_tx,
        );

        let host = bridge.handle_cloud_window(json!({"type": "identity", "isHost": true}));
        assert_eq!(host["ok"], true);
        assert_eq!(host["value"]["role"], "host");
        assert_eq!(host["value"]["name"], "proLauncher");

        let child = bridge.handle_cloud_window(json!({"type": "identity", "isHost": false}));
        assert_eq!(child["ok"], true);
        assert_eq!(child["value"]["role"], "window");
        assert_eq!(child["value"]["name"], "cloudWindow");
    }
}
