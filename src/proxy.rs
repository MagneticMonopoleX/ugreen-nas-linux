//! Hybrid local HTTP/1.1 + WebSocket reverse proxy and same-origin DesktopBridge server.

use crate::bridge::DesktopBridge;
use crate::config::frontend_cache_dir;
use bytes::Bytes;
use flate2::read::GzDecoder;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Frame, Incoming};
use hyper::header::{HeaderName, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio_rustls::TlsConnector;
use url::Url;

pub type ProxyBody = BoxBody<Bytes, std::io::Error>;

const DESKTOP_ROOT_PREFIXES: &[&str] = &[
    "/_ugreen-",
    "/account-setting/",
    "/device-wizard/",
    "/web-video-player/",
    "/browser-compatible/",
];

pub fn rewrite_desktop_html(html: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(html);
    let patched = text
        .replace(
            "const isClient = window.isClient =false",
            "const isClient = window.isClient =true",
        )
        .replace(
            "const isClient = window.isClient = false",
            "const isClient = window.isClient = true",
        );
    patched.into_bytes()
}

pub fn rewrite_upstream_path(path_and_query: &str) -> String {
    for prefix in DESKTOP_ROOT_PREFIXES {
        if path_and_query.starts_with(prefix) {
            return format!("/desktop{path_and_query}");
        }
    }
    path_and_query.to_string()
}

fn full_body(bytes: impl Into<Bytes>) -> ProxyBody {
    Full::new(bytes.into())
        .map_err(|never: Infallible| match never {})
        .boxed()
}

#[derive(Debug)]
struct NoCertVerifier;

impl ServerCertVerifier for NoCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, tokio_rustls::rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, tokio_rustls::rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![
            SignatureScheme::RSA_PKCS1_SHA256,
            SignatureScheme::RSA_PKCS1_SHA384,
            SignatureScheme::RSA_PKCS1_SHA512,
            SignatureScheme::ECDSA_NISTP256_SHA256,
            SignatureScheme::ECDSA_NISTP384_SHA384,
            SignatureScheme::RSA_PSS_SHA256,
            SignatureScheme::RSA_PSS_SHA384,
            SignatureScheme::RSA_PSS_SHA512,
            SignatureScheme::ED25519,
        ]
    }
}

#[derive(Clone)]
pub struct LocalNasProxy {
    pub bridge: DesktopBridge,
    pub port: u16,
    http_client_insecure: reqwest::Client,
    http_client_verified: reqwest::Client,
}

fn parse_target_proxy_path(pq: &str) -> Option<(String, String)> {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;

    let rest = pq.strip_prefix("/__ugreen_target__/")?;
    let (encoded, tail) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let decoded = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    let origin = String::from_utf8(decoded).ok()?;
    if !origin.starts_with("http://") && !origin.starts_with("https://") {
        return None;
    }
    let parsed = Url::parse(&origin).ok()?;
    let normalized = match parsed.port() {
        Some(p) => format!("{}://{}:{p}", parsed.scheme(), parsed.host_str()?),
        None => format!("{}://{}", parsed.scheme(), parsed.host_str()?),
    };
    Some((normalized, tail.to_string()))
}

fn encode_target_origin(origin: &str) -> String {
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    URL_SAFE_NO_PAD.encode(origin.as_bytes())
}

impl LocalNasProxy {
    fn http_client(&self) -> &reqwest::Client {
        if self.bridge.cfg.lock().unwrap().verify_tls {
            &self.http_client_verified
        } else {
            &self.http_client_insecure
        }
    }

    pub async fn start(bridge: DesktopBridge) -> Result<Self, std::io::Error> {
        let http_client_insecure = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest insecure client");
        let http_client_verified = reqwest::Client::builder()
            .danger_accept_invalid_certs(false)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest verified client");

        let listener = match TcpListener::bind("127.0.0.1:38491").await {
            Ok(l) => l,
            Err(_) => TcpListener::bind("127.0.0.1:0").await?,
        };
        let port = listener.local_addr()?.port();
        *bridge.proxy_base_url.lock().unwrap() = format!("http://127.0.0.1:{port}");

        let proxy = Self {
            bridge,
            port,
            http_client_insecure,
            http_client_verified,
        };

        let proxy_loop = proxy.clone();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let srv = proxy_loop.clone();
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let service = service_fn(move |req| {
                        let srv_inner = srv.clone();
                        async move { srv_inner.handle_request(req).await }
                    });
                    let _ = http1::Builder::new()
                        .preserve_header_case(true)
                        .title_case_headers(true)
                        .serve_connection(io, service)
                        .with_upgrades()
                        .await;
                });
            }
        });

        Ok(proxy)
    }

    async fn handle_request(&self, req: Request<Incoming>) -> Result<Response<ProxyBody>, Infallible> {
        let path_and_query = req
            .uri()
            .path_and_query()
            .map(|pq| pq.as_str().to_string())
            .unwrap_or_else(|| "/".to_string());

        if path_and_query.starts_with("/__ugreen_ipc__/") {
            return Ok(self.handle_ipc_request(req, &path_and_query).await);
        }

        if path_and_query == "/__syncthing__" || path_and_query.starts_with("/__syncthing__/") {
            return Ok(self.handle_syncthing_proxy(req, &path_and_query).await);
        }

        if path_and_query.starts_with("/__ugreen_target__/") {
            let Some((target_origin, sub_pq)) = parse_target_proxy_path(&path_and_query) else {
                return Ok(Response::builder()
                    .status(StatusCode::BAD_REQUEST)
                    .body(full_body("Invalid target proxy URL"))
                    .unwrap());
            };
            return Ok(self.forward_http_to(req, &target_origin, &sub_pq).await);
        }

        let is_ws_upgrade = req
            .headers()
            .get(hyper::header::UPGRADE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.eq_ignore_ascii_case("websocket"))
            .unwrap_or(false);

        if is_ws_upgrade {
            return Ok(self.handle_websocket_upgrade(req, &path_and_query).await);
        }

        // Hybrid asset lookup: serve locally cached static desktop assets if present
        if req.method() == Method::GET {
            let path_only = req.uri().path();
            if let Some(local_resp) = self.try_serve_local_frontend(path_only, req.headers()) {
                return Ok(local_resp);
            }
        }

        let upstream = self.bridge.upstream_url.lock().unwrap().clone();
        Ok(self.forward_http_to(req, &upstream, &path_and_query).await)
    }

    fn try_serve_local_frontend(
        &self,
        url_path: &str,
        req_headers: &hyper::HeaderMap,
    ) -> Option<Response<ProxyBody>> {
        let clean = rewrite_upstream_path(url_path);
        let rel = clean.trim_start_matches('/');
        if rel.is_empty() || !rel.starts_with("desktop/") {
            return None;
        }
        // Only serve static immutable hashed assets directly from local cache; HTML stays live-synced or falls back
        if !rel.contains("/static/") && !rel.contains("/assets/") && !rel.ends_with(".js") && !rel.ends_with(".css") {
            return None;
        }
        let cache_root = frontend_cache_dir();
        let disk_path = cache_root.join(rel);
        let gz_path = PathBuf::from(format!("{}.gz", disk_path.display()));

        let accepts_gzip = req_headers
            .get(hyper::header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_ascii_lowercase().contains("gzip"))
            .unwrap_or(false);

        let (bytes, send_gzip) = if disk_path.is_file() {
            (fs::read(&disk_path).ok()?, false)
        } else if gz_path.is_file() {
            let gz_bytes = fs::read(&gz_path).ok()?;
            if accepts_gzip {
                (gz_bytes, true)
            } else {
                let mut dec = GzDecoder::new(&gz_bytes[..]);
                let mut plain = Vec::new();
                dec.read_to_end(&mut plain).ok()?;
                (plain, false)
            }
        } else {
            return None;
        };

        let mime = mime_guess::from_path(&disk_path)
            .first_or_octet_stream()
            .essence_str()
            .to_string();
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header("Content-Type", mime)
            .header("Content-Length", bytes.len().to_string())
            .header("Access-Control-Allow-Origin", "*")
            .header("Access-Control-Allow-Headers", "*")
            .header("Access-Control-Allow-Methods", "GET, HEAD, OPTIONS")
            .header("X-UGREEN-Hybrid-Source", "local-cache");
        if send_gzip {
            builder = builder.header("Content-Encoding", "gzip");
        }
        builder.body(full_body(bytes)).ok()
    }

    async fn handle_ipc_request(&self, req: Request<Incoming>, pq: &str) -> Response<ProxyBody> {
        let path = pq.split('?').next().unwrap_or(pq);

        if path == "/__ugreen_ipc__/events" {
            let mut rx_ev = self.bridge.event_tx.subscribe();
            let mut rx_prog = self.bridge.transfer_progress_tx.subscribe();
            let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(128);

            tokio::spawn(async move {
                let mut keepalive = tokio::time::interval(std::time::Duration::from_secs(20));
                loop {
                    tokio::select! {
                        Ok((chan, payload)) = rx_ev.recv() => {
                            let line = format!("data: {}\n\n", json!({"channel": chan, "payload": payload}));
                            if tx.send(Ok(Frame::data(Bytes::from(line)))).await.is_err() {
                                break;
                            }
                        }
                        Ok((tid, delta)) = rx_prog.recv() => {
                            let line = format!("data: {}\n\n", json!({
                                "channel": "__ugreen:transfer-progress",
                                "payload": {"transferId": tid, "delta": delta}
                            }));
                            if tx.send(Ok(Frame::data(Bytes::from(line)))).await.is_err() {
                                break;
                            }
                        }
                        _ = keepalive.tick() => {
                            if tx.send(Ok(Frame::data(Bytes::from_static(b": keepalive\n\n")))).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            });

            let stream = ChannelFrameStream { rx };
            return Response::builder()
                .status(StatusCode::OK)
                .header("Content-Type", "text/event-stream")
                .header("Cache-Control", "no-cache")
                .body(stream.boxed())
                .unwrap();
        }

        let body_bytes = match req.into_body().collect().await {
            Ok(col) => col.to_bytes(),
            Err(_) => Bytes::new(),
        };
        let req_data: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);

        match path {
            "/__ugreen_ipc__/sync" => {
                let ch = req_data.get("channel").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let args = req_data
                    .get("args")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let val = self.bridge.handle_sync(&ch, &args);
                json_response(StatusCode::OK, json!({"ok": true, "value": val}))
            }
            "/__ugreen_ipc__/invoke" | "/__ugreen_ipc__/send" => {
                let ch = req_data.get("channel").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let args = req_data
                    .get("args")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let val = self.bridge.handle_async(&ch, &args).await;
                json_response(StatusCode::OK, json!({"ok": true, "value": val}))
            }
            "/__ugreen_ipc__/shell" => {
                let action = req_data.get("action").and_then(|v| v.as_str()).unwrap_or("");
                let target = req_data.get("target").and_then(|v| v.as_str()).unwrap_or("");
                let val = DesktopBridge::handle_shell(action, target);
                json_response(StatusCode::OK, json!({"ok": true, "value": val}))
            }
            "/__ugreen_ipc__/fs" => {
                let op = req_data.get("op").and_then(|v| v.as_str()).unwrap_or("");
                let val = DesktopBridge::handle_fs(op, &req_data);
                json_response(StatusCode::OK, val)
            }
            "/__ugreen_ipc__/transfer/upload" => {
                let tid = req_data
                    .get("transferId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
                let opts = req_data.get("opts").cloned().unwrap_or(Value::Null);
                let result = self.bridge.transfers.upload_file(tid.clone(), opts).await;
                json_response(StatusCode::OK, json!({"ok": true, "transferId": tid, "result": result}))
            }
            "/__ugreen_ipc__/transfer/download" => {
                let tid = req_data
                    .get("transferId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
                let opts = req_data.get("opts").cloned().unwrap_or(Value::Null);
                let result = self.bridge.transfers.download_file(tid.clone(), opts).await;
                json_response(StatusCode::OK, json!({"ok": true, "transferId": tid, "result": result}))
            }
            "/__ugreen_ipc__/transfer/cancel" => {
                let tid = req_data.get("transferId").and_then(|v| v.as_str()).unwrap_or("");
                let ok = self.bridge.transfers.cancel(tid);
                json_response(StatusCode::OK, json!({"ok": ok}))
            }
            "/__ugreen_ipc__/transfer/delete" => {
                let target = req_data.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let ok = crate::transport::TransferManager::delete_file(target);
                json_response(StatusCode::OK, json!({"ok": ok}))
            }
            _ => json_response(StatusCode::NOT_FOUND, json!({"ok": false, "error": "Unknown IPC path"})),
        }
    }

    async fn handle_syncthing_proxy(&self, req: Request<Incoming>, pq: &str) -> Response<ProxyBody> {
        let req_origin = req
            .headers()
            .get(hyper::header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("*")
            .to_string();

        if req.method() == Method::OPTIONS {
            return Response::builder()
                .status(StatusCode::NO_CONTENT)
                .header("Access-Control-Allow-Origin", &req_origin)
                .header("Access-Control-Allow-Methods", "GET, POST, PUT, DELETE, PATCH, OPTIONS, HEAD")
                .header("Access-Control-Allow-Headers", "*")
                .header("Access-Control-Allow-Credentials", "true")
                .header("Content-Length", "0")
                .body(full_body(Bytes::new()))
                .unwrap();
        }

        let sub_pq = pq.strip_prefix("/__syncthing__").unwrap_or("/");
        let sub_pq = if sub_pq.is_empty() { "/" } else { sub_pq };
        let sub_path = sub_pq.split('?').next().unwrap_or(sub_pq);
        if sub_path != "/rest" && !sub_path.starts_with("/rest/") {
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .header("Access-Control-Allow-Origin", &req_origin)
                .body(full_body("Syncthing Web UI is disabled"))
                .unwrap();
        }
        let st_port = self.bridge.syncthing.port;
        let target_url = format!("http://127.0.0.1:{st_port}{sub_pq}");

        let orig_method = req.method().clone();
        let req_method =
            reqwest::Method::from_bytes(orig_method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
        let headers = req.headers().clone();
        let body_bytes = match req.into_body().collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => Bytes::new(),
        };

        if matches!(orig_method, Method::POST | Method::PUT | Method::PATCH) {
            ensure_syncthing_folder_markers(sub_pq, &body_bytes);
        }

        let mut builder = self
            .http_client()
            .request(req_method, &target_url)
            .header("Host", format!("127.0.0.1:{st_port}"));

        for (k, v) in headers.iter() {
            let kl = k.as_str().to_lowercase();
            if kl == "host" || kl == "origin" || kl == "referer" || kl == "connection" || kl == "content-length" {
                continue;
            }
            if let Ok(vs) = v.to_str() {
                builder = builder.header(k.as_str(), vs);
            }
        }
        if !body_bytes.is_empty() {
            builder = builder.body(body_bytes);
        }

        let upstream_resp = match builder.send().await {
            Ok(r) => r,
            Err(e) => {
                return Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .header("Access-Control-Allow-Origin", &req_origin)
                    .body(full_body(format!("Syncthing proxy error: {e}")))
                    .unwrap();
            }
        };

        let status = StatusCode::from_u16(upstream_resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let resp_headers = upstream_resp.headers().clone();
        let bytes = upstream_resp.bytes().await.unwrap_or_default();

        let mut out = Response::builder().status(status);
        for (k, v) in resp_headers.iter() {
            let kl = k.as_str().to_lowercase();
            if kl == "transfer-encoding" || kl == "connection" || kl == "content-length" || kl == "access-control-allow-origin" {
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_str().as_bytes()),
                HeaderValue::from_bytes(v.as_bytes()),
            ) {
                out = out.header(hn, hv);
            }
        }
        out.header("Access-Control-Allow-Origin", &req_origin)
            .header("Access-Control-Allow-Methods", "GET, POST, PUT, DELETE, PATCH, OPTIONS, HEAD")
            .header("Access-Control-Allow-Headers", "*")
            .header("Access-Control-Allow-Credentials", "true")
            .header("Content-Length", bytes.len().to_string())
            .body(full_body(bytes))
            .unwrap()
    }

    async fn forward_http_to(&self, req: Request<Incoming>, upstream: &str, pq: &str) -> Response<ProxyBody> {
        if upstream.is_empty() {
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body(full_body("No UGREEN NAS URL configured."))
                .unwrap();
        }

        let rewritten = rewrite_upstream_path(pq);
        let method = req.method().clone();
        let headers = req.headers().clone();
        let body_bytes = match req.into_body().collect().await {
            Ok(b) => b.to_bytes(),
            Err(_) => Bytes::new(),
        };

        let mut resp = self
            .send_upstream_once(&upstream, &method, &rewritten, &headers, body_bytes.clone())
            .await;

        if let Ok(ref r) = resp {
            if r.status() == reqwest::StatusCode::NOT_FOUND
                && (method == Method::GET || method == Method::HEAD)
                && !rewritten.starts_with("/desktop/")
                && !rewritten.starts_with("/ugreen/")
            {
                resp = self
                    .send_upstream_once(
                        &upstream,
                        &method,
                        &format!("/desktop{rewritten}"),
                        &headers,
                        body_bytes,
                    )
                    .await;
            }
        }

        let upstream_resp = match resp {
            Ok(r) => r,
            Err(e) => {
                return Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(full_body(format!("Upstream NAS error: {e}")))
                    .unwrap();
            }
        };

        let status = StatusCode::from_u16(upstream_resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        let req_origin = headers
            .get(hyper::header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("*")
            .to_string();

        if method == Method::OPTIONS && (status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED) {
            return Response::builder()
                .status(StatusCode::NO_CONTENT)
                .header("Access-Control-Allow-Origin", &req_origin)
                .header("Access-Control-Allow-Methods", "GET, POST, PUT, DELETE, PATCH, OPTIONS, HEAD")
                .header("Access-Control-Allow-Headers", "*")
                .header("Access-Control-Allow-Credentials", "true")
                .header("Content-Length", "0")
                .body(full_body(Bytes::new()))
                .unwrap();
        }

        let resp_headers = upstream_resp.headers().clone();
        let ctype = resp_headers
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();
        let cenc = resp_headers
            .get(reqwest::header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();

        let mut builder = Response::builder().status(status);
        let is_html = ctype.contains("text/html");
        let mut has_acao = false;

        for (k, v) in resp_headers.iter() {
            let kl = k.as_str().to_lowercase();
            if kl == "x-frame-options" || kl == "transfer-encoding" || kl == "connection" {
                continue;
            }
            if is_html && (kl == "content-encoding" || kl == "content-length") {
                continue;
            }
            if kl == "access-control-allow-origin" {
                has_acao = true;
            }
            if kl == "set-cookie" {
                if let Ok(s) = v.to_str() {
                    let cleaned = s.replace("; secure", "").replace("; Secure", "");
                    if let Ok(hv) = HeaderValue::from_str(&cleaned) {
                        builder = builder.header("Set-Cookie", hv);
                    }
                }
                continue;
            }
            if kl == "content-security-policy" {
                if let Ok(s) = v.to_str() {
                    let patched = s.replace("'self'", &format!("'self' http://127.0.0.1:{}", self.port));
                    if let Ok(hv) = HeaderValue::from_str(&patched) {
                        builder = builder.header("Content-Security-Policy", hv);
                    }
                }
                continue;
            }
            if kl == "location" {
                if let Ok(loc) = v.to_str() {
                    let rewritten_loc = if loc.starts_with("http://") || loc.starts_with("https://") {
                        if let (Ok(lu), Ok(up)) = (Url::parse(loc), Url::parse(upstream)) {
                            let pq = match lu.query() {
                                Some(q) => format!("{}?{q}", lu.path()),
                                None => lu.path().to_string(),
                            };
                            if lu.origin() == up.origin() {
                                format!("http://127.0.0.1:{}{}", self.port, pq)
                            } else {
                                let loc_origin = match lu.port() {
                                    Some(p) => format!("{}://{}:{p}", lu.scheme(), lu.host_str().unwrap_or("")),
                                    None => format!("{}://{}", lu.scheme(), lu.host_str().unwrap_or("")),
                                };
                                format!(
                                    "http://127.0.0.1:{}/__ugreen_target__/{}{}",
                                    self.port,
                                    encode_target_origin(&loc_origin),
                                    pq
                                )
                            }
                        } else {
                            loc.to_string()
                        }
                    } else {
                        loc.to_string()
                    };
                    if let Ok(hv) = HeaderValue::from_str(&rewritten_loc) {
                        builder = builder.header("Location", hv);
                    }
                }
                continue;
            }
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_str().as_bytes()),
                HeaderValue::from_bytes(v.as_bytes()),
            ) {
                builder = builder.header(hn, hv);
            }
        }

        if !has_acao {
            builder = builder
                .header("Access-Control-Allow-Origin", &req_origin)
                .header("Access-Control-Allow-Headers", "*")
                .header("Access-Control-Allow-Methods", "GET, POST, PUT, DELETE, PATCH, OPTIONS, HEAD")
                .header("Access-Control-Allow-Credentials", "true");
        }

        if is_html && method != Method::HEAD {
            let raw = upstream_resp.bytes().await.unwrap_or_default();
            let plain = if cenc == "gzip" {
                let mut dec = GzDecoder::new(&raw[..]);
                let mut out = Vec::new();
                if dec.read_to_end(&mut out).is_ok() {
                    out
                } else {
                    raw.to_vec()
                }
            } else {
                raw.to_vec()
            };
            let rewritten_html = rewrite_desktop_html(&plain);
            return builder
                .header("Content-Length", rewritten_html.len().to_string())
                .body(full_body(rewritten_html))
                .unwrap();
        }

        // Hybrid auto-cache for static desktop JS/CSS/font/image assets
        let cache_rel = if status == StatusCode::OK
            && method == Method::GET
            && rewritten.starts_with("/desktop/")
            && (rewritten.contains("/static/") || rewritten.contains("/assets/"))
        {
            Some(rewritten.split('?').next().unwrap_or("").trim_start_matches('/').to_string())
        } else {
            None
        };

        let mut upstream_resp = upstream_resp;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(32);
        let is_gzipped_asset = cenc == "gzip";

        tokio::spawn(async move {
            let mut cache_buf: Option<Vec<u8>> = cache_rel.as_ref().map(|_| Vec::new());
            let mut stream_complete = false;
            loop {
                match upstream_resp.chunk().await {
                    Ok(Some(chunk)) => {
                        if let Some(ref mut buf) = cache_buf {
                            if buf.len() + chunk.len() <= 8 * 1024 * 1024 {
                                buf.extend_from_slice(&chunk);
                            } else {
                                cache_buf = None;
                            }
                        }
                        if tx.send(Ok(Frame::data(chunk))).await.is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        stream_complete = true;
                        break;
                    }
                    Err(_) => break,
                }
            }
            if stream_complete {
                if let (Some(rel), Some(bytes)) = (cache_rel, cache_buf) {
                    if !bytes.is_empty() {
                        let target = if is_gzipped_asset {
                            frontend_cache_dir().join(format!("{rel}.gz"))
                        } else {
                            frontend_cache_dir().join(&rel)
                        };
                        if let Some(parent) = target.parent() {
                            let _ = fs::create_dir_all(parent);
                        }
                        let _ = fs::write(target, bytes);
                    }
                }
            }
        });

        builder
            .body(ChannelFrameStream { rx }.boxed())
            .unwrap()
    }

    async fn send_upstream_once(
        &self,
        upstream_base: &str,
        method: &Method,
        path_and_query: &str,
        headers: &hyper::HeaderMap,
        body: Bytes,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let target_url = format!("{}{}", upstream_base.trim_end_matches('/'), path_and_query);
        let parsed = Url::parse(upstream_base).ok();
        let origin_hdr = parsed
            .as_ref()
            .map(|u| {
                let scheme = u.scheme();
                let host = u.host_str().unwrap_or("");
                match u.port() {
                    Some(p) => format!("{scheme}://{host}:{p}"),
                    None => format!("{scheme}://{host}"),
                }
            })
            .unwrap_or_default();

        let req_method = reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);
        let mut req = self.http_client().request(req_method, &target_url);

        for (k, v) in headers.iter() {
            let kl = k.as_str().to_lowercase();
            if kl == "host" || kl == "connection" || kl == "content-length" {
                continue;
            }
            if kl == "origin" && !origin_hdr.is_empty() {
                req = req.header("Origin", &origin_hdr);
                continue;
            }
            if kl == "referer" && !origin_hdr.is_empty() {
                if let Ok(ref_str) = v.to_str() {
                    if let Ok(ru) = Url::parse(ref_str) {
                        let q = ru.query().map(|q| format!("?{q}")).unwrap_or_default();
                        req = req.header("Referer", format!("{origin_hdr}{}{}", ru.path(), q));
                        continue;
                    }
                }
            }
            if let Ok(vs) = v.to_str() {
                req = req.header(k.as_str(), vs);
            }
        }

        if !body.is_empty() {
            req = req.body(body);
        }
        req.send().await
    }

    async fn handle_websocket_upgrade(&self, req: Request<Incoming>, pq: &str) -> Response<ProxyBody> {
        let upstream = self.bridge.upstream_url.lock().unwrap().clone();
        let Ok(parsed) = Url::parse(&upstream) else {
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .body(full_body("Invalid upstream URL"))
                .unwrap();
        };

        let scheme = parsed.scheme().to_string();
        let host = parsed.host_str().unwrap_or("").to_string();
        let port = parsed
            .port_or_known_default()
            .unwrap_or(if scheme == "https" { 443 } else { 80 });
        let req_path = rewrite_upstream_path(pq);
        let host_hdr = if (scheme == "http" && port != 80) || (scheme == "https" && port != 443) {
            format!("{host}:{port}")
        } else {
            host.clone()
        };
        let origin_hdr = format!("{scheme}://{host_hdr}");

        let mut req_head = format!("GET {req_path} HTTP/1.1\r\nHost: {host_hdr}\r\n");
        for (k, v) in req.headers() {
            let kl = k.as_str().to_lowercase();
            if kl == "host" {
                continue;
            }
            if kl == "origin" {
                req_head.push_str(&format!("Origin: {origin_hdr}\r\n"));
                continue;
            }
            if let Ok(vs) = v.to_str() {
                req_head.push_str(&format!("{}: {vs}\r\n", k.as_str()));
            }
        }
        req_head.push_str("\r\n");

        let Ok(tcp) = TcpStream::connect((host.as_str(), port)).await else {
            return Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(full_body("Upstream WS TCP connect failed"))
                .unwrap();
        };

        let verify_tls = self.bridge.cfg.lock().unwrap().verify_tls;
        if scheme == "https" {
            let mut tls_cfg = if verify_tls {
                ClientConfig::builder()
                    .with_root_certificates(RootCertStore::empty())
                    .with_no_client_auth()
            } else {
                ClientConfig::builder()
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(NoCertVerifier))
                    .with_no_client_auth()
            };
            tls_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            let connector = TlsConnector::from(Arc::new(tls_cfg));
            let Ok(server_name) = ServerName::try_from(host.clone()) else {
                return Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(full_body("Invalid TLS server name"))
                    .unwrap();
            };
            let Ok(tls_stream) = connector.connect(server_name, tcp).await else {
                return Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(full_body("Upstream WS TLS handshake failed"))
                    .unwrap();
            };
            return self.complete_ws_tunnel(req, tls_stream, req_head).await;
        }

        self.complete_ws_tunnel(req, tcp, req_head).await
    }

    async fn complete_ws_tunnel<S>(&self, mut req: Request<Incoming>, mut upstream: S, req_head: String) -> Response<ProxyBody>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        if upstream.write_all(req_head.as_bytes()).await.is_err() {
            return Response::builder()
                .status(StatusCode::BAD_GATEWAY)
                .body(full_body("Upstream WS write failed"))
                .unwrap();
        }

        let mut raw_resp = Vec::with_capacity(1024);
        let mut buf = [0u8; 1024];
        let header_end = loop {
            match upstream.read(&mut buf).await {
                Ok(0) | Err(_) => {
                    return Response::builder()
                        .status(StatusCode::BAD_GATEWAY)
                        .body(full_body("Upstream WS handshake EOF"))
                        .unwrap();
                }
                Ok(n) => {
                    raw_resp.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw_resp.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                    if raw_resp.len() > 16384 {
                        return Response::builder()
                            .status(StatusCode::BAD_GATEWAY)
                            .body(full_body("Upstream WS header too large"))
                            .unwrap();
                    }
                }
            }
        };

        let head_str = String::from_utf8_lossy(&raw_resp[..header_end]);
        let trailing = raw_resp[header_end..].to_vec();
        let mut builder = Response::builder().status(StatusCode::SWITCHING_PROTOCOLS);
        for line in head_str.lines().skip(1) {
            if let Some((k, v)) = line.split_once(':') {
                if let (Ok(hn), Ok(hv)) = (
                    HeaderName::from_bytes(k.trim().as_bytes()),
                    HeaderValue::from_str(v.trim()),
                ) {
                    builder = builder.header(hn, hv);
                }
            }
        }

        tokio::spawn(async move {
            if let Ok(upgraded) = hyper::upgrade::on(&mut req).await {
                let mut client_io = TokioIo::new(upgraded);
                if !trailing.is_empty() {
                    let _ = client_io.write_all(&trailing).await;
                }
                let _ = tokio::io::copy_bidirectional(&mut client_io, &mut upstream).await;
            }
        });

        builder.body(full_body(Bytes::new())).unwrap()
    }
}

fn json_response(status: StatusCode, val: Value) -> Response<ProxyBody> {
    let raw = val.to_string().into_bytes();
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .header("Content-Length", raw.len().to_string())
        .header("Cache-Control", "no-store")
        .body(full_body(raw))
        .unwrap()
}

fn create_marker_for_folder(folder: &Value) {
    let Some(path_str) = folder.get("path").and_then(|v| v.as_str()) else {
        return;
    };
    let dir = std::path::Path::new(path_str);
    if path_str.is_empty() || !dir.is_dir() {
        return;
    }
    let marker = folder
        .get("markerName")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty() && !s.contains("..") && !s.contains('/') && !s.contains('\\'))
        .unwrap_or(".stfolder");
    let _ = fs::create_dir_all(dir.join(marker));
}

fn ensure_syncthing_folder_markers(sub_pq: &str, body: &[u8]) {
    let path_only = sub_pq.split('?').next().unwrap_or(sub_pq);
    if !path_only.starts_with("/rest/config/folders") && path_only != "/rest/config" {
        return;
    }
    let Ok(val) = serde_json::from_slice::<Value>(body) else {
        return;
    };
    if let Some(arr) = val.as_array() {
        for item in arr {
            create_marker_for_folder(item);
        }
    } else if let Some(folders) = val.get("folders").and_then(|v| v.as_array()) {
        for item in folders {
            create_marker_for_folder(item);
        }
    } else if val.is_object() {
        create_marker_for_folder(&val);
    }
}

struct ChannelFrameStream {
    rx: tokio::sync::mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>,
}

impl hyper::body::Body for ChannelFrameStream {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.rx.poll_recv(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;
    use std::sync::Mutex;

    #[test]
    fn test_rewrite_html_and_paths() {
        let html = b"<script>const isClient = window.isClient =false;</script>";
        let patched = String::from_utf8(rewrite_desktop_html(html)).unwrap();
        assert!(patched.contains("const isClient = window.isClient =true;"));

        assert_eq!(
            rewrite_upstream_path("/_ugreen-widget-page/index.html"),
            "/desktop/_ugreen-widget-page/index.html"
        );
        assert_eq!(rewrite_upstream_path("/ugreen/v1/verify/is_login"), "/ugreen/v1/verify/is_login");
    }

    #[tokio::test]
    async fn test_proxy_ipc_and_mock_upstream() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<Incoming>| async move {
                    if req.uri().path().starts_with("/desktop/") {
                        let body = b"<script>const isClient = window.isClient =false;</script>";
                        Ok::<_, Infallible>(
                            Response::builder()
                                .status(200)
                                .header("Content-Type", "text/html")
                                .header("Set-Cookie", "sid=1; SameSite=Strict; secure")
                                .body(full_body(&body[..]))
                                .unwrap(),
                        )
                    } else {
                        Ok::<_, Infallible>(Response::builder().status(404).body(full_body("")).unwrap())
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            }
        });

        let cfg = Arc::new(Mutex::new(AppConfig::default()));
        let upstream = Arc::new(Mutex::new(format!("http://127.0.0.1:{mock_port}")));
        let base = Arc::new(Mutex::new(String::new()));
        let (etx, _) = tokio::sync::broadcast::channel(16);
        let (ptx, _) = tokio::sync::broadcast::channel(16);
        let bridge = DesktopBridge::new(cfg, upstream, base, etx, ptx);
        let proxy = LocalNasProxy::start(bridge).await.unwrap();

        let client = reqwest::Client::new();
        let resp = client
            .get(format!("http://127.0.0.1:{}/desktop/?os=ugospro", proxy.port))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        assert!(!resp.headers().get("set-cookie").unwrap().to_str().unwrap().contains("; secure"));
        let text = resp.text().await.unwrap();
        assert!(text.contains("const isClient = window.isClient =true;"));

        let ipc_resp: Value = client
            .post(format!("http://127.0.0.1:{}/__ugreen_ipc__/sync", proxy.port))
            .json(&json!({"channel": "system", "args": ["getInstallerLang"]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(ipc_resp["value"], "en-US");
    }

    #[tokio::test]
    async fn test_cors_preflight_and_icon_proxy() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<Incoming>| async move {
                    if req.method() == Method::OPTIONS {
                        return Ok::<_, Infallible>(
                            Response::builder().status(405).body(full_body("")).unwrap(),
                        );
                    }
                    if req.uri().path() == "/ugreen/static/icons/ctlmgr.png" {
                        return Ok::<_, Infallible>(
                            Response::builder()
                                .status(200)
                                .header("Content-Type", "image/png")
                                .body(full_body(&b"\x89PNG\r\n\x1a\n"[..]))
                                .unwrap(),
                        );
                    }
                    Ok::<_, Infallible>(Response::builder().status(404).body(full_body("")).unwrap())
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            }
        });

        let expected_upstream = format!("http://127.0.0.1:{mock_port}");
        let cfg = Arc::new(Mutex::new(AppConfig::default()));
        let upstream = Arc::new(Mutex::new(expected_upstream.clone()));
        let base = Arc::new(Mutex::new(String::new()));
        let (etx, _) = tokio::sync::broadcast::channel(16);
        let (ptx, _) = tokio::sync::broadcast::channel(16);
        let bridge = DesktopBridge::new(cfg, upstream, base, etx, ptx);
        let proxy = LocalNasProxy::start(bridge).await.unwrap();

        let client = reqwest::Client::new();
        let preflight = client
            .request(
                reqwest::Method::OPTIONS,
                format!("http://127.0.0.1:{}/ugreen/static/icons/ctlmgr.png", proxy.port),
            )
            .header("Origin", format!("http://127.0.0.1:{}", proxy.port))
            .header("Access-Control-Request-Headers", "thumb-id,app-id,client-id")
            .send()
            .await
            .unwrap();
        assert_eq!(preflight.status(), 204);
        assert_eq!(
            preflight.headers().get("access-control-allow-headers").unwrap().to_str().unwrap(),
            "*"
        );

        let icon_resp = client
            .get(format!("http://127.0.0.1:{}/ugreen/static/icons/ctlmgr.png", proxy.port))
            .header("Origin", format!("http://127.0.0.1:{}", proxy.port))
            .send()
            .await
            .unwrap();
        assert_eq!(icon_resp.status(), 200);
        assert!(icon_resp.headers().get("access-control-allow-origin").is_some());
        assert_eq!(icon_resp.bytes().await.unwrap().as_ref(), b"\x89PNG\r\n\x1a\n");

        let upstream_ipc: Value = client
            .post(format!("http://127.0.0.1:{}/__ugreen_ipc__/sync", proxy.port))
            .json(&json!({"channel": "system", "args": ["getUpstreamUrl"]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(upstream_ipc["value"], expected_upstream);

        assert_eq!(
            mime_guess::from_path("iconfont.woff2").first_or_octet_stream().essence_str(),
            "font/woff2"
        );
        assert_eq!(
            mime_guess::from_path("icon.svg").first_or_octet_stream().essence_str(),
            "image/svg+xml"
        );
    }

    #[tokio::test]
    async fn test_syncthing_proxy_cors_and_fs_readdir() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let st_mock_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else { break };
                let io = TokioIo::new(stream);
                let svc = service_fn(|req: Request<Incoming>| async move {
                    if req.uri().path() == "/rest/config/folders" && req.method() == Method::POST {
                        return Ok::<_, Infallible>(
                            Response::builder().status(200).body(full_body("{}")).unwrap(),
                        );
                    }
                    if req.uri().path() == "/rest/system/ping" {
                        let api_key = req
                            .headers()
                            .get("x-api-key")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("");
                        let has_origin = req.headers().contains_key(hyper::header::ORIGIN);
                        if api_key == "test-key" && !has_origin {
                            return Ok::<_, Infallible>(
                                Response::builder()
                                    .status(200)
                                    .header("Content-Type", "application/json")
                                    .body(full_body(r#"{"ping":"pong"}"#))
                                    .unwrap(),
                            );
                        }
                    }
                    Ok::<_, Infallible>(Response::builder().status(403).body(full_body("Host check error")).unwrap())
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            }
        });

        let mut st_cfg = AppConfig::default();
        st_cfg.syncthing_port = st_mock_port;
        let cfg = Arc::new(Mutex::new(st_cfg));
        let upstream = Arc::new(Mutex::new(String::new()));
        let base = Arc::new(Mutex::new(String::new()));
        let (etx, _) = tokio::sync::broadcast::channel(16);
        let (ptx, _) = tokio::sync::broadcast::channel(16);
        let bridge = DesktopBridge::new(cfg, upstream, base, etx, ptx);
        let proxy = LocalNasProxy::start(bridge).await.unwrap();

        let client = reqwest::Client::new();
        let opt = client
            .request(
                reqwest::Method::OPTIONS,
                format!("http://127.0.0.1:{}/__syncthing__/rest/system/ping", proxy.port),
            )
            .header("Origin", format!("http://127.0.0.1:{}", proxy.port))
            .send()
            .await
            .unwrap();
        assert_eq!(opt.status(), 204);

        let ping = client
            .get(format!("http://127.0.0.1:{}/__syncthing__/rest/system/ping", proxy.port))
            .header("Origin", format!("http://127.0.0.1:{}", proxy.port))
            .header("X-API-Key", "test-key")
            .send()
            .await
            .unwrap();
        assert_eq!(ping.status(), 200);
        assert!(ping.headers().get("access-control-allow-origin").is_some());
        let ping_json: Value = ping.json().await.unwrap();
        assert_eq!(ping_json["ping"], "pong");

        let webui = client
            .get(format!("http://127.0.0.1:{}/__syncthing__/", proxy.port))
            .send()
            .await
            .unwrap();
        assert_eq!(webui.status(), 404);

        let port_ipc: Value = client
            .post(format!("http://127.0.0.1:{}/__ugreen_ipc__/sync", proxy.port))
            .json(&json!({"channel": "system", "args": ["getSyncthingPort"]}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(port_ipc["value"], st_mock_port);

        let dir = std::env::temp_dir().join(format!("ugreen_fs_test_{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("sub_a")).unwrap();
        fs::write(dir.join("hello.txt"), b"hi").unwrap();
        let dir_str = dir.to_string_lossy().to_string();

        let acc: Value = client
            .post(format!("http://127.0.0.1:{}/__ugreen_ipc__/fs", proxy.port))
            .json(&json!({"op": "access", "path": &dir_str}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(acc["ok"], true);

        let rd: Value = client
            .post(format!("http://127.0.0.1:{}/__ugreen_ipc__/fs", proxy.port))
            .json(&json!({"op": "readdir", "path": &dir_str}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rd["ok"], true);
        assert_eq!(rd["value"], json!(["hello.txt", "sub_a"]));

        let probe_path = format!("{dir_str}\\.writable-test");
        let mk: Value = client
            .post(format!("http://127.0.0.1:{}/__ugreen_ipc__/fs", proxy.port))
            .json(&json!({"op": "mkdir", "path": &probe_path, "recursive": true}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(mk["ok"], true);
        assert!(dir.join(".writable-test").is_dir());

        let rm: Value = client
            .post(format!("http://127.0.0.1:{}/__ugreen_ipc__/fs", proxy.port))
            .json(&json!({"op": "rm", "path": &probe_path, "recursive": true}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rm["ok"], true);
        assert!(!dir.join(".writable-test").exists());

        let folder_post = client
            .post(format!("http://127.0.0.1:{}/__syncthing__/rest/config/folders", proxy.port))
            .json(&json!({
                "id": "abc1234567",
                "path": &dir_str,
                "markerName": ".stfolder-abc1234567"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(folder_post.status(), 200);
        assert!(dir.join(".stfolder-abc1234567").is_dir());

        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn test_target_proxy_and_redirect_rewrite() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let alt_origin = format!("http://{addr}");

        tokio::spawn(async move {
            for i in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let _ = sock.read(&mut buf).await;
                let resp = if i == 0 {
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 10\r\nConnection: close\r\n\r\n{\"code\":0}".to_string()
                } else {
                    format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/desktop/?os=ugospro\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });

        let (ev_tx, _) = tokio::sync::broadcast::channel(16);
        let (pr_tx, _) = tokio::sync::broadcast::channel(16);
        let bridge = DesktopBridge::new(
            Arc::new(std::sync::Mutex::new(crate::config::AppConfig::default())),
            Arc::new(std::sync::Mutex::new("http://127.0.0.1:1".to_string())),
            Arc::new(std::sync::Mutex::new(String::new())),
            ev_tx,
            pr_tx,
        );
        let proxy = LocalNasProxy::start(bridge).await.unwrap();

        let encoded = encode_target_origin(&alt_origin);
        let (parsed_orig, parsed_tail) =
            parse_target_proxy_path(&format!("/__ugreen_target__/{encoded}/ugreen/v1/verify/check?a=1")).unwrap();
        assert_eq!(parsed_orig, alt_origin);
        assert_eq!(parsed_tail, "/ugreen/v1/verify/check?a=1");

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        let r1 = client
            .get(format!("http://127.0.0.1:{}/__ugreen_target__/{encoded}/ugreen/v1/verify/check", proxy.port))
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), 200);
        assert_eq!(r1.text().await.unwrap(), "{\"code\":0}");

        let r2 = client
            .get(format!("http://127.0.0.1:{}/__ugreen_target__/{encoded}/", proxy.port))
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), 302);
        let loc = r2.headers().get("location").unwrap().to_str().unwrap();
        assert_eq!(loc, format!("http://127.0.0.1:{}/desktop/?os=ugospro", proxy.port));
    }
}
