// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::cli::{CliArgs, OperationMode, VirtualMonitorSpec};

/// Settings parsed from `ferrdprc` or KDE's `krdpserverrc` (`[General]` group).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ServerRcConfig {
    /// TCP port to listen on (defaults to `3389`).
    pub listen_port: u16,
    /// Automatically generate a self-signed TLS key pair when missing.
    pub autogenerate_certificates: bool,
    /// Optional explicit path to the server TLS certificate file.
    pub certificate: Option<PathBuf>,
    /// Optional explicit path to the server TLS private key file.
    pub certificate_key: Option<PathBuf>,
    /// Video encoding quality from `0` to `100`.
    pub quality: u8,
    /// Whether runtime adaptive quality is enabled.
    pub adaptive_quality: bool,
    /// Configured RDP usernames whose passwords live in Secret Service.
    pub users: Vec<String>,
    /// Whether PAM authentication against the system user account is allowed.
    pub system_user_enabled: bool,
    /// KDE KCM autostart preference (parsed for compatibility).
    pub autostart: bool,
    /// When `true`, default to `RemoteAccess` mode instead of `SharedAccess`.
    pub exclusive_mode: bool,
    /// When `true`, dynamically adjust KDE Wayland output mode/HiDPI scale to match the client.
    pub dynamic_display: bool,
    /// When `true`, allow capturing and streaming multiple monitors simultaneously.
    pub multi_monitor: bool,
    /// When `true`, advertise `MS-RDPEUDP` reliable UDP transport (`UDP_FECR`).
    pub udp_transport: bool,
}

impl Default for ServerRcConfig {
    fn default() -> Self {
        Self {
            listen_port: 3389,
            autogenerate_certificates: true,
            certificate: None,
            certificate_key: None,
            quality: 75,
            adaptive_quality: true,
            users: Vec::new(),
            system_user_enabled: false,
            autostart: false,
            exclusive_mode: false,
            dynamic_display: false,
            multi_monitor: false,
            udp_transport: true,
        }
    }
}

/// Fully resolved runtime configuration combining CLI overrides and `ferrdprc`/`krdpserverrc`.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResolvedConfig {
    /// Local IP address to bind the RDP TCP listener on.
    pub address: IpAddr,
    /// TCP port to bind the RDP listener on.
    pub port: u16,
    /// Resolved path to the TLS certificate PEM file.
    pub certificate: PathBuf,
    /// Resolved path to the TLS private key PEM file.
    pub certificate_key: PathBuf,
    /// Whether to auto-generate a self-signed certificate pair if missing.
    pub autogenerate_certificates: bool,
    /// Video encoding quality (`0..=100`).
    pub quality: u8,
    /// Whether adaptive encoding quality is enabled.
    pub adaptive_quality: bool,
    /// Active desktop sharing operation mode.
    pub mode: OperationMode,
    /// Optional monitor index override for multi-monitor sessions.
    pub monitor_index: Option<i32>,
    /// Optional virtual monitor geometry override.
    pub virtual_monitor: Option<VirtualMonitorSpec>,
    /// Optional explicit `(username, password)` credentials passed on the CLI.
    pub cli_credentials: Option<(String, String)>,
    /// Usernames configured in `ferrdprc` or `krdpserverrc`.
    pub configured_users: Vec<String>,
    /// Whether system PAM authentication is enabled.
    pub system_user_enabled: bool,
    /// Whether `PipeWire` `rdpsnd` audio streaming is enabled.
    pub audio_enabled: bool,
    /// Whether `AUDIO_INPUT` client microphone redirection is enabled.
    pub mic_enabled: bool,
    /// Whether `rdpdr` (`MS-RDPEFS`) client drive redirection is enabled.
    pub drives_enabled: bool,
    /// Whether H.264 EGFX video encoding is enabled.
    pub h264_enabled: bool,
    /// Whether live KDE Wayland display mode/HiDPI scale syncing is enabled.
    pub dynamic_display: bool,
    /// Whether multi-monitor `ScreenCast` + multi-surface EGFX streaming is enabled.
    pub multi_monitor: bool,
    /// Whether `MS-RDPEUDP` reliable UDP multitransport (`UDP_FECR`) is enabled.
    pub udp_enabled: bool,
}

impl ResolvedConfig {
    /// Merges CLI flag overrides with defaults loaded from `ferrdprc`/`krdpserverrc`.
    pub fn from_cli_and_rc(cli: &CliArgs, rc: &ServerRcConfig) -> Result<Self> {
        let mode = match cli.mode.as_deref() {
            Some(raw) => OperationMode::parse(raw).map_err(anyhow::Error::msg)?,
            None => {
                if rc.exclusive_mode {
                    OperationMode::RemoteAccess
                } else {
                    OperationMode::SharedAccess
                }
            }
        };

        let virtual_monitor = match cli.virtual_monitor.as_deref() {
            Some(raw) => Some(VirtualMonitorSpec::parse(raw).map_err(anyhow::Error::msg)?),
            None => None,
        };

        let monitor_index = if virtual_monitor.is_some() {
            None
        } else {
            cli.monitor.filter(|&idx| idx >= 0)
        };

        let (default_cert, default_key) = default_certificate_paths();
        let certificate = cli
            .certificate
            .clone()
            .or_else(|| rc.certificate.clone())
            .unwrap_or(default_cert);
        let certificate_key = cli
            .certificate_key
            .clone()
            .or_else(|| rc.certificate_key.clone())
            .unwrap_or(default_key);

        let cli_credentials = cli.username.as_ref().map(|u| {
            let p = cli.password.clone().unwrap_or_default();
            (u.clone(), p)
        });

        let quality = cli.quality.unwrap_or(rc.quality).min(100);
        let adaptive_quality = (cli.adaptive_quality || rc.adaptive_quality) && !cli.static_quality;
        let h264_disabled_env = ["FERRDP_DISABLE_H264", "KRDP_DISABLE_H264"]
            .iter()
            .any(|name| env::var(name).is_ok_and(|v| !v.is_empty() && v != "0"));
        let dynamic_display_env =
            env::var("FERRDP_DYNAMIC_DISPLAY").is_ok_and(|v| !v.is_empty() && v != "0");
        let dynamic_display = cli.dynamic_display
            || rc.dynamic_display
            || dynamic_display_env
            || virtual_monitor.is_some()
            || matches!(
                mode,
                OperationMode::RemoteAccess | OperationMode::AdditionalDisplay
            );

        let multi_monitor_env =
            env::var("FERRDP_MULTI_MONITOR").is_ok_and(|v| !v.is_empty() && v != "0");
        let multi_monitor = (cli.multi_monitor || rc.multi_monitor || multi_monitor_env)
            && monitor_index.is_none()
            && virtual_monitor.is_none();
        let udp_disabled_env =
            env::var("FERRDP_DISABLE_UDP").is_ok_and(|v| !v.is_empty() && v != "0");
        let udp_enabled = !cli.no_udp && rc.udp_transport && !udp_disabled_env;

        Ok(Self {
            address: cli.address.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED)),
            port: cli.port.unwrap_or(rc.listen_port),
            certificate,
            certificate_key,
            autogenerate_certificates: rc.autogenerate_certificates,
            quality,
            adaptive_quality,
            mode,
            monitor_index,
            virtual_monitor,
            cli_credentials,
            configured_users: rc.users.clone(),
            system_user_enabled: rc.system_user_enabled,
            audio_enabled: !cli.no_audio,
            mic_enabled: !cli.no_audio && !cli.no_mic,
            drives_enabled: !cli.no_drives,
            h264_enabled: !cli.no_h264 && !h264_disabled_env,
            dynamic_display,
            multi_monitor,
            udp_enabled,
        })
    }

    /// Returns `true` when at least one authentication mechanism is configured.
    pub const fn has_any_auth_source(&self) -> bool {
        self.cli_credentials.is_some()
            || !self.configured_users.is_empty()
            || self.system_user_enabled
    }
}

/// Returns the user's XDG configuration directory (`$XDG_CONFIG_HOME` or `~/.config`).
pub fn config_dir() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg);
    }
    env::var("HOME").map_or_else(
        |_| PathBuf::from(".config"),
        |h| PathBuf::from(h).join(".config"),
    )
}

/// Returns the user's XDG state directory (`$XDG_STATE_HOME` or `~/.local/state`).
pub fn state_dir() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_STATE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg);
    }
    env::var("HOME").map_or_else(
        |_| PathBuf::from(".local/state"),
        |h| PathBuf::from(h).join(".local/state"),
    )
}

/// Returns the user's XDG data directory (`$XDG_DATA_HOME` or `~/.local/share`).
fn xdg_data_root() -> PathBuf {
    if let Ok(xdg) = env::var("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg);
    }
    env::var("HOME").map_or_else(
        |_| PathBuf::from(".local/share"),
        |h| PathBuf::from(h).join(".local/share"),
    )
}

/// Resolves default TLS certificate/key paths, preferring `ferrdp/` while reusing
/// existing KDE `krdpserver/krdp.{crt,key}` files when present.
pub fn default_certificate_paths() -> (PathBuf, PathBuf) {
    let root = xdg_data_root();
    let ferrdp_cert = root.join("ferrdp/ferrdp.crt");
    let ferrdp_key = root.join("ferrdp/ferrdp.key");
    if ferrdp_cert.exists() && ferrdp_key.exists() {
        return (ferrdp_cert, ferrdp_key);
    }
    let kde_cert = root.join("krdpserver/krdp.crt");
    let kde_key = root.join("krdpserver/krdp.key");
    if kde_cert.exists() && kde_key.exists() {
        return (kde_cert, kde_key);
    }
    (ferrdp_cert, ferrdp_key)
}

/// Loads `ferrdprc`, falling back to KDE's `krdpserverrc` for drop-in compatibility.
pub fn load_server_rc() -> ServerRcConfig {
    let dir = config_dir();
    for filename in ["ferrdprc", "krdpserverrc"] {
        let path = dir.join(filename);
        if let Ok(content) = fs::read_to_string(&path) {
            return parse_server_rc(&content);
        }
    }
    ServerRcConfig::default()
}

/// Parses `KConfig` INI syntax for `ferrdprc` / KDE `krdpserverrc`.
pub fn parse_server_rc(content: &str) -> ServerRcConfig {
    let groups = parse_kconfig_groups(content);
    let Some(general) = groups.get("General") else {
        return ServerRcConfig::default();
    };

    let mut cfg = ServerRcConfig::default();
    if let Some(v) = general
        .get("ListenPort")
        .and_then(|s| s.parse::<u16>().ok())
    {
        cfg.listen_port = v;
    }
    if let Some(v) = general
        .get("AutogenerateCertificates")
        .and_then(|s| parse_bool(s))
    {
        cfg.autogenerate_certificates = v;
    }
    if let Some(v) = general.get("Certificate").filter(|s| !s.is_empty()) {
        cfg.certificate = Some(expand_home(v));
    }
    if let Some(v) = general.get("CertificateKey").filter(|s| !s.is_empty()) {
        cfg.certificate_key = Some(expand_home(v));
    }
    if let Some(v) = general.get("Quality").and_then(|s| s.parse::<u8>().ok()) {
        cfg.quality = v.min(100);
    }
    if let Some(v) = general.get("AdaptiveQuality").and_then(|s| parse_bool(s)) {
        cfg.adaptive_quality = v;
    }
    if let Some(v) = general.get("Users") {
        cfg.users = parse_kconfig_string_list(v);
    }
    if let Some(v) = general.get("SystemUserEnabled").and_then(|s| parse_bool(s)) {
        cfg.system_user_enabled = v;
    }
    if let Some(v) = general.get("Autostart").and_then(|s| parse_bool(s)) {
        cfg.autostart = v;
    }
    if let Some(v) = general.get("ExclusiveMode").and_then(|s| parse_bool(s)) {
        cfg.exclusive_mode = v;
    }
    if let Some(v) = general.get("DynamicDisplay").and_then(|s| parse_bool(s)) {
        cfg.dynamic_display = v;
    }
    if let Some(v) = general.get("MultiMonitor").and_then(|s| parse_bool(s)) {
        cfg.multi_monitor = v;
    }
    if let Some(v) = general.get("UdpTransport").and_then(|s| parse_bool(s)) {
        cfg.udp_transport = v;
    }
    cfg
}

/// Reads the persisted XDG `RemoteDesktop` portal restore token from `ferrdp-staterc`
/// (with fallback to KDE's `krdp-serverstaterc` and legacy `krdp-serverrc`).
pub fn load_restore_token() -> Option<String> {
    let state = state_dir();
    for candidate in [
        state.join("ferrdp-staterc"),
        state.join("krdp-serverstaterc"),
        config_dir().join("krdp-serverrc"),
    ] {
        if let Some(tok) = read_restore_token_from(&candidate) {
            return Some(tok);
        }
    }
    None
}

/// Persists an XDG `RemoteDesktop` portal restore token to `$XDG_STATE_HOME/ferrdp-staterc`.
pub fn save_restore_token(token: &str) -> Result<()> {
    let dir = state_dir();
    fs::create_dir_all(&dir).with_context(|| format!("creating state dir {}", dir.display()))?;
    let path = dir.join("ferrdp-staterc");
    let content = format!("[General]\nrestorationToken={token}\n");
    fs::write(&path, content).with_context(|| format!("writing {}", path.display()))
}

/// Reads `restorationToken` from the `[General]` section of a `KConfig` file if present.
fn read_restore_token_from(path: &Path) -> Option<String> {
    let content = fs::read_to_string(path).ok()?;
    let groups = parse_kconfig_groups(&content);
    groups
        .get("General")?
        .get("restorationToken")
        .filter(|s| !s.is_empty())
        .cloned()
}

/// Parses INI-style `[Group]` sections and `key=value` entries.
fn parse_kconfig_groups(content: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut groups: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut current_group = String::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(group) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            current_group = group.trim().to_string();
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            groups
                .entry(current_group.clone())
                .or_default()
                .insert(key.trim().to_string(), value.trim().to_string());
        }
    }

    groups
}

/// Parses a `KConfig` boolean literal (`true`/`false`, `1`/`0`, `yes`/`no`, `on`/`off`).
fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Parses a `KConfig` comma-separated string list supporting `\,` escapes.
fn parse_kconfig_string_list(raw: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut escaped = false;

    for ch in raw.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == ',' {
            let trimmed = current.trim();
            if !trimmed.is_empty() {
                items.push(trimmed.to_string());
            }
            current.clear();
        } else {
            current.push(ch);
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        items.push(trimmed.to_string());
    }
    items
}

/// Expands a leading `~/` prefix against `$HOME`.
fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Ok(home) = env::var("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_kde_krdpserverrc() {
        let ini = "
[General]
ListenPort=3390
AutogenerateCertificates=false
Certificate=/tmp/test.crt
CertificateKey=/tmp/test.key
Quality=85
AdaptiveQuality=false
Users=alice,bob
SystemUserEnabled=true
ExclusiveMode=true
";
        let cfg = parse_server_rc(ini);
        assert_eq!(cfg.listen_port, 3390);
        assert!(!cfg.autogenerate_certificates);
        assert_eq!(cfg.certificate, Some(PathBuf::from("/tmp/test.crt")));
        assert_eq!(cfg.certificate_key, Some(PathBuf::from("/tmp/test.key")));
        assert_eq!(cfg.quality, 85);
        assert!(!cfg.adaptive_quality);
        assert_eq!(cfg.users, vec!["alice", "bob"]);
        assert!(cfg.system_user_enabled);
        assert!(cfg.exclusive_mode);
    }

    #[test]
    fn escaped_commas_in_user_list() {
        assert_eq!(
            parse_kconfig_string_list(r"alice,bob\,jr,carol"),
            vec!["alice", "bob,jr", "carol"]
        );
    }
}
