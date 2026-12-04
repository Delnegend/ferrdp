// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use ironrdp_server::{DisplayUpdate, RGBAPointer};
use libspa::param::video::VideoFormat;
use pw_cursor::{CursorSprite, CursorUpdate};
use tracing::debug;

/// Maximum cursor width/height accepted by RDP `NewPointer` (`RGBAPointer`).
const MAX_POINTER_DIM: usize = 96;

/// Maximum cursor shapes kept in the RDP pointer cache (matches typical client minimums).
const POINTER_CACHE_SLOTS: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
struct CachedCursor {
    cache_index: u16,
    width: u16,
    height: u16,
    hot_x: u16,
    hot_y: u16,
    data: Vec<u8>,
    last_used_tick: u64,
}

/// Converts PipeWire `SPA_META_Cursor` updates into cached RDP pointer updates
/// (`RGBAPointer` + `CachedPointer` + `HidePointer`), matching C++ KRdp's `Cursor`.
pub struct CursorCache {
    entries: Vec<CachedCursor>,
    active_index: Option<u16>,
    hidden: bool,
    tick: u64,
}

impl CursorCache {
    pub fn new() -> Self {
        Self {
            entries: Vec::with_capacity(POINTER_CACHE_SLOTS),
            active_index: None,
            hidden: false,
            tick: 0,
        }
    }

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
                    self.entries.len() as u16
                } else {
                    let lru_pos = self
                        .entries
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, e)| e.last_used_tick)
                        .map(|(i, _)| i)
                        .unwrap_or(0);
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

/// Converts a top-down PipeWire cursor bitmap into bottom-up 32-bit BGRA (`[B, G, R, A]`)
/// for RDP `NewPointer`, downscaling cleanly if a high-DPI cursor exceeds 96x96.
pub fn convert_sprite_to_rdp_bgra(sprite: &CursorSprite) -> Option<(u16, u16, u16, u16, Vec<u8>)> {
    let src_w = usize::try_from(sprite.width).ok()?;
    let src_h = usize::try_from(sprite.height).ok()?;
    if src_w == 0 || src_h == 0 || sprite.stride < src_w * 4 {
        return None;
    }
    if sprite.pixels.len() < sprite.stride.saturating_mul(src_h) {
        return None;
    }

    let (dst_w, dst_h) = if src_w > MAX_POINTER_DIM || src_h > MAX_POINTER_DIM {
        let scale =
            (MAX_POINTER_DIM as f64 / src_w as f64).min(MAX_POINTER_DIM as f64 / src_h as f64);
        (
            ((src_w as f64 * scale).round() as usize).clamp(1, MAX_POINTER_DIM),
            ((src_h as f64 * scale).round() as usize).clamp(1, MAX_POINTER_DIM),
        )
    } else {
        (src_w, src_h)
    };

    let hot_x = ((sprite.hot_x.max(0) as usize * dst_w) / src_w).min(dst_w - 1) as u16;
    let hot_y = ((sprite.hot_y.max(0) as usize * dst_h) / src_h).min(dst_h - 1) as u16;

    let is_rgba = sprite.spa_video_format == VideoFormat::RGBA.as_raw()
        || sprite.spa_video_format == VideoFormat::RGBx.as_raw();
    let opaque_alpha = sprite.spa_video_format == VideoFormat::BGRx.as_raw()
        || sprite.spa_video_format == VideoFormat::RGBx.as_raw();

    let mut out = vec![0u8; dst_w * dst_h * 4];

    // RDP 32-bit NewPointer XOR mask is bottom-up BGRA (matches C++ KRdp's vertical flip).
    for dst_y in 0..dst_h {
        let src_y = (dst_y * src_h) / dst_h;
        let flipped_y = dst_h - 1 - dst_y;
        let src_row = &sprite.pixels[src_y * sprite.stride..src_y * sprite.stride + src_w * 4];
        let dst_row = &mut out[flipped_y * dst_w * 4..(flipped_y + 1) * dst_w * 4];

        for dst_x in 0..dst_w {
            let src_x = (dst_x * src_w) / dst_w;
            let sp = src_x * 4;
            let dp = dst_x * 4;

            let (b, g, r, a) = if is_rgba {
                (
                    src_row[sp + 2],
                    src_row[sp + 1],
                    src_row[sp],
                    src_row[sp + 3],
                )
            } else {
                (
                    src_row[sp],
                    src_row[sp + 1],
                    src_row[sp + 2],
                    src_row[sp + 3],
                )
            };
            let a = if opaque_alpha { 255 } else { a };

            dst_row[dp] = b;
            dst_row[dp + 1] = g;
            dst_row[dp + 2] = r;
            dst_row[dp + 3] = a;
        }
    }

    Some((dst_w as u16, dst_h as u16, hot_x, hot_y, out))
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
