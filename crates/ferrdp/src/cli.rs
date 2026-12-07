// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::net::IpAddr;
use std::path::PathBuf;

use clap::Parser;

/// Desktop sharing mode requested for the XDG `RemoteDesktop` portal session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationMode {
    /// Create a dedicated virtual monitor for remote access.
    RemoteAccess,
    /// Share the active desktop session monitors.
    SharedAccess,
    /// Attach an additional virtual monitor alongside existing outputs.
    AdditionalDisplay,
}

impl OperationMode {
    /// Parses a CLI or config string into an [`OperationMode`].
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "RemoteAccess" => Ok(Self::RemoteAccess),
            "SharedAccess" => Ok(Self::SharedAccess),
            "AdditionalDisplay" => Ok(Self::AdditionalDisplay),
            _ => Err(format!(
                "failed to parse {value}. Expected RemoteAccess, SharedAccess, or AdditionalDisplay"
            )),
        }
    }

    /// Returns the canonical string representation used in config files and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RemoteAccess => "RemoteAccess",
            Self::SharedAccess => "SharedAccess",
            Self::AdditionalDisplay => "AdditionalDisplay",
        }
    }
}

/// Requested virtual monitor geometry parsed from `WIDTHxHEIGHT@SCALE`.
#[derive(Debug, Clone, PartialEq)]
pub struct VirtualMonitorSpec {
    /// Logical width in pixels.
    pub width: u16,
    /// Logical height in pixels.
    pub height: u16,
    /// Display scale factor (greater than zero).
    pub scale: f64,
}

impl VirtualMonitorSpec {
    /// Parses a `WIDTHxHEIGHT@SCALE` virtual monitor specification.
    pub fn parse(value: &str) -> Result<Self, String> {
        let Some((dims, scale_str)) = value.split_once('@') else {
            return Err(format!(
                "failed to parse {value}. Should be WIDTHxHEIGHT@SCALE"
            ));
        };
        let Some((w_str, h_str)) = dims.split_once('x') else {
            return Err(format!(
                "failed to parse {value}. Should be WIDTHxHEIGHT@SCALE"
            ));
        };

        let width: u16 = w_str
            .parse()
            .ok()
            .filter(|&w| w > 0)
            .ok_or_else(|| format!("failed to parse {value}. Should be WIDTHxHEIGHT@SCALE"))?;
        let height: u16 = h_str
            .parse()
            .ok()
            .filter(|&h| h > 0)
            .ok_or_else(|| format!("failed to parse {value}. Should be WIDTHxHEIGHT@SCALE"))?;
        let scale: f64 = scale_str
            .parse()
            .ok()
            .filter(|s: &f64| s.is_finite() && *s > 0.0)
            .ok_or_else(|| format!("failed to parse {value}. Should be WIDTHxHEIGHT@SCALE"))?;

        Ok(Self {
            width,
            height,
            scale,
        })
    }
}

/// Command-line flags accepted by `ferrdp`.
#[derive(Debug, Parser)]
#[allow(clippy::struct_excessive_bools)]
#[command(
    name = "ferrdp",
    version = env!("CARGO_PKG_VERSION"),
    about = "Pure-Rust Wayland RDP server with H.264 EGFX, PipeWire audio, and KDE krdpserverrc compatibility."
)]
pub struct CliArgs {
    /// The username to use for login.
    #[arg(short = 'u', long = "username")]
    pub username: Option<String>,

    /// The password to use for login. Requires `--username` to be passed as well.
    #[arg(short = 'p', long = "password")]
    pub password: Option<String>,

    /// The address to listen on for connections. Defaults to `0.0.0.0`.
    #[arg(long = "address")]
    pub address: Option<IpAddr>,

    /// The port to use for connections. Defaults to `ListenPort` from `ferrdprc`/`krdpserverrc` (3389).
    #[arg(long = "port")]
    pub port: Option<u16>,

    /// The TLS certificate file to use.
    #[arg(long = "certificate")]
    pub certificate: Option<PathBuf>,

    /// The TLS certificate key file to use.
    #[arg(long = "certificate-key")]
    pub certificate_key: Option<PathBuf>,

    /// The index of the monitor to use when streaming.
    #[arg(long = "monitor")]
    pub monitor: Option<i32>,

    /// Capture and stream all monitors selected in the XDG `ScreenCast` portal as a multi-monitor desktop.
    #[arg(long = "multi-monitor")]
    pub multi_monitor: bool,

    /// Creates a new virtual output to connect to (`WIDTHxHEIGHT@SCALE`, e.g. `1920x1080@1`).
    #[arg(long = "virtual-monitor")]
    pub virtual_monitor: Option<String>,

    /// Operation mode: `RemoteAccess`, `SharedAccess`, or `AdditionalDisplay`.
    #[arg(long = "mode")]
    pub mode: Option<String>,

    /// Encoding quality of the stream, from 0 (lowest) to 100 (highest).
    #[arg(long = "quality", value_parser = clap::value_parser!(u8).range(0..=100))]
    pub quality: Option<u8>,

    /// Adjust encoding quality at runtime based on network conditions.
    #[arg(long = "adaptive-quality")]
    pub adaptive_quality: bool,

    /// Pin encoding quality at `--quality` instead of adapting to network conditions.
    #[arg(long = "static-quality")]
    pub static_quality: bool,

    /// Disable `rdpsnd` `PipeWire` audio playback streaming.
    #[arg(long = "no-audio")]
    pub no_audio: bool,

    /// Disable `AUDIO_INPUT` (`MS-RDPEAI`) client microphone redirection.
    #[arg(long = "no-mic")]
    pub no_mic: bool,

    /// Disable `rdpdr` (`MS-RDPEFS`) client drive/folder redirection.
    #[arg(long = "no-drives")]
    pub no_drives: bool,

    /// Disable H.264 EGFX video encoding and fall back to bitmap/RFX updates.
    #[arg(long = "no-h264")]
    pub no_h264: bool,

    /// Disable `MS-RDPEUDP` reliable UDP transport and keep all `DRDYNVC` traffic on TCP.
    #[arg(long = "no-udp")]
    pub no_udp: bool,

    /// Dynamically adjust KDE Wayland output mode, `HiDPI` scale, and rotation to match the client
    /// (automatically restored on disconnect).
    #[arg(long = "dynamic-display")]
    pub dynamic_display: bool,

    /// Validate CLI arguments and `ferrdprc`/`krdpserverrc`, print resolved settings, and exit.
    #[arg(long = "check-config")]
    pub check_config: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_operation_modes() {
        assert_eq!(
            OperationMode::parse("RemoteAccess").unwrap(),
            OperationMode::RemoteAccess
        );
        assert_eq!(
            OperationMode::parse("SharedAccess").unwrap(),
            OperationMode::SharedAccess
        );
        assert_eq!(
            OperationMode::parse("AdditionalDisplay").unwrap(),
            OperationMode::AdditionalDisplay
        );
        assert!(OperationMode::parse("Bogus").is_err());
    }

    #[test]
    fn parses_virtual_monitor() {
        let vm = VirtualMonitorSpec::parse("1920x1080@1.5").unwrap();
        assert_eq!(vm.width, 1920);
        assert_eq!(vm.height, 1080);
        assert!((vm.scale - 1.5).abs() < f64::EPSILON);

        assert!(VirtualMonitorSpec::parse("1920x1080").is_err());
        assert!(VirtualMonitorSpec::parse("0x1080@1").is_err());
        assert!(VirtualMonitorSpec::parse("1920x1080@0").is_err());
    }
}
