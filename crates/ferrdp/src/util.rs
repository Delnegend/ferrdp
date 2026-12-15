// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Small shared helpers for raw virtual-channel PDUs and URI percent-decoding.

use ironrdp_core::{Encode, EncodeResult, WriteCursor, ensure_size};
use ironrdp_dvc::DvcEncode;
use ironrdp_svc::SvcEncode;

/// Pre-serialized outgoing virtual-channel PDU implementing both [`DvcEncode`] and [`SvcEncode`].
pub struct RawPdu {
    /// Static PDU name reported for diagnostics.
    pub name: &'static str,
    /// Complete serialized wire PDU bytes.
    pub bytes: Vec<u8>,
}

impl Encode for RawPdu {
    fn encode(&self, dst: &mut WriteCursor<'_>) -> EncodeResult<()> {
        ensure_size!(in: dst, size: self.bytes.len());
        dst.write_slice(&self.bytes);
        Ok(())
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn size(&self) -> usize {
        self.bytes.len()
    }
}

impl DvcEncode for RawPdu {}
impl SvcEncode for RawPdu {}

/// Percent-decodes `%XX` hex escapes in `raw` into raw bytes, leaving invalid escapes untouched.
pub fn percent_decode_bytes(raw: &str) -> Vec<u8> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'%'
            && let (Some(&hi), Some(&lo)) = (
                bytes.get(i.saturating_add(1)),
                bytes.get(i.saturating_add(2)),
            )
            && let (Some(h), Some(l)) = (hex_nibble(hi), hex_nibble(lo))
        {
            out.push((h << 4) | l);
            i = i.saturating_add(3);
            continue;
        }
        out.push(b);
        i = i.saturating_add(1);
    }
    out
}

/// Converts a single ASCII hex digit byte into its numeric nibble (`0..=15`).
const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b.saturating_sub(b'0')),
        b'a'..=b'f' => Some(b.saturating_sub(b'a').saturating_add(10)),
        b'A'..=b'F' => Some(b.saturating_sub(b'A').saturating_add(10)),
        _ => None,
    }
}
