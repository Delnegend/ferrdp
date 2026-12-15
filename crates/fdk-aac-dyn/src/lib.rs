// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Runtime-loaded `libfdk-aac.so.2` AAC-LC encoder for compressed RDP `rdpsnd` audio.
//!
//! Uses `dlopen` so builds succeed without `fdk-aac` development headers and binaries
//! automatically fall back to uncompressed PCM when `libfdk-aac.so.2` is not installed.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::ptr::{self, NonNull};
use std::sync::OnceLock;

/// Fraunhofer FDK AAC success error code (`AACENC_OK`).
const AACENC_OK: c_int = 0;

/// FDK AAC encoder parameter: Audio Object Type (`AACENC_AOT`).
const AACENC_AOT: c_uint = 0x0100;
/// FDK AAC encoder parameter: target bitrate in bits per second (`AACENC_BITRATE`).
const AACENC_BITRATE: c_uint = 0x0101;
/// FDK AAC encoder parameter: input sample rate in Hz (`AACENC_SAMPLERATE`).
const AACENC_SAMPLERATE: c_uint = 0x0103;
/// FDK AAC encoder parameter: channel layout mode (`AACENC_CHANNELMODE`).
const AACENC_CHANNELMODE: c_uint = 0x0106;
/// FDK AAC encoder parameter: WAV channel ordering (`AACENC_CHANNELORDER`).
const AACENC_CHANNELORDER: c_uint = 0x0107;
/// FDK AAC encoder parameter: afterburner psychoacoustic quality toggle (`AACENC_AFTERBURNER`).
const AACENC_AFTERBURNER: c_uint = 0x0200;
/// FDK AAC encoder parameter: bitstream transport format (`AACENC_TRANSMUX`).
const AACENC_TRANSMUX: c_uint = 0x0300;

/// MPEG-4 Audio Object Type: AAC Low Complexity (`AOT_AAC_LC`).
const AOT_AAC_LC: c_uint = 2;
/// Channel mode: 1 channel (mono, `MODE_1`).
const MODE_1: c_uint = 1;
/// Channel mode: 2 channels (stereo, `MODE_2`).
const MODE_2: c_uint = 2;
/// Input buffer identifier for interleaved 16-bit PCM audio (`IN_AUDIO_DATA`).
const IN_AUDIO_DATA: c_int = 0;
/// Output buffer identifier for compressed AAC access unit bytes (`OUT_BITSTREAM_DATA`).
const OUT_BITSTREAM_DATA: c_int = 3;
/// Transport format: raw AAC access units without ADTS headers (`TT_MP4_RAW`),
/// as expected by `WAVE_FORMAT_AAC_MS` (`0xA106`) over `rdpsnd`.
const TT_MP4_RAW: c_uint = 0;

/// Opaque FDK AAC encoder handle (`HANDLE_AACENCODER`).
type HandleAacEncoder = *mut c_void;

/// FDK AAC buffer descriptor (`AACENC_BufDesc`).
#[repr(C)]
struct AacEncBufDesc {
    /// Number of buffers described by the pointer arrays.
    num_bufs: c_int,
    /// Array of data buffer pointers.
    bufs: *mut *mut c_void,
    /// Array of `AACENC_BufferIdentifier` tags.
    buffer_identifiers: *mut c_int,
    /// Array of buffer sizes in bytes.
    buf_sizes: *mut c_int,
    /// Array of element sizes in bytes (`2` for `i16`, `1` for `u8`).
    buf_el_sizes: *mut c_int,
}

/// FDK AAC input arguments (`AACENC_InArgs`).
#[repr(C)]
struct AacEncInArgs {
    /// Total number of `i16` PCM samples supplied (frames * channels).
    num_in_samples: c_int,
    /// Number of ancillary payload bytes.
    num_anc_bytes: c_int,
}

/// FDK AAC output arguments (`AACENC_OutArgs`).
#[repr(C)]
struct AacEncOutArgs {
    /// Number of compressed AAC bytes written to the output buffer.
    num_out_bytes: c_int,
    /// Number of `i16` PCM input samples consumed.
    num_in_samples: c_int,
    /// Number of ancillary bytes consumed.
    num_anc_bytes: c_int,
    /// Internal bit reservoir fill level after encoding.
    bit_res_state: c_int,
}

/// FDK AAC 2.0 encoder configuration summary (`AACENC_InfoStruct`).
#[repr(C)]
struct AacEncInfoStruct {
    /// Maximum encoded access unit size in bytes.
    max_out_buf_bytes: c_uint,
    /// Maximum ancillary data bytes per frame.
    max_anc_bytes: c_uint,
    /// Current internal input buffer fill level.
    in_buf_fill_level: c_uint,
    /// Configured input channel count.
    input_channels: c_uint,
    /// Required PCM frames per channel for one AAC access unit (typically `1024`).
    frame_length: c_uint,
    /// Total encoder algorithmic delay in samples.
    n_delay: c_uint,
    /// Core coder delay in samples.
    n_delay_core: c_uint,
    /// Raw `AudioSpecificConfig` bytes.
    conf_buf: [u8; 64],
    /// Number of valid bytes in `conf_buf`.
    conf_size: c_uint,
}

/// Function pointer signature for `aacEncOpen`.
type FnAacEncOpen = unsafe extern "C" fn(*mut HandleAacEncoder, c_uint, c_uint) -> c_int;
/// Function pointer signature for `aacEncClose`.
type FnAacEncClose = unsafe extern "C" fn(*mut HandleAacEncoder) -> c_int;
/// Function pointer signature for `aacEncoder_SetParam`.
type FnAacEncoderSetParam = unsafe extern "C" fn(HandleAacEncoder, c_uint, c_uint) -> c_int;
/// Function pointer signature for `aacEncInfo`.
type FnAacEncInfo = unsafe extern "C" fn(HandleAacEncoder, *mut AacEncInfoStruct) -> c_int;
/// Function pointer signature for `aacEncEncode`.
type FnAacEncEncode = unsafe extern "C" fn(
    HandleAacEncoder,
    *const AacEncBufDesc,
    *const AacEncBufDesc,
    *const AacEncInArgs,
    *mut AacEncOutArgs,
) -> c_int;

/// Dynamically loaded `libfdk-aac.so.2` symbol table.
struct FdkAacApi {
    /// Kept open for the lifetime of the process so function pointers remain valid.
    _handle: NonNull<c_void>,
    /// `aacEncOpen`.
    open: FnAacEncOpen,
    /// `aacEncClose`.
    close: FnAacEncClose,
    /// `aacEncoder_SetParam`.
    set_param: FnAacEncoderSetParam,
    /// `aacEncInfo`.
    info: FnAacEncInfo,
    /// `aacEncEncode`.
    encode: FnAacEncEncode,
}

// SAFETY: `FdkAacApi` holds immutable process-global function pointers loaded from a shared library.
unsafe impl Send for FdkAacApi {}
// SAFETY: All `FdkAacApi` function pointers are thread-safe when called on distinct encoder handles.
unsafe impl Sync for FdkAacApi {}

/// Process-global cached `libfdk-aac.so.2` handle.
static FDK_AAC_API: OnceLock<Option<FdkAacApi>> = OnceLock::new();

/// Loads a named C symbol from an open `dlopen` handle.
///
/// # Safety
/// The caller must ensure `handle` is a valid `dlopen` handle and `T` matches the exact C ABI
/// function pointer signature of `symbol`.
#[allow(clippy::as_conversions)]
unsafe fn load_symbol<T: Copy>(handle: *mut c_void, symbol: &CStr) -> Option<T> {
    // SAFETY: Caller guarantees `handle` is valid and `symbol` is NUL-terminated.
    let raw = unsafe { libc::dlsym(handle, symbol.as_ptr()) };
    if raw.is_null() {
        return None;
    }
    debug_assert_eq!(size_of::<T>(), size_of::<*mut c_void>());
    // SAFETY: POSIX `dlsym` returns a function pointer cast to `*mut c_void`, which has identical
    // size and alignment to the target `extern "C" fn` pointer `T`.
    Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&raw) })
}

/// Attempts to open `libfdk-aac.so.2` and resolve the encoder entry points.
fn load_fdk_aac_api() -> Option<FdkAacApi> {
    const CANDIDATES: [&CStr; 2] = [c"libfdk-aac.so.2", c"libfdk-aac.so"];

    for name in CANDIDATES {
        // SAFETY: `name` is a static NUL-terminated C string.
        let raw_handle = unsafe {
            libc::dlopen(
                name.as_ptr().cast::<c_char>(),
                libc::RTLD_LAZY | libc::RTLD_LOCAL,
            )
        };
        let Some(handle) = NonNull::new(raw_handle) else {
            continue;
        };

        // SAFETY: Each symbol signature matches `aacenc_lib.h` from FDK-AAC 2.x.
        let resolved = unsafe {
            let open = load_symbol::<FnAacEncOpen>(handle.as_ptr(), c"aacEncOpen");
            let close = load_symbol::<FnAacEncClose>(handle.as_ptr(), c"aacEncClose");
            let set_param =
                load_symbol::<FnAacEncoderSetParam>(handle.as_ptr(), c"aacEncoder_SetParam");
            let info = load_symbol::<FnAacEncInfo>(handle.as_ptr(), c"aacEncInfo");
            let encode = load_symbol::<FnAacEncEncode>(handle.as_ptr(), c"aacEncEncode");
            match (open, close, set_param, info, encode) {
                (Some(open), Some(close), Some(set_param), Some(info), Some(encode)) => {
                    Some(FdkAacApi {
                        _handle: handle,
                        open,
                        close,
                        set_param,
                        info,
                        encode,
                    })
                }
                _ => None,
            }
        };

        if let Some(api) = resolved {
            return Some(api);
        }
        // SAFETY: Closing an unusable handle before trying the next candidate.
        unsafe {
            libc::dlclose(handle.as_ptr());
        }
    }

    None
}

/// Returns the cached `libfdk-aac.so.2` API table if the shared library is installed.
fn api() -> Option<&'static FdkAacApi> {
    FDK_AAC_API.get_or_init(load_fdk_aac_api).as_ref()
}

/// Returns `true` when `libfdk-aac.so.2` can be dynamically loaded on this host.
#[must_use]
pub fn is_available() -> bool {
    api().is_some()
}

/// Configuration for an AAC-LC encoder targeting `WAVE_FORMAT_AAC_MS` (`0xA106`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AacEncoderConfig {
    /// Input PCM sample rate in Hz (e.g. `44_100` or `48_000`).
    pub sample_rate: u32,
    /// Number of interleaved input channels (`1` for mono or `2` for stereo).
    pub channels: u16,
    /// Target constant bitrate in bits per second (e.g. `128_000`).
    pub bitrate_bps: u32,
}

/// Safe wrapper over a live `libfdk-aac` AAC-LC raw-packet encoder instance.
pub struct AacEncoder {
    /// Process-global function table for `libfdk-aac.so.2`.
    api: &'static FdkAacApi,
    /// Non-null FDK AAC encoder handle freed on [`Drop`].
    handle: HandleAacEncoder,
    /// Configured channel count (`1` or `2`).
    channels: usize,
    /// Required PCM frames per channel per encoded AAC access unit (`1024`).
    frame_length: usize,
    /// Maximum encoded output size in bytes per frame.
    max_out_bytes: usize,
    /// MPEG-4 `AudioSpecificConfig` bytes produced by the encoder.
    audio_specific_config: Vec<u8>,
}

// SAFETY: Each `AacEncoder` owns an exclusive FDK AAC handle and is never aliased across threads.
unsafe impl Send for AacEncoder {}

impl AacEncoder {
    /// Initializes a raw AAC-LC (`TT_MP4_RAW`) encoder using `libfdk-aac.so.2`.
    ///
    /// # Errors
    /// Returns an error string when `libfdk-aac.so.2` is unavailable, parameters are invalid,
    /// or `libfdk-aac` rejects the configuration.
    pub fn new(config: AacEncoderConfig) -> Result<Self, String> {
        let api = api().ok_or_else(|| "libfdk-aac.so.2 not found on system".to_string())?;
        let channel_mode = match config.channels {
            1 => MODE_1,
            2 => MODE_2,
            other => return Err(format!("unsupported AAC channel count: {other}")),
        };

        let mut handle: HandleAacEncoder = ptr::null_mut();
        // SAFETY: `aacEncOpen` initializes `handle` for the requested channel count.
        let open_err = unsafe { (api.open)(&raw mut handle, 0, c_uint::from(config.channels)) };
        if open_err != AACENC_OK || handle.is_null() {
            return Err(format!("aacEncOpen failed with code {open_err}"));
        }

        let init_result = (|| -> Result<Self, String> {
            let params: [(c_uint, c_uint, &str); 7] = [
                (AACENC_AOT, AOT_AAC_LC, "AACENC_AOT"),
                (AACENC_SAMPLERATE, config.sample_rate, "AACENC_SAMPLERATE"),
                (AACENC_CHANNELMODE, channel_mode, "AACENC_CHANNELMODE"),
                (AACENC_CHANNELORDER, 1, "AACENC_CHANNELORDER"),
                (AACENC_BITRATE, config.bitrate_bps, "AACENC_BITRATE"),
                (AACENC_TRANSMUX, TT_MP4_RAW, "AACENC_TRANSMUX"),
                (AACENC_AFTERBURNER, 1, "AACENC_AFTERBURNER"),
            ];
            for (key, value, label) in params {
                // SAFETY: `handle` is valid and open.
                let err = unsafe { (api.set_param)(handle, key, value) };
                if err != AACENC_OK {
                    return Err(format!(
                        "aacEncoder_SetParam({label}={value}) failed: {err}"
                    ));
                }
            }

            // Finalize configuration by calling `aacEncEncode` with null descriptors per FDK-AAC docs.
            // SAFETY: Calling `aacEncEncode(handle, NULL, NULL, NULL, NULL)` initializes internal tables.
            let prime_err = unsafe {
                (api.encode)(
                    handle,
                    ptr::null(),
                    ptr::null(),
                    ptr::null(),
                    ptr::null_mut(),
                )
            };
            if prime_err != AACENC_OK {
                return Err(format!("aacEncEncode init failed with code {prime_err}"));
            }

            let mut info = AacEncInfoStruct {
                max_out_buf_bytes: 0,
                max_anc_bytes: 0,
                in_buf_fill_level: 0,
                input_channels: 0,
                frame_length: 0,
                n_delay: 0,
                n_delay_core: 0,
                conf_buf: [0u8; 64],
                conf_size: 0,
            };
            // SAFETY: `handle` is initialized and `info` is a valid mutable `AACENC_InfoStruct`.
            let info_err = unsafe { (api.info)(handle, &raw mut info) };
            if info_err != AACENC_OK {
                return Err(format!("aacEncInfo failed with code {info_err}"));
            }

            let frame_length = usize::try_from(info.frame_length).unwrap_or(1024).max(1);
            let max_out_bytes = usize::try_from(info.max_out_buf_bytes)
                .unwrap_or(8192)
                .max(1024);
            let conf_len = usize::try_from(info.conf_size)
                .unwrap_or(0)
                .min(info.conf_buf.len());
            let audio_specific_config = info.conf_buf.get(..conf_len).unwrap_or(&[]).to_vec();

            Ok(Self {
                api,
                handle,
                channels: usize::from(config.channels),
                frame_length,
                max_out_bytes,
                audio_specific_config,
            })
        })();

        if init_result.is_err() {
            // SAFETY: Release handle before propagating initialization error.
            unsafe {
                let _ = (api.close)(&raw mut handle);
            }
        }
        init_result
    }

    /// Returns the number of PCM frames per channel required for each [`Self::encode_frame`] call.
    #[must_use]
    pub const fn frame_length(&self) -> usize {
        self.frame_length
    }

    /// Returns the MPEG-4 `AudioSpecificConfig` bytes generated by the encoder.
    #[must_use]
    pub fn audio_specific_config(&self) -> &[u8] {
        &self.audio_specific_config
    }

    /// Encodes one full AAC-LC frame (`frame_length * channels` interleaved `i16` samples)
    /// into raw AAC-LC bytes (`TT_MP4_RAW`), replacing the contents of `out`.
    ///
    /// # Errors
    /// Returns an error string if `pcm_samples.len()` does not match `frame_length * channels`
    /// or `aacEncEncode` returns a non-zero error code.
    pub fn encode_frame(&mut self, pcm_samples: &[i16], out: &mut Vec<u8>) -> Result<(), String> {
        let expected_samples = self.frame_length.saturating_mul(self.channels);
        if pcm_samples.len() != expected_samples {
            return Err(format!(
                "expected {expected_samples} PCM samples, got {}",
                pcm_samples.len()
            ));
        }

        out.resize(self.max_out_bytes, 0);

        let in_bytes = pcm_samples.len().saturating_mul(size_of::<i16>());
        let in_bytes_i32 =
            c_int::try_from(in_bytes).map_err(|_| "PCM input buffer too large".to_string())?;
        let in_samples_i32 = c_int::try_from(pcm_samples.len())
            .map_err(|_| "PCM sample count too large".to_string())?;
        let out_bytes_i32 =
            c_int::try_from(out.len()).map_err(|_| "AAC output buffer too large".to_string())?;

        // FDK AAC takes non-const `*mut *mut c_void` even for read-only input buffers.
        let mut in_ptr: *mut c_void = pcm_samples.as_ptr().cast_mut().cast::<c_void>();
        let mut in_id: c_int = IN_AUDIO_DATA;
        let mut in_size: c_int = in_bytes_i32;
        let mut in_el_size: c_int = 2;
        let in_desc = AacEncBufDesc {
            num_bufs: 1,
            bufs: &raw mut in_ptr,
            buffer_identifiers: &raw mut in_id,
            buf_sizes: &raw mut in_size,
            buf_el_sizes: &raw mut in_el_size,
        };

        let mut out_ptr: *mut c_void = out.as_mut_ptr().cast::<c_void>();
        let mut out_id: c_int = OUT_BITSTREAM_DATA;
        let mut out_size: c_int = out_bytes_i32;
        let mut out_el_size: c_int = 1;
        let out_desc = AacEncBufDesc {
            num_bufs: 1,
            bufs: &raw mut out_ptr,
            buffer_identifiers: &raw mut out_id,
            buf_sizes: &raw mut out_size,
            buf_el_sizes: &raw mut out_el_size,
        };

        let in_args = AacEncInArgs {
            num_in_samples: in_samples_i32,
            num_anc_bytes: 0,
        };
        let mut out_args = AacEncOutArgs {
            num_out_bytes: 0,
            num_in_samples: 0,
            num_anc_bytes: 0,
            bit_res_state: 0,
        };

        // SAFETY: `self.handle` is valid, `in_desc` points to `pcm_samples` for reading, and
        // `out_desc` points to `out` with capacity `out.len()` for writing.
        let err = unsafe {
            (self.api.encode)(
                self.handle,
                &raw const in_desc,
                &raw const out_desc,
                &raw const in_args,
                &raw mut out_args,
            )
        };
        if err != AACENC_OK {
            out.clear();
            return Err(format!("aacEncEncode failed with code {err}"));
        }

        let written = usize::try_from(out_args.num_out_bytes.max(0))
            .unwrap_or(0)
            .min(out.len());
        out.truncate(written);
        Ok(())
    }
}

impl Drop for AacEncoder {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: Releases the exclusively owned FDK AAC encoder handle.
            unsafe {
                let _ = (self.api.close)(&raw mut self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_stereo_44100_sine_wave_when_fdk_aac_is_installed() {
        if !is_available() {
            assert!(
                std::env::var("FERRDP_REQUIRE_HW_TESTS").as_deref() != Ok("1"),
                "FERRDP_REQUIRE_HW_TESTS=1 set, but libfdk-aac is unavailable"
            );
            return;
        }
        let mut encoder = AacEncoder::new(AacEncoderConfig {
            sample_rate: 44_100,
            channels: 2,
            bitrate_bps: 128_000,
        })
        .expect("fdk-aac encoder should initialize");

        assert_eq!(encoder.frame_length(), 1024);
        // ISO 14496-3 AudioSpecificConfig for AAC-LC (2), 44100 Hz (4), stereo (2) = 0x12 0x10.
        assert_eq!(encoder.audio_specific_config(), &[0x12, 0x10]);

        let mut pcm = vec![0i16; 1024 * 2];
        for (idx, pair) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            // Simple periodic triangle wave (~430 Hz at 44.1 kHz) without float-to-int casts.
            let phase = i16::try_from(idx % 100).unwrap_or(0);
            let sample = if phase < 50 {
                phase.saturating_mul(400).saturating_sub(10_000)
            } else {
                10_000i16.saturating_sub(phase.saturating_sub(50).saturating_mul(400))
            };
            pair[0] = sample;
            pair[1] = sample;
        }

        let mut out = Vec::new();
        let mut non_empty_frames = 0usize;
        let mut total_bytes = 0usize;
        for _ in 0..8 {
            encoder
                .encode_frame(&pcm, &mut out)
                .expect("encode_frame should succeed");
            if !out.is_empty() {
                non_empty_frames = non_empty_frames.saturating_add(1);
                total_bytes = total_bytes.saturating_add(out.len());
            }
        }
        assert!(
            non_empty_frames >= 6,
            "expected encoded AAC access units, got {non_empty_frames}"
        );
        // 128 kbps at 44.1 kHz (~23.2 ms/frame) is ~371 bytes/frame vs 4096 bytes raw PCM.
        assert!(
            total_bytes < 8 * 1024,
            "encoded AAC should be much smaller than 32 KiB raw PCM (got {total_bytes} bytes)"
        );
    }
}
