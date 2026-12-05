//! Native async Rust chunked upload & Range download engine replacing transportCore.

use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub struct TransferState {
    pub canceled: AtomicBool,
}

#[derive(Clone)]
pub struct TransferManager {
    tasks: Arc<Mutex<HashMap<String, Arc<TransferState>>>>,
    progress_tx: tokio::sync::broadcast::Sender<(String, u64)>,
    upstream_url: Arc<Mutex<String>>,
}

pub fn resolve_transfer_url(raw_url: &str, upstream_url: &str) -> String {
    let Ok(mut u) = url::Url::parse(raw_url) else {
        return raw_url.to_string();
    };
    let Ok(up) = url::Url::parse(upstream_url) else {
        return raw_url.to_string();
    };
    let raw_host = u.host_str().unwrap_or("");
    let up_host = up.host_str().unwrap_or("");
    if raw_host.starts_with("file-") && !up_host.is_empty() {
        let stripped = raw_host.trim_start_matches("file-");
        if stripped.eq_ignore_ascii_case(up_host) {
            let _ = u.set_scheme(up.scheme());
            let _ = u.set_host(Some(up_host));
            let _ = u.set_port(up.port());
            return u.to_string();
        }
    }
    raw_url.to_string()
}

impl TransferManager {
    pub fn new(
        progress_tx: tokio::sync::broadcast::Sender<(String, u64)>,
        upstream_url: Arc<Mutex<String>>,
    ) -> Self {
        Self {
            tasks: Arc::new(Mutex::new(HashMap::new())),
            progress_tx,
            upstream_url,
        }
    }

    fn effective_url(&self, raw_url: &str) -> String {
        let up = self.upstream_url.lock().unwrap().clone();
        resolve_transfer_url(raw_url, &up)
    }

    pub fn register_task(&self, id: String) -> Arc<TransferState> {
        let state = Arc::new(TransferState {
            canceled: AtomicBool::new(false),
        });
        if let Ok(mut guard) = self.tasks.lock() {
            guard.insert(id, Arc::clone(&state));
        }
        state
    }

    pub fn unregister_task(&self, id: &str) {
        if let Ok(mut guard) = self.tasks.lock() {
            guard.remove(id);
        }
    }

    pub fn cancel(&self, id: &str) -> bool {
        if let Ok(guard) = self.tasks.lock() {
            if let Some(st) = guard.get(id) {
                st.canceled.store(true, Ordering::SeqCst);
                return true;
            }
        }
        false
    }

    pub fn delete_file(path: &str) -> bool {
        let p = Path::new(path);
        if p.exists() {
            fs::remove_file(p).is_ok()
        } else {
            true
        }
    }

    pub async fn upload_file(&self, id: String, opts: Value) -> Value {
        let raw_url = opts.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let url = self.effective_url(raw_url);
        let file_path = opts.get("filePath").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let ug = opts.get("ugParams").cloned().unwrap_or(Value::Null);

        if url.is_empty() || file_path.is_empty() || !Path::new(&file_path).is_file() {
            return json!({"code": -500, "msg": "Invalid upload URL or source file"});
        }

        let Ok(meta) = fs::metadata(&file_path) else {
            return json!({"code": -500, "msg": "Cannot stat source file"});
        };

        let begin_size = ug
            .get("beginSize")
            .or_else(|| ug.get("begin_size"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let total_size = ug.get("size").and_then(|v| v.as_u64()).unwrap_or(meta.len());
        let current_size = ug
            .get("currentSize")
            .or_else(|| ug.get("current_size"))
            .and_then(|v| v.as_u64())
            .unwrap_or_else(|| total_size.saturating_sub(begin_size));
        let file_name = ug
            .get("fileName")
            .or_else(|| ug.get("file_name"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                Path::new(&file_path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("file")
                    .to_string()
            });

        let wire_params = json!({
            "uuid": ug.get("uuid").and_then(|v| v.as_str()).unwrap_or(""),
            "file_name": file_name,
            "action_type": ug.get("actionType").or_else(|| ug.get("action_type")).and_then(|v| v.as_i64()).unwrap_or(0),
            "size": total_size,
            "current_size": current_size,
            "resume": ug.get("resume").and_then(|v| v.as_bool()).unwrap_or(true),
            "dir": ug.get("dir").and_then(|v| v.as_str()).unwrap_or(""),
            "change_time": ug.get("changeTime").or_else(|| ug.get("change_time")).cloned().unwrap_or(json!(0)),
            "is_live_photo": ug.get("isLivePhoto").or_else(|| ug.get("is_live_photo")).and_then(|v| v.as_bool()).unwrap_or(false),
            "first_request": ug.get("firstRequest").or_else(|| ug.get("first_request")).and_then(|v| v.as_bool()).unwrap_or(false),
            "begin_size": begin_size,
        });

        let task_state = self.register_task(id.clone());
        let progress_tx = self.progress_tx.clone();
        let raw_headers = opts.get("headers").cloned().unwrap_or(Value::Null);
        let buf_size = opts
            .get("bufferSize")
            .and_then(|v| v.as_u64())
            .unwrap_or(1048576)
            .clamp(65536, 4 * 1024 * 1024) as usize;

        // Read the slice in streaming chunks via mpsc channel into reqwest::Body
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<bytes::Bytes, std::io::Error>>(4);
        let fp_clone = file_path.clone();
        let tid_clone = id.clone();
        let st_clone = Arc::clone(&task_state);

        tokio::task::spawn_blocking(move || {
            let mut file = match File::open(&fp_clone) {
                Ok(f) => f,
                Err(e) => {
                    let _ = tx.blocking_send(Err(e));
                    return;
                }
            };
            if let Err(e) = file.seek(SeekFrom::Start(begin_size)) {
                let _ = tx.blocking_send(Err(e));
                return;
            }
            let mut remaining = current_size;
            let mut uploaded: u64 = 0;
            let mut buf = vec![0u8; buf_size];
            while remaining > 0 {
                if st_clone.canceled.load(Ordering::SeqCst) {
                    let _ = tx.blocking_send(Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "CANCELED",
                    )));
                    return;
                }
                let to_read = (remaining as usize).min(buf.len());
                match file.read(&mut buf[..to_read]) {
                    Ok(0) => break,
                    Ok(n) => {
                        remaining -= n as u64;
                        uploaded += n as u64;
                        let _ = progress_tx.send((tid_clone.clone(), uploaded));
                        if tx.blocking_send(Ok(bytes::Bytes::copy_from_slice(&buf[..n]))).is_err() {
                            return;
                        }
                    }
                    Err(e) => {
                        let _ = tx.blocking_send(Err(e));
                        return;
                    }
                }
            }
        });

        let client = match reqwest::Client::builder().danger_accept_invalid_certs(true).build() {
            Ok(c) => c,
            Err(e) => {
                self.unregister_task(&id);
                return json!({"code": -500, "msg": e.to_string()});
            }
        };

        let base_name = Path::new(&file_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        let mut req = client
            .post(&url)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Length", current_size.to_string())
            .header(
                "Content-Disposition",
                format!("attachment; filename=\"{}\"", urlencoding::encode(base_name)),
            )
            .header("ug-param", wire_params.to_string())
            .body(reqwest::Body::wrap_stream(ChannelStream { rx }));

        if let Some(map) = raw_headers.as_object() {
            for (k, v) in map {
                if let Some(vs) = v.as_str() {
                    req = req.header(k.as_str(), vs);
                }
            }
        }

        let res = req.send().await;
        self.unregister_task(&id);

        if task_state.canceled.load(Ordering::SeqCst) {
            return json!({"code": -300, "msg": "canceled"});
        }

        match res {
            Ok(resp) => {
                let status = resp.status().as_u16();
                if let Ok(json_body) = resp.json::<Value>().await {
                    if json_body.get("code").is_some() {
                        return json_body;
                    }
                }
                if (200..300).contains(&status) {
                    json!({"code": 200, "msg": "success"})
                } else if status == 403 {
                    json!({"code": -403, "msg": "forbidden"})
                } else {
                    json!({"code": -500, "msg": format!("HTTP {status}")})
                }
            }
            Err(e) => json!({"code": -500, "msg": e.to_string()}),
        }
    }

    pub async fn download_file(&self, id: String, opts: Value) -> Value {
        let raw_url = opts.get("url").and_then(|v| v.as_str()).unwrap_or("");
        let url = self.effective_url(raw_url);
        let dest_path = opts.get("destPath").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if url.is_empty() || dest_path.is_empty() {
            return json!({"code": -500, "msg": "Missing download url or destPath"});
        }

        let range_start = opts.get("rangeStart").and_then(|v| v.as_u64()).unwrap_or(0);
        let range_end = opts.get("rangeEnd").and_then(|v| v.as_u64()).unwrap_or(0);
        let raw_headers = opts.get("headers").cloned().unwrap_or(Value::Null);

        if let Some(parent) = Path::new(&dest_path).parent() {
            let _ = fs::create_dir_all(parent);
        }

        let client = match reqwest::Client::builder().danger_accept_invalid_certs(true).build() {
            Ok(c) => c,
            Err(e) => return json!({"code": -500, "msg": e.to_string()}),
        };

        let mut req = client.get(&url);
        if range_end > 0 && range_end >= range_start {
            req = req.header("Range", format!("bytes={range_start}-{range_end}"));
        } else if range_start > 0 {
            req = req.header("Range", format!("bytes={range_start}-"));
        }
        if let Some(map) = raw_headers.as_object() {
            for (k, v) in map {
                if let Some(vs) = v.as_str() {
                    req = req.header(k.as_str(), vs);
                }
            }
        }

        let task_state = self.register_task(id.clone());
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                eprintln!("[ugreen-transport] download request failed: {e}");
                self.unregister_task(&id);
                return json!({"code": -500, "msg": e.to_string()});
            }
        };

        let status = resp.status().as_u16();
        if status == 403 {
            eprintln!("[ugreen-transport] download HTTP 403");
            self.unregister_task(&id);
            return json!({"code": -403, "msg": "forbidden"});
        }
        if status == 404 {
            eprintln!("[ugreen-transport] download HTTP 404");
            self.unregister_task(&id);
            return json!({"code": -499, "msg": "not found"});
        }
        if status != 200 && status != 206 {
            eprintln!("[ugreen-transport] download HTTP {status}");
            self.unregister_task(&id);
            return json!({"code": -500, "msg": format!("HTTP {status}")});
        }

        let is_json_api_err = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_ascii_lowercase().contains("application/json"))
            .unwrap_or(false)
            && !resp.headers().contains_key(reqwest::header::CONTENT_DISPOSITION)
            && resp
                .headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .map(|n| n <= 8192)
                .unwrap_or(true);

        if is_json_api_err {
            if let Ok(body) = resp.bytes().await {
                if let Ok(val) = serde_json::from_slice::<Value>(&body) {
                    if let Some(api_code) = val.get("code").and_then(|v| v.as_i64()) {
                        let api_msg = val
                            .get("msg")
                            .and_then(|v| v.as_str())
                            .unwrap_or("API error");
                        if api_code != 200 {
                            eprintln!("[ugreen-transport] download API JSON error code={api_code} msg={api_msg}");
                            self.unregister_task(&id);
                            let mapped = if api_code == 403 || api_code == 1010 { -403 } else { -500 };
                            return json!({"code": mapped, "msg": api_msg});
                        }
                    }
                }
                // Not an error JSON; write the already-buffered bytes cleanly
                let mut file = match OpenOptions::new().create(true).write(true).read(true).open(&dest_path) {
                    Ok(f) => f,
                    Err(e) => {
                        self.unregister_task(&id);
                        return json!({"code": -500, "msg": e.to_string()});
                    }
                };
                if let Err(e) = file.seek(SeekFrom::Start(range_start)).and_then(|_| file.write_all(&body)) {
                    self.unregister_task(&id);
                    return json!({"code": -500, "msg": e.to_string()});
                }
                let _ = self.progress_tx.send((id.clone(), body.len() as u64));
                self.unregister_task(&id);
                return json!({"code": -200, "msg": "success"});
            }
            self.unregister_task(&id);
            return json!({"code": -500, "msg": "Failed reading download response"});
        }

        let mut file = match OpenOptions::new().create(true).write(true).read(true).open(&dest_path) {
            Ok(f) => f,
            Err(e) => {
                self.unregister_task(&id);
                return json!({"code": -500, "msg": e.to_string()});
            }
        };
        if let Err(e) = file.seek(SeekFrom::Start(range_start)) {
            self.unregister_task(&id);
            return json!({"code": -500, "msg": e.to_string()});
        }

        let mut resp = resp;
        loop {
            if task_state.canceled.load(Ordering::SeqCst) {
                self.unregister_task(&id);
                return json!({"code": -300, "msg": "canceled"});
            }
            match resp.chunk().await {
                Ok(Some(chunk)) => {
                    if let Err(e) = file.write_all(&chunk) {
                        self.unregister_task(&id);
                        return json!({"code": -500, "msg": e.to_string()});
                    }
                    let _ = self.progress_tx.send((id.clone(), chunk.len() as u64));
                }
                Ok(None) => break,
                Err(e) => {
                    self.unregister_task(&id);
                    return json!({"code": -500, "msg": e.to_string()});
                }
            }
        }

        self.unregister_task(&id);
        // Matches transportCore convention for successful chunk download
        json!({"code": -200, "msg": "success"})
    }
}

struct ChannelStream {
    rx: tokio::sync::mpsc::Receiver<Result<bytes::Bytes, std::io::Error>>,
}

impl futures_core::Stream for ChannelStream {
    type Item = Result<bytes::Bytes, std::io::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn test_upload_slice_and_ug_param() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut headers = HashMap::new();
            let mut request_line = String::new();
            reader.read_line(&mut request_line).await.unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            let len: usize = headers["content-length"].parse().unwrap();
            let mut body = vec![0u8; len];
            reader.read_exact(&mut body).await.unwrap();

            let resp_body = r#"{"code":200,"msg":"uploaded"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                resp_body.len(),
                resp_body
            );
            reader.into_inner().write_all(resp.as_bytes()).await.unwrap();
            (headers, body)
        });

        let tmp = std::env::temp_dir().join(format!("ugreen_up_{}.bin", std::process::id()));
        fs::write(&tmp, b"0123456789ABCDEF").unwrap();

        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        let mgr = TransferManager::new(tx, Arc::new(Mutex::new(String::new())));
        let res = mgr
            .upload_file(
                "up-1".into(),
                json!({
                    "url": format!("http://{addr}/ugreen/v1/file/upload/fileUploadV2"),
                    "filePath": tmp,
                    "ugParams": {
                        "uuid": "uuid-1",
                        "fileName": "sample.bin",
                        "beginSize": 4,
                        "currentSize": 6,
                        "size": 16,
                        "dir": "/volume1/test",
                        "firstRequest": false,
                    }
                }),
            )
            .await;

        let _ = fs::remove_file(&tmp);
        assert_eq!(res["code"], 200);
        let (tid, bytes_sent) = rx.try_recv().unwrap();
        assert_eq!(tid, "up-1");
        assert_eq!(bytes_sent, 6);

        let (headers, body) = server.await.unwrap();
        assert_eq!(body, b"456789");
        let ug_param: Value = serde_json::from_str(&headers["ug-param"]).unwrap();
        assert_eq!(ug_param["uuid"], "uuid-1");
        assert_eq!(ug_param["file_name"], "sample.bin");
        assert_eq!(ug_param["begin_size"], 4);
        assert_eq!(ug_param["current_size"], 6);
        assert_eq!(ug_param["dir"], "/volume1/test");
    }

    #[tokio::test]
    async fn test_download_range_writes_dest_and_returns_neg200() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let mut headers = HashMap::new();
            let mut request_line = String::new();
            reader.read_line(&mut request_line).await.unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                }
            }
            let payload = b"WXYZ";
            let resp = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            let mut sock = reader.into_inner();
            sock.write_all(resp.as_bytes()).await.unwrap();
            sock.write_all(payload).await.unwrap();
            headers
        });

        let dest = std::env::temp_dir().join(format!("ugreen_dl_{}.bin", std::process::id()));
        fs::write(&dest, b"abcd----").unwrap();

        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        let mgr = TransferManager::new(tx, Arc::new(Mutex::new(String::new())));
        let res = mgr
            .download_file(
                "dl-1".into(),
                json!({
                    "url": format!("http://{addr}/file.bin"),
                    "destPath": dest,
                    "rangeStart": 4,
                    "rangeEnd": 7,
                }),
            )
            .await;

        assert_eq!(res["code"], -200);
        assert_eq!(res["msg"], "success");
        let content = fs::read(&dest).unwrap();
        let _ = fs::remove_file(&dest);
        assert_eq!(&content, b"abcdWXYZ");

        let (tid, bytes_recv) = rx.try_recv().unwrap();
        assert_eq!(tid, "dl-1");
        assert_eq!(bytes_recv, 4);

        let headers = server.await.unwrap();
        assert_eq!(headers["range"], "bytes=4-7");
    }

    #[test]
    fn test_resolve_file_prefix_url() {
        let resolved = resolve_transfer_url(
            "https://file-192-0-2-10.demo.lan.ug.link:9443/ugreen/v1/filemgr/downloadFile?paths=%2Fa.txt&token=t",
            "https://192-0-2-10.demo.lan.ug.link:9443",
        );
        assert_eq!(
            resolved,
            "https://192-0-2-10.demo.lan.ug.link:9443/ugreen/v1/filemgr/downloadFile?paths=%2Fa.txt&token=t"
        );
    }

    #[tokio::test]
    async fn test_download_json_api_error_mapped() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
            let body = r#"{"code":1010,"msg":"Token cannot be empty!","data":{}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
        });

        let dest = std::env::temp_dir().join(format!("ugreen_dl_err_{}.bin", std::process::id()));
        let (tx, _rx) = tokio::sync::broadcast::channel(16);
        let mgr = TransferManager::new(tx, Arc::new(Mutex::new(String::new())));
        let res = mgr
            .download_file(
                "dl-err".into(),
                json!({
                    "url": format!("http://{addr}/ugreen/v1/filemgr/downloadFile"),
                    "destPath": dest,
                    "rangeStart": 0,
                    "rangeEnd": 100,
                }),
            )
            .await;

        assert_eq!(res["code"], -403);
        assert_eq!(res["msg"], "Token cannot be empty!");
        assert!(!dest.exists());
    }
}
