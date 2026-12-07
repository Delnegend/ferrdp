// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use futures_util::StreamExt;
use reis::ei;
use reis::enumflags2::BitFlags;
use reis::event::{Device, DeviceCapability, EiEvent};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::input::InputAction;

/// Shared stream metadata used to map RDP desktop coordinates into the EIS pointer region.
#[derive(Debug, Clone, Default)]
pub struct PointerMappingState {
    /// Total negotiated RDP desktop width in pixels.
    pub stream_width: u32,
    /// Total negotiated RDP desktop height in pixels.
    pub stream_height: u32,
    /// Left offset of the active letterboxed content rectangle inside the client desktop.
    pub viewport_x: u32,
    /// Top offset of the active letterboxed content rectangle inside the client desktop.
    pub viewport_y: u32,
    /// Width of the active letterboxed content rectangle inside the client desktop.
    pub viewport_width: u32,
    /// Height of the active letterboxed content rectangle inside the client desktop.
    pub viewport_height: u32,
    /// Optional compositor region mapping ID reported by the `ScreenCast` portal.
    pub mapping_id: Option<String>,
}

/// Active EIS devices bound for pointer, touchscreen, keyboard, and text emulation.
#[derive(Default)]
struct EisDevices {
    /// Devices supporting absolute/relative pointer, buttons, or scroll.
    pointer: Vec<Device>,
    /// Devices supporting multi-touch screen input (`MS-RDPEI`).
    touch: Vec<Device>,
    /// Primary keyboard emulation device.
    keyboard: Option<Device>,
    /// Primary UTF-8 text injection device.
    text: Option<Device>,
    /// Monotonic sequence number for `start_emulating`.
    sequence: u32,
}

/// Processes a single incoming `EiEvent`, returning `false` when the EIS session ended.
fn handle_ei_event(
    event: EiEvent,
    connection: &reis::event::Connection,
    devices: &mut EisDevices,
) -> bool {
    match event {
        EiEvent::SeatAdded(evt) => {
            let caps: BitFlags<DeviceCapability> = DeviceCapability::PointerAbsolute
                | DeviceCapability::Pointer
                | DeviceCapability::Button
                | DeviceCapability::Scroll
                | DeviceCapability::Touch
                | DeviceCapability::Keyboard
                | DeviceCapability::Text;
            info!(seat = ?evt.seat.name(), "EIS seat added; binding input capabilities");
            evt.seat.bind_capabilities(caps);
            let _ = connection.flush();
        }
        EiEvent::DeviceAdded(evt) => {
            let dev = evt.device;
            info!(
                name = ?dev.name(),
                pointer_abs = dev.has_capability(DeviceCapability::PointerAbsolute),
                button = dev.has_capability(DeviceCapability::Button),
                scroll = dev.has_capability(DeviceCapability::Scroll),
                touch = dev.has_capability(DeviceCapability::Touch),
                keyboard = dev.has_capability(DeviceCapability::Keyboard),
                text = dev.has_capability(DeviceCapability::Text),
                regions = dev.regions().len(),
                "EIS device added (waiting for DeviceResumed)"
            );
            if dev.has_capability(DeviceCapability::PointerAbsolute)
                || dev.has_capability(DeviceCapability::Pointer)
                || dev.has_capability(DeviceCapability::Button)
                || dev.has_capability(DeviceCapability::Scroll)
            {
                devices.pointer.push(dev.clone());
            }
            if dev.has_capability(DeviceCapability::Touch) {
                devices.touch.push(dev.clone());
            }
            if devices.keyboard.is_none() && dev.has_capability(DeviceCapability::Keyboard) {
                devices.keyboard = Some(dev.clone());
            }
            if devices.text.is_none() && dev.has_capability(DeviceCapability::Text) {
                devices.text = Some(dev);
            }
        }
        EiEvent::DeviceResumed(evt) => {
            info!(name = ?evt.device.name(), serial = evt.serial, "EIS device resumed; starting emulation");
            evt.device
                .device()
                .start_emulating(evt.serial, devices.sequence);
            devices.sequence = devices.sequence.wrapping_add(1);
            let _ = connection.flush();
        }
        EiEvent::DevicePaused(evt) => {
            debug!(name = ?evt.device.name(), serial = evt.serial, "EIS device paused");
        }
        EiEvent::DeviceRemoved(evt) => {
            info!(name = ?evt.device.name(), "EIS device removed");
            devices.pointer.retain(|d| d != &evt.device);
            devices.touch.retain(|d| d != &evt.device);
            if devices.keyboard.as_ref() == Some(&evt.device) {
                devices.keyboard = None;
            }
            if devices.text.as_ref() == Some(&evt.device) {
                devices.text = None;
            }
        }
        EiEvent::Disconnected(evt) => {
            warn!(reason = ?evt.reason, explanation = ?evt.explanation, "EIS disconnected");
            return false;
        }
        _ => {}
    }
    true
}

/// Runs the pure-Rust `reis` EIS sender loop, converting incoming `InputAction`s
/// into Wayland emulated input events via the portal-supplied EIS socket.
#[allow(clippy::future_not_send)]
pub async fn run_eis_client(
    fd: OwnedFd,
    mut actions: mpsc::UnboundedReceiver<InputAction>,
    mapping: Arc<RwLock<PointerMappingState>>,
) -> Result<()> {
    let stream = UnixStream::from(fd);
    stream
        .set_nonblocking(true)
        .context("setting EIS socket non-blocking")?;

    let context = ei::Context::new(stream).context("creating reis EI context")?;
    let (connection, mut convert_stream) = context
        .handshake_tokio("ferrdp", ei::handshake::ContextType::Sender)
        .await
        .map_err(|e| anyhow::anyhow!("EIS handshake failed: {e}"))?;

    let mut devices = EisDevices {
        sequence: 1,
        ..EisDevices::default()
    };

    info!("Connected to portal EIS via reis");

    loop {
        tokio::select! {
            maybe_event = convert_stream.next() => {
                let Some(event_res) = maybe_event else {
                    debug!("EIS event stream ended");
                    break;
                };
                match event_res {
                    Ok(event) => {
                        if !handle_ei_event(event, &connection, &mut devices) {
                            break;
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "EIS protocol error");
                        break;
                    }
                }
            }
            maybe_action = actions.recv() => {
                let Some(action) = maybe_action else {
                    debug!("Input action channel closed, stopping EIS client");
                    break;
                };
                let serial = connection.serial();
                let ts = now_micros();
                dispatch_action(
                    action,
                    serial,
                    ts,
                    &devices,
                    &mapping,
                );
                let _ = connection.flush();
            }
        }
    }

    Ok(())
}

/// Dispatches a multi-touch [`InputAction`] onto the EIS touchscreen device.
fn dispatch_touch_action(
    action: &InputAction,
    serial: u32,
    ts: u64,
    touch_devices: &[Device],
    mapping: &Arc<RwLock<PointerMappingState>>,
) {
    match *action {
        InputAction::TouchDown { id, x, y } => {
            let state = mapping
                .read()
                .map_or_else(|_| PointerMappingState::default(), |s| s.clone());
            if let Some((dev, tx, ty)) =
                resolve_device_coords(touch_devices, DeviceCapability::Touch, x, y, &state)
                && let Some(touch) = dev.interface::<ei::Touchscreen>()
            {
                touch.down(id, tx, ty);
                dev.device().frame(serial, ts);
            }
        }
        InputAction::TouchMotion { id, x, y } => {
            let state = mapping
                .read()
                .map_or_else(|_| PointerMappingState::default(), |s| s.clone());
            if let Some((dev, tx, ty)) =
                resolve_device_coords(touch_devices, DeviceCapability::Touch, x, y, &state)
                && let Some(touch) = dev.interface::<ei::Touchscreen>()
            {
                touch.motion(id, tx, ty);
                dev.device().frame(serial, ts);
            }
        }
        InputAction::TouchUp { id } => {
            if let Some(dev) = touch_devices.first()
                && let Some(touch) = dev.interface::<ei::Touchscreen>()
            {
                touch.up(id);
                dev.device().frame(serial, ts);
            }
        }
        InputAction::TouchCancel { id } => {
            if let Some(dev) = touch_devices.first()
                && let Some(touch) = dev.interface::<ei::Touchscreen>()
            {
                touch.cancel(id);
                dev.device().frame(serial, ts);
            }
        }
        _ => {}
    }
}

/// Converts a high-level [`InputAction`] into concrete `reis` device protocol calls.
fn dispatch_action(
    action: InputAction,
    serial: u32,
    ts: u64,
    devices: &EisDevices,
    mapping: &Arc<RwLock<PointerMappingState>>,
) {
    let pointer_devices = &devices.pointer;
    match action {
        InputAction::MouseMove { x, y } => {
            let state = mapping
                .read()
                .map_or_else(|_| PointerMappingState::default(), |s| s.clone());
            if let Some((dev, dx, dy)) = resolve_device_coords(
                pointer_devices,
                DeviceCapability::PointerAbsolute,
                x,
                y,
                &state,
            ) && let Some(ptr_abs) = dev.interface::<ei::PointerAbsolute>()
            {
                ptr_abs.motion_absolute(dx, dy);
                dev.device().frame(serial, ts);
            }
        }
        InputAction::MouseRelMove { dx, dy } => {
            if let Some(dev) = pointer_devices
                .iter()
                .find(|d| d.has_capability(DeviceCapability::Pointer))
                && let Some(ptr) = dev.interface::<ei::Pointer>()
            {
                ptr.motion_relative(f32::from(dx), f32::from(dy));
                dev.device().frame(serial, ts);
            }
        }
        InputAction::MouseButton { button, pressed } => {
            if let Some(dev) = pointer_devices
                .iter()
                .find(|d| d.has_capability(DeviceCapability::Button))
                && let Some(btn) = dev.interface::<ei::Button>()
            {
                let state = if pressed {
                    ei::button::ButtonState::Press
                } else {
                    ei::button::ButtonState::Released
                };
                btn.button(button, state);
                dev.device().frame(serial, ts);
            }
        }
        InputAction::Scroll { dx, dy } => {
            if let Some(dev) = pointer_devices
                .iter()
                .find(|d| d.has_capability(DeviceCapability::Scroll))
                && let Some(scroll) = dev.interface::<ei::Scroll>()
            {
                scroll.scroll_discrete(dx, dy);
                dev.device().frame(serial, ts);
            }
        }
        touch @ (InputAction::TouchDown { .. }
        | InputAction::TouchMotion { .. }
        | InputAction::TouchUp { .. }
        | InputAction::TouchCancel { .. }) => {
            dispatch_touch_action(&touch, serial, ts, &devices.touch, mapping);
        }
        InputAction::Key {
            evdev_keycode,
            pressed,
        } => {
            if let Some(dev) = devices.keyboard.as_ref()
                && let Some(kbd) = dev.interface::<ei::Keyboard>()
            {
                let state = if pressed {
                    ei::keyboard::KeyState::Press
                } else {
                    ei::keyboard::KeyState::Released
                };
                kbd.key(evdev_keycode, state);
                dev.device().frame(serial, ts);
            }
        }
        InputAction::UnicodeText(text) => {
            if let Some(dev) = devices.text.as_ref()
                && let Some(text_iface) = dev.interface::<ei::Text>()
            {
                text_iface.utf8(&text);
                dev.device().frame(serial, ts);
            }
        }
    }
}

/// Converts a non-negative screen pixel coordinate (`u32`) losslessly into `f32` via `u16`.
fn coord_to_f32(value: u32) -> f32 {
    f32::from(u16::try_from(value).unwrap_or(u16::MAX))
}

/// Maps client RDP coordinates into local coordinates inside an EIS pointer region,
/// accounting for any active letterboxing viewport.
fn map_rdp_to_region(
    x: u16,
    y: u16,
    state: &PointerMappingState,
    region_w: u32,
    region_h: u32,
) -> (f32, f32) {
    let (vx, vy, vw, vh) = if state.viewport_width > 0 && state.viewport_height > 0 {
        (
            state.viewport_x,
            state.viewport_y,
            state.viewport_width,
            state.viewport_height,
        )
    } else {
        (0, 0, state.stream_width, state.stream_height)
    };
    if vw == 0 || vh == 0 {
        return (f32::from(x), f32::from(y));
    }
    let nx = ((f32::from(x) - coord_to_f32(vx)) / coord_to_f32(vw)).clamp(0.0, 1.0);
    let ny = ((f32::from(y) - coord_to_f32(vy)) / coord_to_f32(vh)).clamp(0.0, 1.0);
    (nx * coord_to_f32(region_w), ny * coord_to_f32(region_h))
}

/// Resolves the target EIS device (absolute pointer or touchscreen) and mapped region coordinates.
fn resolve_device_coords<'a>(
    devices: &'a [Device],
    capability: DeviceCapability,
    x: u16,
    y: u16,
    state: &PointerMappingState,
) -> Option<(&'a Device, f32, f32)> {
    if let Some(mapping_id) = state.mapping_id.as_deref()
        && !mapping_id.is_empty()
        && state.stream_width > 0
        && state.stream_height > 0
    {
        for dev in devices {
            if let Some(region) = dev
                .regions()
                .iter()
                .find(|r| r.mapping_id.as_deref() == Some(mapping_id))
            {
                let (lx, ly) = map_rdp_to_region(x, y, state, region.width, region.height);
                return Some((
                    dev,
                    coord_to_f32(region.x) + lx,
                    coord_to_f32(region.y) + ly,
                ));
            }
        }
    }

    devices
        .iter()
        .find(|d| d.has_capability(capability))
        .map(|dev| {
            if let Some(region) = dev.regions().first()
                && state.stream_width > 0
                && state.stream_height > 0
            {
                let (lx, ly) = map_rdp_to_region(x, y, state, region.width, region.height);
                (
                    dev,
                    coord_to_f32(region.x) + lx,
                    coord_to_f32(region.y) + ly,
                )
            } else {
                (dev, f32::from(x), f32::from(y))
            }
        })
}

/// Returns the current UNIX timestamp in microseconds for EIS input frames.
fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_letterboxed_pointer_coordinates_accurately() {
        // 1920x1200 source letterboxed inside 1920x1080 client -> 1728x1080 at x=96..1824.
        let state = PointerMappingState {
            stream_width: 1920,
            stream_height: 1080,
            viewport_x: 96,
            viewport_y: 0,
            viewport_width: 1728,
            viewport_height: 1080,
            mapping_id: None,
        };
        // Left black bar clamps to 0.
        assert_eq!(map_rdp_to_region(50, 540, &state, 1920, 1200), (0.0, 600.0));
        // Exact center maps to exact center of 1920x1200.
        assert_eq!(
            map_rdp_to_region(960, 540, &state, 1920, 1200),
            (960.0, 600.0)
        );
        // Right edge of active content maps to 1920.
        assert_eq!(
            map_rdp_to_region(1824, 1080, &state, 1920, 1200),
            (1920.0, 1200.0)
        );
    }
}
