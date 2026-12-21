//! Tauri v2 entry point for UGREEN NAS Linux desktop client.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bridge;
mod config;
mod discovery;
mod player;
mod proxy;
mod syncthing;
mod transport;

use crate::bridge::{is_autostart_enabled, set_autostart_enabled, DesktopBridge};
use crate::config::{frontend_cache_dir, load_config, normalize_nas_url, save_config, AppConfig};
use crate::discovery::{discover_lan_nas, wake_on_lan, DiscoveredNas};
use crate::player::{default_bundled_mpv_config_dir, ensure_embedded_mpv, find_path_mpv};
use crate::proxy::LocalNasProxy;
use crate::syncthing::find_syncthing_binary;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

struct AppState {
    bridge: DesktopBridge,
    proxy_port: u16,
}

#[derive(Debug, Serialize)]
struct LauncherState {
    config: AppConfig,
    syncthing_bin: Option<String>,
    system_mpv_path: Option<String>,
    bundled_mpv_path: Option<String>,
    default_bundled_mpv_config: String,
    frontend_dir: String,
    frontend_files: usize,
    proxy_port: u16,
    autostart: bool,
}

#[derive(Debug, Deserialize)]
struct ConfigPatch {
    nas_url: String,
    verify_tls: bool,
    player_backend: String,
    hwdec: String,
    custom_player_cmd: String,
    #[serde(default = "default_mpv_source")]
    mpv_source: String,
    #[serde(default)]
    bundled_mpv_config: String,
    hdr_enabled: bool,
    syncthing_enabled: bool,
    #[serde(default = "default_true")]
    minimize_to_tray: bool,
    #[serde(default)]
    start_minimized: bool,
    #[serde(default)]
    autostart: Option<bool>,
}

fn default_true() -> bool {
    true
}

fn default_mpv_source() -> String {
    "path_fallback".to_string()
}

fn count_files(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut count = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            count += count_files(&p);
        } else if p.is_file() {
            count += 1;
        }
    }
    count
}

fn apply_patch(cfg: &mut AppConfig, patch: &ConfigPatch) {
    if !patch.nas_url.trim().is_empty() {
        cfg.add_saved_url(&patch.nas_url);
    }
    cfg.verify_tls = patch.verify_tls;
    cfg.player_backend = patch.player_backend.clone();
    cfg.hwdec = patch.hwdec.clone();
    cfg.custom_player_cmd = patch.custom_player_cmd.clone();
    cfg.mpv_source = if patch.mpv_source.trim().is_empty() {
        default_mpv_source()
    } else {
        patch.mpv_source.clone()
    };
    cfg.bundled_mpv_config = patch.bundled_mpv_config.trim().to_string();
    cfg.hdr_enabled = patch.hdr_enabled;
    cfg.syncthing_enabled = patch.syncthing_enabled;
    cfg.minimize_to_tray = patch.minimize_to_tray;
    cfg.start_minimized = patch.start_minimized;
}

#[tauri::command]
fn get_launcher_state(state: tauri::State<'_, AppState>) -> LauncherState {
    let cfg = state.bridge.cfg.lock().unwrap().clone();
    let st_bin = find_syncthing_binary(&cfg.syncthing_bin).map(|p| p.to_string_lossy().to_string());
    let sys_mpv = find_path_mpv().map(|p| p.to_string_lossy().to_string());
    let bun_mpv = ensure_embedded_mpv().map(|p| p.to_string_lossy().to_string());
    let fdir = frontend_cache_dir();
    LauncherState {
        config: cfg,
        syncthing_bin: st_bin,
        system_mpv_path: sys_mpv,
        bundled_mpv_path: bun_mpv,
        default_bundled_mpv_config: default_bundled_mpv_config_dir().to_string_lossy().to_string(),
        frontend_dir: fdir.to_string_lossy().to_string(),
        frontend_files: count_files(&fdir),
        proxy_port: state.proxy_port,
        autostart: is_autostart_enabled(),
    }
}

#[tauri::command]
fn save_settings(patch: ConfigPatch, state: tauri::State<'_, AppState>) -> Result<(), String> {
    if let Some(auto) = patch.autostart {
        set_autostart_enabled(auto, patch.start_minimized)?;
    }
    let mut cfg = state.bridge.cfg.lock().unwrap();
    apply_patch(&mut cfg, &patch);
    save_config(&cfg).map_err(|e| e.to_string())
}

#[tauri::command]
fn connect_nas(patch: ConfigPatch, app: AppHandle, state: tauri::State<'_, AppState>) -> Result<(), String> {
    let target = normalize_nas_url(&patch.nas_url);
    if target.is_empty() {
        return Err("Empty NAS URL".to_string());
    }
    if let Some(auto) = patch.autostart {
        let _ = set_autostart_enabled(auto, patch.start_minimized);
    }
    {
        let mut cfg = state.bridge.cfg.lock().unwrap();
        apply_patch(&mut cfg, &patch);
        cfg.add_saved_url(&target);
        save_config(&cfg).map_err(|e| e.to_string())?;
    }
    *state.bridge.upstream_url.lock().unwrap() = target;

    if let Some(win) = app.get_webview_window("main") {
        let dest = format!("http://127.0.0.1:{}/desktop/?os=ugospro", state.proxy_port);
        win.eval(&format!("window.location.href='{dest}';"))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
async fn discover_lan() -> Vec<DiscoveredNas> {
    discover_lan_nas().await
}

#[tauri::command]
fn clear_frontend_cache() -> Result<usize, String> {
    let dir = frontend_cache_dir();
    let removed = count_files(&dir);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    }
    Ok(removed)
}

#[tauri::command]
fn close_current_window(window: tauri::WebviewWindow) -> Result<(), String> {
    window.close().map_err(|e| e.to_string())
}

#[tauri::command]
async fn pick_mpv_config(dir_mode: bool) -> Option<String> {
    tokio::task::spawn_blocking(move || {
        let dlg = rfd::FileDialog::new().set_title("Select Bundled mpv Config");
        if dir_mode {
            dlg.pick_folder().map(|p| p.to_string_lossy().to_string())
        } else {
            dlg.add_filter("mpv config", &["conf"])
                .pick_file()
                .map(|p| p.to_string_lossy().to_string())
        }
    })
    .await
    .ok()
    .flatten()
}

fn install_desktop_entry() -> Result<std::path::PathBuf, String> {
    let icon_dir = dirs::data_local_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("icons")
        .join("hicolor")
        .join("256x256")
        .join("apps");
    std::fs::create_dir_all(&icon_dir).map_err(|e| e.to_string())?;
    let icon_path = icon_dir.join("ugreen-nas-linux.png");
    std::fs::write(&icon_path, include_bytes!("../icons/icon.png")).map_err(|e| e.to_string())?;

    let apps_dir = dirs::data_local_dir()
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("applications");
    std::fs::create_dir_all(&apps_dir).map_err(|e| e.to_string())?;
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "ugreen-nas-linux".to_string());
    let desktop_path = apps_dir.join("ugreen-nas-linux.desktop");
    let desktop = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=UGREEN NAS Linux\n\
         Comment=Native Linux desktop client for UGREEN NAS\n\
         Exec={exe}\n\
         Icon={}\n\
         Terminal=false\n\
         Categories=Network;FileTransfer;AudioVideo;\n\
         StartupWMClass=com.ugreen.nas.linux\n",
        icon_path.display()
    );
    std::fs::write(&desktop_path, desktop).map_err(|e| e.to_string())?;
    let legacy_desktop = apps_dir.join("ugreen-nas-tauri.desktop");
    if legacy_desktop.exists() {
        let _ = std::fs::remove_file(&legacy_desktop);
    }
    Ok(desktop_path)
}

fn has_status_notifier_watcher() -> bool {
    let gdbus_ok = std::process::Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "org.freedesktop.DBus",
            "--object-path",
            "/org/freedesktop/DBus",
            "--method",
            "org.freedesktop.DBus.NameHasOwner",
            "org.kde.StatusNotifierWatcher",
        ])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.contains("true"))
        .unwrap_or(false);
    if gdbus_ok {
        return true;
    }
    std::process::Command::new("dbus-send")
        .args([
            "--session",
            "--print-reply",
            "--dest=org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus.NameHasOwner",
            "string:org.kde.StatusNotifierWatcher",
        ])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.contains("boolean true"))
        .unwrap_or(false)
}

fn instance_socket_path() -> std::path::PathBuf {
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty()) {
        return std::path::PathBuf::from(rt).join("ugreen-nas-linux.sock");
    }
    crate::config::config_dir().join("instance.sock")
}

fn try_notify_existing_instance(sock_path: &Path, command: &str) -> bool {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    let Ok(mut stream) = UnixStream::connect(sock_path) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(800)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(800)));
    if stream.write_all(command.as_bytes()).is_err() {
        return false;
    }
    let mut ack = [0u8; 8];
    let _ = stream.read(&mut ack);
    true
}

fn bind_instance_listener(sock_path: &Path) -> Option<std::os::unix::net::UnixListener> {
    if let Some(parent) = sock_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if sock_path.exists() {
        let _ = std::fs::remove_file(sock_path);
    }
    std::os::unix::net::UnixListener::bind(sock_path).ok()
}

fn focus_main_window(handle: &AppHandle) {
    if let Some(w) = handle.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn spawn_instance_listener(
    listener: std::os::unix::net::UnixListener,
    handle: AppHandle,
    bridge: DesktopBridge,
    proxy_port: u16,
) {
    std::thread::spawn(move || {
        use std::io::{BufRead, BufReader, Write};
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let mut stream = reader.into_inner();
            let _ = stream.write_all(b"OK\n");

            let cmd = line.trim();
            if let Some(raw_url) = cmd.strip_prefix("OPEN ") {
                let target = normalize_nas_url(raw_url);
                if !target.is_empty() {
                    {
                        let mut cfg = bridge.cfg.lock().unwrap();
                        cfg.add_saved_url(&target);
                        let _ = save_config(&cfg);
                    }
                    *bridge.upstream_url.lock().unwrap() = target;
                    if let Some(w) = handle.get_webview_window("main") {
                        let dest = format!("http://127.0.0.1:{proxy_port}/desktop/?os=ugospro");
                        let _ = w.eval(&format!("window.location.href='{dest}';"));
                    }
                }
                focus_main_window(&handle);
            } else if cmd == "SHOW" {
                focus_main_window(&handle);
            }
        }
    });
}

fn handle_cli_flags(
    cfg: &mut AppConfig,
    start_minimized: &mut bool,
    cli_url: &mut Option<String>,
) -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => {
                println!(
                    "ugreen-nas-linux — Open-source Linux client for UGREEN NAS\n\
                     Options:\n  \
                       --url <URL>          Connect to NAS URL directly\n  \
                       --minimized          Start minimized in background tray (or taskbar)\n  \
                       --discover           Scan LAN for UGREEN NAS devices\n  \
                       --wol <MAC>          Send Wake-on-LAN packet\n  \
                       --no-hdr             Disable mpv Vulkan HDR flag\n  \
                       --no-dmabuf          Disable WebKitGTK DMA-BUF renderer (for Wayland/GPU quirks)\n  \
                       --install-desktop    Install .desktop launcher & icon into ~/.local/share\n  \
                       --syncthing-status   Check native Linux Syncthing availability"
                );
                return Some(0);
            }
            "--minimized" => *start_minimized = true,
            "--discover" => {
                let rt = tokio::runtime::Runtime::new().ok()?;
                let list = rt.block_on(discover_lan_nas());
                if list.is_empty() {
                    println!("No UGREEN NAS devices found on local LAN.");
                    return Some(1);
                }
                for d in list {
                    println!("{}  ({})", d.url, d.name);
                }
                return Some(0);
            }
            "--wol" => {
                if let Some(mac) = args.get(i + 1) {
                    let ok = wake_on_lan(mac);
                    println!("Wake-on-LAN -> {mac}: {}", if ok { "OK" } else { "FAILED" });
                    return Some(if ok { 0 } else { 1 });
                }
                return Some(2);
            }
            "--syncthing-status" => {
                if let Some(bin) = find_syncthing_binary(&cfg.syncthing_bin) {
                    println!("Syncthing found: {} (port {})", bin.display(), cfg.syncthing_port);
                    return Some(0);
                }
                println!("Syncthing not installed (install via package manager or scripts/fetch-syncthing.sh).");
                return Some(1);
            }
            "--install-desktop" => match install_desktop_entry() {
                Ok(p) => {
                    println!("Installed desktop entry: {}", p.display());
                    return Some(0);
                }
                Err(e) => {
                    eprintln!("Failed installing desktop entry: {e}");
                    return Some(1);
                }
            },
            "--no-hdr" => cfg.hdr_enabled = false,
            "--no-dmabuf" => std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1"),
            "--url" => {
                if let Some(u) = args.get(i + 1) {
                    let normalized = normalize_nas_url(u);
                    if !normalized.is_empty() {
                        *cli_url = Some(normalized);
                    }
                    cfg.add_saved_url(u);
                    let _ = save_config(cfg);
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn main() {
    let mut cfg = load_config();
    let mut start_minimized = false;
    let mut cli_url = None;
    if let Some(code) = handle_cli_flags(&mut cfg, &mut start_minimized, &mut cli_url) {
        std::process::exit(code);
    }

    let sock_path = instance_socket_path();
    let instance_cmd = if start_minimized {
        "PING\n".to_string()
    } else if let Some(ref url) = cli_url {
        format!("OPEN {url}\n")
    } else {
        "SHOW\n".to_string()
    };
    if try_notify_existing_instance(&sock_path, &instance_cmd) {
        return;
    }
    let mut instance_listener = bind_instance_listener(&sock_path);
    let sock_quit = sock_path.clone();
    let sock_close = sock_path;

    let initial_url = cfg.nas_url.clone();
    let cfg_arc = Arc::new(Mutex::new(cfg));
    let upstream_arc = Arc::new(Mutex::new(initial_url.clone()));
    let proxy_base_arc = Arc::new(Mutex::new(String::new()));
    let (event_tx, _) = tokio::sync::broadcast::channel::<(String, Value)>(256);
    let (prog_tx, _) = tokio::sync::broadcast::channel::<(String, u64)>(256);

    let bridge = DesktopBridge::new(
        Arc::clone(&cfg_arc),
        Arc::clone(&upstream_arc),
        Arc::clone(&proxy_base_arc),
        event_tx,
        prog_tx,
    );

    let proxy = tauri::async_runtime::block_on(LocalNasProxy::start(bridge.clone()))
        .expect("start local NAS reverse proxy");
    let proxy_port = proxy.port;
    let bridge_shutdown = bridge.clone();
    let bridge_setup = bridge.clone();

    tauri::Builder::default()
        .manage(AppState { bridge, proxy_port })
        .invoke_handler(tauri::generate_handler![
            get_launcher_state,
            save_settings,
            connect_nas,
            discover_lan,
            clear_frontend_cache,
            close_current_window,
            pick_mpv_config
        ])
        .setup(move |app| {
            bridge_setup.set_app_handle(app.handle().clone());

            if let Some(listener) = instance_listener.take() {
                spawn_instance_listener(
                    listener,
                    app.handle().clone(),
                    bridge_setup.clone(),
                    proxy_port,
                );
            }

            let start_url = if initial_url.is_empty() {
                WebviewUrl::App("index.html".into())
            } else {
                let url = format!("http://127.0.0.1:{proxy_port}/desktop/?os=ugospro");
                WebviewUrl::External(url.parse().unwrap())
            };

            let start_hidden = start_minimized && has_status_notifier_watcher();
            let _main_win = WebviewWindowBuilder::new(app, "main", start_url)
                .title("UGREEN NAS")
                .inner_size(1280.0, 840.0)
                .min_inner_size(900.0, 600.0)
                .decorations(false)
                .visible(!start_hidden)
                .on_new_window(|url, _features| {
                    DesktopBridge::handle_shell("openExternal", url.as_str());
                    tauri::webview::NewWindowResponse::Deny
                })
                .on_download(DesktopBridge::handle_webview_download)
                .initialization_script("window.__UGREEN_IS_HOST_WINDOW__ = true;")
                .initialization_script_for_all_frames(include_str!("preload.js"))
                .build()?;

            if start_minimized && !start_hidden {
                let _ = _main_win.minimize();
            }

            // Windows-style tray menu: Open UGREEN NAS, Settings, Quit (non-fatal if DE lacks tray)
            let show_item = MenuItem::with_id(app, "show", "Open UGREEN NAS", true, None::<&str>)?;
            let settings_item = MenuItem::with_id(app, "settings", "Settings", true, None::<&str>)?;
            let sep_item = PredefinedMenuItem::separator(app)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let tray_menu = Menu::with_items(app, &[&show_item, &settings_item, &sep_item, &quit_item])?;

            let tray_icon = tauri::image::Image::from_bytes(include_bytes!("../icons/icon.png"))?;
            let bridge_tray = bridge_setup.clone();
            let sock_tray = sock_quit.clone();
            if let Err(e) = TrayIconBuilder::new()
                .icon(tray_icon)
                .menu(&tray_menu)
                .on_menu_event(move |app, ev| match ev.id.as_ref() {
                    "show" => focus_main_window(app),
                    "settings" => DesktopBridge::open_settings_window(app),
                    "quit" => {
                        let _ = std::fs::remove_file(&sock_tray);
                        bridge_tray.shutdown();
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        focus_main_window(tray.app_handle());
                    }
                })
                .build(app)
            {
                eprintln!("[ugreen-nas-linux] tray icon unavailable: {e}");
            }

            Ok(())
        })
        .on_window_event(move |window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    let minimize = cfg_arc.lock().unwrap().minimize_to_tray;
                    if minimize && has_status_notifier_watcher() {
                        api.prevent_close();
                        let _ = window.hide();
                    } else {
                        let _ = std::fs::remove_file(&sock_close);
                        bridge_shutdown.shutdown();
                    }
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error running UGREEN NAS Linux application");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    #[test]
    fn test_single_instance_socket_handoff_and_stale_recovery() {
        let dir = std::env::temp_dir().join(format!("ugreen_single_inst_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sock = dir.join("instance.sock");

        // No listener -> should return false
        assert!(!try_notify_existing_instance(&sock, "SHOW\n"));

        // Leave a stale regular file -> bind recovers cleanly
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&sock, b"stale").unwrap();
        let listener = bind_instance_listener(&sock).expect("bind after stale file");

        let recv_handle = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let mut stream = reader.into_inner();
            stream.write_all(b"OK\n").unwrap();
            line
        });

        assert!(try_notify_existing_instance(&sock, "SHOW\n"));
        assert_eq!(recv_handle.join().unwrap(), "SHOW\n");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
