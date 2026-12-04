// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::collections::HashSet;
use std::sync::{Arc, RwLock};

use ironrdp_server::{KeyboardEvent, MouseEvent, RdpServerInputHandler};
use tokio::sync::mpsc;
use tracing::debug;

// Linux evdev mouse button codes from `<linux/input-event-codes.h>`.
pub const BTN_LEFT: u32 = 0x110;
pub const BTN_RIGHT: u32 = 0x111;
pub const BTN_MIDDLE: u32 = 0x112;
pub const BTN_SIDE: u32 = 0x113;
pub const BTN_EXTRA: u32 = 0x114;

/// High-level input actions forwarded from `ironrdp-server` to the Wayland EIS sender.
#[derive(Debug, Clone, PartialEq)]
pub enum InputAction {
    MouseMove { x: u16, y: u16 },
    MouseRelMove { dx: i16, dy: i16 },
    MouseButton { button: u32, pressed: bool },
    Scroll { dx: i32, dy: i32 },
    Key { evdev_keycode: u32, pressed: bool },
    UnicodeText(String),
}

/// Shared swappable sender so each new EIS session can attach a fresh receiver.
pub type SharedInputSender = Arc<RwLock<Option<mpsc::UnboundedSender<InputAction>>>>;

/// Translates RDP keyboard/mouse events into Linux evdev / EIS actions, tracking
/// held keys so a client `Synchronize` event never leaves keys stuck down.
pub struct RdpInputBridge {
    tx: SharedInputSender,
    pressed_keys: HashSet<u32>,
    pending_high_surrogate: Option<u16>,
}

impl RdpInputBridge {
    pub fn new(tx: SharedInputSender) -> Self {
        Self {
            tx,
            pressed_keys: HashSet::new(),
            pending_high_surrogate: None,
        }
    }

    fn emit(&self, action: InputAction) {
        if let Ok(guard) = self.tx.read()
            && let Some(sender) = guard.as_ref()
        {
            let _ = sender.send(action);
        }
    }
}

impl RdpServerInputHandler for RdpInputBridge {
    fn keyboard(&mut self, event: KeyboardEvent) {
        match event {
            KeyboardEvent::Pressed { code, extended } => {
                if let Some(evdev) = rdp_scancode_to_evdev(code, extended) {
                    self.pressed_keys.insert(evdev);
                    self.emit(InputAction::Key {
                        evdev_keycode: evdev,
                        pressed: true,
                    });
                }
            }
            KeyboardEvent::Released { code, extended } => {
                if let Some(evdev) = rdp_scancode_to_evdev(code, extended) {
                    self.pressed_keys.remove(&evdev);
                    self.emit(InputAction::Key {
                        evdev_keycode: evdev,
                        pressed: false,
                    });
                }
            }
            KeyboardEvent::UnicodePressed(unit) => {
                if let Some(text) = decode_utf16_unit(&mut self.pending_high_surrogate, unit) {
                    self.emit(InputAction::UnicodeText(text));
                }
            }
            KeyboardEvent::UnicodeReleased(_) => {}
            KeyboardEvent::Synchronize(_) => {
                if !self.pressed_keys.is_empty() {
                    debug!(
                        count = self.pressed_keys.len(),
                        "Keyboard synchronize: releasing held keys"
                    );
                    let stuck: Vec<u32> = self.pressed_keys.drain().collect();
                    for evdev_keycode in stuck {
                        self.emit(InputAction::Key {
                            evdev_keycode,
                            pressed: false,
                        });
                    }
                }
            }
        }
    }

    fn mouse(&mut self, event: MouseEvent) {
        match event {
            MouseEvent::Move { x, y } => self.emit(InputAction::MouseMove { x, y }),
            MouseEvent::RelMove { x, y } => self.emit(InputAction::MouseRelMove {
                dx: i16::try_from(x).unwrap_or(0),
                dy: i16::try_from(y).unwrap_or(0),
            }),
            MouseEvent::LeftPressed => self.emit(InputAction::MouseButton {
                button: BTN_LEFT,
                pressed: true,
            }),
            MouseEvent::LeftReleased => self.emit(InputAction::MouseButton {
                button: BTN_LEFT,
                pressed: false,
            }),
            MouseEvent::RightPressed => self.emit(InputAction::MouseButton {
                button: BTN_RIGHT,
                pressed: true,
            }),
            MouseEvent::RightReleased => self.emit(InputAction::MouseButton {
                button: BTN_RIGHT,
                pressed: false,
            }),
            MouseEvent::MiddlePressed => self.emit(InputAction::MouseButton {
                button: BTN_MIDDLE,
                pressed: true,
            }),
            MouseEvent::MiddleReleased => self.emit(InputAction::MouseButton {
                button: BTN_MIDDLE,
                pressed: false,
            }),
            MouseEvent::Button4Pressed => self.emit(InputAction::MouseButton {
                button: BTN_SIDE,
                pressed: true,
            }),
            MouseEvent::Button4Released => self.emit(InputAction::MouseButton {
                button: BTN_SIDE,
                pressed: false,
            }),
            MouseEvent::Button5Pressed => self.emit(InputAction::MouseButton {
                button: BTN_EXTRA,
                pressed: true,
            }),
            MouseEvent::Button5Released => self.emit(InputAction::MouseButton {
                button: BTN_EXTRA,
                pressed: false,
            }),
            MouseEvent::VerticalScroll { value } => {
                // Both RDP (PTR_FLAGS_WHEEL) and EIS scroll_discrete use 120 units per notch;
                // RDP positive = scroll up, EIS negative Y = scroll up.
                self.emit(InputAction::Scroll {
                    dx: 0,
                    dy: -i32::from(value),
                });
            }
            MouseEvent::Scroll { x, y } => {
                self.emit(InputAction::Scroll { dx: x, dy: -y });
            }
        }
    }
}

fn decode_utf16_unit(pending_high: &mut Option<u16>, unit: u16) -> Option<String> {
    if (0xD800..=0xDBFF).contains(&unit) {
        *pending_high = Some(unit);
        return None;
    }
    if (0xDC00..=0xDFFF).contains(&unit) {
        let high = pending_high.take()?;
        return String::from_utf16(&[high, unit]).ok();
    }
    *pending_high = None;
    char::from_u32(u32::from(unit)).map(|ch| ch.to_string())
}

/// Converts an RDP AT Set 1 scan code (`code`, `extended`) to a Linux evdev keycode.
pub fn rdp_scancode_to_evdev(code: u8, extended: bool) -> Option<u32> {
    if !extended {
        // IBM AT Set 1 codes 0x01..=0x58 map directly to Linux evdev keycodes.
        return match code {
            0x01..=0x58 => Some(u32::from(code)),
            _ => None,
        };
    }

    // Extended (E0-prefixed) AT Set 1 scan codes -> Linux evdev keycodes.
    match code {
        0x1C => Some(96),  // KEY_KPENTER
        0x1D => Some(97),  // KEY_RIGHTCTRL
        0x35 => Some(98),  // KEY_KPSLASH
        0x37 => Some(99),  // KEY_SYSRQ (PrintScreen)
        0x38 => Some(100), // KEY_RIGHTALT
        0x47 => Some(102), // KEY_HOME
        0x48 => Some(103), // KEY_UP
        0x49 => Some(104), // KEY_PAGEUP
        0x4B => Some(105), // KEY_LEFT
        0x4D => Some(106), // KEY_RIGHT
        0x4F => Some(107), // KEY_END
        0x50 => Some(108), // KEY_DOWN
        0x51 => Some(109), // KEY_PAGEDOWN
        0x52 => Some(110), // KEY_INSERT
        0x53 => Some(111), // KEY_DELETE
        0x5B => Some(125), // KEY_LEFTMETA
        0x5C => Some(126), // KEY_RIGHTMETA
        0x5D => Some(127), // KEY_COMPOSE (Menu)
        0x20 => Some(113), // KEY_MUTE
        0x2E => Some(114), // KEY_VOLUMEDOWN
        0x30 => Some(115), // KEY_VOLUMEUP
        0x22 => Some(164), // KEY_PLAYPAUSE
        0x19 => Some(163), // KEY_NEXTSONG
        0x10 => Some(165), // KEY_PREVIOUSSONG
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_standard_and_extended_scancodes() {
        assert_eq!(rdp_scancode_to_evdev(0x01, false), Some(1)); // Esc
        assert_eq!(rdp_scancode_to_evdev(0x1E, false), Some(30)); // A
        assert_eq!(rdp_scancode_to_evdev(0x48, true), Some(103)); // Up arrow
        assert_eq!(rdp_scancode_to_evdev(0x5B, true), Some(125)); // Left Super
    }

    #[test]
    fn releases_stuck_keys_on_synchronize() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let shared: SharedInputSender = Arc::new(RwLock::new(Some(tx)));
        let mut bridge = RdpInputBridge::new(shared);

        bridge.keyboard(KeyboardEvent::Pressed {
            code: 0x1E,
            extended: false,
        });
        bridge.keyboard(KeyboardEvent::Synchronize(
            ironrdp_pdu::input::fast_path::SynchronizeFlags::empty(),
        ));

        assert_eq!(
            rx.try_recv().unwrap(),
            InputAction::Key {
                evdev_keycode: 30,
                pressed: true
            }
        );
        assert_eq!(
            rx.try_recv().unwrap(),
            InputAction::Key {
                evdev_keycode: 30,
                pressed: false
            }
        );
    }

    #[test]
    fn reassembles_utf16_surrogate_pairs() {
        let mut high = None;
        // '😀' = U+1F600 = D83D DE00
        assert_eq!(decode_utf16_unit(&mut high, 0xD83D), None);
        assert_eq!(decode_utf16_unit(&mut high, 0xDE00), Some("😀".to_string()));
    }
}
