//! Native Linux HDR video player controller backed by mpv (or custom external player).

use crate::config::{app_data_dir, config_dir, AppConfig};
use flate2::read::GzDecoder;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[cfg(has_embedded_mpv)]
static EMBEDDED_MPV_GZ: &[u8] = include_bytes!("../resources/bin/mpv.gz");

const SUBTITLE_EXTENSIONS: &[&str] = &[".srt", ".ass", ".ssa", ".vtt", ".sub"];

#[derive(Debug, Clone)]
pub struct PlaybackItem {
    pub title: String,
    pub video_path: String,
    pub direct_url: String,
    pub watched_time: f64,
    pub category_id: Option<Value>,
    pub episode_id: Value,
    pub season: Option<Value>,
    pub episode: Option<Value>,
    pub media_lib_set_id: Option<Value>,
    pub media_type: String,
    pub play_folder_path: String,
    pub is_iso: bool,
}

pub fn extract_playback_items(payload: &Value) -> Vec<PlaybackItem> {
    let mut items = Vec::new();
    let Some(list) = payload.get("value").and_then(|v| v.as_array()) else {
        return items;
    };
    for raw in list {
        let params = raw.get("params").and_then(|v| v.as_object());
        let origin = raw.get("origin").and_then(|v| v.as_object());

        let video_path = params
            .and_then(|p| p.get("path"))
            .or_else(|| origin.and_then(|o| o.get("path")))
            .or_else(|| raw.get("path"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let direct_url = params
            .and_then(|p| p.get("url"))
            .or_else(|| raw.get("url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let fallback_name = Path::new(&video_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("UGREEN Video");
        let title = raw
            .get("name")
            .or_else(|| origin.and_then(|o| o.get("name")))
            .and_then(|v| v.as_str())
            .unwrap_or(fallback_name)
            .to_string();

        let watched_time = origin
            .and_then(|o| o.get("watchedTime"))
            .or_else(|| raw.get("watchedTime"))
            .or_else(|| raw.get("startTime"))
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .max(0.0);

        let is_iso = video_path.to_lowercase().ends_with(".iso");
        items.push(PlaybackItem {
            title,
            video_path,
            direct_url,
            watched_time,
            category_id: origin.and_then(|o| o.get("category_id")).cloned(),
            episode_id: origin
                .and_then(|o| o.get("ug_television_episode_id"))
                .cloned()
                .unwrap_or(json!(0)),
            season: raw.get("season").cloned(),
            episode: raw.get("episode").cloned(),
            media_lib_set_id: raw.get("media_lib_set_id").cloned(),
            media_type: raw
                .get("type")
                .or_else(|| origin.and_then(|o| o.get("type")))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            play_folder_path: raw
                .get("playFolderPath")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            is_iso,
        });
    }
    items
}

pub fn build_raw_stream_url(base_url: &str, video_path: &str, token: &str, task_id: &str) -> String {
    format!(
        "{}/ugreen/v1/stream/transcode/raw/get?video_path={}&token={}&task_id={}",
        base_url.trim_end_matches('/'),
        urlencoding::encode(video_path),
        urlencoding::encode(token),
        urlencoding::encode(task_id)
    )
}

pub fn build_subtitle_url(base_url: &str, subtitle_path: &str, token: &str) -> String {
    format!(
        "{}/ugreen/v1/stream/transcode/subtitle?subtitle_path={}&token={}",
        base_url.trim_end_matches('/'),
        urlencoding::encode(subtitle_path),
        urlencoding::encode(token)
    )
}

async fn fetch_external_subtitles(base_url: &str, video_path: &str, token: &str) -> Vec<String> {
    if video_path.is_empty() || token.is_empty() {
        return Vec::new();
    }
    let url = format!(
        "{}/ugreen/v1/stream/transcode/subtitle/list?token={}",
        base_url.trim_end_matches('/'),
        urlencoding::encode(token)
    );
    let Ok(client) = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return Vec::new();
    };
    let Ok(resp) = client
        .post(url)
        .json(&json!({"videoPath": video_path, "supports": SUBTITLE_EXTENSIONS}))
        .send()
        .await
    else {
        return Vec::new();
    };
    let Ok(payload) = resp.json::<Value>().await else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(arr) = payload.get("data").and_then(|d| d.as_array()) {
        for entry in arr {
            if let Some(s) = entry.as_str() {
                if !s.is_empty() {
                    out.push(build_subtitle_url(base_url, s, token));
                }
            } else if let Some(p) = entry
                .get("path")
                .or_else(|| entry.get("subtitle_path"))
                .or_else(|| entry.get("url"))
                .and_then(|v| v.as_str())
            {
                if p.starts_with("http://") || p.starts_with("https://") {
                    out.push(p.to_string());
                } else if !p.is_empty() {
                    out.push(build_subtitle_url(base_url, p, token));
                }
            }
        }
    }
    out
}

async fn resolve_iso_stream_path(base_url: &str, iso_path: &str, token: &str) -> Option<String> {
    let url = format!(
        "{}/ugreen/v1/stream/transcode/iso/path?video_path={}&token={}",
        base_url.trim_end_matches('/'),
        urlencoding::encode(iso_path),
        urlencoding::encode(token)
    );
    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .timeout(Duration::from_secs(8))
        .build()
        .ok()?;
    let resp = client.get(url).send().await.ok()?;
    let payload: Value = resp.json().await.ok()?;
    let data = payload.get("data")?;
    if let Some(s) = data.as_str() {
        return Some(s.to_string());
    }
    if let Some(arr) = data.as_array() {
        if let Some(first) = arr.first() {
            if let Some(s) = first.as_str() {
                return Some(s.to_string());
            }
            if let Some(s) = first
                .get("path")
                .or_else(|| first.get("url"))
                .and_then(|v| v.as_str())
            {
                return Some(s.to_string());
            }
        }
    }
    data.get("path")
        .or_else(|| data.get("url"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn report_watch_progress(
    rt_handle: &tokio::runtime::Handle,
    base_url: &str,
    token: &str,
    item: &PlaybackItem,
    pos_sec: f64,
    dur_sec: f64,
    finished: bool,
) {
    let Some(ref cat_id) = item.category_id else {
        return;
    };
    if item.video_path.is_empty() || token.is_empty() {
        return;
    }
    let progress = if finished {
        1.0
    } else if dur_sec > 0.0 {
        ((pos_sec / dur_sec).clamp(0.0, 1.0) * 10000.0).round() / 10000.0
    } else {
        0.0
    };

    let mut rec = json!({
        "season": item.season,
        "episode": item.episode,
        "media_lib_set_id": item.media_lib_set_id,
        "type": if item.media_type == "movie" { 1 } else { 2 },
        "category_id": cat_id,
        "current_play_time": pos_sec.round() as i64,
        "recently_played_file_path": item.video_path,
        "progress": progress,
        "play_folder_path": item.play_folder_path,
    });
    if item.media_type != "movie" {
        if let Some(obj) = rec.as_object_mut() {
            obj.insert("ug_television_episode_id".to_string(), item.episode_id.clone());
        }
    }

    let url = format!(
        "{}/ugreen/v1/video/recently_played/create?token={}",
        base_url.trim_end_matches('/'),
        urlencoding::encode(token)
    );
    let body = json!({"recently_played": rec, "app_name": "ugos-player"});
    rt_handle.spawn(async move {
        if let Ok(client) = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .timeout(Duration::from_secs(4))
            .build()
        {
            let _ = client.post(url).json(&body).send().await;
        }
    });
}

pub fn bundled_mpv_dir() -> PathBuf {
    app_data_dir().join("bin").join("mpv-appdir")
}

pub fn bundled_mpv_path() -> PathBuf {
    bundled_mpv_dir().join("AppRun")
}

pub fn default_bundled_mpv_config_dir() -> PathBuf {
    config_dir().join("mpv")
}

fn is_executable_file(path: &Path) -> bool {
    fs::metadata(path)
        .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
        .unwrap_or(false)
}

#[cfg(has_embedded_mpv)]
pub fn ensure_embedded_mpv() -> Option<PathBuf> {
    let appdir = bundled_mpv_dir();
    let apprun = bundled_mpv_path();
    let marker = appdir.join(".gz_len");
    let expected_marker = format!("{}", EMBEDDED_MPV_GZ.len());

    if is_executable_file(&apprun)
        && fs::read_to_string(&marker).ok().as_deref() == Some(expected_marker.as_str())
    {
        return Some(apprun);
    }

    let bin_root = appdir.parent()?;
    fs::create_dir_all(bin_root).ok()?;

    let stage = bin_root.join(format!("mpv-stage-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir_all(&stage).ok()?;

    let mut dec = GzDecoder::new(EMBEDDED_MPV_GZ);
    let mut plain = Vec::with_capacity(EMBEDDED_MPV_GZ.len());
    if dec.read_to_end(&mut plain).is_err() {
        let _ = fs::remove_dir_all(&stage);
        return None;
    }

    let appimage_tmp = stage.join("mpv.AppImage");
    if fs::write(&appimage_tmp, &plain).is_err()
        || fs::set_permissions(&appimage_tmp, fs::Permissions::from_mode(0o755)).is_err()
    {
        let _ = fs::remove_dir_all(&stage);
        return None;
    }
    drop(plain);

    let extract_ok = Command::new(&appimage_tmp)
        .arg("--appimage-extract")
        .current_dir(&stage)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    let candidate_root = if stage.join("AppDir").is_dir() {
        stage.join("AppDir")
    } else {
        stage.join("squashfs-root")
    };
    let extracted_root = fs::canonicalize(&candidate_root).unwrap_or(candidate_root);
    if !extract_ok || !is_executable_file(&extracted_root.join("AppRun")) {
        let _ = fs::remove_dir_all(&stage);
        return None;
    }

    if appdir.is_symlink() {
        let _ = fs::remove_file(&appdir);
    } else {
        let _ = fs::remove_dir_all(&appdir);
    }
    if fs::rename(&extracted_root, &appdir).is_err() {
        let _ = fs::remove_dir_all(&stage);
        return None;
    }
    let _ = fs::remove_dir_all(&stage);
    let _ = fs::write(&marker, expected_marker);
    Some(apprun)
}

#[cfg(not(has_embedded_mpv))]
pub fn ensure_embedded_mpv() -> Option<PathBuf> {
    let apprun = bundled_mpv_path();
    is_executable_file(&apprun).then_some(apprun)
}

pub fn find_path_mpv() -> Option<PathBuf> {
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join("mpv");
            if is_executable_file(&cand) {
                return Some(cand);
            }
        }
    }
    None
}

pub fn resolve_mpv_with_candidates(
    source: &str,
    path_mpv: Option<PathBuf>,
    bundled_mpv: Option<PathBuf>,
) -> Option<(PathBuf, bool)> {
    match source {
        "bundled_only" => bundled_mpv.map(|p| (p, true)),
        "path_only" => path_mpv.map(|p| (p, false)),
        _ => path_mpv.map(|p| (p, false)).or_else(|| bundled_mpv.map(|p| (p, true))),
    }
}

pub fn resolve_mpv_binary(source: &str) -> Option<(PathBuf, bool)> {
    let path_mpv = if source == "bundled_only" { None } else { find_path_mpv() };
    let bundled_mpv = if source == "path_only" { None } else { ensure_embedded_mpv() };
    resolve_mpv_with_candidates(source, path_mpv, bundled_mpv)
}

pub fn bundled_mpv_config_args(configured_path: &str) -> Vec<String> {
    let trimmed = configured_path.trim();
    if trimmed.is_empty() {
        let dir = default_bundled_mpv_config_dir();
        if !dir.exists() {
            let _ = fs::create_dir_all(&dir);
        }
        let default_conf = dir.join("mpv.conf");
        if !default_conf.exists() {
            let _ = fs::write(
                &default_conf,
                "# Bundled mpv configuration (used when running the bundled mpv binary)\n",
            );
        }
        return vec![format!("--config-dir={}", dir.display())];
    }

    let p = Path::new(trimmed);
    if p.is_file() {
        vec!["--no-config".to_string(), format!("--include={}", p.display())]
    } else {
        vec![format!("--config-dir={}", p.display())]
    }
}

pub fn has_vulkan_icd() -> bool {
    if let Ok(v) = std::env::var("VK_ICD_FILENAMES") {
        if !v.trim().is_empty() {
            return true;
        }
    }
    for dir in ["/usr/share/vulkan/icd.d", "/etc/vulkan/icd.d", "/run/opengl-driver/share/vulkan/icd.d"] {
        if let Ok(entries) = fs::read_dir(dir) {
            if entries
                .flatten()
                .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("json"))
            {
                return true;
            }
        }
    }
    false
}

fn send_mpv_ipc(sock_path: &str, cmd: Value) -> Option<Value> {
    let mut stream = UnixStream::connect(sock_path).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let line = format!("{cmd}\n");
    stream.write_all(line.as_bytes()).ok()?;
    let mut reader = BufReader::new(stream);
    let mut resp_line = String::new();
    reader.read_line(&mut resp_line).ok()?;
    serde_json::from_str(&resp_line).ok()
}

struct ActiveMpv {
    child: Child,
    sock_path: String,
}

pub struct NativeVideoPlayer {
    cfg: Arc<Mutex<AppConfig>>,
    local_proxy_base: Arc<Mutex<String>>,
    event_tx: tokio::sync::broadcast::Sender<(String, Value)>,
    active: Arc<Mutex<Option<ActiveMpv>>>,
}

impl NativeVideoPlayer {
    pub fn new(
        cfg: Arc<Mutex<AppConfig>>,
        local_proxy_base: Arc<Mutex<String>>,
        event_tx: tokio::sync::broadcast::Sender<(String, Value)>,
    ) -> Self {
        Self {
            cfg,
            local_proxy_base,
            event_tx,
            active: Arc::new(Mutex::new(None)),
        }
    }

    pub fn is_playing(&self) -> bool {
        if let Ok(mut guard) = self.active.lock() {
            if let Some(ref mut act) = *guard {
                return matches!(act.child.try_wait(), Ok(None));
            }
        }
        false
    }

    pub fn close(&self) {
        let taken = self.active.lock().ok().and_then(|mut g| g.take());
        if let Some(mut act) = taken {
            if Path::new(&act.sock_path).exists() {
                let _ = send_mpv_ipc(&act.sock_path, json!({"command": ["quit"]}));
                std::thread::sleep(Duration::from_millis(120));
            }
            if matches!(act.child.try_wait(), Ok(None)) {
                let _ = act.child.kill();
                let _ = act.child.wait();
            }
            let _ = std::fs::remove_file(&act.sock_path);
        }
    }

    pub async fn play_payload(&self, payload: Value) -> Value {
        let items = extract_playback_items(&payload);
        if items.is_empty() {
            return json!({"ok": false, "error": "No playable media items"});
        }
        let token = payload.get("token").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let app_id = payload.get("appId").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let mut base_url = self
            .local_proxy_base
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        if base_url.is_empty() {
            base_url = payload
                .get("clientAddress")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
        }
        if base_url.is_empty() {
            return json!({"ok": false, "error": "Missing NAS base URL"});
        }

        let mut idx = payload.get("playerIdx").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        if idx >= items.len() {
            idx = 0;
        }
        let task_id = uuid::Uuid::new_v4().simple().to_string()[..16].to_string();
        let active_item = items[idx].clone();

        self.close();

        let mut urls = Vec::with_capacity(items.len());
        for it in &items {
            if it.direct_url.starts_with("http://") || it.direct_url.starts_with("https://") {
                urls.push(it.direct_url.clone());
            } else {
                let mut target_path = it.video_path.clone();
                if it.is_iso {
                    if let Some(resolved) = resolve_iso_stream_path(&base_url, &target_path, &token).await {
                        target_path = resolved;
                    }
                }
                urls.push(build_raw_stream_url(&base_url, &target_path, &token, &task_id));
            }
        }

        let subtitles = fetch_external_subtitles(&base_url, &active_item.video_path, &token).await;
        let cfg_snapshot = self.cfg.lock().unwrap().clone();

        if cfg_snapshot.player_backend == "custom" && !cfg_snapshot.custom_player_cmd.trim().is_empty() {
            let parts: Vec<&str> = cfg_snapshot.custom_player_cmd.split_whitespace().collect();
            if let Some((prog, rest)) = parts.split_first() {
                match Command::new(prog)
                    .args(rest)
                    .arg(&urls[idx])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(child) => {
                        let pid = child.id();
                        *self.active.lock().unwrap() = Some(ActiveMpv {
                            child,
                            sock_path: String::new(),
                        });
                        return json!({"ok": true, "pid": pid, "backend": "custom", "url": urls[idx]});
                    }
                    Err(e) => return json!({"ok": false, "error": e.to_string()}),
                }
            }
        }

        let Some((mpv_bin, is_bundled)) = resolve_mpv_binary(&cfg_snapshot.mpv_source) else {
            return json!({"ok": false, "error": "No mpv binary found (neither on PATH nor bundled)"});
        };

        let sock_path = std::env::temp_dir()
            .join(format!("ugreen-mpv-{}-{}.sock", std::process::id(), &task_id[..6]))
            .to_string_lossy()
            .to_string();

        let mut cmd = Command::new(&mpv_bin);
        if is_bundled {
            cmd.args(bundled_mpv_config_args(&cfg_snapshot.bundled_mpv_config));
        }
        cmd.arg(format!("--input-ipc-server={sock_path}"))
            .arg(format!("--force-media-title={}", active_item.title))
            .arg(format!("--hwdec={}", if cfg_snapshot.hwdec.is_empty() { "auto-safe" } else { &cfg_snapshot.hwdec }))
            .arg("--force-window=yes")
            .arg("--keep-open=no")
            .arg("--tls-verify=no")
            .arg("--demuxer-max-bytes=150MiB")
            .arg("--demuxer-readahead-secs=20");

        if cfg_snapshot.hdr_enabled && has_vulkan_icd() {
            cmd.args(["--vo=gpu-next", "--gpu-api=vulkan", "--target-colorspace-hint=yes"]);
        } else {
            cmd.arg("--vo=gpu");
        }
        if active_item.watched_time > 5.0 {
            cmd.arg(format!("--start={}", active_item.watched_time as u64));
        }
        if urls.len() > 1 {
            cmd.arg(format!("--playlist-start={idx}"));
        }
        for sub in &subtitles {
            cmd.arg(format!("--sub-file={sub}"));
        }
        for extra in &cfg_snapshot.extra_mpv_args {
            if !extra.trim().is_empty() {
                cmd.arg(extra.trim());
            }
        }
        cmd.args(&urls)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        match cmd.spawn() {
            Ok(child) => {
                let pid = child.id();
                *self.active.lock().unwrap() = Some(ActiveMpv {
                    child,
                    sock_path: sock_path.clone(),
                });
                let active_ref = Arc::clone(&self.active);
                let event_tx = self.event_tx.clone();
                let stream_url = urls[idx].clone();
                let sub_count = subtitles.len();
                let rt_handle = tokio::runtime::Handle::current();

                std::thread::spawn(move || {
                    monitor_mpv_loop(
                        rt_handle,
                        active_ref,
                        pid,
                        sock_path,
                        base_url,
                        token,
                        active_item,
                        task_id,
                        app_id,
                        event_tx,
                    );
                });

                json!({"ok": true, "pid": pid, "backend": "mpv", "url": stream_url, "subtitles": sub_count})
            }
            Err(e) => json!({"ok": false, "error": e.to_string()}),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn monitor_mpv_loop(
    rt_handle: tokio::runtime::Handle,
    active_ref: Arc<Mutex<Option<ActiveMpv>>>,
    target_pid: u32,
    sock_path: String,
    base_url: String,
    token: String,
    item: PlaybackItem,
    task_id: String,
    app_id: String,
    event_tx: tokio::sync::broadcast::Sender<(String, Value)>,
) {
    let mut last_pos = item.watched_time;
    let mut last_dur = 0.0f64;
    let mut last_report = Instant::now();

    loop {
        let alive = {
            let mut guard = active_ref.lock().unwrap();
            match *guard {
                Some(ref mut act) if act.child.id() == target_pid => {
                    matches!(act.child.try_wait(), Ok(None))
                }
                _ => false,
            }
        };
        if !alive {
            break;
        }
        if Path::new(&sock_path).exists() {
            if let Some(pos) = send_mpv_ipc(&sock_path, json!({"command": ["get_property", "time-pos"]}))
                .and_then(|v| v.get("data").and_then(|d| d.as_f64()))
            {
                if pos >= 0.0 {
                    last_pos = pos;
                }
            }
            if let Some(dur) = send_mpv_ipc(&sock_path, json!({"command": ["get_property", "duration"]}))
                .and_then(|v| v.get("data").and_then(|d| d.as_f64()))
            {
                if dur > 0.0 {
                    last_dur = dur;
                }
            }
            if last_report.elapsed() >= Duration::from_secs(15) && last_pos > 0.0 {
                last_report = Instant::now();
                report_watch_progress(&rt_handle, &base_url, &token, &item, last_pos, last_dur, false);
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }

    let finished = last_dur > 0.0 && (last_dur - last_pos) <= 10.0;
    if last_pos > 0.0 {
        report_watch_progress(&rt_handle, &base_url, &token, &item, last_pos, last_dur, finished);
    }
    let _ = std::fs::remove_file(&sock_path);
    let _ = event_tx.send((
        "system".to_string(),
        json!({"type": "closeVideoPlay", "data": {"taskId": task_id, "appId": app_id}}),
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_playback_and_urls() {
        let payload = json!({
            "playerIdx": 0,
            "value": [{
                "name": "Sample HDR",
                "type": "movie",
                "params": {"path": "/volume1/Video/Sample.mkv"},
                "origin": {"path": "/volume1/Video/Sample.mkv", "watchedTime": 95.5, "category_id": 7}
            }]
        });
        let items = extract_playback_items(&payload);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Sample HDR");
        assert_eq!(items[0].watched_time, 95.5);

        let raw_url = build_raw_stream_url("http://127.0.0.1:45000", &items[0].video_path, "tok1", "t1");
        assert!(raw_url.contains("/ugreen/v1/stream/transcode/raw/get?video_path=%2Fvolume1%2FVideo%2FSample.mkv"));
        let sub_url = build_subtitle_url("http://127.0.0.1:45000", "/volume1/Video/Sample.ass", "tok1");
        assert!(sub_url.contains("subtitle_path=%2Fvolume1%2FVideo%2FSample.ass"));
    }

    #[test]
    fn test_mpv_resolution_and_bundled_config_args() {
        let sys = PathBuf::from("/usr/bin/mpv");
        let bun = PathBuf::from("/tmp/bundled/mpv");

        assert_eq!(
            resolve_mpv_with_candidates("path_fallback", Some(sys.clone()), Some(bun.clone())),
            Some((sys.clone(), false))
        );
        assert_eq!(
            resolve_mpv_with_candidates("path_fallback", None, Some(bun.clone())),
            Some((bun.clone(), true))
        );
        assert_eq!(
            resolve_mpv_with_candidates("bundled_only", Some(sys.clone()), Some(bun.clone())),
            Some((bun.clone(), true))
        );
        assert_eq!(
            resolve_mpv_with_candidates("path_only", None, Some(bun)),
            None
        );

        let dir = std::env::temp_dir().join(format!("ugreen_mpv_cfg_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("custom.conf");
        fs::write(&conf, "hwdec=vaapi\n").unwrap();

        assert_eq!(
            bundled_mpv_config_args(dir.to_str().unwrap()),
            vec![format!("--config-dir={}", dir.display())]
        );
        assert_eq!(
            bundled_mpv_config_args(conf.to_str().unwrap()),
            vec!["--no-config".to_string(), format!("--include={}", conf.display())]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(has_embedded_mpv)]
    #[test]
    fn test_embedded_mpv_extracts_and_runs() {
        let bin = ensure_embedded_mpv().expect("embedded mpv should extract");
        assert!(bin.is_file());
        let out = Command::new(&bin)
            .args(["--no-config", "--version"])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success());
        let ver = String::from_utf8_lossy(&out.stdout);
        assert!(ver.contains("mpv"), "unexpected --version: {ver}");
    }
}
