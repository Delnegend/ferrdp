// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Minimal isolated FFI wrapper to read both video frame data and `SPA_META_Cursor`
//! metadata from a single `pipewire::stream::Stream` buffer, so the main `ferrdp`
//! crate can remain `#![forbid(unsafe_code)]`.

use std::mem::size_of;
use std::slice;

use libspa::pod::{ChoiceValue, Property, PropertyFlags, Value};
use libspa::utils::{Choice, ChoiceEnum, ChoiceFlags, Id, SpaTypes};
use libspa_sys as spa_sys;
use pipewire::stream::Stream;
use pipewire_sys as pw_sys;

/// Raw video plane slice borrowed from a dequeued `PipeWire` buffer.
pub struct VideoDataRef<'a> {
    /// Mapped byte slice covering the active video frame payload.
    pub bytes: &'a [u8],
    /// Row stride in bytes reported by the buffer chunk.
    pub stride: usize,
}

/// Extracted `PipeWire` cursor metadata update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CursorUpdate {
    /// Cursor is currently hidden (empty bitmap or zero offset).
    Hidden,
    /// Updated top-down cursor sprite bitmap and hotspot.
    Sprite(CursorSprite),
}

/// Top-down cursor bitmap extracted from `SPA_META_Cursor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorSprite {
    /// Cursor width in pixels.
    pub width: u32,
    /// Cursor height in pixels.
    pub height: u32,
    /// Horizontal hotspot offset in pixels from the top-left corner.
    pub hot_x: i32,
    /// Vertical hotspot offset in pixels from the top-left corner.
    pub hot_y: i32,
    /// Raw `spa_video_format` identifier describing the pixel layout.
    pub spa_video_format: u32,
    /// Row stride in bytes for `pixels`.
    pub stride: usize,
    /// Top-down pixel data copied from the cursor metadata buffer.
    pub pixels: Vec<u8>,
}

/// Builds a serialized `SPA_PARAM_Meta` pod requesting `SPA_META_Cursor` metadata
/// on `PipeWire` screencast buffers.
///
/// # Errors
///
/// Returns an error string if `libspa` pod serialization fails.
pub fn build_cursor_meta_param() -> Result<Vec<u8>, String> {
    let size_choice = Value::Choice(ChoiceValue::Int(Choice(
        ChoiceFlags::empty(),
        ChoiceEnum::Range {
            default: 65_536,
            min: 64,
            max: 1_048_576,
        },
    )));

    let obj = libspa::pod::Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: libspa::param::ParamType::Meta.as_raw(),
        properties: vec![
            Property {
                key: spa_sys::SPA_PARAM_META_type,
                flags: PropertyFlags::empty(),
                value: Value::Id(Id(spa_sys::SPA_META_Cursor)),
            },
            Property {
                key: spa_sys::SPA_PARAM_META_size,
                flags: PropertyFlags::empty(),
                value: size_choice,
            },
        ],
    };

    libspa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| format!("serializing SPA_PARAM_Meta cursor pod: {e:?}"))
}

/// Builds a serialized `SPA_PARAM_Meta` pod requesting `SPA_META_Header` metadata
/// on `PipeWire` screencast buffers so corrupted frames can be skipped safely.
///
/// # Errors
///
/// Returns an error string if `libspa` pod serialization fails.
pub fn build_header_meta_param() -> Result<Vec<u8>, String> {
    let size = i32::try_from(size_of::<spa_sys::spa_meta_header>())
        .map_err(|_| "spa_meta_header size overflow".to_string())?;
    let obj = libspa::pod::Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: libspa::param::ParamType::Meta.as_raw(),
        properties: vec![
            Property {
                key: spa_sys::SPA_PARAM_META_type,
                flags: PropertyFlags::empty(),
                value: Value::Id(Id(spa_sys::SPA_META_Header)),
            },
            Property {
                key: spa_sys::SPA_PARAM_META_size,
                flags: PropertyFlags::empty(),
                value: Value::Int(size),
            },
        ],
    };

    libspa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| format!("serializing SPA_PARAM_Meta header pod: {e:?}"))
}

/// RAII guard ensuring a dequeued raw `pw_buffer` is always queued back to `PipeWire`.
struct RawBufferGuard<'a> {
    /// Owning `PipeWire` stream.
    stream: &'a Stream,
    /// Non-null raw `pw_buffer` pointer returned by `dequeue_raw_buffer`.
    raw: *mut pw_sys::pw_buffer,
}

impl Drop for RawBufferGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: `raw` was returned by `stream.dequeue_raw_buffer()` and is returned once here.
        unsafe {
            self.stream.queue_raw_buffer(self.raw);
        }
    }
}

/// Drains queued `PipeWire` buffers and invokes `f` with the newest valid video frame and cursor.
///
/// Older skipped video buffers and empty/corrupted buffers are immediately queued back to `PipeWire`.
pub fn with_dequeued_buffer(
    stream: &Stream,
    f: impl FnOnce(Option<VideoDataRef<'_>>, Option<CursorUpdate>),
) {
    let mut latest_video_guard: Option<RawBufferGuard<'_>> = None;
    let mut latest_cursor: Option<CursorUpdate> = None;
    let mut saw_any = false;

    loop {
        // SAFETY: Called on the PipeWire stream process callback thread.
        let raw = unsafe { stream.dequeue_raw_buffer() };
        if raw.is_null() {
            break;
        }
        saw_any = true;
        let guard = RawBufferGuard { stream, raw };

        // SAFETY: `raw` is non-null and owned while `guard` is live.
        let spa_buf = unsafe { (*raw).buffer };
        if spa_buf.is_null() {
            continue;
        }

        // SAFETY: `spa_buf` is valid for the lifetime of `guard`.
        if let Some(cursor) = unsafe { extract_cursor_meta(spa_buf) } {
            latest_cursor = Some(cursor);
        }

        // SAFETY: `spa_buf` is valid for the lifetime of `guard`.
        if unsafe { extract_video_data(spa_buf) }.is_some() {
            // Re-queue any older skipped video buffer before retaining the newer one.
            latest_video_guard = Some(guard);
        }
    }

    if !saw_any {
        return;
    }

    let video = latest_video_guard.as_ref().and_then(|guard| {
        // SAFETY: `guard.raw` is non-null and stays owned until after `f` returns.
        let spa_buf = unsafe { (*guard.raw).buffer };
        if spa_buf.is_null() {
            None
        } else {
            // SAFETY: `spa_buf` is valid for the lifetime of `guard`.
            unsafe { extract_video_data(spa_buf) }
        }
    });

    if video.is_some() || latest_cursor.is_some() {
        f(video, latest_cursor);
    }
}

/// Returns `true` when `spa_buf` carries a `SPA_META_Header` flagged as corrupted.
///
/// # Safety
///
/// `spa_buf` must point to a valid `spa_buffer` owned by a dequeued `pw_buffer`.
unsafe fn is_header_corrupted(spa_buf: *mut spa_sys::spa_buffer) -> bool {
    // SAFETY: Caller guarantees `spa_buf` is valid.
    let (n_metas, metas_ptr) = unsafe { ((*spa_buf).n_metas, (*spa_buf).metas) };
    if n_metas == 0 || metas_ptr.is_null() {
        return false;
    }
    let Ok(n_metas_usize) = usize::try_from(n_metas) else {
        return false;
    };
    // SAFETY: `metas_ptr` points to `n_metas` valid `spa_meta` entries.
    let metas = unsafe { slice::from_raw_parts(metas_ptr, n_metas_usize) };
    let Some(header_meta) = metas
        .iter()
        .find(|m| m.type_ == spa_sys::SPA_META_Header && !m.data.is_null())
    else {
        return false;
    };
    let Ok(meta_size) = usize::try_from(header_meta.size) else {
        return false;
    };
    if meta_size < size_of::<spa_sys::spa_meta_header>() {
        return false;
    }
    // SAFETY: `meta_size >= size_of::<spa_meta_header>()`, using unaligned read.
    let header: spa_sys::spa_meta_header = unsafe {
        header_meta
            .data
            .cast::<spa_sys::spa_meta_header>()
            .read_unaligned()
    };
    (header.flags & spa_sys::SPA_META_HEADER_FLAG_CORRUPTED) != 0
}

/// Returns `true` when `chunk_flags` marks a video payload unusable (corrupted or empty).
#[must_use]
const fn chunk_flags_skip_video(chunk_flags: i32) -> bool {
    let flags = chunk_flags.cast_unsigned();
    (flags & (spa_sys::SPA_CHUNK_FLAG_CORRUPTED | spa_sys::SPA_CHUNK_FLAG_EMPTY)) != 0
}

/// Extracts the first mapped video plane slice and stride from a `spa_buffer`,
/// returning `None` for empty, cursor-only, or corrupted buffers so recycled
/// `PipeWire` pool memory from older frames is never re-encoded.
///
/// # Safety
///
/// `spa_buf` must point to a valid `spa_buffer` owned by a dequeued `pw_buffer`
/// whose mapped memory stays alive for `'a`.
unsafe fn extract_video_data<'a>(spa_buf: *mut spa_sys::spa_buffer) -> Option<VideoDataRef<'a>> {
    // SAFETY: Caller guarantees `spa_buf` is valid.
    if unsafe { is_header_corrupted(spa_buf) } {
        return None;
    }

    // SAFETY: Caller guarantees `spa_buf` is valid.
    let (n_datas, datas) = unsafe { ((*spa_buf).n_datas, (*spa_buf).datas) };
    if n_datas == 0 || datas.is_null() {
        return None;
    }

    // SAFETY: `n_datas >= 1` and `datas` is non-null.
    let first = unsafe { &*datas };
    if first.data.is_null() || first.chunk.is_null() {
        return None;
    }

    // SAFETY: `first.chunk` is non-null and owned by the buffer.
    let chunk = unsafe { &*first.chunk };
    if chunk_flags_skip_video(chunk.flags) {
        return None;
    }
    let offset = usize::try_from(chunk.offset).ok()?;
    let size = usize::try_from(chunk.size).ok()?;
    let maxsize = usize::try_from(first.maxsize).ok()?;
    if size == 0 || maxsize == 0 {
        return None;
    }

    let end = offset.saturating_add(size).min(maxsize);
    if offset >= end {
        return None;
    }

    // SAFETY: `first.data` points to `maxsize` mapped bytes for the lifetime of the buffer.
    let full = unsafe { slice::from_raw_parts(first.data.cast::<u8>(), maxsize) };
    let stride = usize::try_from(chunk.stride).unwrap_or(0);
    let bytes = full.get(offset..end)?;
    Some(VideoDataRef { bytes, stride })
}

/// Extracts a `SPA_META_Cursor` bitmap or hide update from a `spa_buffer`.
///
/// # Safety
///
/// `spa_buf` must point to a valid `spa_buffer` owned by a dequeued `pw_buffer`.
unsafe fn extract_cursor_meta(spa_buf: *mut spa_sys::spa_buffer) -> Option<CursorUpdate> {
    // SAFETY: Caller guarantees `spa_buf` is valid.
    let (n_metas, metas_ptr) = unsafe { ((*spa_buf).n_metas, (*spa_buf).metas) };
    if n_metas == 0 || metas_ptr.is_null() {
        return None;
    }

    let n_metas_usize = usize::try_from(n_metas).ok()?;
    // SAFETY: `metas_ptr` points to `n_metas` valid `spa_meta` entries.
    let metas = unsafe { slice::from_raw_parts(metas_ptr, n_metas_usize) };
    let cursor_meta = metas
        .iter()
        .find(|m| m.type_ == spa_sys::SPA_META_Cursor && !m.data.is_null())?;

    let meta_size = usize::try_from(cursor_meta.size).ok()?;
    if meta_size < size_of::<spa_sys::spa_meta_cursor>() {
        return None;
    }

    // SAFETY: `cursor_meta.data` has at least `meta_size` bytes.
    let meta_bytes = unsafe { slice::from_raw_parts(cursor_meta.data.cast::<u8>(), meta_size) };

    // SAFETY: `meta_size >= size_of::<spa_meta_cursor>()`, using unaligned read.
    let cursor: spa_sys::spa_meta_cursor = unsafe {
        cursor_meta
            .data
            .cast::<spa_sys::spa_meta_cursor>()
            .read_unaligned()
    };

    if cursor.id == 0 {
        return None;
    }

    let bmp_off = usize::try_from(cursor.bitmap_offset).ok()?;
    if bmp_off == 0 {
        // Position-only update; no new bitmap.
        return None;
    }
    if bmp_off < size_of::<spa_sys::spa_meta_cursor>()
        || bmp_off.saturating_add(size_of::<spa_sys::spa_meta_bitmap>()) > meta_bytes.len()
    {
        return None;
    }

    // SAFETY: Bounds checked above; read unaligned `spa_meta_bitmap`.
    let bitmap: spa_sys::spa_meta_bitmap = unsafe {
        meta_bytes
            .as_ptr()
            .add(bmp_off)
            .cast::<spa_sys::spa_meta_bitmap>()
            .read_unaligned()
    };

    if bitmap.size.width == 0 || bitmap.size.height == 0 {
        return Some(CursorUpdate::Hidden);
    }
    if bitmap.format == 0 {
        return None;
    }

    let data_rel_off = usize::try_from(bitmap.offset).ok()?;
    if data_rel_off == 0 {
        return Some(CursorUpdate::Hidden);
    }

    let stride = usize::try_from(bitmap.stride).ok()?;
    let height = usize::try_from(bitmap.size.height).ok()?;
    let width = usize::try_from(bitmap.size.width).ok()?;
    if stride < width.saturating_mul(4) {
        return None;
    }

    let pixel_start = bmp_off.checked_add(data_rel_off)?;
    let pixel_len = stride.checked_mul(height)?;
    let pixel_end = pixel_start.checked_add(pixel_len)?;
    let pixels = meta_bytes.get(pixel_start..pixel_end)?.to_vec();

    Some(CursorUpdate::Sprite(CursorSprite {
        width: bitmap.size.width,
        height: bitmap.size.height,
        hot_x: cursor.hotspot.x,
        hot_y: cursor.hotspot.y,
        spa_video_format: bitmap.format,
        stride,
        pixels,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_empty_and_corrupted_chunk_flags() {
        assert!(!chunk_flags_skip_video(0));
        assert!(chunk_flags_skip_video(
            spa_sys::SPA_CHUNK_FLAG_CORRUPTED.cast_signed()
        ));
        assert!(chunk_flags_skip_video(
            spa_sys::SPA_CHUNK_FLAG_EMPTY.cast_signed()
        ));
    }

    #[test]
    fn builds_cursor_and_header_meta_pods() {
        assert_ne!(build_cursor_meta_param().unwrap().len(), 0);
        assert_ne!(build_header_meta_param().unwrap().len(), 0);
    }

    /// Runs `extract_video_data` on a synthetic `spa_buffer` with the given chunk/header flags.
    fn probe_synthetic_buffer(chunk_flags: i32, header_flags: u32) -> Option<usize> {
        let mut pixels = [0xAAu8; 64];
        let mut chunk = spa_sys::spa_chunk {
            offset: 0,
            size: 64,
            stride: 16,
            flags: chunk_flags,
        };
        let mut data = spa_sys::spa_data {
            type_: 0,
            flags: 0,
            fd: -1,
            mapoffset: 0,
            maxsize: 64,
            data: pixels.as_mut_ptr().cast(),
            chunk: &raw mut chunk,
        };
        let mut header = spa_sys::spa_meta_header {
            flags: header_flags,
            offset: 0,
            pts: 0,
            dts_offset: 0,
            seq: 1,
        };
        let mut meta = spa_sys::spa_meta {
            type_: spa_sys::SPA_META_Header,
            size: u32::try_from(size_of::<spa_sys::spa_meta_header>()).unwrap(),
            data: (&raw mut header).cast(),
        };
        let mut spa_buf = spa_sys::spa_buffer {
            n_metas: 1,
            n_datas: 1,
            metas: &raw mut meta,
            datas: &raw mut data,
        };
        // SAFETY: all pointers reference live stack variables for the duration of this call.
        unsafe { extract_video_data(&raw mut spa_buf) }.map(|v| v.bytes.len())
    }

    #[test]
    fn rejects_corrupted_header_and_empty_chunk_buffers() {
        assert_eq!(probe_synthetic_buffer(0, 0), Some(64));
        assert_eq!(
            probe_synthetic_buffer(spa_sys::SPA_CHUNK_FLAG_EMPTY.cast_signed(), 0),
            None
        );
        assert_eq!(
            probe_synthetic_buffer(0, spa_sys::SPA_META_HEADER_FLAG_CORRUPTED),
            None
        );
    }
}
