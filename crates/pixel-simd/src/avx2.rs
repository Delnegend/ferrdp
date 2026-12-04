// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! AVX2 kernels for fused 8-column BGRA/RGBA scaling and full-range BT.709 conversion
//! to semi-planar NV12 and planar I420.
//!
//! Every lane uses the exact same integer arithmetic as the scalar implementation, so
//! AVX2 output is bit-for-bit identical to scalar output.

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{
    __m256i, _mm_cvtsi128_si32, _mm_cvtsi128_si64, _mm_packus_epi16, _mm_packus_epi32,
    _mm256_add_epi32, _mm256_and_si256, _mm256_blend_epi32, _mm256_castsi256_si128,
    _mm256_loadu_si256, _mm256_max_epi32, _mm256_min_epi32, _mm256_mullo_epi32,
    _mm256_packus_epi32, _mm256_permute4x64_epi64, _mm256_set1_epi32, _mm256_setr_epi32,
    _mm256_shuffle_epi32, _mm256_srai_epi32, _mm256_srli_epi32, _mm256_sub_epi32,
};
use std::ptr::{copy_nonoverlapping, read_unaligned};

/// Gathers 8 arbitrary 32-bit pixels from `row_ptr` using 8 direct unaligned loads.
///
/// Direct loads outperform hardware `vpgatherdd` on AMD Zen 4/5 and modern Intel CPUs
/// (where `vpgatherdd` is microcoded and affected by Gather Data Sampling mitigations).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
#[allow(clippy::cast_ptr_alignment)]
unsafe fn gather_8_pixels(row_ptr: *const u8, off_ptr: *const usize) -> __m256i {
    // SAFETY: caller guarantees `off_ptr[0..8]` are valid byte offsets within `row_ptr`.
    unsafe {
        let p0 = read_unaligned(row_ptr.add(*off_ptr).cast::<i32>());
        let p1 = read_unaligned(row_ptr.add(*off_ptr.add(1)).cast::<i32>());
        let p2 = read_unaligned(row_ptr.add(*off_ptr.add(2)).cast::<i32>());
        let p3 = read_unaligned(row_ptr.add(*off_ptr.add(3)).cast::<i32>());
        let p4 = read_unaligned(row_ptr.add(*off_ptr.add(4)).cast::<i32>());
        let p5 = read_unaligned(row_ptr.add(*off_ptr.add(5)).cast::<i32>());
        let p6 = read_unaligned(row_ptr.add(*off_ptr.add(6)).cast::<i32>());
        let p7 = read_unaligned(row_ptr.add(*off_ptr.add(7)).cast::<i32>());
        _mm256_setr_epi32(p0, p1, p2, p3, p4, p5, p6, p7)
    }
}

/// Packs 8 `i32` values in `0..=255` from `v` into 8 contiguous `u8` bytes in lane order.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn pack_8_i32_to_u8(v: __m256i) -> [u8; 8] {
    let p16 = _mm256_packus_epi32(v, v);
    let ordered = _mm256_permute4x64_epi64::<0xD8>(p16);
    let lo = _mm256_castsi256_si128(ordered);
    let p8 = _mm_packus_epi16(lo, lo);
    _mm_cvtsi128_si64(p8).to_ne_bytes()
}

/// Packs even `i32` lanes `[0, 2, 4, 6]` in `0..=255` from `v` into 4 contiguous `u8` bytes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn pack_even_4_i32_to_u8(v: __m256i) -> [u8; 4] {
    let evens = _mm256_shuffle_epi32::<0x88>(v);
    let ordered = _mm256_permute4x64_epi64::<0xD8>(evens);
    let lo = _mm256_castsi256_si128(ordered);
    let p16 = _mm_packus_epi32(lo, lo);
    let p8 = _mm_packus_epi16(p16, p16);
    _mm_cvtsi128_si32(p8).to_ne_bytes()
}

/// Extracts `(r, g, b)` as 8x `i32` (`0..=255`) from 8 packed 32-bit BGRA or RGBA pixels.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn split_rgb_8(px: __m256i, is_bgra: bool) -> (__m256i, __m256i, __m256i) {
    let mask = _mm256_set1_epi32(0xff);
    let c0 = _mm256_and_si256(px, mask);
    let c1 = _mm256_and_si256(_mm256_srli_epi32::<8>(px), mask);
    let c2 = _mm256_and_si256(_mm256_srli_epi32::<16>(px), mask);
    if is_bgra { (c2, c1, c0) } else { (c0, c1, c2) }
}

/// Computes 8 full-range BT.709 luma values (`0..=255`) as 8x `i32`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn rgb_to_y_8(r: __m256i, g: __m256i, b: __m256i) -> __m256i {
    let c54 = _mm256_set1_epi32(54);
    let c183 = _mm256_set1_epi32(183);
    let c19 = _mm256_set1_epi32(19);
    let c128 = _mm256_set1_epi32(128);
    let zero = _mm256_set1_epi32(0);
    let c255 = _mm256_set1_epi32(255);

    let sum = _mm256_add_epi32(
        _mm256_add_epi32(_mm256_mullo_epi32(r, c54), _mm256_mullo_epi32(g, c183)),
        _mm256_add_epi32(_mm256_mullo_epi32(b, c19), c128),
    );
    let y = _mm256_srai_epi32::<8>(sum);
    _mm256_max_epi32(zero, _mm256_min_epi32(c255, y))
}

/// Computes 4 averaged 2x2 full-range BT.709 `(u, v)` vectors where both lanes `2k` and `2k+1`
/// hold the `k`-th 2x2 block's chroma value in `0..=255`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn rgb_2x2_to_uv_4(
    r0: __m256i,
    g0: __m256i,
    b0: __m256i,
    r1: __m256i,
    g1: __m256i,
    b1: __m256i,
) -> (__m256i, __m256i) {
    let c2 = _mm256_set1_epi32(2);
    let c128 = _mm256_set1_epi32(128);
    let zero = _mm256_set1_epi32(0);
    let c255 = _mm256_set1_epi32(255);

    let r_v = _mm256_add_epi32(r0, r1);
    let g_v = _mm256_add_epi32(g0, g1);
    let b_v = _mm256_add_epi32(b0, b1);

    let r_avg = _mm256_srai_epi32::<2>(_mm256_add_epi32(
        _mm256_add_epi32(r_v, _mm256_shuffle_epi32::<0xB1>(r_v)),
        c2,
    ));
    let g_avg = _mm256_srai_epi32::<2>(_mm256_add_epi32(
        _mm256_add_epi32(g_v, _mm256_shuffle_epi32::<0xB1>(g_v)),
        c2,
    ));
    let b_avg = _mm256_srai_epi32::<2>(_mm256_add_epi32(
        _mm256_add_epi32(b_v, _mm256_shuffle_epi32::<0xB1>(b_v)),
        c2,
    ));

    let u_raw = _mm256_add_epi32(
        _mm256_sub_epi32(
            _mm256_mullo_epi32(r_avg, _mm256_set1_epi32(-29)),
            _mm256_mullo_epi32(g_avg, _mm256_set1_epi32(99)),
        ),
        _mm256_add_epi32(_mm256_mullo_epi32(b_avg, c128), c128),
    );
    let v_raw = _mm256_add_epi32(
        _mm256_sub_epi32(
            _mm256_sub_epi32(
                _mm256_mullo_epi32(r_avg, c128),
                _mm256_mullo_epi32(g_avg, _mm256_set1_epi32(116)),
            ),
            _mm256_mullo_epi32(b_avg, _mm256_set1_epi32(12)),
        ),
        c128,
    );

    let u = _mm256_add_epi32(_mm256_srai_epi32::<8>(u_raw), c128);
    let v = _mm256_add_epi32(_mm256_srai_epi32::<8>(v_raw), c128);

    (
        _mm256_max_epi32(zero, _mm256_min_epi32(c255, u)),
        _mm256_max_epi32(zero, _mm256_min_epi32(c255, v)),
    )
}

/// Converts `count_8` chunks of 8 columns (16 pixels across two rows) into NV12 (`Y0`, `Y1`,
/// interleaved `UV`) using AVX2 gather (scaled) or unaligned loads (1:1 contiguous).
///
/// # Safety
///
/// Caller must ensure:
/// - AVX2 is supported on the current CPU.
/// - Every offset `off` in `x_offsets` satisfies `off >= 0` and `(off as usize) + 4 <= src_row.len()`.
/// - `y0_out.len() >= count_8 * 8`, `y1_out.len() >= count_8 * 8`, `uv_out.len() >= count_8 * 8`.
/// - When `contiguous` is true, `src_row0.len() >= count_8 * 32` and `src_row1.len() >= count_8 * 32`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments, clippy::cast_ptr_alignment)]
pub unsafe fn convert_row_pair_nv12_avx2(
    src_row0: &[u8],
    src_row1: &[u8],
    x_offsets: &[usize],
    contiguous: bool,
    is_bgra: bool,
    y0_out: &mut [u8],
    y1_out: &mut [u8],
    uv_out: &mut [u8],
) {
    let chunks = x_offsets.len() / 8;
    let base0 = src_row0.as_ptr();
    let base1 = src_row1.as_ptr();
    let off_ptr = x_offsets.as_ptr();
    let y0_ptr = y0_out.as_mut_ptr();
    let y1_ptr = y1_out.as_mut_ptr();
    let uv_ptr = uv_out.as_mut_ptr();

    for idx in 0..chunks {
        let col = idx.saturating_mul(8);
        // SAFETY: caller guarantees bounds for all `chunks * 8` columns and offsets.
        let (px0, px1) = if contiguous {
            let byte_off = col.saturating_mul(4);
            unsafe {
                (
                    _mm256_loadu_si256(base0.add(byte_off).cast::<__m256i>()),
                    _mm256_loadu_si256(base1.add(byte_off).cast::<__m256i>()),
                )
            }
        } else {
            unsafe {
                let col_off = off_ptr.add(col);
                (
                    gather_8_pixels(base0, col_off),
                    gather_8_pixels(base1, col_off),
                )
            }
        };

        // SAFETY: AVX2 target feature is active for this function.
        unsafe {
            let (r0, g0, b0) = split_rgb_8(px0, is_bgra);
            let (r1, g1, b1) = split_rgb_8(px1, is_bgra);

            let y0_bytes = pack_8_i32_to_u8(rgb_to_y_8(r0, g0, b0));
            let y1_bytes = pack_8_i32_to_u8(rgb_to_y_8(r1, g1, b1));

            let (u_vec, v_vec) = rgb_2x2_to_uv_4(r0, g0, b0, r1, g1, b1);
            let uv_interleaved = _mm256_blend_epi32::<0xAA>(u_vec, v_vec);
            let uv_bytes = pack_8_i32_to_u8(uv_interleaved);

            copy_nonoverlapping(y0_bytes.as_ptr(), y0_ptr.add(col), 8);
            copy_nonoverlapping(y1_bytes.as_ptr(), y1_ptr.add(col), 8);
            copy_nonoverlapping(uv_bytes.as_ptr(), uv_ptr.add(col), 8);
        }
    }
}

/// Converts `count_8` chunks of 8 columns (16 pixels across two rows) into planar I420
/// (`Y0`, `Y1`, `U`, `V`) using AVX2 gather (scaled) or unaligned loads (1:1 contiguous).
///
/// # Safety
///
/// Same preconditions as [`convert_row_pair_nv12_avx2`], with `u_out.len() >= count_8 * 4`
/// and `v_out.len() >= count_8 * 4`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments, clippy::cast_ptr_alignment)]
pub unsafe fn convert_row_pair_i420_avx2(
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
    let chunks = x_offsets.len() / 8;
    let base0 = src_row0.as_ptr();
    let base1 = src_row1.as_ptr();
    let off_ptr = x_offsets.as_ptr();
    let y0_ptr = y0_out.as_mut_ptr();
    let y1_ptr = y1_out.as_mut_ptr();
    let u_ptr = u_out.as_mut_ptr();
    let v_ptr = v_out.as_mut_ptr();

    for idx in 0..chunks {
        let col = idx.saturating_mul(8);
        let chroma_col = idx.saturating_mul(4);
        // SAFETY: caller guarantees bounds for all `chunks * 8` columns and offsets.
        let (px0, px1) = if contiguous {
            let byte_off = col.saturating_mul(4);
            unsafe {
                (
                    _mm256_loadu_si256(base0.add(byte_off).cast::<__m256i>()),
                    _mm256_loadu_si256(base1.add(byte_off).cast::<__m256i>()),
                )
            }
        } else {
            unsafe {
                let col_off = off_ptr.add(col);
                (
                    gather_8_pixels(base0, col_off),
                    gather_8_pixels(base1, col_off),
                )
            }
        };

        // SAFETY: AVX2 target feature is active for this function.
        unsafe {
            let (r0, g0, b0) = split_rgb_8(px0, is_bgra);
            let (r1, g1, b1) = split_rgb_8(px1, is_bgra);

            let y0_bytes = pack_8_i32_to_u8(rgb_to_y_8(r0, g0, b0));
            let y1_bytes = pack_8_i32_to_u8(rgb_to_y_8(r1, g1, b1));

            let (u_vec, v_vec) = rgb_2x2_to_uv_4(r0, g0, b0, r1, g1, b1);
            let u_bytes = pack_even_4_i32_to_u8(u_vec);
            let v_bytes = pack_even_4_i32_to_u8(v_vec);

            copy_nonoverlapping(y0_bytes.as_ptr(), y0_ptr.add(col), 8);
            copy_nonoverlapping(y1_bytes.as_ptr(), y1_ptr.add(col), 8);
            copy_nonoverlapping(u_bytes.as_ptr(), u_ptr.add(chroma_col), 4);
            copy_nonoverlapping(v_bytes.as_ptr(), v_ptr.add(chroma_col), 4);
        }
    }
}
