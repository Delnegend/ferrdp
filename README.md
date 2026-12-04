# ferrdp

`ferrdp` is a pure-Rust Wayland RDP server built on `ironrdp-server`, XDG Desktop Portal (`ashpd`), PipeWire, and EIS (`reis`), with drop-in compatibility for KDE Plasma's `krdpserverrc` configuration, Secret Service credentials, and CLI flags.

## Workspace layout

- `crates/ferrdp`: Main `ferrdp` daemon binary (`#![forbid(unsafe_code)]`)
- `crates/pw-cursor`: Minimal PipeWire `SPA_META_Cursor` buffer metadata FFI helper crate
- `patches/ironrdp-pdu`: Local `[patch.crates-io]` backport skipping unknown GCC blocks (`0xC00D`) for modern Microsoft Windows App clients

## Features

- **H.264 EGFX video (`ironrdp-egfx` + `openh264`):** Baseline Profile with full-range BT.709 color, automatic aspect-preserving letterboxing (black bars) when client and monitor aspect ratios differ, and automatic bitmap/RFX fallback (`--no-h264` or `FERRDP_DISABLE_H264=1`).
- **PipeWire desktop audio (`rdpsnd`):** Streams system audio via PipeWire sink monitor capture (`--no-audio` to disable).
- **Native Linux cursors:** Extracts `SPA_META_Cursor` bitmaps via PipeWire (`pw-cursor`) and sends cached RDP pointer shapes (`RGBAPointer` / `CachedPointer` / `HidePointer`).
- **Input and clipboard:** Pure-Rust EIS input injection (`reis`) with viewport-aligned pointer mapping, plus clipboard text sync (`cliprdr`).
- **Authentication:** Hybrid/NLA (CredSSP) for stored/CLI accounts (`ferrdp` and KDE `KRDP` Secret Service entries) plus PAM fallback (`SystemUserEnabled=true`).
- **KDE compatibility:** Reads `$XDG_CONFIG_HOME/ferrdprc` first, falling back to `$XDG_CONFIG_HOME/krdpserverrc`, `$XDG_STATE_HOME/krdp-serverstaterc`, existing KDE certificates, and KWallet `KRDP` passwords.

## Quick start

Build (inside the Fedora 45 devcontainer or on a host with `pipewire-devel`, `clang-devel`, `pam-devel`, and `nasm`):

```bash
cargo build --release
```

Run tests and lints across the workspace:

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

Run using your existing KDE `krdpserverrc` / KWallet setup or explicit credentials:

```bash
RUST_LOG=ferrdp=info,ironrdp_server=info ./target/release/ferrdp
```

Validate resolved configuration without starting the server:

```bash
./target/release/ferrdp --check-config
```

## License

Dual-licensed under `LGPL-2.1-only OR LGPL-3.0-only`.
