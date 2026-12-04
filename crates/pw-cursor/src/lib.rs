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

/// Dequeues a `PipeWire` buffer, extracts any mapped video frame slice and any valid
/// `SPA_META_Cursor` update, invokes `f`, and always returns the buffer to `PipeWire`.
pub fn with_dequeued_buffer(
    stream: &Stream,
    f: impl FnOnce(Option<VideoDataRef<'_>>, Option<CursorUpdate>),
) {
    // SAFETY: Called on the PipeWire stream process callback thread.
    let raw = unsafe { stream.dequeue_raw_buffer() };
    if raw.is_null() {
        return;
    }
    let _guard = RawBufferGuard { stream, raw };

    // SAFETY: `raw` is non-null and owned until `_guard` drops.
    let spa_buf = unsafe { (*raw).buffer };
    if spa_buf.is_null() {
        return;
    }

    // SAFETY: `spa_buf` is valid for the lifetime of `_guard`.
    let video = unsafe { extract_video_data(spa_buf) };
    // SAFETY: `spa_buf` is valid for the lifetime of `_guard`.
    let cursor = unsafe { extract_cursor_meta(spa_buf) };

    f(video, cursor);
}

/// Extracts the first mapped video plane slice and stride from a `spa_buffer`.
///
/// # Safety
///
/// `spa_buf` must point to a valid `spa_buffer` owned by a dequeued `pw_buffer`
/// whose mapped memory stays alive for `'a`.
unsafe fn extract_video_data<'a>(spa_buf: *mut spa_sys::spa_buffer) -> Option<VideoDataRef<'a>> {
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
