// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::process::Command;

use ironrdp_displaycontrol::pdu::{DisplayControlMonitorLayout, MonitorOrientation};
use ironrdp_pdu::gcc::{Monitor, MonitorFlags};
use ironrdp_server::DesktopSize;
use tracing::{debug, info, warn};

/// Minimum valid desktop dimension per `MS-RDPEDISP` 2.2.2.2.1.
const MIN_DISPLAY_DIM: u32 = 200;
/// Maximum valid desktop dimension per `MS-RDPEDISP` 2.2.2.2.1.
const MAX_DISPLAY_DIM: u32 = 8192;
/// Target refresh rate (in millihertz) preferred when choosing a matching output mode.
const PREFERRED_REFRESH_MHZ: u32 = 60_000;

/// Validated client monitor layout parsed from `MS-RDPEDISP` `DisplayControlMonitorLayout`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMonitorLayout {
    /// Total virtual desktop dimensions across all monitors (even width, clamped `200..=8192`).
    pub desktop_size: DesktopSize,
    /// Validated primary desktop scale factor in percent (`100..=500`), only present when both
    /// `desktop_scale_factor` and `device_scale_factor` are valid per `MS-RDPEDISP` 2.2.2.2.1.
    pub scale_percent: Option<u32>,
    /// Validated primary device scale factor in percent (`100`, `140`, or `180`).
    pub device_scale_percent: Option<u32>,
    /// Validated primary monitor orientation (`0`, `90`, `180`, or `270` degrees).
    pub orientation: Option<MonitorOrientation>,
    /// Normalized `MS-RDPEGFX` `ResetGraphics` monitor rectangles shifted to a `(0, 0)` origin.
    pub gfx_monitors: Vec<Monitor>,
}

/// Parses and validates an incoming `MS-RDPEDISP` `DisplayControlMonitorLayout` PDU.
///
/// Computes the virtual desktop bounding box, normalizes monitor coordinates so the
/// top-left corner sits at `(0, 0)`, and validates `HiDPI` scale factors strictly per
/// `MS-RDPEDISP` 2.2.2.2.1 (both desktop and device scale factors must be valid).
pub fn parse_monitor_layout(layout: &DisplayControlMonitorLayout) -> Option<ParsedMonitorLayout> {
    let monitors = layout.monitors();
    if monitors.is_empty() {
        return None;
    }

    let primary = monitors
        .iter()
        .find(|m| m.is_primary())
        .or_else(|| monitors.first())?;

    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;

    let mut raw_rects = Vec::with_capacity(monitors.len());
    for entry in monitors {
        let (w, h) = entry.dimensions();
        if w < MIN_DISPLAY_DIM || h < MIN_DISPLAY_DIM {
            continue;
        }
        let (left, top) = entry.position().unwrap_or((0, 0));
        let left_i64 = i64::from(left);
        let top_i64 = i64::from(top);
        let right_i64 = left_i64.saturating_add(i64::from(w));
        let bottom_i64 = top_i64.saturating_add(i64::from(h));
        min_x = min_x.min(left_i64);
        min_y = min_y.min(top_i64);
        max_x = max_x.max(right_i64);
        max_y = max_y.max(bottom_i64);
        raw_rects.push((left_i64, top_i64, right_i64, bottom_i64, entry.is_primary()));
    }

    if raw_rects.is_empty() || max_x <= min_x || max_y <= min_y {
        return None;
    }

    let total_width = u32::try_from(max_x.saturating_sub(min_x))
        .unwrap_or(MAX_DISPLAY_DIM)
        .clamp(MIN_DISPLAY_DIM, MAX_DISPLAY_DIM)
        & !1;
    let total_height = u32::try_from(max_y.saturating_sub(min_y))
        .unwrap_or(MAX_DISPLAY_DIM)
        .clamp(MIN_DISPLAY_DIM, MAX_DISPLAY_DIM);
    let width = u16::try_from(total_width).ok()?;
    let height = u16::try_from(total_height).ok()?;
    if width < 200 || height < 200 {
        return None;
    }

    let mut gfx_monitors = Vec::with_capacity(raw_rects.len());
    for (left, top, right, bottom, is_primary) in raw_rects {
        let norm_left = i32::try_from(left.saturating_sub(min_x)).unwrap_or(0);
        let norm_top = i32::try_from(top.saturating_sub(min_y)).unwrap_or(0);
        let norm_right = i32::try_from(right.saturating_sub(min_x).saturating_sub(1))
            .unwrap_or_else(|_| i32::from(width).saturating_sub(1));
        let norm_bottom = i32::try_from(bottom.saturating_sub(min_y).saturating_sub(1))
            .unwrap_or_else(|_| i32::from(height).saturating_sub(1));
        let flags = if is_primary {
            MonitorFlags::PRIMARY
        } else {
            MonitorFlags::empty()
        };
        gfx_monitors.push(Monitor {
            left: norm_left,
            top: norm_top,
            right: norm_right.max(norm_left),
            bottom: norm_bottom.max(norm_top),
            flags,
        });
    }

    // Per MS-RDPEDISP 2.2.2.2.1, scale factors are only valid when BOTH desktop and device
    // scale factors are within their legal ranges.
    let (scale_percent, device_scale_percent) = match (
        primary.desktop_scale_factor(),
        primary.device_scale_factor(),
    ) {
        (Some(desktop), Some(device)) => (Some(desktop), Some(device.value())),
        _ => (None, None),
    };

    Some(ParsedMonitorLayout {
        desktop_size: DesktopSize { width, height },
        scale_percent,
        device_scale_percent,
        orientation: primary.orientation(),
        gfx_monitors,
    })
}

/// One advertised mode of a KDE `kscreen-doctor` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KScreenMode {
    /// Mode identifier passed to `output.<name>.mode.<id>`.
    pub id: String,
    /// Horizontal pixel resolution.
    pub width: u16,
    /// Vertical pixel resolution.
    pub height: u16,
    /// Refresh rate in millihertz (e.g. `59_980` for `59.98 Hz`).
    pub refresh_mhz: u32,
    /// Whether this mode is currently active (`*` marker).
    pub active: bool,
    /// Whether this mode is marked preferred (`!` marker).
    pub preferred: bool,
}

/// Parsed summary of a single KDE `kscreen-doctor` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KScreenOutput {
    /// Connector name (e.g. `HDMI-A-1`, `DP-2`).
    pub name: String,
    /// Whether the output is currently enabled.
    pub enabled: bool,
    /// Whether the output is physically or virtually connected.
    pub connected: bool,
    /// KDE priority ordering (`1` is primary).
    pub priority: u32,
    /// Current scale percentage (e.g. `100` for `1`, `150` for `1.5`).
    pub scale_percent: u32,
    /// Raw KDE rotation code (`1` = none, `2` = left, `4` = inverted, `8` = right).
    pub rotation: u32,
    /// Available resolution/refresh modes on this output.
    pub modes: Vec<KScreenMode>,
}

impl KScreenOutput {
    /// Returns the currently active mode (`*` marker), if present.
    pub fn active_mode(&self) -> Option<&KScreenMode> {
        self.modes.iter().find(|m| m.active)
    }
}

/// Snapshot of an output's original configuration captured before the first live resize
/// so `ferrdp` can restore the host display cleanly when the RDP client disconnects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputSnapshot {
    /// Connector name whose state was modified.
    pub name: String,
    /// Original active mode identifier, if known.
    pub mode_id: Option<String>,
    /// Original scale percentage (`100` = 1.0x).
    pub scale_percent: u32,
    /// Original KDE rotation code (`1`, `2`, `4`, or `8`).
    pub rotation: u32,
}

/// Strips ANSI CSI color escape sequences (e.g. `\x1b[01;32m`) from `kscreen-doctor -o` output.
pub fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if let Some(next) = chars.next()
                && next == '['
            {
                for esc_ch in chars.by_ref() {
                    if ('@'..='~').contains(&esc_ch) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Parses a decimal number such as `"59.98"` into millihertz (`59_980`).
fn parse_refresh_mhz(raw: &str) -> Option<u32> {
    let (whole_str, frac_str) = raw.split_once('.').unwrap_or((raw, ""));
    let whole: u32 = whole_str.parse().ok()?;
    let mut frac_digits = [0u32; 3];
    for (slot, ch) in frac_digits.iter_mut().zip(frac_str.chars()) {
        *slot = ch.to_digit(10)?;
    }
    let frac = frac_digits[0]
        .saturating_mul(100)
        .saturating_add(frac_digits[1].saturating_mul(10))
        .saturating_add(frac_digits[2]);
    Some(whole.saturating_mul(1000).saturating_add(frac))
}

/// Parses a floating-point KDE scale string such as `"1"`, `"1.25"`, or `"1.5"` into percent.
fn parse_scale_percent(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let (whole_str, frac_str) = trimmed.split_once('.').unwrap_or((trimmed, ""));
    let whole: u32 = whole_str.parse().ok()?;
    let mut frac_digits = [0u32; 2];
    for (slot, ch) in frac_digits.iter_mut().zip(frac_str.chars()) {
        *slot = ch.to_digit(10)?;
    }
    let frac = frac_digits[0]
        .saturating_mul(10)
        .saturating_add(frac_digits[1]);
    Some(whole.saturating_mul(100).saturating_add(frac))
}

/// Parses a single `kscreen-doctor -o` mode token such as `"68:1920x1200@59.88*"`.
fn parse_mode_token(token: &str) -> Option<KScreenMode> {
    let (id, rest) = token.split_once(':')?;
    let mut active = false;
    let mut preferred = false;
    let mut clean = rest;
    loop {
        if let Some(stripped) = clean.strip_suffix('*') {
            active = true;
            clean = stripped;
        } else if let Some(stripped) = clean.strip_suffix('!') {
            preferred = true;
            clean = stripped;
        } else {
            break;
        }
    }
    let (dims, refresh_str) = clean.split_once('@')?;
    let (width_str, height_str) = dims.split_once('x')?;
    let width: u16 = width_str.parse().ok()?;
    let height: u16 = height_str.parse().ok()?;
    let refresh_mhz = parse_refresh_mhz(refresh_str)?;
    Some(KScreenMode {
        id: id.to_owned(),
        width,
        height,
        refresh_mhz,
        active,
        preferred,
    })
}

/// Parses plain-text output from `kscreen-doctor -o` into structured [`KScreenOutput`] entries.
pub fn parse_kscreen_outputs(raw: &str) -> Vec<KScreenOutput> {
    let cleaned = strip_ansi(raw);
    let mut outputs = Vec::new();
    let mut current: Option<KScreenOutput> = None;

    for line in cleaned.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Output:") {
            if let Some(prev) = current.take() {
                outputs.push(prev);
            }
            let mut parts = rest.split_whitespace();
            let _id = parts.next();
            if let Some(name) = parts.next() {
                current = Some(KScreenOutput {
                    name: name.to_owned(),
                    enabled: false,
                    connected: false,
                    priority: u32::MAX,
                    scale_percent: 100,
                    rotation: 1,
                    modes: Vec::new(),
                });
            }
            continue;
        }

        let Some(out) = current.as_mut() else {
            continue;
        };

        if trimmed == "enabled" {
            out.enabled = true;
        } else if trimmed == "disabled" {
            out.enabled = false;
        } else if trimmed == "connected" {
            out.connected = true;
        } else if let Some(prio) = trimmed.strip_prefix("priority ") {
            if let Ok(val) = prio.trim().parse::<u32>() {
                out.priority = val;
            }
        } else if let Some(modes_str) = trimmed.strip_prefix("Modes:") {
            for token in modes_str.split_whitespace() {
                if let Some(mode) = parse_mode_token(token) {
                    out.modes.push(mode);
                }
            }
        } else if let Some(scale_str) = trimmed.strip_prefix("Scale:") {
            if let Some(pct) = parse_scale_percent(scale_str) {
                out.scale_percent = pct;
            }
        } else if let Some(rot_str) = trimmed.strip_prefix("Rotation:")
            && let Ok(rot) = rot_str.trim().parse::<u32>()
        {
            out.rotation = rot;
        }
    }

    if let Some(last) = current {
        outputs.push(last);
    }
    outputs
}

/// Chooses the target enabled output matching `monitor_index`, falling back to highest priority.
pub fn pick_target_output(
    outputs: &[KScreenOutput],
    monitor_index: Option<i32>,
) -> Option<&KScreenOutput> {
    let mut enabled: Vec<&KScreenOutput> = outputs
        .iter()
        .filter(|o| o.enabled && o.connected)
        .collect();
    enabled.sort_by_key(|o| o.priority);
    if let Some(idx) = monitor_index.and_then(|v| usize::try_from(v).ok())
        && let Some(chosen) = enabled.get(idx)
    {
        return Some(*chosen);
    }
    enabled.first().copied()
}

/// Picks the best mode matching `(width, height)`, preferring refresh rates close to 60 Hz.
pub fn pick_best_mode(modes: &[KScreenMode], width: u16, height: u16) -> Option<&KScreenMode> {
    modes
        .iter()
        .filter(|m| m.width == width && m.height == height)
        .min_by_key(|m| {
            // Prefer refresh rates near 60 Hz, breaking ties toward higher rates <= 60 Hz.
            let dist = m.refresh_mhz.abs_diff(PREFERRED_REFRESH_MHZ);
            let over_60 = u8::from(m.refresh_mhz > PREFERRED_REFRESH_MHZ.saturating_add(500));
            (over_60, dist, !m.preferred)
        })
}

/// Formats a scale percentage (`100..=500`) into a `kscreen-doctor` decimal argument.
pub fn format_scale_arg(scale_percent: u32) -> String {
    let clamped = scale_percent.clamp(100, 500);
    let whole = clamped / 100;
    let frac = clamped % 100;
    if frac == 0 {
        format!("{whole}")
    } else if frac.is_multiple_of(10) {
        format!("{whole}.{}", frac / 10)
    } else {
        format!("{whole}.{frac:02}")
    }
}

/// Converts an `MS-RDPEDISP` `MonitorOrientation` into a KDE rotation code (`1`, `2`, `4`, `8`).
pub const fn orientation_to_kscreen_code(orientation: MonitorOrientation) -> u32 {
    match orientation {
        MonitorOrientation::Landscape => 1,
        MonitorOrientation::Portrait => 2,
        MonitorOrientation::LandscapeFlipped => 4,
        MonitorOrientation::PortraitFlipped => 8,
    }
}

/// Converts a KDE rotation code (`1`, `2`, `4`, `8`) into the `kscreen-doctor` keyword.
pub const fn kscreen_rotation_code_to_name(code: u32) -> &'static str {
    match code {
        2 => "left",
        4 => "inverted",
        8 => "right",
        _ => "none",
    }
}

/// Builds the minimal atomic `kscreen-doctor` arguments needed to apply the requested layout.
pub fn build_apply_args(
    output: &KScreenOutput,
    width: u16,
    height: u16,
    scale_percent: Option<u32>,
    orientation: Option<MonitorOrientation>,
) -> Vec<String> {
    let mut args = Vec::new();
    let active_matches = output
        .active_mode()
        .is_some_and(|m| m.width == width && m.height == height);
    if !active_matches && let Some(best) = pick_best_mode(&output.modes, width, height) {
        args.push(format!("output.{}.mode.{}", output.name, best.id));
    }

    if let Some(pct) = scale_percent {
        let clamped = pct.clamp(100, 500);
        if clamped != output.scale_percent {
            args.push(format!(
                "output.{}.scale.{}",
                output.name,
                format_scale_arg(clamped)
            ));
        }
    }

    if let Some(orient) = orientation {
        let target_code = orientation_to_kscreen_code(orient);
        if target_code != output.rotation {
            args.push(format!(
                "output.{}.rotation.{}",
                output.name,
                kscreen_rotation_code_to_name(target_code)
            ));
        }
    }

    args
}

/// Builds the atomic `kscreen-doctor` argument list to restore a captured [`OutputSnapshot`].
pub fn build_restore_args(snapshot: &OutputSnapshot) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(ref mode_id) = snapshot.mode_id {
        args.push(format!("output.{}.mode.{mode_id}", snapshot.name));
    }
    args.push(format!(
        "output.{}.scale.{}",
        snapshot.name,
        format_scale_arg(snapshot.scale_percent)
    ));
    args.push(format!(
        "output.{}.rotation.{}",
        snapshot.name,
        kscreen_rotation_code_to_name(snapshot.rotation)
    ));
    args
}

/// Applies live display mode, `HiDPI` scale, and rotation changes on KDE Plasma via
/// `kscreen-doctor` and restores the pre-session configuration on client disconnect.
#[derive(Default)]
pub struct DynamicDisplayController {
    /// Original output configuration captured right before the first live adjustment.
    original_snapshot: Option<OutputSnapshot>,
}

impl DynamicDisplayController {
    /// Applies requested dimensions, `HiDPI` scale, and orientation to the active KDE output.
    ///
    /// Gracefully no-ops when `kscreen-doctor` is unavailable or no matching mode exists.
    pub fn apply(
        &mut self,
        width: u16,
        height: u16,
        scale_percent: Option<u32>,
        orientation: Option<MonitorOrientation>,
        monitor_index: Option<i32>,
    ) {
        let output_raw = match Command::new("kscreen-doctor").arg("-o").output() {
            Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
            Ok(out) => {
                debug!(
                    status = ?out.status.code(),
                    "kscreen-doctor -o exited non-zero; skipping dynamic display resize"
                );
                return;
            }
            Err(err) => {
                debug!(
                    error = %err,
                    "kscreen-doctor not available; skipping dynamic display resize"
                );
                return;
            }
        };

        let outputs = parse_kscreen_outputs(&output_raw);
        let Some(target) = pick_target_output(&outputs, monitor_index) else {
            debug!("No enabled connected kscreen output found for dynamic display adjustment");
            return;
        };

        let args = build_apply_args(target, width, height, scale_percent, orientation);
        if args.is_empty() {
            return;
        }

        if self.original_snapshot.is_none() {
            self.original_snapshot = Some(OutputSnapshot {
                name: target.name.clone(),
                mode_id: target.active_mode().map(|m| m.id.clone()),
                scale_percent: target.scale_percent,
                rotation: target.rotation,
            });
        }

        info!(
            output = %target.name,
            args = ?args,
            "Applying dynamic Wayland display layout via kscreen-doctor"
        );
        match Command::new("kscreen-doctor").args(&args).status() {
            Ok(status) if status.success() => {}
            Ok(status) => {
                warn!(
                    output = %target.name,
                    status = ?status.code(),
                    "kscreen-doctor returned non-zero status applying display layout"
                );
            }
            Err(err) => {
                warn!(
                    output = %target.name,
                    error = %err,
                    "Failed executing kscreen-doctor to apply display layout"
                );
            }
        }
    }

    /// Restores the host output's original mode, scale, and rotation if modified during this session.
    pub fn restore(&mut self) {
        let Some(snapshot) = self.original_snapshot.take() else {
            return;
        };
        let args = build_restore_args(&snapshot);
        info!(
            output = %snapshot.name,
            args = ?args,
            "Restoring pre-session Wayland display layout via kscreen-doctor"
        );
        match Command::new("kscreen-doctor").args(&args).status() {
            Ok(status) if status.success() => {}
            Ok(status) => {
                warn!(
                    output = %snapshot.name,
                    status = ?status.code(),
                    "kscreen-doctor returned non-zero status restoring display layout"
                );
            }
            Err(err) => {
                warn!(
                    output = %snapshot.name,
                    error = %err,
                    "Failed executing kscreen-doctor to restore display layout"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_displaycontrol::pdu::{DeviceScaleFactor, MonitorLayoutEntry};

    use super::*;

    #[test]
    fn parses_hidpi_layout_and_validates_both_scale_factors() {
        let valid = MonitorLayoutEntry::new_primary(2560, 1600)
            .expect("valid primary")
            .with_desktop_scale_factor(150)
            .expect("valid desktop scale")
            .with_device_scale_factor(DeviceScaleFactor::Scale140Percent)
            .with_orientation(MonitorOrientation::Landscape);
        let layout = DisplayControlMonitorLayout::new(&[valid]).expect("valid layout");
        let parsed = parse_monitor_layout(&layout).expect("should parse");

        assert_eq!(
            parsed.desktop_size,
            DesktopSize {
                width: 2560,
                height: 1600
            }
        );
        assert_eq!(parsed.scale_percent, Some(150));
        assert_eq!(parsed.device_scale_percent, Some(140));
        assert_eq!(parsed.orientation, Some(MonitorOrientation::Landscape));
        assert_eq!(parsed.gfx_monitors.len(), 1);
        assert_eq!(parsed.gfx_monitors[0].right, 2559);
        assert_eq!(parsed.gfx_monitors[0].bottom, 1599);

        // Missing device_scale_factor (left at default 0) must invalidate both per MS-RDPEDISP.
        let missing_device = MonitorLayoutEntry::new_primary(1920, 1080)
            .expect("valid primary")
            .with_desktop_scale_factor(200)
            .expect("valid desktop scale");
        let layout2 = DisplayControlMonitorLayout::new(&[missing_device]).expect("valid layout");
        let parsed2 = parse_monitor_layout(&layout2).expect("should parse");
        assert_eq!(parsed2.scale_percent, None);
        assert_eq!(parsed2.device_scale_percent, None);
    }

    #[test]
    fn normalizes_multi_monitor_negative_offsets_to_zero_origin() {
        let left_secondary = MonitorLayoutEntry::new_secondary(1920, 1080)
            .expect("secondary")
            .with_position(-1920, 0)
            .expect("pos");
        let primary = MonitorLayoutEntry::new_primary(2560, 1440)
            .expect("primary")
            .with_desktop_scale_factor(125)
            .expect("scale")
            .with_device_scale_factor(DeviceScaleFactor::Scale100Percent);
        let layout = DisplayControlMonitorLayout::new(&[left_secondary, primary]).expect("layout");
        let parsed = parse_monitor_layout(&layout).expect("parsed");

        assert_eq!(
            parsed.desktop_size,
            DesktopSize {
                width: 4480,
                height: 1440
            }
        );
        assert_eq!(parsed.scale_percent, Some(125));
        assert_eq!(parsed.gfx_monitors.len(), 2);
        assert_eq!(parsed.gfx_monitors[0].left, 0);
        assert_eq!(parsed.gfx_monitors[0].right, 1919);
        assert_eq!(parsed.gfx_monitors[0].flags, MonitorFlags::empty());
        assert_eq!(parsed.gfx_monitors[1].left, 1920);
        assert_eq!(parsed.gfx_monitors[1].right, 4479);
        assert_eq!(parsed.gfx_monitors[1].flags, MonitorFlags::PRIMARY);
    }

    #[test]
    fn parses_kscreen_doctor_output_and_builds_minimal_apply_and_restore_args() {
        let sample = "\
\x1b[01;32mOutput: \x1b[0;0m1 HDMI-A-1 5a204c5a
\tenabled
\tconnected
\tpriority 1
\tModes:  1:3840x2160@59.98!  28:1920x1080@60.00  35:1920x1080@30.00  68:1920x1200@59.88*
\tGeometry: 0,0 1920x1200
\tScale: 1
\tRotation: 1
Output: 2 DP-2 d4d47c23
\tdisabled
\tconnected
\tpriority 2
\tModes:  70:2560x1440@200.00*
\tScale: 1.25
\tRotation: 1
";
        let outputs = parse_kscreen_outputs(sample);
        assert_eq!(outputs.len(), 2);
        let target = pick_target_output(&outputs, None).expect("enabled output");
        assert_eq!(target.name, "HDMI-A-1");
        assert_eq!(target.active_mode().map(|m| m.id.as_str()), Some("68"));
        assert_eq!(target.scale_percent, 100);

        // Request 1920x1080 @ 150% -> picks 60 Hz mode 28 (not 30 Hz mode 35) + scale 1.5.
        let apply = build_apply_args(
            target,
            1920,
            1080,
            Some(150),
            Some(MonitorOrientation::Landscape),
        );
        assert_eq!(
            apply,
            vec!["output.HDMI-A-1.mode.28", "output.HDMI-A-1.scale.1.5"]
        );

        // Requesting the already-active 1920x1200 @ 100% emits no commands.
        let noop = build_apply_args(
            target,
            1920,
            1200,
            Some(100),
            Some(MonitorOrientation::Landscape),
        );
        assert_eq!(noop, Vec::<String>::new());

        // Snapshot restore returns HDMI-A-1 to mode 68, scale 1, rotation none.
        let snap = OutputSnapshot {
            name: target.name.clone(),
            mode_id: target.active_mode().map(|m| m.id.clone()),
            scale_percent: target.scale_percent,
            rotation: target.rotation,
        };
        assert_eq!(
            build_restore_args(&snap),
            vec![
                "output.HDMI-A-1.mode.68",
                "output.HDMI-A-1.scale.1",
                "output.HDMI-A-1.rotation.none",
            ]
        );
    }

    #[test]
    fn formats_scale_percentages_cleanly() {
        assert_eq!(format_scale_arg(100), "1");
        assert_eq!(format_scale_arg(125), "1.25");
        assert_eq!(format_scale_arg(150), "1.5");
        assert_eq!(format_scale_arg(175), "1.75");
        assert_eq!(format_scale_arg(200), "2");
        assert_eq!(format_scale_arg(50), "1");
        assert_eq!(format_scale_arg(700), "5");
    }
}
