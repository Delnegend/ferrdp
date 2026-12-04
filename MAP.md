# Migration Map (`krdp` C++ -> `ferrdp` Pure Rust)

- **Goal:** Replace the C++ `krdpserver` daemon (and add audio, H.264 EGFX, letterboxing, and native Linux cursors) with `ferrdp`, a pure-Rust Wayland RDP server (`#![forbid(unsafe_code)]` in `src/`) compatible with `ferrdprc` and KDE Plasma's `krdpserverrc`, Secret Service credentials, systemd unit, and CLI flags.
- **ADRs:** [DECISIONS.md](DECISIONS.md) (`ADR-001` through `ADR-005`)
- **Glossary:** [GLOSSARY.md](GLOSSARY.md)
- **Out of scope (Wave 1-3):** KDE System Settings QML KCM (`src/kcm/` stays Qt/QML), Plasma-private Wayland XML protocols (`--plasma` mode).

## Units and Waves

| Wave | Unit | Original C++ | Rust Module | State |
| --- | --- | --- | --- | --- |
| 1 | CLI & `krdpserverrc` config | `references/server/main.cpp`, `krdpserversettings.kcfg` | `src/cli.rs`, `src/config.rs` | done |
| 1 | TLS certificates (load & self-signed autogen) | `references/server/main.cpp`, `references/src/RdpConnection.cpp` | `src/tls.rs` | done |
| 1 | Auth (CLI users + Secret Service `oo7` + PAM) | `references/server/main.cpp`, `references/src/RdpConnection.cpp` | `src/auth.rs` | done |
| 2 | PipeWire audio capture & `ironrdp-rdpsnd` | `references/src/AudioStream.cpp`, `references/krdp-audio/` | `src/audio.rs` | done |
| 2 | Input scancode/mouse mapping & `reis` EIS | `references/src/InputHandler.cpp`, `references/src/EiConnection.cpp` | `src/input.rs`, `src/eis.rs` | done |
| 2 | Clipboard (`ironrdp-cliprdr`) | `references/src/Clipboard.cpp` | `src/clipboard.rs` | done |
| 3 | XDG RemoteDesktop + ScreenCast portal (`ashpd`) | `references/src/PortalSession.cpp` | `src/portal.rs` | done |
| 3 | PipeWire video capture, letterboxing & native cursors | `references/src/VideoStream.cpp`, `references/src/Cursor.cpp` | `src/video.rs`, `src/egfx.rs`, `src/cursor.rs`, `src/display.rs`, `crates/pw-cursor/` | done |
| 3 | Server wiring, signals & lifecycle hooks | `references/server/SessionController.cpp`, `references/src/Server.cpp` | `src/server.rs`, `src/main.rs` | done |
