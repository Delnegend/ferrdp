# Domain Glossary (C++ KRdp -> `ferrdp`)

| Original C++ KRdp | Meaning | `ferrdp` Name |
| --- | --- | --- |
| `ServerConfig` (`krdpserverrc`) | KConfig INI file storing port, certs, quality, users, modes | `ferrdp::config::ServerRcConfig` |
| `krdp-serverstaterc` | State file persisting XDG portal `restorationToken` | `ferrdp::config::{load,save}_restore_token` |
| `OperationMode` (`RemoteAccess`, `SharedAccess`, `AdditionalDisplay`) | Whether to share host monitors or request a virtual monitor | `ferrdp::cli::OperationMode` |
| `VirtualMonitor` (`WIDTHxHEIGHT@SCALE`) | Requested virtual display geometry and DPR scale | `ferrdp::cli::VirtualMonitorSpec` |
| `KRdp::Server` + `KRdp::RdpConnection` | TCP listener + per-client RDP protocol session | `ferrdp::server::run_server` (`ironrdp_server::RdpServer`) |
| `KRdp::AudioStream` | MS-RDPEA (`rdpsnd`) speaker playback stream | `ferrdp::audio::PipeWireSoundFactory` |
| `KRdp::VideoStream` + `VideoStreamSurface` | PipeWire screencast frame receiver -> H.264 EGFX / RDP display | `ferrdp::video::PipeWireVideoCapture` + `ferrdp::egfx::EgfxH264Submitter` |
| `KRdp::Cursor` | Native Linux cursor bitmap metadata -> RDP pointer cache | `ferrdp::cursor::CursorCache` + `pw_cursor` |
| `KRdp::Clipboard` | MS-RDPECLIP (`cliprdr`) text clipboard sync | `ferrdp::clipboard::FerrdpCliprdrFactory` |
| `KRdp::InputHandler` + `KRdp::EiConnection` | RDP keyboard/mouse PDUs -> EIS input injection | `ferrdp::input::RdpInputBridge` + `ferrdp::eis::run_eis_client` |
| `KRdp::PortalSession` | XDG RemoteDesktop + ScreenCast D-Bus portal session | `ferrdp::portal::start_portal_session` |
| `QKeychain` (`KRDP`) | User password retrieval from KWallet / Secret Service | `ferrdp::auth::load_user_accounts` (`oo7`) |
