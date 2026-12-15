// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Pure-Rust Wayland RDP server with H.264 EGFX video, `PipeWire` audio,
//! native Linux cursors, EIS input, and KDE `krdpserverrc` compatibility.

#![forbid(unsafe_code)]

/// `PipeWire` desktop audio capture and `rdpsnd` channel streaming.
mod audio;
/// `MS-RDPEAI` (`AUDIO_INPUT`) client microphone redirection to a `PipeWire` virtual source.
mod audio_input;
/// User account loading, Secret Service lookup, and PAM credential validation.
mod auth;
/// Command-line argument parsing and value types.
mod cli;
/// Wayland clipboard synchronization (`cliprdr`).
mod clipboard;
/// Clipboard file transfer helpers (`MS-RDPECLIP` file streams).
mod clipboard_files;
/// Configuration file loading (`ferrdprc` and KDE `krdpserverrc` fallback).
mod config;
/// Native Linux cursor conversion and RDP pointer cache management.
mod cursor;
/// `ironrdp-server` display backend bridging XDG Portal, `PipeWire`, and EIS.
mod display;
/// `MS-RDPEDISP` monitor layout parsing and dynamic Wayland output scaling/resize.
mod display_layout;
/// Hardware-compatible H.264 AVC420 EGFX graphics pipeline encoder and pacing.
mod egfx;
/// Pure-Rust Wayland EIS input injection via `reis`.
mod eis;
/// RDP keyboard and mouse event translation to Linux evdev/EIS actions.
mod input;
/// XDG Desktop Portal `RemoteDesktop` and `ScreenCast` session lifecycle.
mod portal;
/// Shared `PipeWire` mainloop worker thread lifecycle and S16LE audio pod helpers.
mod pw_util;
/// `MS-RDPEFS` (`rdpdr`) client drive/folder redirection Static Virtual Channel.
mod rdpdr;
/// Localhost `WebDAV` loopback bridge exposing redirected `RDPDR` client drives.
mod rdpdr_webdav;
/// `MS-RDPEI` multi-touch Dynamic Virtual Channel server.
mod rdpei;
/// `MS-RDPEMT` multitransport tunnel framing over TLS-on-`MS-RDPEUDP`.
mod rdpemt;
/// Reliable `MS-RDPEUDP` v1 (`UDP_FECR`) datagram transport.
mod rdpeudp;
/// TCP listener, per-connection `RdpServer` isolation, and shutdown coordination.
mod server;
/// TLS certificate loading and automatic self-signed pair generation.
mod tls;
/// Shared helpers for raw virtual-channel PDUs and URI percent-decoding.
mod util;
/// `PipeWire` screencast capture, aspect-preserving letterboxing, and EGFX wakeup loop.
mod video;

use std::process::ExitCode;

use clap::Parser;
use tracing_subscriber::EnvFilter;

use crate::cli::CliArgs;
use crate::config::{ResolvedConfig, load_server_rc};

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let args = CliArgs::parse();

    let rc = load_server_rc();
    let resolved = match ResolvedConfig::from_cli_and_rc(&args, &rc) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };

    if args.check_config {
        println!("listen={}:{}", resolved.address, resolved.port);
        println!("mode={}", resolved.mode.as_str());
        println!("quality={}", resolved.quality);
        println!("adaptive_quality={}", resolved.adaptive_quality);
        println!("audio={}", resolved.audio_enabled);
        println!("mic={}", resolved.mic_enabled);
        println!("drives={}", resolved.drives_enabled);
        println!("h264_egfx={}", resolved.h264_enabled);
        println!("udp={}", resolved.udp_enabled);
        println!("dynamic_display={}", resolved.dynamic_display);
        println!("multi_monitor={}", resolved.multi_monitor);
        println!("pam_auth={}", resolved.system_user_enabled);
        println!("auth_configured={}", resolved.has_any_auth_source());
        return ExitCode::SUCCESS;
    }

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("ferrdp=info,ironrdp_server=info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    if let Err(err) = server::run_server(resolved).await {
        eprintln!("{err:#}");
        return ExitCode::from(1);
    }

    ExitCode::SUCCESS
}
