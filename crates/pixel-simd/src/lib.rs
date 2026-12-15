// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Runtime-dispatched AVX-512 and AVX2 (with bit-exact scalar fallback) pixel conversion
//! kernels for `ferrdp`.
//!
//! Isolates `x86_64` SIMD intrinsics here so the main `ferrdp` crate remains
//! `#![forbid(unsafe_code)]`.

#![allow(unsafe_code)]

#[cfg(target_arch = "x86_64")]
mod avx2;
#[cfg(target_arch = "x86_64")]
mod avx512;

/// Centered content rectangle inside the destination desktop viewport.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRect {
    /// Left offset in pixels inside the destination frame.
    pub x: usize,
    /// Top offset in pixels inside the destination frame.
    pub y: usize,
    /// Active content width in pixels.
    pub width: usize,
    /// Active content height in pixels.
    pub height: usize,
}

/// Precomputed nearest-neighbor scaling and letterboxing lookup tables supporting
/// branchless interior AVX2 gathering and bit-exact scalar boundary handling.
#[derive(Default)]
pub struct ScaleMap {
    /// Geometry key `(src_w, src_h, dst_w, dst_h, stride, vp_x, vp_y, vp_w, vp_h)`.
    key: (
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
        usize,
    ),
    /// Per-column source byte offset inside a row, or `None` for horizontal black bars.
    x_map: Vec<Option<usize>>,
    /// Per-row source byte offset inside the frame, or `None` for vertical black bars.
    y_map: Vec<Option<usize>>,
    /// First even-aligned destination column guaranteed to be inside active content.
    interior_x_start: usize,
    /// Exclusive end column (`interior_x_start + 8 * k`) processed by AVX2 8-column chunks.
    interior_x_end: usize,
    /// Byte offsets for `interior_x_start..interior_x_end` validated to fit within `src_row_bytes`.
    interior_x_offsets: Vec<usize>,
    /// True when `interior_x_start..interior_x_end` maps 1:1 contiguously starting at source column 0.
    interior_contiguous: bool,
}

impl ScaleMap {
    /// Recomputes lookup tables only when source/destination geometry, stride, or viewport changes.
    pub fn update(
        &mut self,
        src_w: usize,
        src_h: usize,
        dst_w: usize,
        dst_h: usize,
        stride: usize,
        vp: ContentRect,
    ) {
        let key = (
            src_w, src_h, dst_w, dst_h, stride, vp.x, vp.y, vp.width, vp.height,
        );
        if self.key == key {
            return;
        }
        self.key = key;
        self.x_map.clear();
        self.y_map.clear();
        self.interior_x_offsets.clear();
        self.interior_x_start = 0;
        self.interior_x_end = 0;
        self.interior_contiguous = false;

        let x_end = vp.x.saturating_add(vp.width).min(dst_w);
        let y_end = vp.y.saturating_add(vp.height).min(dst_h);

        self.x_map.reserve(dst_w);
        for dst_x in 0..dst_w {
            if dst_x >= vp.x && dst_x < x_end && vp.width > 0 && src_w > 0 {
                let wx = dst_x.saturating_sub(vp.x);
                let src_x = wx.saturating_mul(src_w).checked_div(vp.width).unwrap_or(0);
                self.x_map.push(Some(src_x.saturating_mul(4)));
            } else {
                self.x_map.push(None);
            }
        }

        self.y_map.reserve(dst_h);
        for dst_y in 0..dst_h {
            if dst_y >= vp.y && dst_y < y_end && vp.height > 0 && src_h > 0 {
                let wy = dst_y.saturating_sub(vp.y);
                let src_y = wy.saturating_mul(src_h).checked_div(vp.height).unwrap_or(0);
                self.y_map.push(Some(src_y.saturating_mul(stride)));
            } else {
                self.y_map.push(None);
            }
        }

        let src_row_bytes = src_w.saturating_mul(4);
        let max_valid_offset = src_row_bytes.saturating_sub(4);
        if src_w > 0 && src_row_bytes >= 4 {
            // Align interior SIMD span to even chroma-pair boundaries and 8-column chunks.
            let start = vp.x.saturating_add(1) & !1;
            let raw_end = x_end & !1;
            let span = raw_end.saturating_sub(start);
            let simd_len = span & !7;
            if simd_len >= 8 {
                let end = start.saturating_add(simd_len);
                let mut offsets = Vec::with_capacity(simd_len);
                let mut all_valid = true;
                for col in start..end {
                    let Some(Some(off)) = self.x_map.get(col).copied() else {
                        all_valid = false;
                        break;
                    };
                    if off > max_valid_offset {
                        all_valid = false;
                        break;
                    }
                    offsets.push(off);
                }
                if all_valid && offsets.len() == simd_len {
                    self.interior_x_start = start;
                    self.interior_x_end = end;
                    self.interior_contiguous = start == 0 && vp.x == 0 && vp.width == src_w;
                    self.interior_x_offsets = offsets;
                }
            }
        }
    }
}

/// Returns `true` when the runtime CPU supports AVX2 SIMD acceleration.
#[must_use]
pub fn has_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Returns `true` when the runtime CPU supports AVX-512 (`F`, `BW`, `VL`) and AVX2 acceleration.
#[must_use]
pub fn has_avx512() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx512bw")
            && std::arch::is_x86_feature_detected!("avx512vl")
            && std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

/// Runtime SIMD backend selected for row-pair pixel conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SimdBackend {
    /// Portable scalar fallback.
    Scalar,
    /// 256-bit AVX2 (8 columns per iteration).
    Avx2,
    /// 512-bit AVX-512 (16 columns per iteration, AVX2 for any remaining 8-column chunk).
    Avx512,
}

/// Detects the fastest SIMD backend supported by the current CPU.
fn detect_backend() -> SimdBackend {
    if has_avx512() {
        SimdBackend::Avx512
    } else if has_avx2() {
        SimdBackend::Avx2
    } else {
        SimdBackend::Scalar
    }
}

/// Fuses scaling, letterboxing, and 32-bit BGRA/RGBA conversion directly into full-range
/// (0..=255) BT.709 semi-planar NV12 (`Y` + interleaved `UV`) using AVX-512 or AVX2 when available.
///
/// # Errors
///
/// Returns an error string if the input frame or output NV12 plane slices are too short.
#[allow(clippy::too_many_arguments)]
pub fn convert_scaled_rgba_to_full_range_nv12(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    stride: usize,
    dst_w: usize,
    dst_h: usize,
    is_bgra: bool,
    scale_map: &ScaleMap,
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
) -> Result<(), String> {
    convert_nv12_impl(
        src,
        src_w,
        src_h,
        stride,
        dst_w,
        dst_h,
        is_bgra,
        scale_map,
        y_plane,
        uv_plane,
        detect_backend(),
    )
}

/// Fuses scaling, letterboxing, and 32-bit BGRA/RGBA conversion directly into full-range
/// (0..=255) BT.709 planar I420 (`Y`, `U`, `V`) using AVX-512 or AVX2 when available.
///
/// # Errors
///
/// Returns an error string if the input frame or output I420 plane slices are too short.
#[allow(clippy::too_many_arguments)]
pub fn convert_scaled_rgba_to_full_range_i420(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    stride: usize,
    dst_w: usize,
    dst_h: usize,
    is_bgra: bool,
    scale_map: &ScaleMap,
    y_plane: &mut [u8],
    u_plane: &mut [u8],
    v_plane: &mut [u8],
) -> Result<(), String> {
    convert_i420_impl(
        src,
        src_w,
        src_h,
        stride,
        dst_w,
        dst_h,
        is_bgra,
        scale_map,
        y_plane,
        u_plane,
        v_plane,
        detect_backend(),
    )
}

/// Dispatches one NV12 row pair through AVX-512/AVX2 for the interior span and scalar for edges.
#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_arguments)]
fn convert_row_pair_nv12_simd_dispatch(
    r0: &[u8],
    r1: &[u8],
    scale_map: &ScaleMap,
    dst_w: usize,
    is_bgra: bool,
    y_row0: &mut [u8],
    y_row1: &mut [u8],
    uv_row: &mut [u8],
    backend: SimdBackend,
) {
    let i_start = scale_map.interior_x_start;
    let i_end = scale_map.interior_x_end;
    if i_start > 0
        && let (Some(x_pre), Some(y0_pre), Some(y1_pre), Some(uv_pre)) = (
            scale_map.x_map.get(..i_start),
            y_row0.get_mut(..i_start),
            y_row1.get_mut(..i_start),
            uv_row.get_mut(..i_start),
        )
    {
        convert_row_pair_nv12_scalar(Some(r0), Some(r1), x_pre, is_bgra, y0_pre, y1_pre, uv_pre);
    }
    if let (Some(y0_mid), Some(y1_mid), Some(uv_mid)) = (
        y_row0.get_mut(i_start..i_end),
        y_row1.get_mut(i_start..i_end),
        uv_row.get_mut(i_start..i_end),
    ) {
        let offsets = &scale_map.interior_x_offsets;
        if backend == SimdBackend::Avx512 {
            let avx512_len = offsets.len() & !15;
            if avx512_len >= 16
                && let (Some(off_512), Some(y0_512), Some(y1_512), Some(uv_512)) = (
                    offsets.get(..avx512_len),
                    y0_mid.get_mut(..avx512_len),
                    y1_mid.get_mut(..avx512_len),
                    uv_mid.get_mut(..avx512_len),
                )
            {
                // SAFETY: caller verified AVX-512 support; `ScaleMap::update` validated all
                // offsets in `interior_x_offsets` and output slices match `avx512_len`.
                unsafe {
                    avx512::convert_row_pair_nv12_avx512(
                        r0,
                        r1,
                        off_512,
                        scale_map.interior_contiguous,
                        is_bgra,
                        y0_512,
                        y1_512,
                        uv_512,
                    );
                }
            }
            if avx512_len < offsets.len()
                && let (Some(off_tail), Some(y0_tail), Some(y1_tail), Some(uv_tail)) = (
                    offsets.get(avx512_len..),
                    y0_mid.get_mut(avx512_len..),
                    y1_mid.get_mut(avx512_len..),
                    uv_mid.get_mut(avx512_len..),
                )
            {
                // SAFETY: `has_avx512()` guarantees AVX2 support; `off_tail` contains validated
                // byte offsets into `r0`/`r1` for the remaining 8 columns.
                unsafe {
                    avx2::convert_row_pair_nv12_avx2(
                        r0, r1, off_tail, false, is_bgra, y0_tail, y1_tail, uv_tail,
                    );
                }
            }
        } else {
            // SAFETY: caller verified AVX2 support; `ScaleMap::update` validated all offsets in
            // `interior_x_offsets` are `+ 4 <= src_row_bytes == r0.len()`; output slices match
            // `interior_x_offsets.len()`.
            unsafe {
                avx2::convert_row_pair_nv12_avx2(
                    r0,
                    r1,
                    offsets,
                    scale_map.interior_contiguous,
                    is_bgra,
                    y0_mid,
                    y1_mid,
                    uv_mid,
                );
            }
        }
    }
    if i_end < dst_w
        && let (Some(x_post), Some(y0_post), Some(y1_post), Some(uv_post)) = (
            scale_map.x_map.get(i_end..dst_w),
            y_row0.get_mut(i_end..dst_w),
            y_row1.get_mut(i_end..dst_w),
            uv_row.get_mut(i_end..dst_w),
        )
    {
        convert_row_pair_nv12_scalar(
            Some(r0),
            Some(r1),
            x_post,
            is_bgra,
            y0_post,
            y1_post,
            uv_post,
        );
    }
}

/// Runs AVX-512 (plus optional 8-column AVX2 tail) or AVX2 over a validated I420 interior span.
#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_arguments)]
fn convert_interior_i420_simd(
    r0: &[u8],
    r1: &[u8],
    offsets: &[usize],
    contiguous: bool,
    is_bgra: bool,
    y0_mid: &mut [u8],
    y1_mid: &mut [u8],
    u_mid: &mut [u8],
    v_mid: &mut [u8],
    backend: SimdBackend,
) {
    if backend != SimdBackend::Avx512 {
        // SAFETY: caller verified AVX2 support and validated all offsets and output slice lengths.
        unsafe {
            avx2::convert_row_pair_i420_avx2(
                r0, r1, offsets, contiguous, is_bgra, y0_mid, y1_mid, u_mid, v_mid,
            );
        }
        return;
    }

    let avx512_len = offsets.len() & !15;
    let avx512_chroma = avx512_len / 2;
    if avx512_len >= 16
        && let (Some(off_512), Some(y0_512), Some(y1_512), Some(u_512), Some(v_512)) = (
            offsets.get(..avx512_len),
            y0_mid.get_mut(..avx512_len),
            y1_mid.get_mut(..avx512_len),
            u_mid.get_mut(..avx512_chroma),
            v_mid.get_mut(..avx512_chroma),
        )
    {
        // SAFETY: caller verified AVX-512 support and validated all offsets and slice lengths.
        unsafe {
            avx512::convert_row_pair_i420_avx512(
                r0, r1, off_512, contiguous, is_bgra, y0_512, y1_512, u_512, v_512,
            );
        }
    }
    if avx512_len < offsets.len()
        && let (Some(off_tail), Some(y0_tail), Some(y1_tail), Some(u_tail), Some(v_tail)) = (
            offsets.get(avx512_len..),
            y0_mid.get_mut(avx512_len..),
            y1_mid.get_mut(avx512_len..),
            u_mid.get_mut(avx512_chroma..),
            v_mid.get_mut(avx512_chroma..),
        )
    {
        // SAFETY: `has_avx512()` guarantees AVX2 support; `off_tail` holds validated offsets.
        unsafe {
            avx2::convert_row_pair_i420_avx2(
                r0, r1, off_tail, false, is_bgra, y0_tail, y1_tail, u_tail, v_tail,
            );
        }
    }
}

/// Dispatches one I420 row pair through AVX-512/AVX2 for the interior span and scalar for edges.
#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_arguments)]
fn convert_row_pair_i420_simd_dispatch(
    r0: &[u8],
    r1: &[u8],
    scale_map: &ScaleMap,
    dst_w: usize,
    is_bgra: bool,
    y_row0: &mut [u8],
    y_row1: &mut [u8],
    u_row: &mut [u8],
    v_row: &mut [u8],
    backend: SimdBackend,
) {
    let i_start = scale_map.interior_x_start;
    let i_end = scale_map.interior_x_end;
    let c_start = i_start / 2;
    let c_end = i_end / 2;
    let half_w = dst_w / 2;
    if i_start > 0
        && let (Some(x_pre), Some(y0_pre), Some(y1_pre), Some(u_pre), Some(v_pre)) = (
            scale_map.x_map.get(..i_start),
            y_row0.get_mut(..i_start),
            y_row1.get_mut(..i_start),
            u_row.get_mut(..c_start),
            v_row.get_mut(..c_start),
        )
    {
        convert_row_pair_i420_scalar(
            Some(r0),
            Some(r1),
            x_pre,
            is_bgra,
            y0_pre,
            y1_pre,
            u_pre,
            v_pre,
        );
    }
    if let (Some(y0_mid), Some(y1_mid), Some(u_mid), Some(v_mid)) = (
        y_row0.get_mut(i_start..i_end),
        y_row1.get_mut(i_start..i_end),
        u_row.get_mut(c_start..c_end),
        v_row.get_mut(c_start..c_end),
    ) {
        convert_interior_i420_simd(
            r0,
            r1,
            &scale_map.interior_x_offsets,
            scale_map.interior_contiguous,
            is_bgra,
            y0_mid,
            y1_mid,
            u_mid,
            v_mid,
            backend,
        );
    }
    if i_end < dst_w
        && let (Some(x_post), Some(y0_post), Some(y1_post), Some(u_post), Some(v_post)) = (
            scale_map.x_map.get(i_end..dst_w),
            y_row0.get_mut(i_end..dst_w),
            y_row1.get_mut(i_end..dst_w),
            u_row.get_mut(c_end..half_w),
            v_row.get_mut(c_end..half_w),
        )
    {
        convert_row_pair_i420_scalar(
            Some(r0),
            Some(r1),
            x_post,
            is_bgra,
            y0_post,
            y1_post,
            u_post,
            v_post,
        );
    }
}

/// Internal NV12 converter with explicit `backend` selector for bit-exact testing against scalar.
#[allow(clippy::too_many_arguments)]
fn convert_nv12_impl(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    stride: usize,
    dst_w: usize,
    dst_h: usize,
    is_bgra: bool,
    scale_map: &ScaleMap,
    y_plane: &mut [u8],
    uv_plane: &mut [u8],
    backend: SimdBackend,
) -> Result<(), String> {
    let src_row_bytes = src_w.saturating_mul(4);
    let half_h = dst_h / 2;
    if stride < src_row_bytes
        || src.len() < stride.saturating_mul(src_h)
        || y_plane.len() < dst_w.saturating_mul(dst_h)
        || uv_plane.len() < dst_w.saturating_mul(half_h)
        || scale_map.x_map.len() < dst_w
        || scale_map.y_map.len() < dst_h
    {
        return Err("video frame or NV12 plane shorter than expected dimensions".to_owned());
    }

    let y_pair_len = dst_w.saturating_mul(2);
    let has_interior = backend != SimdBackend::Scalar && !scale_map.interior_x_offsets.is_empty();

    for (((y_offsets, y_pair), uv_row), _) in scale_map
        .y_map
        .as_chunks::<2>()
        .0
        .iter()
        .zip(y_plane.chunks_exact_mut(y_pair_len))
        .zip(uv_plane.chunks_exact_mut(dst_w))
        .zip(0..half_h)
    {
        let src_row0 = y_offsets[0].and_then(|o| src.get(o..o.saturating_add(src_row_bytes)));
        let src_row1 = y_offsets[1].and_then(|o| src.get(o..o.saturating_add(src_row_bytes)));
        if src_row0.is_none() && src_row1.is_none() {
            y_pair.fill(0);
            uv_row.fill(128);
            continue;
        }
        let (y_row0, y_row1) = y_pair.split_at_mut(dst_w);

        #[cfg(target_arch = "x86_64")]
        if has_interior
            && let (Some(r0), Some(r1)) = (src_row0, src_row1)
            && (!scale_map.interior_contiguous
                || r0.len() >= scale_map.interior_x_end.saturating_mul(4))
        {
            convert_row_pair_nv12_simd_dispatch(
                r0, r1, scale_map, dst_w, is_bgra, y_row0, y_row1, uv_row, backend,
            );
            continue;
        }

        let _ = has_interior;
        if let Some(x_full) = scale_map.x_map.get(..dst_w) {
            convert_row_pair_nv12_scalar(
                src_row0, src_row1, x_full, is_bgra, y_row0, y_row1, uv_row,
            );
        }
    }

    Ok(())
}

/// Internal I420 converter with explicit `backend` selector for bit-exact testing against scalar.
#[allow(clippy::too_many_arguments)]
fn convert_i420_impl(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    stride: usize,
    dst_w: usize,
    dst_h: usize,
    is_bgra: bool,
    scale_map: &ScaleMap,
    y_plane: &mut [u8],
    u_plane: &mut [u8],
    v_plane: &mut [u8],
    backend: SimdBackend,
) -> Result<(), String> {
    let src_row_bytes = src_w.saturating_mul(4);
    let half_w = dst_w / 2;
    let half_h = dst_h / 2;
    if stride < src_row_bytes
        || src.len() < stride.saturating_mul(src_h)
        || y_plane.len() < dst_w.saturating_mul(dst_h)
        || u_plane.len() < half_w.saturating_mul(half_h)
        || v_plane.len() < half_w.saturating_mul(half_h)
        || scale_map.x_map.len() < dst_w
        || scale_map.y_map.len() < dst_h
    {
        return Err("video frame or I420 plane shorter than expected dimensions".to_owned());
    }

    let y_pair_len = dst_w.saturating_mul(2);
    let has_interior = backend != SimdBackend::Scalar && !scale_map.interior_x_offsets.is_empty();

    for ((((y_offsets, y_pair), u_row), v_row), _) in scale_map
        .y_map
        .as_chunks::<2>()
        .0
        .iter()
        .zip(y_plane.chunks_exact_mut(y_pair_len))
        .zip(u_plane.chunks_exact_mut(half_w))
        .zip(v_plane.chunks_exact_mut(half_w))
        .zip(0..half_h)
    {
        let src_row0 = y_offsets[0].and_then(|o| src.get(o..o.saturating_add(src_row_bytes)));
        let src_row1 = y_offsets[1].and_then(|o| src.get(o..o.saturating_add(src_row_bytes)));
        if src_row0.is_none() && src_row1.is_none() {
            y_pair.fill(0);
            u_row.fill(128);
            v_row.fill(128);
            continue;
        }
        let (y_row0, y_row1) = y_pair.split_at_mut(dst_w);

        #[cfg(target_arch = "x86_64")]
        if has_interior
            && let (Some(r0), Some(r1)) = (src_row0, src_row1)
            && (!scale_map.interior_contiguous
                || r0.len() >= scale_map.interior_x_end.saturating_mul(4))
        {
            convert_row_pair_i420_simd_dispatch(
                r0, r1, scale_map, dst_w, is_bgra, y_row0, y_row1, u_row, v_row, backend,
            );
            continue;
        }

        let _ = has_interior;
        if let Some(x_full) = scale_map.x_map.get(..dst_w) {
            convert_row_pair_i420_scalar(
                src_row0, src_row1, x_full, is_bgra, y_row0, y_row1, u_row, v_row,
            );
        }
    }

    Ok(())
}

/// Converts one 2x2 pixel block at `x_offsets` into `(y0_pair, y1_pair, [u, v])`.
#[inline]
fn convert_block_2x2_scalar(
    src_row0: Option<&[u8]>,
    src_row1: Option<&[u8]>,
    x_offsets: [Option<usize>; 2],
    is_bgra: bool,
) -> ([u8; 2], [u8; 2], [u8; 2]) {
    if x_offsets[0].is_none() && x_offsets[1].is_none() {
        return ([0, 0], [0, 0], [128, 128]);
    }
    let p00 = sample_row_rgb(src_row0, x_offsets[0], is_bgra);
    let p01 = sample_row_rgb(src_row0, x_offsets[1], is_bgra);
    let p10 = sample_row_rgb(src_row1, x_offsets[0], is_bgra);
    let p11 = sample_row_rgb(src_row1, x_offsets[1], is_bgra);

    (
        [
            rgb_to_y_full_bt709(p00.0, p00.1, p00.2),
            rgb_to_y_full_bt709(p01.0, p01.1, p01.2),
        ],
        [
            rgb_to_y_full_bt709(p10.0, p10.1, p10.2),
            rgb_to_y_full_bt709(p11.0, p11.1, p11.2),
        ],
        rgb_block_to_uv_full_bt709(p00, p01, p10, p11),
    )
}

/// Scalar fallback converting one pair of destination rows into NV12 (`Y0`, `Y1`, interleaved `UV`).
fn convert_row_pair_nv12_scalar(
    src_row0: Option<&[u8]>,
    src_row1: Option<&[u8]>,
    x_map: &[Option<usize>],
    is_bgra: bool,
    y_row0: &mut [u8],
    y_row1: &mut [u8],
    uv_row: &mut [u8],
) {
    for (((&x_offsets, y0_out), y1_out), uv_out) in x_map
        .as_chunks::<2>()
        .0
        .iter()
        .zip(y_row0.as_chunks_mut::<2>().0.iter_mut())
        .zip(y_row1.as_chunks_mut::<2>().0.iter_mut())
        .zip(uv_row.as_chunks_mut::<2>().0.iter_mut())
    {
        let (y0, y1, uv) = convert_block_2x2_scalar(src_row0, src_row1, x_offsets, is_bgra);
        *y0_out = y0;
        *y1_out = y1;
        *uv_out = uv;
    }
}

/// Scalar fallback converting one pair of destination rows into planar I420 (`Y0`, `Y1`, `U`, `V`).
#[allow(clippy::too_many_arguments)]
fn convert_row_pair_i420_scalar(
    src_row0: Option<&[u8]>,
    src_row1: Option<&[u8]>,
    x_map: &[Option<usize>],
    is_bgra: bool,
    y_row0: &mut [u8],
    y_row1: &mut [u8],
    u_row: &mut [u8],
    v_row: &mut [u8],
) {
    for ((((&x_offsets, y0_out), y1_out), u_out), v_out) in x_map
        .as_chunks::<2>()
        .0
        .iter()
        .zip(y_row0.as_chunks_mut::<2>().0.iter_mut())
        .zip(y_row1.as_chunks_mut::<2>().0.iter_mut())
        .zip(u_row.iter_mut())
        .zip(v_row.iter_mut())
    {
        let (y0, y1, [u, v]) = convert_block_2x2_scalar(src_row0, src_row1, x_offsets, is_bgra);
        *y0_out = y0;
        *y1_out = y1;
        *u_out = u;
        *v_out = v;
    }
}

/// Extracts `(r, g, b)` channels as `i32` from a 4-byte BGRA or RGBA pixel.
#[inline]
fn extract_rgb(px: &[u8], is_bgra: bool) -> (i32, i32, i32) {
    let [c0, c1, c2, _] = px else {
        return (0, 0, 0);
    };
    if is_bgra {
        (i32::from(*c2), i32::from(*c1), i32::from(*c0))
    } else {
        (i32::from(*c0), i32::from(*c1), i32::from(*c2))
    }
}

/// Reads one RGB pixel from `src_row` at an optional byte offset (`None` yields black bar RGB).
#[inline]
fn sample_row_rgb(src_row: Option<&[u8]>, x_off: Option<usize>, is_bgra: bool) -> (i32, i32, i32) {
    let (Some(row), Some(off)) = (src_row, x_off) else {
        return (0, 0, 0);
    };
    let Some(px) = row.get(off..off.saturating_add(4)) else {
        return (0, 0, 0);
    };
    extract_rgb(px, is_bgra)
}

/// Computes full-range BT.709 luma `Y` (`0..=255`) from 8-bit RGB channels.
#[inline]
fn rgb_to_y_full_bt709(r: i32, g: i32, b: i32) -> u8 {
    let y = 54i32
        .saturating_mul(r)
        .saturating_add(183i32.saturating_mul(g))
        .saturating_add(19i32.saturating_mul(b))
        .saturating_add(128)
        >> 8;
    u8::try_from(y.clamp(0, 255)).unwrap_or(0)
}

/// Computes averaged full-range BT.709 chroma `[u, v]` (`0..=255`) from a 2x2 block of RGB pixels.
#[inline]
fn rgb_block_to_uv_full_bt709(
    p00: (i32, i32, i32),
    p01: (i32, i32, i32),
    p10: (i32, i32, i32),
    p11: (i32, i32, i32),
) -> [u8; 2] {
    let r_avg = p00
        .0
        .saturating_add(p01.0)
        .saturating_add(p10.0)
        .saturating_add(p11.0)
        .saturating_add(2)
        >> 2;
    let g_avg = p00
        .1
        .saturating_add(p01.1)
        .saturating_add(p10.1)
        .saturating_add(p11.1)
        .saturating_add(2)
        >> 2;
    let b_avg = p00
        .2
        .saturating_add(p01.2)
        .saturating_add(p10.2)
        .saturating_add(p11.2)
        .saturating_add(2)
        >> 2;

    rgb_to_uv_full_bt709(r_avg, g_avg, b_avg)
}

/// Output buffers for MS-RDPEGFX AVC444 v1 dual-stream NV12 encoding.
///
/// The auxiliary chroma stream height MUST be macroblock-aligned (`dst_h.div_ceil(16) * 16`)
/// so the 8-row interleaved `U_odd`/`V_odd` bands fit cleanly even for non-multiple-of-16
/// desktop heights such as `1080` (`aligned_h = 1088`).
pub struct Avc444Nv12Mut<'a> {
    /// Main stream full-range Y plane (`dst_w * dst_h`).
    pub main_y: &'a mut [u8],
    /// Main stream interleaved UV plane (`dst_w * (dst_h / 2)`).
    pub main_uv: &'a mut [u8],
    /// Auxiliary chroma stream Y plane (`dst_w * aux_h`, 8-row interleaved `U_odd`/`V_odd`).
    pub aux_y: &'a mut [u8],
    /// Auxiliary chroma stream interleaved UV plane (`dst_w * (aux_h / 2)`).
    pub aux_uv: &'a mut [u8],
}

/// Output buffers for MS-RDPEGFX AVC444 v1 dual-stream planar I420 encoding.
pub struct Avc444I420Mut<'a> {
    /// Main stream full-range Y plane (`dst_w * dst_h`).
    pub main_y: &'a mut [u8],
    /// Main stream U plane (`(dst_w / 2) * (dst_h / 2)`).
    pub main_u: &'a mut [u8],
    /// Main stream V plane (`(dst_w / 2) * (dst_h / 2)`).
    pub main_v: &'a mut [u8],
    /// Auxiliary chroma stream Y plane (`dst_w * aux_h`).
    pub aux_y: &'a mut [u8],
    /// Auxiliary chroma stream U plane (`(dst_w / 2) * (aux_h / 2)`).
    pub aux_u: &'a mut [u8],
    /// Auxiliary chroma stream V plane (`(dst_w / 2) * (aux_h / 2)`).
    pub aux_v: &'a mut [u8],
}

/// Computes single-pixel full-range BT.709 `[u, v]` (`0..=255`) from 8-bit RGB channels.
#[inline]
fn rgb_to_uv_full_bt709(r: i32, g: i32, b: i32) -> [u8; 2] {
    let u_val = (-29i32)
        .saturating_mul(r)
        .saturating_sub(99i32.saturating_mul(g))
        .saturating_add(128i32.saturating_mul(b))
        .saturating_add(128)
        >> 8;
    let v_val = 128i32
        .saturating_mul(r)
        .saturating_sub(116i32.saturating_mul(g))
        .saturating_sub(12i32.saturating_mul(b))
        .saturating_add(128)
        >> 8;
    [
        u8::try_from(u_val.saturating_add(128).clamp(0, 255)).unwrap_or(128),
        u8::try_from(v_val.saturating_add(128).clamp(0, 255)).unwrap_or(128),
    ]
}

/// Zero-cost chroma plane writer abstracting interleaved NV12 vs planar I420 for AVC444 encoding.
trait Avc444ChromaSink {
    /// Writes one 2x2 block's main-stream `(u_avg, v_avg)` and auxiliary `(u01, v01)` chroma.
    fn write_chroma(&mut self, cy: usize, cx: usize, main_uv: [u8; 2], aux_uv: [u8; 2]);
}

/// Interleaved NV12 chroma writer for [`convert_scaled_rgba_to_avc444_impl`].
struct Avc444Nv12Chroma<'a> {
    /// Main stream interleaved UV plane (`dst_w * (dst_h / 2)`).
    main_uv: &'a mut [u8],
    /// Auxiliary stream interleaved UV plane (`dst_w * (aux_h / 2)`).
    aux_uv: &'a mut [u8],
    /// Destination row stride in bytes (`dst_w`).
    dst_w: usize,
}

impl Avc444ChromaSink for Avc444Nv12Chroma<'_> {
    #[inline]
    fn write_chroma(&mut self, cy: usize, cx: usize, main_uv: [u8; 2], aux_uv: [u8; 2]) {
        let uv_off = cy.saturating_mul(self.dst_w);
        let x0 = cx.saturating_mul(2);
        let x1 = x0.saturating_add(1);
        if let Some(slot) = self.main_uv.get_mut(uv_off.saturating_add(x0)) {
            *slot = main_uv[0];
        }
        if let Some(slot) = self.main_uv.get_mut(uv_off.saturating_add(x1)) {
            *slot = main_uv[1];
        }
        if let Some(slot) = self.aux_uv.get_mut(uv_off.saturating_add(x0)) {
            *slot = aux_uv[0];
        }
        if let Some(slot) = self.aux_uv.get_mut(uv_off.saturating_add(x1)) {
            *slot = aux_uv[1];
        }
    }
}

/// Planar I420 chroma writer for [`convert_scaled_rgba_to_avc444_impl`].
struct Avc444I420Chroma<'a> {
    /// Main stream U plane (`(dst_w / 2) * (dst_h / 2)`).
    main_u: &'a mut [u8],
    /// Main stream V plane (`(dst_w / 2) * (dst_h / 2)`).
    main_v: &'a mut [u8],
    /// Auxiliary stream U plane (`(dst_w / 2) * (aux_h / 2)`).
    aux_u: &'a mut [u8],
    /// Auxiliary stream V plane (`(dst_w / 2) * (aux_h / 2)`).
    aux_v: &'a mut [u8],
    /// Chroma row stride in bytes (`dst_w / 2`).
    half_w: usize,
}

impl Avc444ChromaSink for Avc444I420Chroma<'_> {
    #[inline]
    fn write_chroma(&mut self, cy: usize, cx: usize, main_uv: [u8; 2], aux_uv: [u8; 2]) {
        let c_idx = cy.saturating_mul(self.half_w).saturating_add(cx);
        if let Some(slot) = self.main_u.get_mut(c_idx) {
            *slot = main_uv[0];
        }
        if let Some(slot) = self.main_v.get_mut(c_idx) {
            *slot = main_uv[1];
        }
        if let Some(slot) = self.aux_u.get_mut(c_idx) {
            *slot = aux_uv[0];
        }
        if let Some(slot) = self.aux_v.get_mut(c_idx) {
            *slot = aux_uv[1];
        }
    }
}

/// Shared MS-RDPEGFX 3.3.8.3.2 AVC444 v1 dual-stream full-range BT.709 converter parameterized
/// over the chroma plane layout (`NV12` interleaved vs `I420` planar).
#[allow(clippy::too_many_arguments)]
fn convert_scaled_rgba_to_avc444_impl<C: Avc444ChromaSink>(
    src: &[u8],
    src_w: usize,
    dst_w: usize,
    dst_h: usize,
    is_bgra: bool,
    scale_map: &ScaleMap,
    main_y: &mut [u8],
    aux_y: &mut [u8],
    chroma: &mut C,
) {
    let src_row_bytes = src_w.saturating_mul(4);
    let half_h = dst_h / 2;
    let half_w = dst_w / 2;

    for cy in 0..half_h {
        let y0 = cy.saturating_mul(2);
        let y1 = y0.saturating_add(1);
        let r0 = scale_map
            .y_map
            .get(y0)
            .copied()
            .flatten()
            .and_then(|off| src.get(off..off.saturating_add(src_row_bytes)));
        let r1 = scale_map
            .y_map
            .get(y1)
            .copied()
            .flatten()
            .and_then(|off| src.get(off..off.saturating_add(src_row_bytes)));

        let n = (cy & !7).saturating_add(cy);
        let b4_off = n.saturating_mul(dst_w);
        let b5_off = n.saturating_add(8).saturating_mul(dst_w);
        let y0_off = y0.saturating_mul(dst_w);
        let y1_off = y1.saturating_mul(dst_w);

        for cx in 0..half_w {
            let x0 = cx.saturating_mul(2);
            let x1 = x0.saturating_add(1);
            let xo0 = scale_map.x_map.get(x0).copied().flatten();
            let xo1 = scale_map.x_map.get(x1).copied().flatten();

            let p00 = sample_row_rgb(r0, xo0, is_bgra);
            let p01 = sample_row_rgb(r0, xo1, is_bgra);
            let p10 = sample_row_rgb(r1, xo0, is_bgra);
            let p11 = sample_row_rgb(r1, xo1, is_bgra);

            let y00 = rgb_to_y_full_bt709(p00.0, p00.1, p00.2);
            let y01 = rgb_to_y_full_bt709(p01.0, p01.1, p01.2);
            let y10 = rgb_to_y_full_bt709(p10.0, p10.1, p10.2);
            let y11 = rgb_to_y_full_bt709(p11.0, p11.1, p11.2);

            let [u00, v00] = rgb_to_uv_full_bt709(p00.0, p00.1, p00.2);
            let [u01, v01] = rgb_to_uv_full_bt709(p01.0, p01.1, p01.2);
            let [u10, v10] = rgb_to_uv_full_bt709(p10.0, p10.1, p10.2);
            let [u11, v11] = rgb_to_uv_full_bt709(p11.0, p11.1, p11.2);

            let u_avg = u8::try_from(
                (u16::from(u00)
                    .saturating_add(u16::from(u01))
                    .saturating_add(u16::from(u10))
                    .saturating_add(u16::from(u11)))
                    >> 2,
            )
            .unwrap_or(128);
            let v_avg = u8::try_from(
                (u16::from(v00)
                    .saturating_add(u16::from(v01))
                    .saturating_add(u16::from(v10))
                    .saturating_add(u16::from(v11)))
                    >> 2,
            )
            .unwrap_or(128);

            if let Some(slot) = main_y.get_mut(y0_off.saturating_add(x0)) {
                *slot = y00;
            }
            if let Some(slot) = main_y.get_mut(y0_off.saturating_add(x1)) {
                *slot = y01;
            }
            if let Some(slot) = main_y.get_mut(y1_off.saturating_add(x0)) {
                *slot = y10;
            }
            if let Some(slot) = main_y.get_mut(y1_off.saturating_add(x1)) {
                *slot = y11;
            }
            if let Some(slot) = aux_y.get_mut(b4_off.saturating_add(x0)) {
                *slot = u10;
            }
            if let Some(slot) = aux_y.get_mut(b4_off.saturating_add(x1)) {
                *slot = u11;
            }
            if let Some(slot) = aux_y.get_mut(b5_off.saturating_add(x0)) {
                *slot = v10;
            }
            if let Some(slot) = aux_y.get_mut(b5_off.saturating_add(x1)) {
                *slot = v11;
            }
            chroma.write_chroma(cy, cx, [u_avg, v_avg], [u01, v01]);
        }
    }
}

/// Validates shared AVC444 source and destination dimensions and returns the macroblock-aligned
/// auxiliary stream height (`aux_h`).
fn validate_avc444_frame(
    src: &[u8],
    src_h: usize,
    stride: usize,
    dst_w: usize,
    dst_h: usize,
) -> Result<usize, String> {
    if !dst_w.is_multiple_of(2) || !dst_h.is_multiple_of(2) {
        return Err("AVC444 requires even destination dimensions".to_owned());
    }
    if src_h > 0 && stride.saturating_mul(src_h) > src.len() {
        return Err("source frame shorter than stride * src_h".to_owned());
    }
    Ok(dst_h.div_ceil(16).saturating_mul(16))
}

/// Converts a scaled/letterboxed 32-bit BGRA/RGBA frame directly into MS-RDPEGFX 3.3.8.3.2
/// AVC444 v1 dual-stream full-range BT.709 NV12 planes.
///
/// # Errors
///
/// Returns an error string if the input frame or any output plane buffer is too small.
#[allow(clippy::too_many_arguments)]
pub fn convert_scaled_rgba_to_avc444_nv12(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    stride: usize,
    dst_w: usize,
    dst_h: usize,
    is_bgra: bool,
    scale_map: &ScaleMap,
    out: &mut Avc444Nv12Mut<'_>,
) -> Result<(), String> {
    let aux_h = validate_avc444_frame(src, src_h, stride, dst_w, dst_h)?;
    if out.main_y.len() < dst_w.saturating_mul(dst_h)
        || out.main_uv.len() < dst_w.saturating_mul(dst_h / 2)
        || out.aux_y.len() < dst_w.saturating_mul(aux_h)
        || out.aux_uv.len() < dst_w.saturating_mul(aux_h / 2)
    {
        return Err("AVC444 NV12 output planes too small".to_owned());
    }
    out.aux_y.fill(128);
    out.aux_uv.fill(128);

    let mut chroma = Avc444Nv12Chroma {
        main_uv: out.main_uv,
        aux_uv: out.aux_uv,
        dst_w,
    };
    convert_scaled_rgba_to_avc444_impl(
        src,
        src_w,
        dst_w,
        dst_h,
        is_bgra,
        scale_map,
        out.main_y,
        out.aux_y,
        &mut chroma,
    );
    Ok(())
}

/// Converts a scaled/letterboxed 32-bit BGRA/RGBA frame directly into MS-RDPEGFX 3.3.8.3.2
/// AVC444 v1 dual-stream full-range BT.709 planar I420 planes.
///
/// # Errors
///
/// Returns an error string if the input frame or any output plane buffer is too small.
#[allow(clippy::too_many_arguments)]
pub fn convert_scaled_rgba_to_avc444_i420(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    stride: usize,
    dst_w: usize,
    dst_h: usize,
    is_bgra: bool,
    scale_map: &ScaleMap,
    out: &mut Avc444I420Mut<'_>,
) -> Result<(), String> {
    let aux_h = validate_avc444_frame(src, src_h, stride, dst_w, dst_h)?;
    let half_w = dst_w / 2;
    let half_h = dst_h / 2;
    let aux_half_h = aux_h / 2;
    if out.main_y.len() < dst_w.saturating_mul(dst_h)
        || out.main_u.len() < half_w.saturating_mul(half_h)
        || out.main_v.len() < half_w.saturating_mul(half_h)
        || out.aux_y.len() < dst_w.saturating_mul(aux_h)
        || out.aux_u.len() < half_w.saturating_mul(aux_half_h)
        || out.aux_v.len() < half_w.saturating_mul(aux_half_h)
    {
        return Err("AVC444 I420 output planes too small".to_owned());
    }
    out.aux_y.fill(128);
    out.aux_u.fill(128);
    out.aux_v.fill(128);

    let mut chroma = Avc444I420Chroma {
        main_u: out.main_u,
        main_v: out.main_v,
        aux_u: out.aux_u,
        aux_v: out.aux_v,
        half_w,
    };
    convert_scaled_rgba_to_avc444_impl(
        src,
        src_w,
        dst_w,
        dst_h,
        is_bgra,
        scale_map,
        out.main_y,
        out.aux_y,
        &mut chroma,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    fn make_pattern(w: usize, h: usize) -> Vec<u8> {
        let mut buf = vec![0u8; w.saturating_mul(h).saturating_mul(4)];
        for (idx, px) in buf.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let x = idx.checked_rem(w).unwrap_or(0);
            let y = idx.checked_div(w).unwrap_or(0);
            px[0] = u8::try_from((x.saturating_mul(7).saturating_add(y.saturating_mul(3))) & 0xff)
                .unwrap_or(0);
            px[1] = u8::try_from((x.saturating_mul(13).saturating_add(y.saturating_mul(5))) & 0xff)
                .unwrap_or(0);
            px[2] =
                u8::try_from((x.saturating_mul(19).saturating_add(y.saturating_mul(11))) & 0xff)
                    .unwrap_or(0);
            px[3] = 255;
        }
        buf
    }

    fn assert_case_matches_scalar(
        src_w: usize,
        src_h: usize,
        dst_w: usize,
        dst_h: usize,
        vp: ContentRect,
        is_bgra: bool,
    ) {
        let stride = src_w.saturating_mul(4);
        let src = make_pattern(src_w, src_h);
        let mut map = ScaleMap::default();
        map.update(src_w, src_h, dst_w, dst_h, stride, vp);

        let run_nv12 = |backend: SimdBackend| {
            let mut y = vec![0u8; dst_w.saturating_mul(dst_h)];
            let mut uv = vec![0u8; dst_w.saturating_mul(dst_h / 2)];
            assert!(
                convert_nv12_impl(
                    &src, src_w, src_h, stride, dst_w, dst_h, is_bgra, &map, &mut y, &mut uv,
                    backend,
                )
                .is_ok()
            );
            (y, uv)
        };
        let run_i420 = |backend: SimdBackend| {
            let chroma = (dst_w / 2).saturating_mul(dst_h / 2);
            let mut y = vec![0u8; dst_w.saturating_mul(dst_h)];
            let mut u = vec![0u8; chroma];
            let mut v = vec![0u8; chroma];
            assert!(
                convert_i420_impl(
                    &src, src_w, src_h, stride, dst_w, dst_h, is_bgra, &map, &mut y, &mut u,
                    &mut v, backend,
                )
                .is_ok()
            );
            (y, u, v)
        };

        let (nv12_luma_ref, nv12_chroma_ref) = run_nv12(SimdBackend::Scalar);
        let (i420_luma_ref, i420_blue_ref, i420_red_ref) = run_i420(SimdBackend::Scalar);

        for backend in [
            has_avx2().then_some(SimdBackend::Avx2),
            has_avx512().then_some(SimdBackend::Avx512),
        ]
        .into_iter()
        .flatten()
        {
            let (nv12_luma, nv12_chroma) = run_nv12(backend);
            assert_eq!(nv12_luma, nv12_luma_ref, "NV12 Y mismatch ({backend:?})");
            assert_eq!(
                nv12_chroma, nv12_chroma_ref,
                "NV12 UV mismatch ({backend:?})"
            );

            let (i420_luma, i420_blue, i420_red) = run_i420(backend);
            assert_eq!(i420_luma, i420_luma_ref, "I420 Y mismatch ({backend:?})");
            assert_eq!(i420_blue, i420_blue_ref, "I420 U mismatch ({backend:?})");
            assert_eq!(i420_red, i420_red_ref, "I420 V mismatch ({backend:?})");
        }
    }

    #[test]
    fn simd_matches_scalar_bit_for_bit_across_geometries() {
        let cases = [
            (
                320usize,
                180usize,
                240usize,
                136usize,
                ContentRect {
                    x: 0,
                    y: 0,
                    width: 240,
                    height: 136,
                },
            ),
            (
                128,
                64,
                128,
                64,
                ContentRect {
                    x: 0,
                    y: 0,
                    width: 128,
                    height: 64,
                },
            ),
            (
                // Exercises 16-column AVX-512 chunks + 8-column AVX2 tail (72 = 4*16 + 8).
                72,
                32,
                72,
                32,
                ContentRect {
                    x: 0,
                    y: 0,
                    width: 72,
                    height: 32,
                },
            ),
            (
                45,
                29,
                64,
                40,
                ContentRect {
                    x: 5,
                    y: 3,
                    width: 53,
                    height: 33,
                },
            ),
        ];

        for (src_w, src_h, dst_w, dst_h, vp) in cases {
            for is_bgra in [true, false] {
                assert_case_matches_scalar(src_w, src_h, dst_w, dst_h, vp, is_bgra);
            }
        }
    }

    #[test]
    fn benchmark_1080p_nv12_simd_vs_scalar() {
        let iters = if cfg!(debug_assertions) { 1u32 } else { 30u32 };
        let backend = detect_backend();
        for (label, src_w, src_h) in [
            ("2560x1440->1920x1080", 2560usize, 1440usize),
            ("1920x1080->1920x1080", 1920usize, 1080usize),
        ] {
            let dst_w = 1920usize;
            let dst_h = 1080usize;
            let stride = src_w.saturating_mul(4);
            let src = make_pattern(src_w, src_h);
            let mut map = ScaleMap::default();
            map.update(
                src_w,
                src_h,
                dst_w,
                dst_h,
                stride,
                ContentRect {
                    x: 0,
                    y: 0,
                    width: dst_w,
                    height: dst_h,
                },
            );
            let mut y = vec![0u8; dst_w.saturating_mul(dst_h)];
            let mut uv = vec![0u8; dst_w.saturating_mul(dst_h / 2)];

            let t0 = Instant::now();
            for _ in 0..iters {
                let _ = convert_nv12_impl(
                    &src,
                    src_w,
                    src_h,
                    stride,
                    dst_w,
                    dst_h,
                    true,
                    &map,
                    &mut y,
                    &mut uv,
                    SimdBackend::Scalar,
                );
            }
            let scalar_ms = t0.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

            let t1 = Instant::now();
            for _ in 0..iters {
                let _ = convert_nv12_impl(
                    &src, src_w, src_h, stride, dst_w, dst_h, true, &map, &mut y, &mut uv, backend,
                );
            }
            let simd_ms = t1.elapsed().as_secs_f64() * 1000.0 / f64::from(iters);

            eprintln!(
                "pixel-simd {label} (backend={backend:?}): scalar={scalar_ms:.3} ms/frame, simd={simd_ms:.3} ms/frame ({:.2}x)",
                scalar_ms / simd_ms.max(0.0001),
            );
        }
    }

    #[test]
    fn avc444_reconstructs_full_chroma_for_all_four_subpixels() {
        let w = 32usize;
        let h = 24usize;
        let aux_h = h.div_ceil(16) * 16;
        let stride = w * 4;
        let src = make_pattern(w, h);
        let mut map = ScaleMap::default();
        map.update(
            w,
            h,
            w,
            h,
            stride,
            ContentRect {
                x: 0,
                y: 0,
                width: w,
                height: h,
            },
        );

        let mut main_y = vec![0u8; w * h];
        let mut main_uv = vec![0u8; w * (h / 2)];
        let mut aux_y = vec![0u8; w * aux_h];
        let mut aux_uv = vec![0u8; w * (aux_h / 2)];
        convert_scaled_rgba_to_avc444_nv12(
            &src,
            w,
            h,
            stride,
            w,
            h,
            true,
            &map,
            &mut Avc444Nv12Mut {
                main_y: &mut main_y,
                main_uv: &mut main_uv,
                aux_y: &mut aux_y,
                aux_uv: &mut aux_uv,
            },
        )
        .unwrap();

        for cy in 0..(h / 2) {
            let y0 = cy * 2;
            let y1 = y0 + 1;
            let n = (cy & !7) + cy;
            for cx in 0..(w / 2) {
                let x0 = cx * 2;
                let x1 = x0 + 1;
                let p00 = extract_rgb(&src[y0 * stride + x0 * 4..][..4], true);
                let p01 = extract_rgb(&src[y0 * stride + x1 * 4..][..4], true);
                let p10 = extract_rgb(&src[y1 * stride + x0 * 4..][..4], true);
                let p11 = extract_rgb(&src[y1 * stride + x1 * 4..][..4], true);

                let [u00, v00] = rgb_to_uv_full_bt709(p00.0, p00.1, p00.2);
                let [u01, v01] = rgb_to_uv_full_bt709(p01.0, p01.1, p01.2);
                let [u10, v10] = rgb_to_uv_full_bt709(p10.0, p10.1, p10.2);
                let [u11, v11] = rgb_to_uv_full_bt709(p11.0, p11.1, p11.2);

                assert_eq!(aux_y[n * w + x0], u10);
                assert_eq!(aux_y[n * w + x1], u11);
                assert_eq!(aux_y[(n + 8) * w + x0], v10);
                assert_eq!(aux_y[(n + 8) * w + x1], v11);
                assert_eq!(aux_uv[cy * w + x0], u01);
                assert_eq!(aux_uv[cy * w + x1], v01);

                let u_avg = i32::from(main_uv[cy * w + x0]);
                let v_avg = i32::from(main_uv[cy * w + x1]);
                let blue_chroma =
                    (4 * u_avg - i32::from(u01) - i32::from(u10) - i32::from(u11)).clamp(0, 255);
                let red_chroma =
                    (4 * v_avg - i32::from(v01) - i32::from(v10) - i32::from(v11)).clamp(0, 255);
                assert!((blue_chroma - i32::from(u00)).abs() <= 3);
                assert!((red_chroma - i32::from(v00)).abs() <= 3);
            }
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(48))]

        #[test]
        fn proptest_simd_matches_scalar_across_random_geometries(
            src_half_w in 1usize..=48,
            src_half_h in 1usize..=32,
            dst_half_w in 1usize..=48,
            dst_half_h in 1usize..=32,
            extra_stride in 0usize..=64,
            pad_x_frac in 0usize..=4,
            pad_y_frac in 0usize..=4,
            is_bgra in proptest::prelude::any::<bool>(),
        ) {
            let src_w = src_half_w.saturating_mul(2);
            let src_h = src_half_h.saturating_mul(2);
            let dst_w = dst_half_w.saturating_mul(2);
            let dst_h = dst_half_h.saturating_mul(2);
            let stride = src_w.saturating_mul(4).saturating_add(extra_stride);

            let mut src = vec![0xA5u8; stride.saturating_mul(src_h)];
            for y in 0..src_h {
                for x in 0..src_w {
                    let off = y.saturating_mul(stride).saturating_add(x.saturating_mul(4));
                    src[off] = u8::try_from((x.saturating_mul(37).saturating_add(y.saturating_mul(13))) & 0xFF).unwrap_or(0);
                    src[off.saturating_add(1)] = u8::try_from((x.saturating_mul(17).saturating_add(y.saturating_mul(53))) & 0xFF).unwrap_or(0);
                    src[off.saturating_add(2)] = u8::try_from((x.saturating_mul(71).saturating_add(y.saturating_mul(29))) & 0xFF).unwrap_or(0);
                    src[off.saturating_add(3)] = 255;
                }
            }

            let pad_x = (dst_w / 8).saturating_mul(pad_x_frac).min(dst_w.saturating_sub(2) / 2);
            let pad_y = (dst_h / 8).saturating_mul(pad_y_frac).min(dst_h.saturating_sub(2) / 2);
            let content = ContentRect {
                x: pad_x,
                y: pad_y,
                width: dst_w.saturating_sub(pad_x.saturating_mul(2)).max(2),
                height: dst_h.saturating_sub(pad_y.saturating_mul(2)).max(2),
            };

            let mut map = ScaleMap::default();
            map.update(src_w, src_h, dst_w, dst_h, stride, content);

            let y_len = dst_w.saturating_mul(dst_h);
            let uv_len = dst_w.saturating_mul(dst_h / 2);
            let c_len = (dst_w / 2).saturating_mul(dst_h / 2);

            let mut y_scalar = vec![0u8; y_len];
            let mut uv_scalar = vec![0u8; uv_len];
            convert_nv12_impl(
                &src, src_w, src_h, stride, dst_w, dst_h, is_bgra, &map,
                &mut y_scalar, &mut uv_scalar, SimdBackend::Scalar,
            ).unwrap();

            let mut yi_scalar = vec![0u8; y_len];
            let mut u_scalar = vec![0u8; c_len];
            let mut v_scalar = vec![0u8; c_len];
            convert_i420_impl(
                &src, src_w, src_h, stride, dst_w, dst_h, is_bgra, &map,
                &mut yi_scalar, &mut u_scalar, &mut v_scalar, SimdBackend::Scalar,
            ).unwrap();
            proptest::prop_assert_eq!(&y_scalar, &yi_scalar);

            let detected = detect_backend();
            for backend in [SimdBackend::Avx2, SimdBackend::Avx512] {
                let supported = match backend {
                    SimdBackend::Avx512 => detected == SimdBackend::Avx512,
                    SimdBackend::Avx2 => detected == SimdBackend::Avx2 || detected == SimdBackend::Avx512,
                    SimdBackend::Scalar => true,
                };
                if !supported {
                    continue;
                }
                let mut y_simd = vec![0u8; y_len];
                let mut uv_simd = vec![0u8; uv_len];
                convert_nv12_impl(
                    &src, src_w, src_h, stride, dst_w, dst_h, is_bgra, &map,
                    &mut y_simd, &mut uv_simd, backend,
                ).unwrap();
                proptest::prop_assert_eq!(&y_simd, &y_scalar);
                proptest::prop_assert_eq!(&uv_simd, &uv_scalar);

                let mut yi_simd = vec![0u8; y_len];
                let mut u_simd = vec![0u8; c_len];
                let mut v_simd = vec![0u8; c_len];
                convert_i420_impl(
                    &src, src_w, src_h, stride, dst_w, dst_h, is_bgra, &map,
                    &mut yi_simd, &mut u_simd, &mut v_simd, backend,
                ).unwrap();
                proptest::prop_assert_eq!(&yi_simd, &yi_scalar);
                proptest::prop_assert_eq!(&u_simd, &u_scalar);
                proptest::prop_assert_eq!(&v_simd, &v_scalar);
            }
        }

        #[test]
        fn proptest_avc444_nv12_and_i420_agree_across_random_geometries(
            half_w in 1usize..=32,
            half_h in 1usize..=24,
            extra_stride in 0usize..=32,
            is_bgra in proptest::prelude::any::<bool>(),
        ) {
            let w = half_w.saturating_mul(2);
            let h = half_h.saturating_mul(2);
            let stride = w.saturating_mul(4).saturating_add(extra_stride);
            let aux_h = h.div_ceil(16).saturating_mul(16);
            let mut src = vec![0u8; stride.saturating_mul(h)];
            for (idx, byte) in src.iter_mut().enumerate() {
                *byte = u8::try_from(idx.saturating_mul(31) & 0xFF).unwrap_or(0);
            }
            let mut map = ScaleMap::default();
            map.update(w, h, w, h, stride, ContentRect { x: 0, y: 0, width: w, height: h });

            let mut nv_my = vec![0u8; w.saturating_mul(h)];
            let mut nv_muv = vec![0u8; w.saturating_mul(half_h)];
            let mut nv_ay = vec![0u8; w.saturating_mul(aux_h)];
            let mut nv_auv = vec![0u8; w.saturating_mul(aux_h / 2)];
            convert_scaled_rgba_to_avc444_nv12(
                &src, w, h, stride, w, h, is_bgra, &map,
                &mut Avc444Nv12Mut {
                    main_y: &mut nv_my,
                    main_uv: &mut nv_muv,
                    aux_y: &mut nv_ay,
                    aux_uv: &mut nv_auv,
                },
            ).unwrap();

            let mut i4_my = vec![0u8; w.saturating_mul(h)];
            let mut i4_mu = vec![0u8; half_w.saturating_mul(half_h)];
            let mut i4_mv = vec![0u8; half_w.saturating_mul(half_h)];
            let mut i4_ay = vec![0u8; w.saturating_mul(aux_h)];
            let mut i4_au = vec![0u8; half_w.saturating_mul(aux_h / 2)];
            let mut i4_av = vec![0u8; half_w.saturating_mul(aux_h / 2)];
            convert_scaled_rgba_to_avc444_i420(
                &src, w, h, stride, w, h, is_bgra, &map,
                &mut Avc444I420Mut {
                    main_y: &mut i4_my,
                    main_u: &mut i4_mu,
                    main_v: &mut i4_mv,
                    aux_y: &mut i4_ay,
                    aux_u: &mut i4_au,
                    aux_v: &mut i4_av,
                },
            ).unwrap();

            proptest::prop_assert_eq!(&nv_my, &i4_my);
            proptest::prop_assert_eq!(&nv_ay, &i4_ay);
            for (i, pair) in nv_muv.as_chunks::<2>().0.iter().enumerate() {
                proptest::prop_assert_eq!(pair[0], i4_mu[i]);
                proptest::prop_assert_eq!(pair[1], i4_mv[i]);
            }
            for (i, pair) in nv_auv.as_chunks::<2>().0.iter().enumerate() {
                proptest::prop_assert_eq!(pair[0], i4_au[i]);
                proptest::prop_assert_eq!(pair[1], i4_av[i]);
            }
        }
    }
}
