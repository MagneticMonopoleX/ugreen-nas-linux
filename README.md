# UGREEN NAS Linux Client

Unofficial, open-source, native Linux desktop client for **UGREEN NAS (UGOS Pro)** written in Rust, re-hosting the exact UGOS Pro desktop frontend without Python or Wine.

## Features

- **Exact UGOS Pro Desktop Frontend (Hybrid Architecture)**:
  - Runs an embedded Rust `hyper` HTTP/1.1 + WebSocket reverse proxy (`src/proxy.rs`) and injects an Electron-compatible desktop preload (`src/preload.js`) so UGOS Pro desktop & micro-apps (Files, Theater, Photos, Music, Control Panel, Task Manager, Docker, VM, App Center, Logs, Sync & Backup) activate natively with `window.isClient = true`.
  - Auto-caches hashed static desktop JS/CSS assets locally into `~/.local/share/ugreen-nas-linux/frontend/` while fetching HTML live from the NAS.
- **Native Linux HDR Video Playback (`mpv` / 3rd-party player)** (`src/player.rs`):
  - Intercepts `videoPlayer` desktop IPC actions and plays lossless streams (`/ugreen/v1/stream/transcode/raw/get`) plus external subtitles via native **`mpv`** (`--vo=gpu-next --gpu-api=vulkan --target-colorspace-hint=yes` when a Vulkan ICD is present, falling back cleanly to `--vo=gpu` on ARM/non-Vulkan GPUs).
  - Uses system `mpv` on `$PATH` by default with automatic fallback to an optional bundled portable `mpv` (`./scripts/fetch-mpv.sh`), configurable in **Settings** along with a custom bundled `mpv` config folder/file (`~/.config/ugreen-nas-linux/mpv` by default).
  - Supports custom 3rd-party video players (`vlc`, `celluloid`, etc.) and watch-progress sync via `mpv` UNIX JSON IPC.
- **Headless PC-to-NAS Sync & Backup (`Syncthing`)** (`src/syncthing.rs`):
  - Manages a headless `syncthing` daemon (REST API only, Web UI disabled) on `127.0.0.1:8395` using UGREEN's deterministic API key (`md5(uid + deviceSn + "UGREEN_Nas_Pro")[:16]`). Optional standalone binary bundling via `./scripts/fetch-syncthing.sh`.
- **Native Rust Transfer & Export Engine** (`src/transport.rs`, `src/bridge.rs`):
  - Async Rust chunked uploads (`POST /ugreen/v1/filemgr/fileUploadV2`), `Range` downloads, `AppCapacity.downloadUrl` / `blob:` exports, and `checkDiskSpace` IPC.
- **Broad Desktop & Architecture Support (GNOME, KDE, Wayland, X11, `x86_64` & `ARM64`)**:
  - Supports `x86_64` and `aarch64` (`ARM64` — Raspberry Pi, Asahi Linux, ARM laptops).
  - Automatically checks `org.kde.StatusNotifierWatcher` so closing on vanilla GNOME (without an AppIndicator extension) cleanly exits instead of hiding invisibly; press `Ctrl+,` anytime to open **Settings**.
  - Includes `--install-desktop` to add an icon and `.desktop` entry to GNOME/KDE app launchers, and `--no-dmabuf` for WebKitGTK Wayland/GPU quirks.

## Build & Run

```bash
# Optional: bundle official Linux Syncthing and/or portable mpv directly into the binary
./scripts/fetch-syncthing.sh
./scripts/fetch-mpv.sh

# Release build
cargo build --release

# Install app icon & desktop entry (optional)
./target/release/ugreen-nas-linux --install-desktop

# Run GUI
./target/release/ugreen-nas-linux

# CLI options
./target/release/ugreen-nas-linux --url https://your-nas.duckdns.org:9443
./target/release/ugreen-nas-linux --discover
./target/release/ugreen-nas-linux --wol AA:BB:CC:DD:EE:FF
./target/release/ugreen-nas-linux --no-dmabuf
./target/release/ugreen-nas-linux --syncthing-status
```

### Runtime Dependencies

Most distros already include GTK 3 and WebKitGTK 4.1. If missing:
- **Ubuntu / Debian / Raspberry Pi OS**: `sudo apt install libwebkit2gtk-4.1-0 libayatana-appindicator3-1`
- **Fedora**: `sudo dnf install webkit2gtk4.1 libappindicator-gtk3`
- **Arch Linux**: `sudo pacman -S webkit2gtk-4.1 libayatana-appindicator`
- **GNOME**: For the status bar tray menu on vanilla GNOME, install the *AppIndicator and KStatusNotifierItem Support* extension (otherwise `Ctrl+,` or the in-app User Menu opens Settings, and closing quits cleanly).

## License

MIT License — see [LICENSE](LICENSE).
