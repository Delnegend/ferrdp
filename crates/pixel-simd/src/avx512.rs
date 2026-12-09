// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! AVX-512 kernels for fused 16-column BGRA/RGBA scaling and full-range BT.709 conversion
//! to semi-planar NV12 and planar I420.
//!
//! Every lane uses the exact same integer arithmetic as the scalar and AVX2 implementations,
//! so AVX-512 output is bit-for-bit identical to scalar output.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{
    __m128i, __m512i, _mm_cvtsi128_si64, _mm_setr_epi8, _mm_shuffle_epi8, _mm_storeu_si128,
    _mm512_add_epi32, _mm512_and_si512, _mm512_cvtepi32_epi8, _mm512_loadu_si512,
    _mm512_mask_blend_epi32, _mm512_max_epi32, _mm512_min_epi32, _mm512_mullo_epi32,
    _mm512_set1_epi32, _mm512_setr_epi32, _mm512_shuffle_epi32, _mm512_srai_epi32,
    _mm512_srli_epi32, _mm512_sub_epi32,
};
use std::ptr::{copy_nonoverlapping, read_unaligned};

/// Gathers 16 arbitrary 32-bit pixels from `row_ptr` using 16 direct unaligned loads.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl")]
#[inline]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn gather_16_pixels(row_ptr: *const u8, off_ptr: *const usize) -> __m512i {
    // SAFETY: caller guarantees `off_ptr[0..16]` are valid byte offsets within `row_ptr`.
    unsafe {
        let p0 = read_unaligned(row_ptr.add(*off_ptr).cast::<i32>());
        let p1 = read_unaligned(row_ptr.add(*off_ptr.add(1)).cast::<i32>());
        let p2 = read_unaligned(row_ptr.add(*off_ptr.add(2)).cast::<i32>());
        let p3 = read_unaligned(row_ptr.add(*off_ptr.add(3)).cast::<i32>());
        let p4 = read_unaligned(row_ptr.add(*off_ptr.add(4)).cast::<i32>());
        let p5 = read_unaligned(row_ptr.add(*off_ptr.add(5)).cast::<i32>());
        let p6 = read_unaligned(row_ptr.add(*off_ptr.add(6)).cast::<i32>());
        let p7 = read_unaligned(row_ptr.add(*off_ptr.add(7)).cast::<i32>());
        let p8 = read_unaligned(row_ptr.add(*off_ptr.add(8)).cast::<i32>());
        let p9 = read_unaligned(row_ptr.add(*off_ptr.add(9)).cast::<i32>());
        let p10 = read_unaligned(row_ptr.add(*off_ptr.add(10)).cast::<i32>());
        let p11 = read_unaligned(row_ptr.add(*off_ptr.add(11)).cast::<i32>());
        let p12 = read_unaligned(row_ptr.add(*off_ptr.add(12)).cast::<i32>());
        let p13 = read_unaligned(row_ptr.add(*off_ptr.add(13)).cast::<i32>());
        let p14 = read_unaligned(row_ptr.add(*off_ptr.add(14)).cast::<i32>());
        let p15 = read_unaligned(row_ptr.add(*off_ptr.add(15)).cast::<i32>());
        _mm512_setr_epi32(
            p0, p1, p2, p3, p4, p5, p6, p7, p8, p9, p10, p11, p12, p13, p14, p15,
        )
    }
}

/// Packs even `i32` lanes `[0, 2, 4, 6, 8, 10, 12, 14]` in `0..=255` from `v` into 8
/// contiguous `u8` bytes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl")]
#[inline]
unsafe fn pack_even_8_i32_to_u8(v: __m512i) -> [u8; 8] {
    let packed = _mm512_cvtepi32_epi8(v);
    let even_idx = _mm_setr_epi8(0, 2, 4, 6, 8, 10, 12, 14, -1, -1, -1, -1, -1, -1, -1, -1);
    let evens = _mm_shuffle_epi8(packed, even_idx);
    _mm_cvtsi128_si64(evens).to_ne_bytes()
}

/// Extracts `(r, g, b)` as 16x `i32` (`0..=255`) from 16 packed 32-bit BGRA or RGBA pixels.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl")]
#[inline]
unsafe fn split_rgb_16(px: __m512i, is_bgra: bool) -> (__m512i, __m512i, __m512i) {
    let mask = _mm512_set1_epi32(0xff);
    let c0 = _mm512_and_si512(px, mask);
    let c1 = _mm512_and_si512(_mm512_srli_epi32::<8>(px), mask);
    let c2 = _mm512_and_si512(_mm512_srli_epi32::<16>(px), mask);
    if is_bgra { (c2, c1, c0) } else { (c0, c1, c2) }
}

/// Computes 16 full-range BT.709 luma values (`0..=255`) as 16x `i32`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl")]
#[inline]
unsafe fn rgb_to_y_16(r: __m512i, g: __m512i, b: __m512i) -> __m512i {
    let c54 = _mm512_set1_epi32(54);
    let c183 = _mm512_set1_epi32(183);
    let c19 = _mm512_set1_epi32(19);
    let c128 = _mm512_set1_epi32(128);
    let zero = _mm512_set1_epi32(0);
    let c255 = _mm512_set1_epi32(255);

    let sum = _mm512_add_epi32(
        _mm512_add_epi32(_mm512_mullo_epi32(r, c54), _mm512_mullo_epi32(g, c183)),
        _mm512_add_epi32(_mm512_mullo_epi32(b, c19), c128),
    );
    let y = _mm512_srai_epi32::<8>(sum);
    _mm512_max_epi32(zero, _mm512_min_epi32(c255, y))
}

/// Computes 8 averaged 2x2 full-range BT.709 `(u, v)` vectors where both lanes `2k` and `2k+1`
/// hold the `k`-th 2x2 block's chroma value in `0..=255`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl")]
#[inline]
unsafe fn rgb_2x2_to_uv_8(
    r0: __m512i,
    g0: __m512i,
    b0: __m512i,
    r1: __m512i,
    g1: __m512i,
    b1: __m512i,
) -> (__m512i, __m512i) {
    let c2 = _mm512_set1_epi32(2);
    let c128 = _mm512_set1_epi32(128);
    let zero = _mm512_set1_epi32(0);
    let c255 = _mm512_set1_epi32(255);

    let r_v = _mm512_add_epi32(r0, r1);
    let g_v = _mm512_add_epi32(g0, g1);
    let b_v = _mm512_add_epi32(b0, b1);

    let r_avg = _mm512_srai_epi32::<2>(_mm512_add_epi32(
        _mm512_add_epi32(r_v, _mm512_shuffle_epi32::<0xB1>(r_v)),
        c2,
    ));
    let g_avg = _mm512_srai_epi32::<2>(_mm512_add_epi32(
        _mm512_add_epi32(g_v, _mm512_shuffle_epi32::<0xB1>(g_v)),
        c2,
    ));
    let b_avg = _mm512_srai_epi32::<2>(_mm512_add_epi32(
        _mm512_add_epi32(b_v, _mm512_shuffle_epi32::<0xB1>(b_v)),
        c2,
    ));

    let u_raw = _mm512_add_epi32(
        _mm512_sub_epi32(
            _mm512_mullo_epi32(r_avg, _mm512_set1_epi32(-29)),
            _mm512_mullo_epi32(g_avg, _mm512_set1_epi32(99)),
        ),
        _mm512_add_epi32(_mm512_mullo_epi32(b_avg, c128), c128),
    );
    let v_raw = _mm512_add_epi32(
        _mm512_sub_epi32(
            _mm512_sub_epi32(
                _mm512_mullo_epi32(r_avg, c128),
                _mm512_mullo_epi32(g_avg, _mm512_set1_epi32(116)),
            ),
            _mm512_mullo_epi32(b_avg, _mm512_set1_epi32(12)),
        ),
        c128,
    );

    let u = _mm512_add_epi32(_mm512_srai_epi32::<8>(u_raw), c128);
    let v = _mm512_add_epi32(_mm512_srai_epi32::<8>(v_raw), c128);

    (
        _mm512_max_epi32(zero, _mm512_min_epi32(c255, u)),
        _mm512_max_epi32(zero, _mm512_min_epi32(c255, v)),
    )
}

/// Converts `count_16` chunks of 16 columns (32 pixels across two rows) into NV12 (`Y0`, `Y1`,
/// interleaved `UV`) using AVX-512 gather (scaled) or unaligned 512-bit loads (1:1 contiguous).
///
/// # Safety
///
/// Caller must ensure:
/// - AVX-512 (`avx512f`, `avx512bw`, `avx512vl`) is supported on the current CPU.
/// - Every offset `off` in `x_offsets[..count_16 * 16]` satisfies `off + 4 <= src_row.len()`.
/// - `y0_out.len() >= count_16 * 16`, `y1_out.len() >= count_16 * 16`, `uv_out.len() >= count_16 * 16`.
/// - When `contiguous` is true, `src_row0.len() >= count_16 * 64` and `src_row1.len() >= count_16 * 64`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl")]
#[allow(clippy::too_many_arguments, clippy::cast_ptr_alignment)]
pub unsafe fn convert_row_pair_nv12_avx512(
    src_row0: &[u8],
    src_row1: &[u8],
    x_offsets: &[usize],
    contiguous: bool,
    is_bgra: bool,
    y0_out: &mut [u8],
    y1_out: &mut [u8],
    uv_out: &mut [u8],
) {
    let chunks = x_offsets.len() / 16;
    let base0 = src_row0.as_ptr();
    let base1 = src_row1.as_ptr();
    let off_ptr = x_offsets.as_ptr();
    let y0_ptr = y0_out.as_mut_ptr();
    let y1_ptr = y1_out.as_mut_ptr();
    let uv_ptr = uv_out.as_mut_ptr();

    for idx in 0..chunks {
        let col = idx.saturating_mul(16);
        // SAFETY: caller guarantees bounds for all `chunks * 16` columns and offsets.
        let (px0, px1) = if contiguous {
            let byte_off = col.saturating_mul(4);
            unsafe {
                (
                    _mm512_loadu_si512(base0.add(byte_off).cast()),
                    _mm512_loadu_si512(base1.add(byte_off).cast()),
                )
            }
        } else {
            unsafe {
                let col_off = off_ptr.add(col);
                (
                    gather_16_pixels(base0, col_off),
                    gather_16_pixels(base1, col_off),
                )
            }
        };

        // SAFETY: AVX-512 target features are active and output buffers hold `chunks * 16` bytes.
        unsafe {
            let (r0, g0, b0) = split_rgb_16(px0, is_bgra);
            let (r1, g1, b1) = split_rgb_16(px1, is_bgra);

            let y0_packed = _mm512_cvtepi32_epi8(rgb_to_y_16(r0, g0, b0));
            let y1_packed = _mm512_cvtepi32_epi8(rgb_to_y_16(r1, g1, b1));

            let (u_vec, v_vec) = rgb_2x2_to_uv_8(r0, g0, b0, r1, g1, b1);
            let uv_interleaved = _mm512_mask_blend_epi32(0xAAAA, u_vec, v_vec);
            let uv_packed = _mm512_cvtepi32_epi8(uv_interleaved);

            _mm_storeu_si128(y0_ptr.add(col).cast::<__m128i>(), y0_packed);
            _mm_storeu_si128(y1_ptr.add(col).cast::<__m128i>(), y1_packed);
            _mm_storeu_si128(uv_ptr.add(col).cast::<__m128i>(), uv_packed);
        }
    }
}

/// Converts `count_16` chunks of 16 columns (32 pixels across two rows) into planar I420
/// (`Y0`, `Y1`, `U`, `V`) using AVX-512 gather (scaled) or unaligned 512-bit loads (1:1 contiguous).
///
/// # Safety
///
/// Same preconditions as [`convert_row_pair_nv12_avx512`], with `u_out.len() >= count_16 * 8`
/// and `v_out.len() >= count_16 * 8`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw,avx512vl")]
#[allow(clippy::too_many_arguments, clippy::cast_ptr_alignment)]
pub unsafe fn convert_row_pair_i420_avx512(
    src_row0: &[u8],
    src_row1: &[u8],
    x_offsets: &[usize],
    contiguous: bool,
    is_bgra: bool,
    y0_out: &mut [u8],
    y1_out: &mut [u8],
    u_out: &mut [u8],
    v_out: &mut [u8],
) {
    let chunks = x_offsets.len() / 16;
    let base0 = src_row0.as_ptr();
    let base1 = src_row1.as_ptr();
    let off_ptr = x_offsets.as_ptr();
    let y0_ptr = y0_out.as_mut_ptr();
    let y1_ptr = y1_out.as_mut_ptr();
    let u_ptr = u_out.as_mut_ptr();
    let v_ptr = v_out.as_mut_ptr();

    for idx in 0..chunks {
        let col = idx.saturating_mul(16);
        let chroma_col = idx.saturating_mul(8);
        // SAFETY: caller guarantees bounds for all `chunks * 16` columns and offsets.
        let (px0, px1) = if contiguous {
            let byte_off = col.saturating_mul(4);
            unsafe {
                (
                    _mm512_loadu_si512(base0.add(byte_off).cast()),
                    _mm512_loadu_si512(base1.add(byte_off).cast()),
                )
            }
        } else {
            unsafe {
                let col_off = off_ptr.add(col);
                (
                    gather_16_pixels(base0, col_off),
                    gather_16_pixels(base1, col_off),
                )
            }
        };

        // SAFETY: AVX-512 target features are active and output buffers hold `chunks * 16` (luma)
        // and `chunks * 8` (chroma) bytes.
        unsafe {
            let (r0, g0, b0) = split_rgb_16(px0, is_bgra);
            let (r1, g1, b1) = split_rgb_16(px1, is_bgra);

            let y0_packed = _mm512_cvtepi32_epi8(rgb_to_y_16(r0, g0, b0));
            let y1_packed = _mm512_cvtepi32_epi8(rgb_to_y_16(r1, g1, b1));

            let (u_vec, v_vec) = rgb_2x2_to_uv_8(r0, g0, b0, r1, g1, b1);
            let u_bytes = pack_even_8_i32_to_u8(u_vec);
            let v_bytes = pack_even_8_i32_to_u8(v_vec);

            _mm_storeu_si128(y0_ptr.add(col).cast::<__m128i>(), y0_packed);
            _mm_storeu_si128(y1_ptr.add(col).cast::<__m128i>(), y1_packed);
            copy_nonoverlapping(u_bytes.as_ptr(), u_ptr.add(chroma_col), 8);
            copy_nonoverlapping(v_bytes.as_ptr(), v_ptr.add(chroma_col), 8);
        }
    }
}
