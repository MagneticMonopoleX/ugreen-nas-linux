# UGREEN NAS Linux

Open-source, native Linux desktop client for **UGREEN NAS (UGOS Pro)** written in Rust, re-hosting the exact UGOS Pro desktop frontend without Python or Wine.

## Features

- **Exact UGOS Pro Desktop Frontend (Hybrid Architecture)**:
  - Runs an embedded Rust `hyper` HTTP/1.1 + WebSocket reverse proxy (`src/proxy.rs`) and injects an Electron-compatible desktop preload (`src/preload.js`) so UGOS Pro desktop & micro-apps (Files, Theater, Photos, Music, Control Panel, Task Manager, Docker, VM, App Center, Logs, Sync & Backup) activate natively with `window.isClient = true`.
  - Auto-caches hashed static desktop JS/CSS assets locally into `~/.local/share/ugreen-nas-linux/frontend/` while fetching HTML live from the NAS.
- **Native Linux HDR Video Playback (`mpv` / 3rd-party player)** (`src/player.rs`):
  - Intercepts `videoPlayer` desktop IPC actions and plays lossless streams (`/ugreen/v1/stream/transcode/raw/get`) plus external subtitles via native **`mpv`** (`--vo=gpu-next --gpu-api=vulkan --target-colorspace-hint=yes --hwdec=auto-safe`).
  - Uses system `mpv` on `$PATH` by default with automatic fallback to an optional bundled portable `mpv` (`./scripts/fetch-mpv.sh`), configurable in **Settings** along with a custom bundled `mpv` config folder/file (`~/.config/ugreen-nas-linux/mpv` by default).
  - Supports custom 3rd-party video players (`vlc`, `celluloid`, etc.) and watch-progress sync via `mpv` UNIX JSON IPC.
- **Headless PC-to-NAS Sync & Backup (`Syncthing`)** (`src/syncthing.rs`):
  - Manages a headless `syncthing` daemon (REST API only, Web UI disabled) on `127.0.0.1:8395` using UGREEN's deterministic API key (`md5(uid + deviceSn + "UGREEN_Nas_Pro")[:16]`). Optional standalone binary bundling via `./scripts/fetch-syncthing.sh`.
- **Native Rust Transfer & Export Engine** (`src/transport.rs`, `src/bridge.rs`):
  - Async Rust chunked uploads (`POST /ugreen/v1/filemgr/fileUploadV2`), `Range` downloads, `AppCapacity.downloadUrl` / `blob:` exports, and `checkDiskSpace` IPC.
- **LAN Scanner, Wake-on-LAN & Native System Tray** (`src/discovery.rs`, `src/main.rs`).

## Build & Run

```bash
# Optional: bundle official Linux Syncthing and/or portable mpv directly into the binary
./scripts/fetch-syncthing.sh
./scripts/fetch-mpv.sh

# Release build
cargo build --release

# Run GUI
./target/release/ugreen-nas-linux

# CLI options
./target/release/ugreen-nas-linux --url https://your-nas.duckdns.org:9443
./target/release/ugreen-nas-linux --discover
./target/release/ugreen-nas-linux --wol AA:BB:CC:DD:EE:FF
./target/release/ugreen-nas-linux --syncthing-status
```

## License

MIT License — see [LICENSE](LICENSE).
