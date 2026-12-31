//! LAN device discovery, hostname resolution, and Wake-on-LAN support.

use serde::{Deserialize, Serialize};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredNas {
    pub url: String,
    pub host: String,
    pub port: u16,
    pub scheme: String,
    pub name: String,
}

pub fn parse_mac(mac_addr: &str) -> Result<[u8; 6], String> {
    let hex: String = mac_addr.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if hex.len() != 12 {
        return Err(format!("Invalid MAC address: {mac_addr}"));
    }
    let mut out = [0u8; 6];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
            .map_err(|e| format!("MAC parse error: {e}"))?;
    }
    Ok(out)
}

pub fn build_wol_packet(mac_addr: &str) -> Result<Vec<u8>, String> {
    let mac = parse_mac(mac_addr)?;
    let mut pkt = Vec::with_capacity(102);
    pkt.extend_from_slice(&[0xffu8; 6]);
    for _ in 0..16 {
        pkt.extend_from_slice(&mac);
    }
    Ok(pkt)
}

pub fn wake_on_lan(mac_addr: &str) -> bool {
    let Ok(pkt) = build_wol_packet(mac_addr) else {
        return false;
    };
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0") else {
        return false;
    };
    if sock.set_broadcast(true).is_err() {
        return false;
    }
    let ok9 = sock.send_to(&pkt, "255.255.255.255:9").is_ok();
    let _ = sock.send_to(&pkt, "255.255.255.255:7");
    ok9
}

pub fn resolve_local_hostname(hostname: &str) -> Vec<String> {
    let clean = hostname.trim().trim_end_matches('.');
    if clean.is_empty() {
        return Vec::new();
    }
    let mut ips = Vec::new();
    if let Ok(addrs) = (clean, 0u16).to_socket_addrs() {
        for addr in addrs {
            let ip = addr.ip().to_string();
            if !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }
    if ips.is_empty() && clean.ends_with(".local") {
        if let Ok(out) = std::process::Command::new("avahi-resolve-host-name")
            .args(["-4", clean])
            .output()
        {
            if out.status.success() {
                for line in String::from_utf8_lossy(&out.stdout).lines() {
                    if let Some(ip) = line.split_whitespace().nth(1) {
                        if !ips.contains(&ip.to_string()) {
                            ips.push(ip.to_string());
                        }
                    }
                }
            }
        }
    }
    ips
}

fn local_ipv4_prefixes() -> Vec<String> {
    let mut prefixes = Vec::new();
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("192.0.2.1:80").is_ok() {
            if let Ok(local) = sock.local_addr() {
                let ip = local.ip().to_string();
                let parts: Vec<&str> = ip.split('.').collect();
                if parts.len() == 4 && !ip.starts_with("127.") {
                    prefixes.push(format!("{}.{}.{}", parts[0], parts[1], parts[2]));
                }
            }
        }
    }
    prefixes
}

pub async fn discover_lan_nas() -> Vec<DiscoveredNas> {
    let prefixes = local_ipv4_prefixes();
    let mut candidates = Vec::new();
    for prefix in prefixes {
        for octet in 1..=254u16 {
            let host = format!("{prefix}.{octet}");
            candidates.push((host.clone(), 9999u16, "http".to_string()));
            candidates.push((host, 9443u16, "https".to_string()));
        }
    }

    let open_ports: Vec<(String, u16, String)> = tokio::task::spawn_blocking(move || {
        use std::sync::{Arc, Mutex};
        let hits = Arc::new(Mutex::new(Vec::new()));
        let chunk_size = (candidates.len() / 32).max(1);
        std::thread::scope(|s| {
            for chunk in candidates.chunks(chunk_size) {
                let hits_ref = Arc::clone(&hits);
                s.spawn(move || {
                    for (host, port, scheme) in chunk {
                        if let Ok(addr) = format!("{host}:{port}").parse::<SocketAddr>() {
                            if TcpStream::connect_timeout(&addr, Duration::from_millis(250)).is_ok() {
                                if let Ok(mut g) = hits_ref.lock() {
                                    g.push((host.clone(), *port, scheme.clone()));
                                }
                            }
                        }
                    }
                });
            }
        });
        Arc::try_unwrap(hits).map(|m| m.into_inner().unwrap_or_default()).unwrap_or_default()
    })
    .await
    .unwrap_or_default();

    let client = reqwest::Client::builder()
        .danger_accept_invalid_certs(true)
        .redirect(reqwest::redirect::Policy::limited(3))
        .timeout(Duration::from_millis(1200))
        .build()
        .ok();

    let mut found = Vec::new();
    if let Some(client) = client {
        for (host, port, scheme) in open_ports {
            let url = format!("{scheme}://{host}:{port}");
            let probe_url = format!("{url}/desktop/?os=ugospro");
            let mut matched = false;
            if let Ok(resp) = client.get(&probe_url).send().await {
                if resp.status().is_success() {
                    if let Ok(text) = resp.text().await {
                        if text.contains("ugosAppId") || text.contains("UGREEN") || text.contains("ugos") {
                            matched = true;
                        }
                    }
                }
            }
            if !matched {
                let verify_url = format!("{url}/ugreen/v1/verify/check");
                if let Ok(resp) = client.get(&verify_url).send().await {
                    if resp.status().is_success() {
                        if let Ok(text) = resp.text().await {
                            if text.contains("\"code\"") {
                                matched = true;
                            }
                        }
                    }
                }
            }
            if matched {
                found.push(DiscoveredNas {
                    url,
                    host,
                    port,
                    scheme,
                    name: "UGREEN NAS".to_string(),
                });
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_wol_packet() {
        let pkt = build_wol_packet("AA:BB:CC:DD:EE:FF").unwrap();
        assert_eq!(pkt.len(), 102);
        assert_eq!(&pkt[..6], &[0xffu8; 6]);
        assert_eq!(&pkt[6..12], &[0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
    }

    #[test]
    fn test_resolve_localhost() {
        let ips = resolve_local_hostname("localhost");
        assert!(ips.iter().any(|ip| ip == "127.0.0.1" || ip == "::1"));
    }
}
