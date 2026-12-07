# Configuration Reference

`ferrdp` merges settings in priority order: **CLI flags > environment variables > config file (`ferrdprc` or KDE `krdpserverrc`) > built-in defaults**. Run `ferrdp --check-config` to inspect the active values.

## Config File (`ferrdprc` / `krdpserverrc`)

`ferrdp` reads `$XDG_CONFIG_HOME/ferrdprc` (default `~/.config/ferrdprc`), falling back to `$XDG_CONFIG_HOME/krdpserverrc` for drop-in KDE Plasma compatibility. Keys live under `[General]`:

| Key | Default | Meaning |
| --- | --- | --- |
| `ListenPort` | `3389` | TCP and UDP port to bind on |
| `Quality` | `75` | Video encoding quality (`0`-`100`; maps to H.264 QP `40`-`18`) |
| `AdaptiveQuality` | `true` | Dynamically raise/lower QP from measured EGFX RTT and backpressure |
| `Users` | *(empty)* | Comma-separated RDP usernames whose passwords are stored in Secret Service (`KRDP`) |
| `SystemUserEnabled` | `false` | Allow Linux PAM authentication against the local system account |
| `AutogenerateCertificates` | `true` | Auto-generate a self-signed TLS cert/key when missing |
| `Certificate` / `CertificateKey` | XDG data dir | Explicit PEM certificate and private key paths (`~/` supported) |
| `ExclusiveMode` | `false` | Default to `RemoteAccess` mode instead of `SharedAccess` |
| `DynamicDisplay` | `false` | Sync KDE Wayland resolution, HiDPI scale, and rotation to the client (restored on disconnect) |
| `MultiMonitor` | `false` | Stream all monitors selected in the XDG `ScreenCast` portal as a multi-monitor desktop |
| `UdpTransport` | `true` | Advertise `MS-RDPEUDP` reliable UDP transport and `DRDYNVC` Soft-Sync |

Portal restore tokens are saved in `$XDG_STATE_HOME/ferrdp-staterc` (falling back to `krdp-serverstaterc`).

## CLI Flags

| Flag | Meaning |
| --- | --- |
| `-u, --username`, `-p, --password` | Explicit login credentials (enables Hybrid/NLA) |
| `--address <IP>`, `--port <PORT>` | Bind address (default `0.0.0.0`) and port (default `3389`) |
| `--certificate`, `--certificate-key` | Override TLS PEM certificate and key paths |
| `--mode <MODE>` | `SharedAccess`, `RemoteAccess`, or `AdditionalDisplay` |
| `--monitor <IDX>` | Select a single monitor index |
| `--multi-monitor` | Stream all portal-selected monitors simultaneously |
| `--virtual-monitor <WxH@SCALE>` | Request a virtual output (e.g. `1920x1080@1` or `2560x1440@1.5`) |
| `--dynamic-display` | Enable live KDE Wayland display mode and HiDPI sync |
| `--quality <0..100>` | Base video quality |
| `--adaptive-quality` / `--static-quality` | Enable or pin video quality at `--quality` |
| `--no-h264`, `--no-udp` | Disable H.264 EGFX (bitmap/RFX fallback) or UDP multitransport |
| `--no-audio`, `--no-mic`, `--no-drives` | Disable PipeWire audio playback, client microphone (`AUDIO_INPUT`), or drive redirection (`rdpdr`) |
| `--check-config` | Validate and print resolved settings, then exit |

## Environment Variables

Boolean flags accept `1`, `true`, or `yes` (case-insensitive) unless noted otherwise (`!= "0"` for config-level toggles).

### Video and Display

| Variable | Default | Meaning |
| --- | --- | --- |
| `FERRDP_VIDEO_CODEC` | `auto` | Video codec preference: `auto` (HEVC 4:2:0 when client and VA-API support it, else AVC444, else AVC420), `hevc`, `avc444`, or `avc420` |
| `FERRDP_VAAPI_DEVICE` | auto (`/dev/dri/renderD128`..`135`) | Pin a specific DRM render node for VA-API hardware HEVC/H.264 |
| `FERRDP_DISABLE_VAAPI` | `0` | Skip VA-API and use `OpenH264` software encoding (`AVC420`) |
| `FERRDP_DISABLE_AVC444` | `0` | Force 4:2:0 (`AVC420`) instead of 4:4:4 (`AVC444`) chroma |
| `FERRDP_DISABLE_H264` | `0` | Disable H.264 EGFX completely (same as `--no-h264`; `KRDP_DISABLE_H264` also honored) |
| `FERRDP_DYNAMIC_DISPLAY` | `0` | Enable `--dynamic-display` via environment |
| `FERRDP_MULTI_MONITOR` | `0` | Enable `--multi-monitor` via environment |

### Transport and Audio

| Variable | Default | Meaning |
| --- | --- | --- |
| `FERRDP_DISABLE_UDP` | `0` | Disable UDP transport and keep `DRDYNVC` on TCP (same as `--no-udp`) |
| `FERRDP_AUDIO_CODEC` | auto (`aac` then `pcm`) | Set to `pcm` to force uncompressed PCM instead of AAC-LC |
| `FERRDP_AUDIO_BITRATE` | `128000` | AAC-LC target bitrate in bps (clamped to `64000`-`256000`) |
| `FERRDP_AUDIO_RATE` | `44100` | Set to `48000` to prefer 48 kHz over 44.1 kHz |
| `FERRDP_AUDIO_LATENCY_MS` | `10` | Target PipeWire capture quantum latency in ms (clamped to `3`-`40`) |
| `RUST_LOG` | `ferrdp=info` | Standard `tracing` log filter (e.g. `ferrdp=info,ferrdp::audio=debug`) |

## Redirected Drives and Microphone

- **Client drives (`rdpdr`):** Exposed on a localhost-only WebDAV bridge (no FUSE needed). While a client shares folders, read the active URL from `$XDG_RUNTIME_DIR/ferrdp-drives/drives.txt` (e.g. open `webdav://127.0.0.1:<port>/` in Dolphin or `dav://` in Nautilus). Cleaned up automatically on disconnect.
- **Client microphone (`AUDIO_INPUT`):** Appears in PipeWire as a virtual microphone source while connected (`--no-mic` to disable).
