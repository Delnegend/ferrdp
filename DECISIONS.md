# Architecture Decisions (`ferrdp`)

This document records the settled architecture decisions for `ferrdp` (rewritten in Rust from KDE KRdp),
following the `rust-anything` whole-app methodology.

## ADR-001: Target shape and KDE KCM compatibility
Status: accepted (2026-12-04)
Context: KDE Plasma System Settings loads `kcm_krdpserver.so` as a Qt/QML KPlugin. The
daemon `krdpserver` is a separate process managed by `app-org.kde.krdpserver.service`
that reads `~/.config/krdpserverrc`, `~/.local/state/krdp-serverstaterc`, and KWallet /
Secret Service credentials under the `KRDP` folder/schema.
Decision: Build a standalone pure-Rust `ferrdp` binary that is a
drop-in replacement for KDE's C++ `krdpserver` daemon, reading `ferrdprc` with automatic
fallback to KDE's KConfig INI files (`krdpserverrc`, `krdp-serverstaterc`), Secret Service
credentials (`ferrdp` and `KRDP`), and CLI flags, while leaving the KDE KCM settings UI
compatible without rewriting QML.
Consequences: Users can swap only the daemon (e.g. via a systemd user override into
`~/.local/bin/krdpserver`) on immutable OSes like Bazzite 45 while keeping Plasma System
Settings working identically.

## ADR-002: Pure Rust RDP protocol stack (`ironrdp-server`)
Status: accepted (2026-12-04)
Context: The C++ KRdp server depended on FreeRDP 3 C APIs (`libfreerdp-server3`) and had
no audio playback implementation. `ironrdp-server 0.13.0` provides a pure Rust, tokio-based
RDP server with Hybrid (CredSSP/NLA) and TLS security, `RdpServerDisplay` (bitmap/RFX/QOI),
`RdpServerInputHandler`, `SoundServerFactory` (`ironrdp-rdpsnd`), `CliprdrServerFactory`
(`ironrdp-cliprdr`), display control, and network RTT detection.
Decision: Use `ironrdp-server 0.13.0` as the RDP protocol engine instead of wrapping FreeRDP 3.
Consequences: Zero FreeRDP C FFI and zero `unsafe` in the RDP protocol layer. Native
`rdpsnd` audio playback, clipboard, display control, and input are implemented directly
through safe Rust traits.

## ADR-003: Wayland capture and input via XDG Desktop Portal, PipeWire, and `reis`
Status: accepted (2026-12-04)
Context: C++ KRdp supported both XDG Desktop Portal (`PortalSession` + `EiConnection`) and
Plasma-private Wayland protocols (`--plasma` mode). On Plasma 6.8+, XDG Desktop Portal
supports persistent restore tokens, monitor/virtual-monitor selection, PipeWire screencast
streams, and EIS (`ConnectToEIS`).
Decision: Implement capture and input using `ashpd 0.14.3` (XDG RemoteDesktop + ScreenCast
portals over `zbus`), `pipewire 0.9.2` (video frame capture + audio sink monitor capture),
and `reis 0.7.1` (`#![forbid(unsafe_code)]` pure Rust EIS sender).
Consequences: Works on KDE Plasma Wayland and other XDG-portal Wayland compositors without
binding to C `libei` or private KWin XML protocols. Plasma-private `--plasma` mode is out
of scope for the initial cutover.

## ADR-004: Minimal-unsafe policy (`#![forbid(unsafe_code)]` in main crate)
Status: accepted (2026-12-04)
Context: Minimizing `unsafe` boundaries is an explicit project goal.
Decision: Apply `#![forbid(unsafe_code)]` across the entire `ferrdp` binary crate (`src/`).
Isolate the single unavoidable PipeWire C FFI boundary (`SPA_META_Cursor` buffer metadata
extraction) in a tiny helper crate (`crates/pw-cursor`) with explicit `// SAFETY:` comments
on every `unsafe` block. System integration uses safe Rust crates (`ironrdp-server`, `ashpd`,
`reis`, `pipewire`, `oo7`, `zbus`, `rcgen`).
Consequences: All application, protocol, portal, audio, EIS, config, and CLI code has
zero `unsafe` blocks, and the only `unsafe` code is audited in one 240-line helper crate.

## ADR-005: `rust-anything` workflow adaptation for C++ -> Rust
Status: accepted (2026-12-04)
Context: `rust-anything 5.1.1` supports C and 10 other languages for automatic function
bridging, but has no C++ parser or RDP protocol recorder.
Decision: Install `rust-anything 5.1.1` in `.devcontainer/Dockerfile` and follow its
`whole-app` workflow: maintain `rust/DECISIONS.md`, `rust/GLOSSARY.md`, `rust/MAP.md`,
and `rust/research/`, use `rust-anything` CLI rules/spec checks for CLI and config
behavior, and verify every wave with unit + integration tests and `clippy -D warnings`.
Consequences: Clean, repeatable incremental migration with clear gates per wave.

## ADR-006: H.264 EGFX video pipeline (`ironrdp-egfx` + `openh264`)
Status: accepted (2026-12-04)
Context: Modern RDP clients (Windows mstsc, FreeRDP 3, Remmina) prefer MS-RDPEGFX with
H.264 AVC420 for smooth, low-bandwidth desktop streaming, while older clients fall back to
bitmap/RFX updates.
Decision: Enable `ironrdp-server`'s `egfx` feature with `ironrdp-egfx 0.3` and encode
captured PipeWire BGRA/RGBA frames to Annex-B H.264 using `openh264 0.9` (source build,
`Baseline` profile + full-range BT.709 VUI), automatically falling back to `ironrdp-server`'s
bitmap/RFX path when a client does not negotiate AVC420 or when `--no-h264` /
`FERRDP_DISABLE_H264=1` / `KRDP_DISABLE_H264=1` is set.
Consequences: Zero extra host codec runtime libraries, zero `unsafe` in `ferrdp/src/`, and
automatic EGFX backpressure + resize surface management.

## ADR-007: PAM authentication (`pam-client2`)
Status: accepted (2026-12-04)
Context: KDE `krdpserverrc` supports `SystemUserEnabled=true` to authenticate the logged-in
Linux user (or any user when running under `plasmalogin`) via PAM's `login` service over TLS.
Decision: Use `pam-client2 0.5` inside `tokio::task::spawn_blocking` within
`MultiUserValidator` when `SystemUserEnabled=true`, preserving C++ KRdp's user allowlist
rule (`username == current_user || current_user == "plasmalogin"`).
Consequences: Links only `libpam.so.0` (standard on Fedora/Bazzite) with zero `unsafe`
code in `ferrdp/src/`.
