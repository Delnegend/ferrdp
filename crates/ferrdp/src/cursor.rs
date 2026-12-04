// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use ironrdp_server::{DisplayUpdate, RGBAPointer};
use libspa::param::video::VideoFormat;
use pw_cursor::{CursorSprite, CursorUpdate};
use tracing::debug;

/// Maximum cursor width/height accepted by RDP `NewPointer` (`RGBAPointer`).
const MAX_POINTER_DIM: usize = 96;

/// Maximum cursor shapes kept in the RDP pointer cache (matches typical client minimums).
const POINTER_CACHE_SLOTS: usize = 20;

/// Cached RDP pointer shape tracked for LRU eviction.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedCursor {
    /// Slot index in the RDP client's pointer cache.
    cache_index: u16,
    /// Cursor width in pixels.
    width: u16,
    /// Cursor height in pixels.
    height: u16,
    /// Horizontal hotspot coordinate.
    hot_x: u16,
    /// Vertical hotspot coordinate.
    hot_y: u16,
    /// Bottom-up 32-bit BGRA bitmap bytes.
    data: Vec<u8>,
    /// Monotonic tick counter recording the last activation time.
    last_used_tick: u64,
}

/// Converts `PipeWire` `SPA_META_Cursor` updates into cached RDP pointer updates
/// (`RGBAPointer` + `CachedPointer` + `HidePointer`), matching C++ `KRdp`'s `Cursor`.
pub struct CursorCache {
    /// Active LRU cache of uploaded cursor shapes.
    entries: Vec<CachedCursor>,
    /// Currently displayed cache index, if visible.
    active_index: Option<u16>,
    /// Whether `DisplayUpdate::HidePointer` is currently active.
    hidden: bool,
    /// Monotonic tick counter incremented on each sprite update.
    tick: u64,
}

impl CursorCache {
    /// Creates an empty pointer cache sized for [`POINTER_CACHE_SLOTS`] entries.
    pub fn new() -> Self {
        Self {
            entries: Vec::with_capacity(POINTER_CACHE_SLOTS),
            active_index: None,
            hidden: false,
            tick: 0,
        }
    }

    /// Processes a `PipeWire` cursor update and returns the RDP display updates to send.
    pub fn process(&mut self, update: CursorUpdate) -> Vec<DisplayUpdate> {
        match update {
            CursorUpdate::Hidden => {
                if self.hidden {
                    return Vec::new();
                }
                self.hidden = true;
                self.active_index = None;
                vec![DisplayUpdate::HidePointer]
            }
            CursorUpdate::Sprite(sprite) => {
                let Some((width, height, hot_x, hot_y, data)) = convert_sprite_to_rdp_bgra(&sprite)
                else {
                    return Vec::new();
                };

                self.tick = self.tick.wrapping_add(1);
                let now = self.tick;

                if let Some(existing) = self.entries.iter_mut().find(|e| {
                    e.width == width
                        && e.height == height
                        && e.hot_x == hot_x
                        && e.hot_y == hot_y
                        && e.data == data
                }) {
                    existing.last_used_tick = now;
                    let idx = existing.cache_index;
                    if !self.hidden && self.active_index == Some(idx) {
                        return Vec::new();
                    }
                    self.hidden = false;
                    self.active_index = Some(idx);
                    return vec![DisplayUpdate::CachedPointer(idx)];
                }

                let cache_index = if self.entries.len() < POINTER_CACHE_SLOTS {
                    u16::try_from(self.entries.len()).unwrap_or(0)
                } else {
                    let lru_pos = self
                        .entries
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, e)| e.last_used_tick)
                        .map_or(0, |(i, _)| i);
                    self.entries.swap_remove(lru_pos).cache_index
                };

                let pointer = RGBAPointer {
                    cache_index,
                    width,
                    height,
                    hot_x,
                    hot_y,
                    data: data.clone(),
                };

                self.entries.push(CachedCursor {
                    cache_index,
                    width,
                    height,
                    hot_x,
                    hot_y,
                    data,
                    last_used_tick: now,
                });
                self.hidden = false;
                self.active_index = Some(cache_index);
                debug!(
                    cache_index,
                    width, height, hot_x, hot_y, "Sending native Linux cursor shape to RDP client"
                );

                vec![
                    DisplayUpdate::RGBAPointer(pointer),
                    DisplayUpdate::CachedPointer(cache_index),
                ]
            }
        }
    }
}

/// Converts a top-down `PipeWire` cursor bitmap into bottom-up 32-bit BGRA (`[B, G, R, A]`)
/// for RDP `NewPointer`, downscaling cleanly if a high-DPI cursor exceeds 96x96.
pub fn convert_sprite_to_rdp_bgra(sprite: &CursorSprite) -> Option<(u16, u16, u16, u16, Vec<u8>)> {
    let src_w = usize::try_from(sprite.width).ok()?;
    let src_h = usize::try_from(sprite.height).ok()?;
    let src_row_bytes = src_w.checked_mul(4)?;
    if src_w == 0 || src_h == 0 || sprite.stride < src_row_bytes {
        return None;
    }
    if sprite.pixels.len() < sprite.stride.saturating_mul(src_h) {
        return None;
    }

    let (dst_w, dst_h) = if src_w > MAX_POINTER_DIM || src_h > MAX_POINTER_DIM {
        if src_w >= src_h {
            let scaled_h = src_h
                .saturating_mul(MAX_POINTER_DIM)
                .saturating_add(src_w / 2)
                .checked_div(src_w)
                .unwrap_or(1)
                .clamp(1, MAX_POINTER_DIM);
            (MAX_POINTER_DIM, scaled_h)
        } else {
            let scaled_w = src_w
                .saturating_mul(MAX_POINTER_DIM)
                .saturating_add(src_h / 2)
                .checked_div(src_h)
                .unwrap_or(1)
                .clamp(1, MAX_POINTER_DIM);
            (scaled_w, MAX_POINTER_DIM)
        }
    } else {
        (src_w, src_h)
    };

    let src_col = usize::try_from(sprite.hot_x.max(0)).unwrap_or(0);
    let src_row = usize::try_from(sprite.hot_y.max(0)).unwrap_or(0);
    let hot_x = u16::try_from(
        src_col
            .saturating_mul(dst_w)
            .checked_div(src_w)
            .unwrap_or(0)
            .min(dst_w.saturating_sub(1)),
    )
    .ok()?;
    let hot_y = u16::try_from(
        src_row
            .saturating_mul(dst_h)
            .checked_div(src_h)
            .unwrap_or(0)
            .min(dst_h.saturating_sub(1)),
    )
    .ok()?;

    let is_rgba = sprite.spa_video_format == VideoFormat::RGBA.as_raw()
        || sprite.spa_video_format == VideoFormat::RGBx.as_raw();
    let opaque_alpha = sprite.spa_video_format == VideoFormat::BGRx.as_raw()
        || sprite.spa_video_format == VideoFormat::RGBx.as_raw();

    let dst_row_bytes = dst_w.checked_mul(4)?;
    let mut out = vec![0u8; dst_row_bytes.checked_mul(dst_h)?];

    // RDP 32-bit NewPointer XOR mask is bottom-up BGRA (matches C++ KRdp's vertical flip).
    for (dst_y, dst_row) in out.chunks_exact_mut(dst_row_bytes).rev().enumerate() {
        let src_y = dst_y.saturating_mul(src_h).checked_div(dst_h).unwrap_or(0);
        let src_row_start = src_y.saturating_mul(sprite.stride);
        let src_row = sprite
            .pixels
            .get(src_row_start..src_row_start.saturating_add(src_row_bytes))?;

        for (dst_x, dst_px) in dst_row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let src_x = dst_x.saturating_mul(src_w).checked_div(dst_w).unwrap_or(0);
            let sp = src_x.saturating_mul(4);
            let Some(&[c0, c1, c2, c3]) = src_row.get(sp..sp.saturating_add(4)) else {
                continue;
            };
            let (b, g, r) = if is_rgba { (c2, c1, c0) } else { (c0, c1, c2) };
            let a = if opaque_alpha { 255 } else { c3 };
            *dst_px = [b, g, r, a];
        }
    }

    Some((
        u16::try_from(dst_w).ok()?,
        u16::try_from(dst_h).ok()?,
        hot_x,
        hot_y,
        out,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_and_flips_rgba_cursor_to_bottom_up_bgra() {
        // 2x2 top-down RGBA: top row red, bottom row blue.
        let sprite = CursorSprite {
            width: 2,
            height: 2,
            hot_x: 1,
            hot_y: 0,
            spa_video_format: VideoFormat::RGBA.as_raw(),
            stride: 8,
            pixels: vec![
                255, 0, 0, 255, 255, 0, 0, 255, // top row (red)
                0, 0, 255, 255, 0, 0, 255, 255, // bottom row (blue)
            ],
        };

        let (w, h, hx, hy, bgra) = convert_sprite_to_rdp_bgra(&sprite).unwrap();
        assert_eq!((w, h, hx, hy), (2, 2, 1, 0));
        // Row 0 of flipped BGRA is original bottom row (blue: B=255,G=0,R=0,A=255).
        assert_eq!(&bgra[0..4], &[255, 0, 0, 255]);
        // Row 1 of flipped BGRA is original top row (red: B=0,G=0,R=255,A=255).
        assert_eq!(&bgra[8..12], &[0, 0, 255, 255]);
    }

    #[test]
    fn caches_repeated_cursor_shapes_and_handles_hide() {
        let mut cache = CursorCache::new();
        let sprite = CursorSprite {
            width: 2,
            height: 2,
            hot_x: 0,
            hot_y: 0,
            spa_video_format: VideoFormat::BGRA.as_raw(),
            stride: 8,
            pixels: vec![255; 16],
        };

        let first = cache.process(CursorUpdate::Sprite(sprite.clone()));
        assert_eq!(first.len(), 2); // RGBAPointer + CachedPointer

        // Same sprite while already active emits nothing.
        assert!(
            cache
                .process(CursorUpdate::Sprite(sprite.clone()))
                .is_empty()
        );

        // Hide emits HidePointer once.
        assert_eq!(cache.process(CursorUpdate::Hidden).len(), 1);
        assert!(cache.process(CursorUpdate::Hidden).is_empty());

        // Re-showing cached sprite uses CachedPointer only.
        let reshown = cache.process(CursorUpdate::Sprite(sprite));
        assert_eq!(reshown.len(), 1);
        assert!(matches!(reshown[0], DisplayUpdate::CachedPointer(0)));
    }
}
