<div align="center">

# ferrdp

**Pure-Rust Wayland RDP server with H.264 EGFX video, PipeWire audio, native Linux cursors, and KDE krdpserverrc compatibility.**

[![CI](https://badgers.space/github/checks/Delnegend/ferrdp/main?corner_radius=0&label=build)](https://github.com/Delnegend/ferrdp/actions)
[![Release](https://badgers.space/github/release/Delnegend/ferrdp?corner_radius=0&color=ea7233)](https://github.com/Delnegend/ferrdp/releases)
[![LGPL\-2\.1\-only OR LGPL\-3\.0\-only](https://badgers.space/badge/license/LGPL-2.1-only%20OR%20LGPL-3.0-only/007ec6?corner_radius=0)](LICENSE)

</div>

---

## Quick Start

Requires Wayland with XDG Desktop Portal, PipeWire, and build dependencies (`pipewire-devel`, `clang-devel`, `libva-devel`, `pam-devel`, `nasm`), or use `.devcontainer/`.

```bash
# 1. Build the release binary
cargo build --release

# 2. Verify resolved settings (reads ferrdprc or KDE krdpserverrc)
./target/release/ferrdp --check-config

# 3. Start the RDP server
RUST_LOG=ferrdp=info,ironrdp_server=info ./target/release/ferrdp
```

## Highlights

- Hardware-accelerated VA-API H.264 EGFX video streaming (automatic `OpenH264` software fallback) with full-range BT.709 color, aspect-preserving letterboxing, and bitmap/RFX fallback (`--no-h264`).
- Desktop audio redirection over `rdpsnd` captured directly from PipeWire (`--no-audio` to disable).
- Native Linux cursors (`SPA_META_Cursor`), pure-Rust Wayland EIS input (`reis`), and Wayland clipboard sync (`cliprdr`).
- Drop-in compatibility with KDE Plasma's `krdpserverrc`, `krdp-serverstaterc`, certificates, and Secret Service (`KRDP`) credentials, with Hybrid/NLA and PAM authentication.

## Upstream

This project is a port of [krdpserver](<https://invent.kde.org/plasma/krdp>).

## License

[LGPL\-2\.1\-only OR LGPL\-3\.0\-only](LICENSE)
