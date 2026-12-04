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
    pub stream_width: u32,
    pub stream_height: u32,
    /// Active letterboxed content rectangle inside the client RDP desktop.
    pub viewport_x: u32,
    pub viewport_y: u32,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub mapping_id: Option<String>,
}

/// Runs the pure-Rust `reis` EIS sender loop, converting incoming `InputAction`s
/// into Wayland emulated input events via the portal-supplied EIS socket.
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

    let mut sequence = 1u32;

    let mut pointer_devices: Vec<Device> = Vec::new();
    let mut keyboard_device: Option<Device> = None;
    let mut text_device: Option<Device> = None;

    info!("Connected to portal EIS via reis");

    loop {
        tokio::select! {
            maybe_event = convert_stream.next() => {
                let Some(event_res) = maybe_event else {
                    debug!("EIS event stream ended");
                    break;
                };
                match event_res {
                    Ok(EiEvent::SeatAdded(evt)) => {
                        let caps: BitFlags<DeviceCapability> = DeviceCapability::PointerAbsolute
                            | DeviceCapability::Pointer
                            | DeviceCapability::Button
                            | DeviceCapability::Scroll
                            | DeviceCapability::Keyboard
                            | DeviceCapability::Text;
                        info!(seat = ?evt.seat.name(), "EIS seat added; binding input capabilities");
                        evt.seat.bind_capabilities(caps);
                        let _ = connection.flush();
                    }
                    Ok(EiEvent::DeviceAdded(evt)) => {
                        let dev = evt.device;
                        info!(
                            name = ?dev.name(),
                            pointer_abs = dev.has_capability(DeviceCapability::PointerAbsolute),
                            button = dev.has_capability(DeviceCapability::Button),
                            scroll = dev.has_capability(DeviceCapability::Scroll),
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
                            pointer_devices.push(dev.clone());
                        }
                        if keyboard_device.is_none() && dev.has_capability(DeviceCapability::Keyboard) {
                            keyboard_device = Some(dev.clone());
                        }
                        if text_device.is_none() && dev.has_capability(DeviceCapability::Text) {
                            text_device = Some(dev.clone());
                        }
                    }
                    Ok(EiEvent::DeviceResumed(evt)) => {
                        info!(name = ?evt.device.name(), serial = evt.serial, "EIS device resumed; starting emulation");
                        evt.device.device().start_emulating(evt.serial, sequence);
                        sequence = sequence.wrapping_add(1);
                        let _ = connection.flush();
                    }
                    Ok(EiEvent::DevicePaused(evt)) => {
                        debug!(name = ?evt.device.name(), serial = evt.serial, "EIS device paused");
                    }
                    Ok(EiEvent::DeviceRemoved(evt)) => {
                        info!(name = ?evt.device.name(), "EIS device removed");
                        pointer_devices.retain(|d| d != &evt.device);
                        if keyboard_device.as_ref() == Some(&evt.device) {
                            keyboard_device = None;
                        }
                        if text_device.as_ref() == Some(&evt.device) {
                            text_device = None;
                        }
                    }
                    Ok(EiEvent::Disconnected(evt)) => {
                        warn!(reason = ?evt.reason, explanation = ?evt.explanation, "EIS disconnected");
                        break;
                    }
                    Ok(_) => {}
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
                    &pointer_devices,
                    keyboard_device.as_ref(),
                    text_device.as_ref(),
                    &mapping,
                );
                let _ = connection.flush();
            }
        }
    }

    Ok(())
}

fn dispatch_action(
    action: InputAction,
    serial: u32,
    ts: u64,
    pointer_devices: &[Device],
    keyboard_device: Option<&Device>,
    text_device: Option<&Device>,
    mapping: &Arc<RwLock<PointerMappingState>>,
) {
    match action {
        InputAction::MouseMove { x, y } => {
            let state = mapping.read().ok().map(|s| s.clone()).unwrap_or_default();
            if let Some((dev, dx, dy)) = resolve_absolute_pointer(pointer_devices, x, y, &state)
                && let Some(ptr_abs) = dev.interface::<ei::PointerAbsolute>()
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
        InputAction::Key {
            evdev_keycode,
            pressed,
        } => {
            if let Some(dev) = keyboard_device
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
            if let Some(dev) = text_device
                && let Some(text_iface) = dev.interface::<ei::Text>()
            {
                text_iface.utf8(&text);
                dev.device().frame(serial, ts);
            }
        }
    }
}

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
    let nx = ((f32::from(x) - vx as f32) / vw as f32).clamp(0.0, 1.0);
    let ny = ((f32::from(y) - vy as f32) / vh as f32).clamp(0.0, 1.0);
    (nx * region_w as f32, ny * region_h as f32)
}

fn resolve_absolute_pointer<'a>(
    devices: &'a [Device],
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
                return Some((dev, region.x as f32 + lx, region.y as f32 + ly));
            }
        }
    }

    devices
        .iter()
        .find(|d| d.has_capability(DeviceCapability::PointerAbsolute))
        .map(|dev| {
            if let Some(region) = dev.regions().first()
                && state.stream_width > 0
                && state.stream_height > 0
            {
                let (lx, ly) = map_rdp_to_region(x, y, state, region.width, region.height);
                (dev, region.x as f32 + lx, region.y as f32 + ly)
            } else {
                (dev, f32::from(x), f32::from(y))
            }
        })
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_micros()).unwrap_or(u64::MAX))
        .unwrap_or(0)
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
