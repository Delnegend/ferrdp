// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Server-side `MS-RDPEI` (`Microsoft::Windows::RDS::Input`) multi-touch Dynamic Virtual Channel.

use std::collections::HashSet;

use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size, impl_as_any};
use ironrdp_dvc::{DrdynvcServer, DvcEncode, DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_server::{DvcServerFactory, ServerEvent, ServerEventSender};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::input::{InputAction, SharedInputSender};

/// Official `MS-RDPEI` Dynamic Virtual Channel name.
pub const RDPEI_CHANNEL_NAME: &str = "Microsoft::Windows::RDS::Input";

/// `MS-RDPEI` event ID: Server Ready (`RDPINPUT_SC_READY_PDU`).
const EVENTID_SC_READY: u16 = 0x0001;
/// `MS-RDPEI` event ID: Client Ready (`RDPINPUT_CS_READY_PDU`).
const EVENTID_CS_READY: u16 = 0x0002;
/// `MS-RDPEI` event ID: Touch Event (`RDPINPUT_TOUCH_EVENT_PDU`).
const EVENTID_TOUCH: u16 = 0x0003;
/// `MS-RDPEI` event ID: Dismiss Hovering Contact (`RDPINPUT_DISMISS_HOVERING_CONTACT_PDU`).
const EVENTID_DISMISS_HOVERING_CONTACT: u16 = 0x0006;

/// `MS-RDPEI` protocol version 1.0.1 (`RDPINPUT_PROTOCOL_V101`).
const RDPINPUT_PROTOCOL_V101: u32 = 0x0001_0001;

/// `RDPINPUT_TOUCH_CONTACT_DATA` optional field flag: `contactRect*` present.
const CONTACT_DATA_CONTACTRECT_PRESENT: u16 = 0x0001;
/// `RDPINPUT_TOUCH_CONTACT_DATA` optional field flag: `orientation` present.
const CONTACT_DATA_ORIENTATION_PRESENT: u16 = 0x0002;
/// `RDPINPUT_TOUCH_CONTACT_DATA` optional field flag: `pressure` present.
const CONTACT_DATA_PRESSURE_PRESENT: u16 = 0x0004;

/// `MS-RDPEI` contact flag: finger/stylus touched down.
const CONTACT_FLAG_DOWN: u32 = 0x0001;
/// `MS-RDPEI` contact flag: active touch moved or updated.
const CONTACT_FLAG_UPDATE: u32 = 0x0002;
/// `MS-RDPEI` contact flag: contact lifted up.
const CONTACT_FLAG_UP: u32 = 0x0004;
/// `MS-RDPEI` contact flag: contact is physically touching the surface.
const CONTACT_FLAG_INCONTACT: u32 = 0x0010;
/// `MS-RDPEI` contact flag: contact was cancelled by the OS/client.
const CONTACT_FLAG_CANCELED: u32 = 0x0020;

/// Minimal byte reader for parsing `MS-RDPEI` compressed integers safely without panics.
struct RdpeiCursor<'a> {
    /// Underlying PDU byte slice.
    buf: &'a [u8],
    /// Current read offset in bytes.
    pos: usize,
}

impl<'a> RdpeiCursor<'a> {
    /// Wraps `buf` at offset `0`.
    const fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// Reads one byte or returns `None` if exhausted.
    fn read_u8(&mut self) -> Option<u8> {
        let byte = *self.buf.get(self.pos)?;
        self.pos = self.pos.saturating_add(1);
        Some(byte)
    }

    /// Reads a little-endian `u16`.
    fn read_u16_le(&mut self) -> Option<u16> {
        let b0 = self.read_u8()?;
        let b1 = self.read_u8()?;
        Some(u16::from_le_bytes([b0, b1]))
    }

    /// Reads a little-endian `u32`.
    fn read_u32_le(&mut self) -> Option<u32> {
        let b0 = self.read_u8()?;
        let b1 = self.read_u8()?;
        let b2 = self.read_u8()?;
        let b3 = self.read_u8()?;
        Some(u32::from_le_bytes([b0, b1, b2, b3]))
    }

    /// Decodes an `MS-RDPEI` `TWO_BYTE_UNSIGNED_INTEGER` (Section 2.2.2.1).
    fn read_2b_uint(&mut self) -> Option<u16> {
        let b0 = self.read_u8()?;
        if (b0 & 0x80) == 0 {
            Some(u16::from(b0 & 0x7F))
        } else {
            let b1 = self.read_u8()?;
            Some((u16::from(b0 & 0x7F) << 8) | u16::from(b1))
        }
    }

    /// Decodes an `MS-RDPEI` `TWO_BYTE_SIGNED_INTEGER` (Section 2.2.2.2).
    fn read_2b_sint(&mut self) -> Option<i32> {
        let b0 = self.read_u8()?;
        let two_bytes = (b0 & 0x80) != 0;
        let negative = (b0 & 0x40) != 0;
        let magnitude = if two_bytes {
            let b1 = self.read_u8()?;
            (i32::from(b0 & 0x3F) << 8) | i32::from(b1)
        } else {
            i32::from(b0 & 0x3F)
        };
        Some(if negative {
            magnitude.saturating_neg()
        } else {
            magnitude
        })
    }

    /// Decodes an `MS-RDPEI` `FOUR_BYTE_UNSIGNED_INTEGER` (Section 2.2.2.3).
    fn read_4b_uint(&mut self) -> Option<u32> {
        let b0 = self.read_u8()?;
        let extra = usize::from((b0 & 0xC0) >> 6);
        let mut value = u32::from(b0 & 0x3F);
        for _ in 0..extra {
            let next = self.read_u8()?;
            value = (value << 8) | u32::from(next);
        }
        Some(value)
    }

    /// Decodes an `MS-RDPEI` `FOUR_BYTE_SIGNED_INTEGER` (Section 2.2.2.4).
    fn read_4b_sint(&mut self) -> Option<i64> {
        let b0 = self.read_u8()?;
        let extra = usize::from((b0 & 0xC0) >> 6);
        let negative = (b0 & 0x20) != 0;
        let mut magnitude = i64::from(b0 & 0x1F);
        for _ in 0..extra {
            let next = self.read_u8()?;
            magnitude = (magnitude << 8) | i64::from(next);
        }
        Some(if negative {
            magnitude.saturating_neg()
        } else {
            magnitude
        })
    }

    /// Decodes an `MS-RDPEI` `EIGHT_BYTE_UNSIGNED_INTEGER` (Section 2.2.2.5).
    fn read_8b_uint(&mut self) -> Option<u64> {
        let b0 = self.read_u8()?;
        let extra = usize::from((b0 & 0xE0) >> 5);
        let mut value = u64::from(b0 & 0x1F);
        for _ in 0..extra {
            let next = self.read_u8()?;
            value = (value << 8) | u64::from(next);
        }
        Some(value)
    }
}

/// Outgoing `RDPINPUT_SC_READY_PDU` announcing server readiness for multi-touch input.
struct ScReadyPdu {
    /// Advertised `MS-RDPEI` protocol version (`RDPINPUT_PROTOCOL_V101`).
    protocol_version: u32,
}

impl Encode for ScReadyPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.size());
        dst.write_u16(EVENTID_SC_READY);
        dst.write_u32(10);
        dst.write_u32(self.protocol_version);
        Ok(())
    }

    fn name(&self) -> &'static str {
        "RDPINPUT_SC_READY_PDU"
    }

    fn size(&self) -> usize {
        10
    }
}

impl DvcEncode for ScReadyPdu {}

/// One decoded touch contact update from an `RDPINPUT_TOUCH_FRAME`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedTouchContact {
    /// Client-assigned touch contact identifier (`0..=255`).
    pub contact_id: u8,
    /// Horizontal client desktop pixel coordinate (clamped to `0..=u16::MAX`).
    pub x: u16,
    /// Vertical client desktop pixel coordinate (clamped to `0..=u16::MAX`).
    pub y: u16,
    /// Raw `MS-RDPEI` `contactFlags` bitmask.
    pub flags: u32,
}

/// Decodes all touch contacts from the body of an `RDPINPUT_TOUCH_EVENT_PDU` (after the 6-byte header).
pub fn decode_touch_event_body(body: &[u8]) -> Option<Vec<DecodedTouchContact>> {
    let mut cur = RdpeiCursor::new(body);
    let _encode_time = cur.read_4b_uint()?;
    let frame_count = cur.read_2b_uint()?;
    let mut contacts = Vec::new();

    for _ in 0..frame_count {
        let contact_count = cur.read_2b_uint()?;
        let _frame_offset = cur.read_8b_uint()?;
        for _ in 0..contact_count {
            let contact_id = cur.read_u8()?;
            let fields_present = cur.read_2b_uint()?;
            let raw_x = cur.read_4b_sint()?;
            let raw_y = cur.read_4b_sint()?;
            let flags = cur.read_4b_uint()?;

            if (fields_present & CONTACT_DATA_CONTACTRECT_PRESENT) != 0 {
                let _left = cur.read_2b_sint()?;
                let _top = cur.read_2b_sint()?;
                let _right = cur.read_2b_sint()?;
                let _bottom = cur.read_2b_sint()?;
            }
            if (fields_present & CONTACT_DATA_ORIENTATION_PRESENT) != 0 {
                let _orientation = cur.read_4b_uint()?;
            }
            if (fields_present & CONTACT_DATA_PRESSURE_PRESENT) != 0 {
                let _pressure = cur.read_4b_uint()?;
            }

            let x = u16::try_from(raw_x.clamp(0, i64::from(u16::MAX))).unwrap_or(0);
            let y = u16::try_from(raw_y.clamp(0, i64::from(u16::MAX))).unwrap_or(0);
            contacts.push(DecodedTouchContact {
                contact_id,
                x,
                y,
                flags,
            });
        }
    }

    Some(contacts)
}

/// Translates a [`DecodedTouchContact`] into an EIS [`InputAction`] while maintaining
/// the active-contact set so Wayland EIS never receives out-of-sequence touch events.
fn translate_contact(
    active_contacts: &mut HashSet<u8>,
    contact: DecodedTouchContact,
) -> Option<InputAction> {
    let id = u32::from(contact.contact_id);
    if (contact.flags & CONTACT_FLAG_CANCELED) != 0 {
        return active_contacts
            .remove(&contact.contact_id)
            .then_some(InputAction::TouchCancel { id });
    }
    if (contact.flags & CONTACT_FLAG_UP) != 0 {
        return active_contacts
            .remove(&contact.contact_id)
            .then_some(InputAction::TouchUp { id });
    }
    if (contact.flags & CONTACT_FLAG_DOWN) != 0 {
        if active_contacts.insert(contact.contact_id) {
            return Some(InputAction::TouchDown {
                id,
                x: contact.x,
                y: contact.y,
            });
        }
        return Some(InputAction::TouchMotion {
            id,
            x: contact.x,
            y: contact.y,
        });
    }
    if (contact.flags & CONTACT_FLAG_UPDATE) != 0 && (contact.flags & CONTACT_FLAG_INCONTACT) != 0 {
        if active_contacts.contains(&contact.contact_id) {
            return Some(InputAction::TouchMotion {
                id,
                x: contact.x,
                y: contact.y,
            });
        }
        active_contacts.insert(contact.contact_id);
        return Some(InputAction::TouchDown {
            id,
            x: contact.x,
            y: contact.y,
        });
    }
    None
}

/// Server-side `MS-RDPEI` Dynamic Virtual Channel processor forwarding multi-touch events to EIS.
pub struct RdpeiServerProcessor {
    /// Shared input sender feeding the active Wayland EIS worker.
    input_sender: SharedInputSender,
    /// Touch contact IDs currently down so disconnect/close cancels them cleanly.
    active_contacts: HashSet<u8>,
}

impl RdpeiServerProcessor {
    /// Creates a new `MS-RDPEI` processor bound to `input_sender`.
    pub fn new(input_sender: SharedInputSender) -> Self {
        Self {
            input_sender,
            active_contacts: HashSet::new(),
        }
    }

    /// Emits a touch [`InputAction`] into the active EIS input channel if connected.
    fn emit(&self, action: InputAction) {
        if let Ok(guard) = self.input_sender.read()
            && let Some(sender) = guard.as_ref()
        {
            let _ = sender.send(action);
        }
    }
}

impl_as_any!(RdpeiServerProcessor);

impl DvcProcessor for RdpeiServerProcessor {
    fn channel_name(&self) -> &'static str {
        RDPEI_CHANNEL_NAME
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!("Opening MS-RDPEI multi-touch DVC channel");
        Ok(vec![Box::new(ScReadyPdu {
            protocol_version: RDPINPUT_PROTOCOL_V101,
        })])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let mut cur = RdpeiCursor::new(payload);
        let Some(event_id) = cur.read_u16_le() else {
            return Ok(Vec::new());
        };
        let Some(pdu_length) = cur.read_u32_le() else {
            return Ok(Vec::new());
        };
        let end = usize::try_from(pdu_length)
            .unwrap_or(payload.len())
            .min(payload.len());
        let Some(body) = payload.get(6..end) else {
            return Ok(Vec::new());
        };

        match event_id {
            EVENTID_CS_READY => {
                let mut body_cur = RdpeiCursor::new(body);
                let flags = body_cur.read_u32_le().unwrap_or(0);
                let version = body_cur.read_u32_le().unwrap_or(0);
                let max_contacts = body_cur.read_u16_le().unwrap_or(0);
                info!(
                    version = format_args!("{version:#010x}"),
                    flags = format_args!("{flags:#010x}"),
                    max_contacts,
                    "MS-RDPEI multi-touch client ready"
                );
            }
            EVENTID_TOUCH => {
                if let Some(contacts) = decode_touch_event_body(body) {
                    for contact in contacts {
                        if let Some(action) = translate_contact(&mut self.active_contacts, contact)
                        {
                            self.emit(action);
                        }
                    }
                } else {
                    warn!(bytes = body.len(), "Failed decoding MS-RDPEI touch PDU");
                }
            }
            EVENTID_DISMISS_HOVERING_CONTACT => {
                if let Some(&contact_id) = body.first()
                    && self.active_contacts.remove(&contact_id)
                {
                    self.emit(InputAction::TouchCancel {
                        id: u32::from(contact_id),
                    });
                }
            }
            other => {
                debug!(
                    event_id = format_args!("{other:#06x}"),
                    "Ignoring unhandled MS-RDPEI event"
                );
            }
        }

        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        let active: Vec<u8> = self.active_contacts.drain().collect();
        for contact_id in active {
            self.emit(InputAction::TouchCancel {
                id: u32::from(contact_id),
            });
        }
    }
}

impl DvcServerProcessor for RdpeiServerProcessor {}

/// Factory registered via `RdpServer::builder().with_dvc_factory(...)` for `MS-RDPEI`.
pub struct RdpeiDvcFactory {
    /// Shared input sender passed to each connection's [`RdpeiServerProcessor`].
    input_sender: SharedInputSender,
}

impl RdpeiDvcFactory {
    /// Creates a new `MS-RDPEI` DVC factory bound to `input_sender`.
    pub const fn new(input_sender: SharedInputSender) -> Self {
        Self { input_sender }
    }
}

impl ServerEventSender for RdpeiDvcFactory {
    fn set_sender(&mut self, _sender: mpsc::UnboundedSender<ServerEvent>) {}
}

impl DvcServerFactory for RdpeiDvcFactory {
    fn attach_dvc(&self, dvc: DrdynvcServer) -> DrdynvcServer {
        dvc.with_dynamic_channel(RdpeiServerProcessor::new(self.input_sender.clone()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, RwLock};

    use ironrdp_core::encode_vec;

    use super::*;

    /// Encodes a `TWO_BYTE_UNSIGNED_INTEGER` for unit test payloads.
    fn enc_2b_uint(v: u16, out: &mut Vec<u8>) {
        if v <= 0x7F {
            out.push(u8::try_from(v).unwrap_or(0));
        } else {
            out.push(0x80 | u8::try_from((v >> 8) & 0x7F).unwrap_or(0));
            out.push(u8::try_from(v & 0xFF).unwrap_or(0));
        }
    }

    /// Encodes a `FOUR_BYTE_UNSIGNED_INTEGER` for unit test payloads.
    fn enc_4b_uint(v: u32, out: &mut Vec<u8>) {
        if v <= 0x3F {
            out.push(u8::try_from(v).unwrap_or(0));
        } else if v <= 0x3FFF {
            out.push(0x40 | u8::try_from((v >> 8) & 0x3F).unwrap_or(0));
            out.push(u8::try_from(v & 0xFF).unwrap_or(0));
        } else {
            out.push(0xC0 | u8::try_from((v >> 24) & 0x3F).unwrap_or(0));
            out.push(u8::try_from((v >> 16) & 0xFF).unwrap_or(0));
            out.push(u8::try_from((v >> 8) & 0xFF).unwrap_or(0));
            out.push(u8::try_from(v & 0xFF).unwrap_or(0));
        }
    }

    /// Encodes a `FOUR_BYTE_SIGNED_INTEGER` for unit test payloads.
    fn enc_4b_sint(v: i32, out: &mut Vec<u8>) {
        let neg = if v < 0 { 0x20u8 } else { 0u8 };
        let mag = v.unsigned_abs();
        if mag <= 0x1F {
            out.push(neg | u8::try_from(mag).unwrap_or(0));
        } else if mag <= 0x1FFF {
            out.push(0x40 | neg | u8::try_from((mag >> 8) & 0x1F).unwrap_or(0));
            out.push(u8::try_from(mag & 0xFF).unwrap_or(0));
        } else {
            out.push(0x80 | neg | u8::try_from((mag >> 16) & 0x1F).unwrap_or(0));
            out.push(u8::try_from((mag >> 8) & 0xFF).unwrap_or(0));
            out.push(u8::try_from(mag & 0xFF).unwrap_or(0));
        }
    }

    #[test]
    fn decodes_all_rdpei_compressed_integer_types() {
        // 2B uint: 5 (1 byte), 1024 (2 bytes: 0x84, 0x00)
        // 2B sint: -12 (0x4C), -300 (0xC1, 0x2C)
        // 4B uint: 0x1234 (0x52, 0x34)
        // 4B sint: -1920 (0x67, 0x80)
        // 8B uint: 0x010203 (0x41, 0x02, 0x03)
        let bytes = [
            0x05, 0x84, 0x00, 0x4C, 0xC1, 0x2C, 0x52, 0x34, 0x67, 0x80, 0x41, 0x02, 0x03,
        ];
        let mut cur = RdpeiCursor::new(&bytes);
        assert_eq!(cur.read_2b_uint(), Some(5));
        assert_eq!(cur.read_2b_uint(), Some(1024));
        assert_eq!(cur.read_2b_sint(), Some(-12));
        assert_eq!(cur.read_2b_sint(), Some(-300));
        assert_eq!(cur.read_4b_uint(), Some(0x1234));
        assert_eq!(cur.read_4b_sint(), Some(-1920));
        assert_eq!(cur.read_8b_uint(), Some(0x0001_0203));
    }

    #[test]
    fn encodes_sc_ready_and_dispatches_touch_lifecycle_and_close_cleanup() {
        let ready_bytes = encode_vec(&ScReadyPdu {
            protocol_version: RDPINPUT_PROTOCOL_V101,
        })
        .expect("encode sc_ready");
        assert_eq!(ready_bytes.len(), 10);
        assert_eq!(&ready_bytes[0..2], &EVENTID_SC_READY.to_le_bytes());
        assert_eq!(&ready_bytes[2..6], &10u32.to_le_bytes());
        assert_eq!(&ready_bytes[6..10], &RDPINPUT_PROTOCOL_V101.to_le_bytes());

        let (tx, mut rx) = mpsc::unbounded_channel();
        let shared: SharedInputSender = Arc::new(RwLock::new(Some(tx)));
        let mut proc = RdpeiServerProcessor::new(shared);

        // Build an EVENTID_TOUCH PDU with 2 frames:
        // Frame 1: contact 7 DOWN at (640, 360) with contactRect + pressure optional fields,
        //          contact 9 DOWN at (100, 200).
        // Frame 2: contact 7 UPDATE at (700, 400), then UP.
        let mut body = Vec::new();
        enc_4b_uint(1234, &mut body); // encodeTime
        enc_2b_uint(2, &mut body); // frameCount = 2

        // Frame 1
        enc_2b_uint(2, &mut body); // contactCount = 2
        body.push(0x00); // frameOffset = 0 (8B uint)
        // Contact 7 DOWN + optional rect + pressure
        body.push(7);
        enc_2b_uint(
            CONTACT_DATA_CONTACTRECT_PRESENT | CONTACT_DATA_PRESSURE_PRESENT,
            &mut body,
        );
        enc_4b_sint(640, &mut body);
        enc_4b_sint(360, &mut body);
        enc_4b_uint(CONTACT_FLAG_DOWN | CONTACT_FLAG_INCONTACT, &mut body);
        body.extend_from_slice(&[0x42, 0x42, 0x02, 0x02]); // rect (-2, -2, +2, +2)
        enc_4b_uint(512, &mut body); // pressure
        // Contact 9 DOWN (left active to verify close() cancels it)
        body.push(9);
        enc_2b_uint(0, &mut body);
        enc_4b_sint(100, &mut body);
        enc_4b_sint(200, &mut body);
        enc_4b_uint(CONTACT_FLAG_DOWN | CONTACT_FLAG_INCONTACT, &mut body);

        // Frame 2
        enc_2b_uint(2, &mut body);
        body.push(0x0A); // frameOffset = 10us
        // Contact 7 UPDATE
        body.push(7);
        enc_2b_uint(0, &mut body);
        enc_4b_sint(700, &mut body);
        enc_4b_sint(400, &mut body);
        enc_4b_uint(CONTACT_FLAG_UPDATE | CONTACT_FLAG_INCONTACT, &mut body);
        // Contact 7 UP
        body.push(7);
        enc_2b_uint(0, &mut body);
        enc_4b_sint(700, &mut body);
        enc_4b_sint(400, &mut body);
        enc_4b_uint(CONTACT_FLAG_UP, &mut body);

        let total_len = u32::try_from(body.len().saturating_add(6)).expect("len fits u32");
        let mut pdu = Vec::with_capacity(body.len().saturating_add(6));
        pdu.extend_from_slice(&EVENTID_TOUCH.to_le_bytes());
        pdu.extend_from_slice(&total_len.to_le_bytes());
        pdu.extend_from_slice(&body);

        proc.process(1, &pdu).expect("process touch pdu");
        proc.close(1);

        let mut actions = Vec::new();
        while let Ok(act) = rx.try_recv() {
            actions.push(act);
        }
        assert_eq!(
            actions,
            vec![
                InputAction::TouchDown {
                    id: 7,
                    x: 640,
                    y: 360
                },
                InputAction::TouchDown {
                    id: 9,
                    x: 100,
                    y: 200
                },
                InputAction::TouchMotion {
                    id: 7,
                    x: 700,
                    y: 400
                },
                InputAction::TouchUp { id: 7 },
                InputAction::TouchCancel { id: 9 },
            ]
        );
    }

    proptest::proptest! {
        #[test]
        fn proptest_rdpei_process_never_panics(
            payload in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..256),
        ) {
            let (tx, _rx) = mpsc::unbounded_channel();
            let shared: SharedInputSender = Arc::new(RwLock::new(Some(tx)));
            let mut proc = RdpeiServerProcessor::new(shared);
            let _ = proc.process(1, &payload);
            proc.close(1);
        }

        #[test]
        fn proptest_rdpei_compressed_integers_roundtrip(
            v2u in 0u16..=0x7FFF,
            v4u in 0u32..=0x3FFF_FFFF,
            v4s in -0x001F_FFFFi32..=0x001F_FFFF,
        ) {
            let mut buf = Vec::new();
            enc_2b_uint(v2u, &mut buf);
            enc_4b_uint(v4u, &mut buf);
            enc_4b_sint(v4s, &mut buf);
            let mut cur = RdpeiCursor::new(&buf);
            proptest::prop_assert_eq!(cur.read_2b_uint(), Some(v2u));
            proptest::prop_assert_eq!(cur.read_4b_uint(), Some(v4u));
            proptest::prop_assert_eq!(cur.read_4b_sint(), Some(i64::from(v4s)));
        }
    }
}
