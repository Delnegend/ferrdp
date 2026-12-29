# Deployment and Operation

Install `ferrdp` from the Homebrew tap on Linux (`x86_64`), verify configuration, and run it as a user background service.

## Prerequisites

- Wayland desktop session with `xdg-desktop-portal` (`RemoteDesktop` + `ScreenCast`) and PipeWire.
- Optional runtime libraries loaded dynamically via `dlopen` (automatic software/PCM fallback if missing):
  - `libva.so.2` + `libva-drm.so.2` for hardware H.265/HEVC and H.264 (`AVC444` and `AVC420`) encoding.
  - `libfdk-aac.so.2` for compressed AAC-LC audio over `AUDIO_PLAYBACK_DVC` / `rdpsnd`.
- Stop KDE's built-in `krdpserver` first if it is listening on port `3389`, or change `ListenPort` in [configuration.md](configuration.md).

## Install from Homebrew

```bash
brew install delnegend/tap/ferrdp
```

Verify your resolved settings (reads `~/.config/ferrdprc` or KDE `~/.config/krdpserverrc`):

```bash
ferrdp --check-config
```

## Firewall

Open **TCP `3389`** for RDP connections and **UDP `3389`** for low-latency `MS-RDPEUDP` transport (falls back to TCP automatically if UDP is blocked):

```bash
# firewalld example
sudo firewall-cmd --permanent --add-port=3389/tcp --add-port=3389/udp
sudo firewall-cmd --reload
```

## Run as a Background Service

```bash
brew services start ferrdp
```

Follow service logs:

```bash
tail -f "$(brew --prefix)/var/log/ferrdp.log"
```

Stop or restart after changing settings:

```bash
brew services restart ferrdp
brew services stop ferrdp
```

## Authentication

`ferrdp` selects authentication in this order:

1. **CLI credentials (`--username` / `--password`):** Hybrid/NLA (CredSSP).
2. **Configured `Users` in `ferrdprc` or `krdpserverrc`:** Looks up passwords in the desktop Secret Service (`KRDP` keyring entries, compatible with KDE System Settings > Remote Desktop) using Hybrid/NLA. If the keyring is locked at boot, `ferrdp` reloads credentials automatically on the first connection after unlock.
3. **System PAM (`SystemUserEnabled=true`):** Authenticates against Linux PAM (`login` / `krdp`) over TLS.

TLS certificates are read from `~/.local/share/ferrdp/ferrdp.{crt,key}` (reusing `~/.local/share/krdpserver/krdp.{crt,key}` if present) and auto-generated if missing.

## Build from Source

Requires Rust toolchain plus `pipewire-devel`, `clang-devel`, `libva-devel`, `pam-devel`, and `nasm` (or use `.devcontainer/`):

```bash
cargo build --release --locked
RUST_LOG=ferrdp=info,ironrdp_server=info ./target/release/ferrdp
```

## Troubleshooting

- **Port 3389 already in use:** Stop KDE's server (`systemctl --user stop app-org.kde.krdpserver.service` or turn off Remote Desktop in KDE System Settings) before starting `ferrdp`.
- **Stuck portal prompt or display mismatch:** Delete `~/.local/state/ferrdp-staterc` to force a fresh XDG RemoteDesktop portal consent dialog on the next connection.
- **Audio or UDP diagnostics:** Run foreground with debug logs:

```bash
RUST_LOG=ferrdp=info,ferrdp::audio=debug,ironrdp_rdpeudp=debug,ironrdp_server=debug ferrdp
```
