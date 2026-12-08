<div align="center">

# ferrdp

**Pure-Rust Wayland RDP server with hardware H.265/HEVC and H.264 AVC444 video, UDP transport, PipeWire audio, and KDE krdpserverrc compatibility.**

[![CI](https://badgers.space/github/checks/Delnegend/ferrdp/main?corner_radius=0&label=build)](https://github.com/Delnegend/ferrdp/actions)
[![Release](https://badgers.space/github/release/Delnegend/ferrdp?corner_radius=0&color=ea7233)](https://github.com/Delnegend/ferrdp/releases)
[![LGPL\-2\.1\-only OR LGPL\-3\.0\-only](https://badgers.space/badge/license/LGPL-2.1-only%20OR%20LGPL-3.0-only/007ec6?corner_radius=0)](LICENSE)

</div>

---

## Quick Start

Requires Wayland with XDG Desktop Portal and PipeWire. Stop KDE's built-in `krdpserver` first if it is listening on port `3389`, and open TCP + UDP `3389` in your firewall for UDP transport.

```bash
# 1. Install from Homebrew (Linux x86_64)
brew install delnegend/tap/ferrdp

# 2. Verify resolved settings (reads ferrdprc or KDE krdpserverrc)
ferrdp --check-config

# 3. Start as a background service (or run `ferrdp` in the foreground)
brew services start ferrdp
```

## Highlights

- Hardware VA-API H.265/HEVC and H.264 EGFX streaming (`HEVC 4:2:0`, `AVC444` 4:4:4 chroma, and `AVC420`, with automatic `OpenH264` software fallback), RTT-driven adaptive quality, dynamic KDE Wayland display/HiDPI scaling, and multi-monitor support.
- Reliable UDP transport (`MS-RDPEUDP` + `DRDYNVC` Soft-Sync) with automatic TCP fallback.
- PipeWire audio playback (`AUDIO_PLAYBACK_DVC` and legacy `rdpsnd` with AAC-LC via `libfdk-aac` or PCM fallback) plus client microphone redirection (`AUDIO_INPUT`).
- Native Linux cursors, Wayland EIS input (high-res smooth scroll and `MS-RDPEI` multi-touch), clipboard sync (text, images, files), localhost WebDAV drive redirection (`rdpdr`), and drop-in KDE `krdpserverrc` / Secret Service / PAM compatibility.

## Documentation

- **[Development](docs/development.md)**: Local build workflow, workspace layout, and iterating on or syncing patched IronRDP crates via `just ironrdp`.
- **[Deployment](docs/deployment.md)**: Installing from Homebrew or source, firewall setup, service management, authentication, and [configuration reference](docs/configuration.md) (CLI flags, `ferrdprc` keys, and `FERRDP_*` environment variables).

## Upstream

This project is a port of [krdpserver](<https://invent.kde.org/plasma/krdp>).

## License

[LGPL\-2\.1\-only OR LGPL\-3\.0\-only](LICENSE)
