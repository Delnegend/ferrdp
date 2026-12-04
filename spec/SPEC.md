# ferrdp

`ferrdp` is a pure-Rust Wayland RDP server with drop-in compatibility for KDE Plasma's `krdpserver` daemon.
It exposes the current Wayland desktop session (H.264 EGFX video, native Linux cursors, mouse/keyboard input, clipboard,
and PipeWire system audio) over the Remote Desktop Protocol (RDP) while staying
compatible with `ferrdprc` and KDE Plasma's `krdpserverrc` configuration, portal
restore tokens, Secret Service/KWallet credentials, and CLI flags.

## Inputs

- Command-line flags matching KDE `krdpserver`:
  - `-u, --username <username>` and `-p, --password <password>`
  - `--address <ip>` (default `0.0.0.0`)
  - `--port <port>` (default `3389` or `ListenPort` from `krdpserverrc`)
  - `--certificate <path>` and `--certificate-key <path>`
  - `--monitor <index>` or `--virtual-monitor <WIDTHxHEIGHT@SCALE>`
  - `--mode <RemoteAccess|SharedAccess|AdditionalDisplay>`
  - `--quality <0..=100>`, `--adaptive-quality`, `--static-quality`
  - `--no-audio` (optional flag to disable `rdpsnd` audio streaming)
  - `--check-config` (validate CLI + `krdpserverrc` and print resolved configuration without starting the daemon)
- Configuration files:
  - `$XDG_CONFIG_HOME/ferrdprc` (fallback `$XDG_CONFIG_HOME/krdpserverrc`)
  - `$XDG_STATE_HOME/ferrdp-staterc` (fallback `$XDG_STATE_HOME/krdp-serverstaterc`)
- Desktop services:
  - XDG Desktop Portal (`org.freedesktop.portal.RemoteDesktop`, `org.freedesktop.portal.ScreenCast`)
  - PipeWire (video stream from portal + desktop audio sink monitor)
  - EIS socket from portal (`reis`)
  - Secret Service (`oo7`) for `KRDP` stored user passwords
  - `org.freedesktop.login1` / `org.freedesktop.DisplayManager` for `RemoteAccess` lock/unlock

## Outputs

- On `--version`: prints `ferrdp 0.1.0` and exits `0`.
- On `--check-config`: prints resolved listen address, port, mode, quality, and audio state to stdout and exits `0`.
- In server mode: listens on TCP `<address>:<port>`, serves RDP with TLS/Hybrid NLA, video, audio (`rdpsnd`), clipboard (`cliprdr`), and input (`reis`), and exits `0` cleanly on `SIGINT`/`SIGTERM`.

## Errors

- Invalid `--mode`: prints `failed to parse <val> . Expected RemoteAccess, SharedAccess, or AdditionalDisplay` to stderr and exits `1`.
- Invalid `--virtual-monitor`: prints `failed to parse <val> . Should be WIDTHxHEIGHT@SCALE` to stderr and exits `1`.
- `--quality` outside `0..=100`: prints validation error to stderr and exits `2`.
- No users configured (neither CLI `-u`/`-p` nor `Users` in `krdpserverrc` nor `SystemUserEnabled`): prints an error to stderr and exits `1`.

## Out of scope

- KDE System Settings QML KCM (`src/kcm/` stays Qt/QML and configures this daemon via `krdpserverrc`).
- Plasma-private Wayland XML protocols (`--plasma` mode).
- Microphone (`audin`) redirection (playback `rdpsnd` is implemented first).

## Open questions

- [x] Target shape: Pure Rust `krdpserver` daemon compatible with KDE KCM and `krdpserverrc`.
- [x] RDP stack: Pure Rust `ironrdp-server`.
- [x] Capture and input backends: XDG Desktop Portal (`ashpd`) + PipeWire (`pipewire-rs`) + `reis` EIS.
- [x] `rust-anything` usage: Installed in `krdp-dev:f45` with `whole-app` ADR/MAP/spec-check workflow.
