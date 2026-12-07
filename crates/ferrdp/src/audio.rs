// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::fmt;
use std::sync::{Arc, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use fdk_aac_dyn::{AacEncoder, AacEncoderConfig};
use ironrdp_rdpsnd::pdu::{AudioFormat, WaveFormat};
use ironrdp_rdpsnd::server::{
    NegotiatedFormat, RdpsndError, RdpsndServerHandler, RdpsndServerMessage,
};
use ironrdp_server::{ServerEvent, ServerEventSender, SoundServerFactory};
use libspa::param::audio::{AudioFormat as SpaAudioFormat, AudioInfoRaw};
use libspa::pod::Pod;
use pipewire as pw;
use pw::properties::properties;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// Ensures `pipewire::init()` is called once per process for audio capture.
static PW_INIT: Once = Once::new();

/// Default target `PipeWire` audio capture latency in milliseconds (`10 ms` -> `512` frames at 48 kHz).
pub const DEFAULT_AUDIO_LATENCY_MS: u32 = 10;

/// Upper bound on a single emitted PCM wave in frames (`2048` frames = `42.7 ms` at 48 kHz),
/// matching `PipeWire`'s standard max quantum so normal `256`/`512`/`1024`/`2048`-frame
/// callbacks are never sliced into tiny runt packets (e.g. `1024 -> 960 + 64`).
const MAX_PACKET_FRAMES: usize = 2048;

/// Duration of consecutive digital silence emitted before gating idle audio (`160 ms` tail).
const SILENCE_TAIL_MS: u32 = 160;

/// Resolves the requested audio capture latency in milliseconds from `FERRDP_AUDIO_LATENCY_MS`
/// (clamped to `3..=40 ms`), defaulting to [`DEFAULT_AUDIO_LATENCY_MS`].
fn resolve_audio_latency_ms() -> u32 {
    std::env::var("FERRDP_AUDIO_LATENCY_MS")
        .ok()
        .and_then(|val| val.trim().parse::<u32>().ok())
        .map_or(DEFAULT_AUDIO_LATENCY_MS, |ms| ms.clamp(3, 40))
}

/// Snaps the desired capture duration (`target_ms`) at `sample_rate` to the nearest
/// power-of-two `PipeWire` quantum in `128..=2048` frames so `PipeWire` schedules cleanly
/// without extra buffering.
pub fn preferred_quantum_frames(sample_rate: u32, target_ms: u32) -> usize {
    let raw = u64::from(sample_rate)
        .saturating_mul(u64::from(target_ms.max(1)))
        .checked_div(1000)
        .unwrap_or(256);
    let clamped = usize::try_from(raw).unwrap_or(256).clamp(128, 2048);
    let upper = clamped.next_power_of_two().min(2048);
    let lower = (upper / 2).max(128);
    if upper.saturating_sub(clamped) <= clamped.saturating_sub(lower) {
        upper
    } else {
        lower
    }
}

/// Negotiated uncompressed PCM audio format parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmConfig {
    /// Sample rate in Hz (e.g. `48_000`).
    pub sample_rate: u32,
    /// Number of interleaved audio channels (`1` or `2`).
    pub channels: u16,
    /// Sample width in bits (currently `16`).
    pub bits_per_sample: u16,
}

impl PcmConfig {
    /// Returns the number of bytes in one multi-channel PCM frame.
    pub fn bytes_per_frame(self) -> usize {
        usize::from(self.channels).saturating_mul(usize::from(self.bits_per_sample / 8))
    }

    /// Returns the number of PCM frames spanning `duration_ms` milliseconds.
    pub fn frames_for_ms(self, duration_ms: u32) -> usize {
        let frames = u64::from(self.sample_rate)
            .saturating_mul(u64::from(duration_ms))
            .checked_div(1000)
            .unwrap_or(0);
        usize::try_from(frames).unwrap_or(usize::MAX)
    }

    /// Returns `true` when this PCM configuration is supported by the `PipeWire` capture pipeline.
    pub const fn is_valid(self) -> bool {
        self.bits_per_sample == 16
            && (self.channels == 1 || self.channels == 2)
            && matches!(
                self.sample_rate,
                16_000 | 22_050 | 24_000 | 32_000 | 44_100 | 48_000
            )
    }
}

/// Forwards frame-aligned `PipeWire` PCM callbacks directly into `rdpsnd` packets without
/// re-chunking delay, capping oversized buffers and gating extended digital silence.
pub struct PcmChunker {
    /// Active PCM sample rate, channels, and bit depth.
    config: PcmConfig,
    /// Maximum number of bytes emitted in a single `rdpsnd` wave packet.
    max_packet_bytes: usize,
    /// Number of consecutive silent frames emitted before gating idle silence.
    silence_tail_frames: usize,
    /// Leftover partial-frame bytes (`< bytes_per_frame`, typically empty).
    pending: Vec<u8>,
    /// Count of consecutive silent frames emitted since the last non-silent packet.
    silent_frames_emitted: usize,
}

impl PcmChunker {
    /// Creates a new low-latency pass-through [`PcmChunker`] capping single waves at `max_frames`.
    pub fn new(config: PcmConfig, max_frames: usize) -> Self {
        let frame_bytes = config.bytes_per_frame().max(1);
        let max_packet_bytes = max_frames.max(1).saturating_mul(frame_bytes);
        let silence_tail_frames = config.frames_for_ms(SILENCE_TAIL_MS).max(1);
        Self {
            config,
            max_packet_bytes,
            silence_tail_frames,
            pending: Vec::with_capacity(frame_bytes),
            silent_frames_emitted: silence_tail_frames,
        }
    }

    /// Emits frame-aligned PCM bytes immediately with wall-clock timestamps (`base_timestamp_ms`)
    /// and time-based silence gating, buffering only sub-frame leftovers (`< bytes_per_frame`).
    pub fn push_bytes(
        &mut self,
        bytes: &[u8],
        base_timestamp_ms: u32,
        mut emit: impl FnMut(&[u8], u32),
    ) {
        if bytes.is_empty() || self.max_packet_bytes == 0 {
            return;
        }

        let frame_bytes = self.config.bytes_per_frame();
        if frame_bytes == 0 {
            return;
        }

        // Fast zero-copy path: PipeWire callbacks are already frame-aligned.
        if self.pending.is_empty() && bytes.len().is_multiple_of(frame_bytes) {
            self.emit_aligned_slice(bytes, frame_bytes, base_timestamp_ms, &mut emit);
            return;
        }

        self.pending.extend_from_slice(bytes);
        let rem = self.pending.len().checked_rem(frame_bytes).unwrap_or(0);
        let aligned_len = self.pending.len().saturating_sub(rem);
        if aligned_len > 0 {
            let aligned_copy = self.pending.get(..aligned_len).map(<[u8]>::to_vec);
            if let Some(buf) = aligned_copy {
                self.emit_aligned_slice(&buf, frame_bytes, base_timestamp_ms, &mut emit);
            }
            self.pending.drain(..aligned_len);
        }
    }

    /// Emits a frame-aligned PCM slice in chunks no larger than `max_packet_bytes`.
    fn emit_aligned_slice(
        &mut self,
        aligned: &[u8],
        frame_bytes: usize,
        base_timestamp_ms: u32,
        emit: &mut impl FnMut(&[u8], u32),
    ) {
        let mut offset_frames = 0u64;
        for chunk in aligned.chunks(self.max_packet_bytes) {
            let frames = chunk.len().checked_div(frame_bytes).unwrap_or(0);
            if frames == 0 {
                continue;
            }
            let delta_ms = offset_frames
                .saturating_mul(1000)
                .checked_div(u64::from(self.config.sample_rate))
                .unwrap_or(0);
            let timestamp_ms =
                base_timestamp_ms.wrapping_add(u32::try_from(delta_ms & 0xFFFF_FFFF).unwrap_or(0));
            offset_frames = offset_frames.saturating_add(u64::try_from(frames).unwrap_or(u64::MAX));

            if chunk.iter().all(|&b| b == 0) {
                if self.silent_frames_emitted < self.silence_tail_frames {
                    self.silent_frames_emitted = self.silent_frames_emitted.saturating_add(frames);
                    emit(chunk, timestamp_ms);
                }
            } else {
                self.silent_frames_emitted = 0;
                emit(chunk, timestamp_ms);
            }
        }
    }
}

/// Default AAC stereo bitrate in bits per second (`128 kbps`, matching `mstsc.exe`'s `16000 B/s`).
const DEFAULT_AAC_BITRATE_BPS: u32 = 128_000;

/// Resolves the requested AAC bitrate from `FERRDP_AUDIO_BITRATE` (clamped to `64..=256 kbps`).
fn resolve_aac_bitrate_bps() -> u32 {
    std::env::var("FERRDP_AUDIO_BITRATE")
        .ok()
        .and_then(|val| val.trim().parse::<u32>().ok())
        .map_or(DEFAULT_AAC_BITRATE_BPS, |bps| bps.clamp(64_000, 256_000))
}

/// Active RDP `rdpsnd` encoding pipeline selected during format negotiation.
enum AudioPacketizer {
    /// Zero-copy low-latency uncompressed linear PCM pass-through.
    Pcm(PcmChunker),
    /// Fixed-frame (`1024` samples/channel) `WAVE_FORMAT_AAC_MS` raw AAC-LC encoder.
    Aac(AacPacketizer),
}

impl AudioPacketizer {
    /// Feeds S16LE PCM bytes from `PipeWire` and invokes `emit` for each encoded `rdpsnd` packet.
    fn push_bytes(&mut self, bytes: &[u8], base_timestamp_ms: u32, emit: impl FnMut(&[u8], u32)) {
        match self {
            Self::Pcm(chunker) => chunker.push_bytes(bytes, base_timestamp_ms, emit),
            Self::Aac(packetizer) => packetizer.push_bytes(bytes, base_timestamp_ms, emit),
        }
    }
}

/// Accumulates S16LE PCM callbacks into `1024`-frame AAC-LC access units (`TT_MP4_RAW`),
/// with the same silence-tail gating as [`PcmChunker`].
pub struct AacPacketizer {
    /// Underlying FDK AAC raw-frame encoder.
    encoder: AacEncoder,
    /// Input PCM sample rate and channel layout.
    config: PcmConfig,
    /// Number of interleaved `i16` samples required per AAC frame (`frame_length * channels`).
    samples_per_block: usize,
    /// Leftover byte when a callback delivers an odd byte count.
    pending_byte: Option<u8>,
    /// Buffered interleaved `i16` samples awaiting a full AAC frame.
    pending_samples: Vec<i16>,
    /// Reusable output buffer for each encoded raw AAC-LC packet.
    out_buf: Vec<u8>,
    /// Consecutive silent frames emitted before gating idle audio.
    silence_tail_frames: usize,
    /// Silent frames emitted since the last audible frame.
    silent_frames_emitted: usize,
}

impl AacPacketizer {
    /// Wraps an initialized [`AacEncoder`] into a streaming packetizer.
    pub fn new(config: PcmConfig, encoder: AacEncoder) -> Self {
        let frame_len = encoder.frame_length().max(1);
        let samples_per_block = frame_len.saturating_mul(usize::from(config.channels).max(1));
        let silence_tail_frames = config.frames_for_ms(SILENCE_TAIL_MS).max(frame_len);
        Self {
            encoder,
            config,
            samples_per_block,
            pending_byte: None,
            pending_samples: Vec::with_capacity(samples_per_block.saturating_mul(2)),
            out_buf: Vec::with_capacity(2048),
            silence_tail_frames,
            silent_frames_emitted: silence_tail_frames,
        }
    }

    /// Consumes S16LE PCM bytes and emits compressed raw AAC-LC access units as full frames arrive.
    pub fn push_bytes(
        &mut self,
        bytes: &[u8],
        base_timestamp_ms: u32,
        mut emit: impl FnMut(&[u8], u32),
    ) {
        if bytes.is_empty() || self.samples_per_block == 0 {
            return;
        }

        let mut iter = bytes.iter().copied();
        if let Some(lo) = self.pending_byte.take()
            && let Some(hi) = iter.next()
        {
            self.pending_samples.push(i16::from_le_bytes([lo, hi]));
        }
        while let Some(lo) = iter.next() {
            if let Some(hi) = iter.next() {
                self.pending_samples.push(i16::from_le_bytes([lo, hi]));
            } else {
                self.pending_byte = Some(lo);
            }
        }

        let frame_len = self.encoder.frame_length().max(1);
        let mut emitted_frames = 0u64;
        while self.pending_samples.len() >= self.samples_per_block {
            let block: Vec<i16> = self
                .pending_samples
                .drain(..self.samples_per_block)
                .collect();
            let delta_ms = emitted_frames
                .saturating_mul(1000)
                .checked_div(u64::from(self.config.sample_rate))
                .unwrap_or(0);
            let ts_ms =
                base_timestamp_ms.wrapping_add(u32::try_from(delta_ms & 0xFFFF_FFFF).unwrap_or(0));
            emitted_frames =
                emitted_frames.saturating_add(u64::try_from(frame_len).unwrap_or(u64::MAX));

            let is_silent = block.iter().all(|&s| s == 0);
            if is_silent {
                if self.silent_frames_emitted >= self.silence_tail_frames {
                    continue;
                }
                self.silent_frames_emitted = self.silent_frames_emitted.saturating_add(frame_len);
            } else {
                self.silent_frames_emitted = 0;
            }

            if let Err(err) = self.encoder.encode_frame(&block, &mut self.out_buf) {
                warn!(error = %err, "AAC audio frame encoding failed");
                continue;
            }
            if !self.out_buf.is_empty() {
                emit(&self.out_buf, ts_ms);
            }
        }
    }
}

/// Error returned when `PipeWire` audio capture initialization fails.
#[derive(Debug)]
struct AudioInitError(String);

impl fmt::Display for AudioInitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AudioInitError {}

/// Control command sent to the `PipeWire` audio capture mainloop thread.
enum ControlMessage {
    /// Terminate the `PipeWire` audio mainloop cleanly.
    Stop,
}

/// Active `PipeWire` audio capture thread and stop signal channel.
struct RunningCapture {
    /// Channel sending [`ControlMessage::Stop`] to quit the `PipeWire` mainloop.
    stop_tx: pw::channel::Sender<ControlMessage>,
    /// Join handle for the audio capture worker thread.
    thread: JoinHandle<()>,
}

/// Factory wired into `ironrdp_server::RdpServer::builder().with_sound_factory(...)`.
pub struct PipeWireSoundFactory {
    /// Shared server event sender populated by `ironrdp-server`.
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<ServerEvent>>>>,
}

impl PipeWireSoundFactory {
    /// Creates a new `PipeWire` audio server factory.
    pub fn new() -> Self {
        Self {
            sender: Arc::new(Mutex::new(None)),
        }
    }
}

impl ServerEventSender for PipeWireSoundFactory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        if let Ok(mut guard) = self.sender.lock() {
            *guard = Some(sender);
        }
    }
}

impl SoundServerFactory for PipeWireSoundFactory {
    fn build_backend(&self) -> Box<dyn RdpsndServerHandler> {
        let sender = self.sender.lock().ok().and_then(|g| g.clone());
        Box::new(PipeWireSoundHandler::new(sender))
    }
}

/// `ironrdp-rdpsnd` server handler capturing desktop audio from `PipeWire`.
pub struct PipeWireSoundHandler {
    /// Advertised uncompressed PCM formats ordered by preference.
    formats: Vec<AudioFormat>,
    /// Server event channel used to emit `RdpsndServerMessage::Wave` packets.
    sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    /// Active `PipeWire` capture thread when streaming has started.
    running: Option<RunningCapture>,
}

impl fmt::Debug for PipeWireSoundHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipeWireSoundHandler")
            .field("formats", &self.formats.len())
            .field("sender", &self.sender.is_some())
            .field("running", &self.running.is_some())
            .finish()
    }
}

impl PipeWireSoundHandler {
    /// Creates a new `rdpsnd` handler advertising AAC-LC (`WAVE_FORMAT_AAC_MS`) when
    /// `libfdk-aac.so.2` is available, followed by uncompressed 16-bit PCM fallbacks.
    ///
    /// Prefers `44.1 kHz` stereo first because classic Windows `mstsc.exe` plays back on a
    /// native `44.1 kHz` audio endpoint without resampling. Set `FERRDP_AUDIO_RATE=48000`
    /// to prefer `48 kHz`, or `FERRDP_AUDIO_CODEC=pcm` to force uncompressed PCM.
    fn new(sender: Option<mpsc::UnboundedSender<ServerEvent>>) -> Self {
        let prefer_48k = std::env::var("FERRDP_AUDIO_RATE").is_ok_and(|v| v.trim() == "48000");
        let force_pcm =
            std::env::var("FERRDP_AUDIO_CODEC").is_ok_and(|v| v.trim().eq_ignore_ascii_case("pcm"));
        let bitrate_bps = resolve_aac_bitrate_bps();
        let formats = build_offered_formats(
            fdk_aac_dyn::is_available(),
            prefer_48k,
            force_pcm,
            bitrate_bps,
        );
        Self {
            formats,
            sender,
            running: None,
        }
    }
}

/// Builds the preference-ordered list of `rdpsnd` audio formats advertised to the client.
fn build_offered_formats(
    aac_available: bool,
    prefer_48k: bool,
    force_pcm: bool,
    aac_bitrate_bps: u32,
) -> Vec<AudioFormat> {
    let mut formats = Vec::with_capacity(6);
    if aac_available && !force_pcm {
        if prefer_48k {
            formats.push(aac_audio_format(2, 48_000, aac_bitrate_bps));
            formats.push(aac_audio_format(2, 44_100, aac_bitrate_bps));
        } else {
            formats.push(aac_audio_format(2, 44_100, aac_bitrate_bps));
            formats.push(aac_audio_format(2, 48_000, aac_bitrate_bps));
        }
    }
    if prefer_48k {
        formats.push(pcm_audio_format(2, 48_000, 16));
        formats.push(pcm_audio_format(2, 44_100, 16));
        formats.push(pcm_audio_format(1, 48_000, 16));
        formats.push(pcm_audio_format(1, 44_100, 16));
    } else {
        formats.push(pcm_audio_format(2, 44_100, 16));
        formats.push(pcm_audio_format(2, 48_000, 16));
        formats.push(pcm_audio_format(1, 44_100, 16));
        formats.push(pcm_audio_format(1, 48_000, 16));
    }
    formats
}

/// Builds an `ironrdp_rdpsnd::pdu::AudioFormat` descriptor for `WAVE_FORMAT_AAC_MS` (`0xA106`).
const fn aac_audio_format(channels: u16, sample_rate: u32, bitrate_bps: u32) -> AudioFormat {
    AudioFormat {
        format: WaveFormat::AAC_MS,
        n_channels: channels,
        n_samples_per_sec: sample_rate,
        n_avg_bytes_per_sec: bitrate_bps / 8,
        n_block_align: 4,
        bits_per_sample: 16,
        data: None,
    }
}

/// Builds an `ironrdp_rdpsnd::pdu::AudioFormat` descriptor for linear PCM.
fn pcm_audio_format(channels: u16, sample_rate: u32, bits_per_sample: u16) -> AudioFormat {
    let block_align = channels.saturating_mul(bits_per_sample / 8);
    AudioFormat {
        format: WaveFormat::PCM,
        n_channels: channels,
        n_samples_per_sec: sample_rate,
        n_avg_bytes_per_sec: sample_rate.saturating_mul(u32::from(block_align)),
        n_block_align: block_align,
        bits_per_sample,
        data: None,
    }
}

impl RdpsndServerHandler for PipeWireSoundHandler {
    fn get_formats(&self) -> &[AudioFormat] {
        &self.formats
    }

    fn choose_format<'a>(
        &mut self,
        common: &'a [NegotiatedFormat],
    ) -> Option<&'a NegotiatedFormat> {
        debug!(formats = ?common, "Negotiated common rdpsnd audio formats with client");
        // `common` is already ordered by our `get_formats` preference.
        common.first()
    }

    fn start(&mut self, negotiated: &NegotiatedFormat) -> Result<(), Box<dyn RdpsndError>> {
        self.stop();

        let fmt = negotiated.format();
        let config = PcmConfig {
            sample_rate: fmt.n_samples_per_sec,
            channels: fmt.n_channels,
            bits_per_sample: fmt.bits_per_sample,
        };
        if !config.is_valid() {
            return Err(Box::new(AudioInitError(format!(
                "unsupported negotiated audio format: {config:?}"
            ))));
        }

        let (packetizer, codec_label, bitrate_bps) = if fmt.format == WaveFormat::AAC_MS {
            let bitrate = fmt
                .n_avg_bytes_per_sec
                .saturating_mul(8)
                .clamp(64_000, 256_000);
            let encoder = AacEncoder::new(AacEncoderConfig {
                sample_rate: config.sample_rate,
                channels: config.channels,
                bitrate_bps: bitrate,
            })
            .map_err(|err| -> Box<dyn RdpsndError> {
                Box::new(AudioInitError(format!("initializing AAC encoder: {err}")))
            })?;
            (
                AudioPacketizer::Aac(AacPacketizer::new(config, encoder)),
                "aac",
                bitrate,
            )
        } else if fmt.format == WaveFormat::PCM {
            (
                AudioPacketizer::Pcm(PcmChunker::new(config, MAX_PACKET_FRAMES)),
                "pcm",
                config
                    .sample_rate
                    .saturating_mul(u32::from(config.channels))
                    .saturating_mul(u32::from(config.bits_per_sample)),
            )
        } else {
            return Err(Box::new(AudioInitError(format!(
                "unsupported negotiated wave format: {}",
                fmt.format
            ))));
        };

        let Some(sender) = self.sender.clone() else {
            return Err(Box::new(AudioInitError(
                "RDP server event sender not initialized".to_string(),
            )));
        };

        PW_INIT.call_once(pw::init);

        let target_latency_ms = resolve_audio_latency_ms();
        let quantum_frames = preferred_quantum_frames(config.sample_rate, target_latency_ms);
        let (stop_tx, stop_rx) = pw::channel::channel::<ControlMessage>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let thread = thread::Builder::new()
            .name("ferrdp_audio_pw".to_string())
            .spawn(move || {
                run_audio_capture_loop(
                    config,
                    packetizer,
                    quantum_frames,
                    sender,
                    stop_rx,
                    &ready_tx,
                );
            })
            .map_err(|e| -> Box<dyn RdpsndError> {
                Box::new(AudioInitError(format!(
                    "spawning PipeWire audio thread: {e}"
                )))
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => {
                info!(
                    codec = codec_label,
                    bitrate_bps,
                    sample_rate = config.sample_rate,
                    channels = config.channels,
                    bits = config.bits_per_sample,
                    quantum_frames,
                    target_latency_ms,
                    "Started low-latency PipeWire rdpsnd audio capture"
                );
                self.running = Some(RunningCapture { stop_tx, thread });
                Ok(())
            }
            Ok(Err(msg)) => {
                let _ = thread.join();
                Err(Box::new(AudioInitError(msg)))
            }
            Err(_) => {
                let _ = thread.join();
                Err(Box::new(AudioInitError(
                    "PipeWire audio capture thread exited early".to_string(),
                )))
            }
        }
    }

    fn stop(&mut self) {
        if let Some(running) = self.running.take() {
            debug!("Stopping PipeWire rdpsnd audio capture");
            let _ = running.stop_tx.send(ControlMessage::Stop);
            let _ = running.thread.join();
        }
    }
}

impl Drop for PipeWireSoundHandler {
    fn drop(&mut self) {
        self.stop();
    }
}

/// State stored inside the `PipeWire` audio stream process callback.
struct ListenerState {
    /// Target RDP negotiated PCM format used to detect `PipeWire` format/rate mismatches.
    config: PcmConfig,
    /// Active PCM pass-through chunker or AAC-LC frame encoder.
    packetizer: AudioPacketizer,
    /// Server event channel receiving `RdpsndServerMessage::Wave` packets.
    sender: mpsc::UnboundedSender<ServerEvent>,
    /// Monotonic capture start instant for true wall-clock `dwAudioTimeStamp` values.
    started_at: Instant,
    /// Whether the first captured callback's frame count has been logged.
    logged_first_callback: bool,
}

/// Serializes the negotiated S16LE PCM format pod for `PipeWire` stream connection.
fn build_audio_format_pod(config: PcmConfig) -> Result<Vec<u8>, String> {
    let mut audio_info = AudioInfoRaw::new();
    audio_info.set_format(SpaAudioFormat::S16LE);
    audio_info.set_rate(config.sample_rate);
    audio_info.set_channels(u32::from(config.channels));

    let obj = libspa::pod::Object {
        type_: libspa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: libspa::param::ParamType::EnumFormat.as_raw(),
        properties: audio_info.into(),
    };

    libspa::pod::serialize::PodSerializer::serialize(
        std::io::Cursor::new(Vec::new()),
        &libspa::pod::Value::Object(obj),
    )
    .map(|(cursor, _)| cursor.into_inner())
    .map_err(|e| format!("serializing PipeWire audio format pod: {e:?}"))
}

/// Logs the negotiated `PipeWire` audio format and warns if it differs from `rdpsnd`.
fn handle_audio_param_changed(
    _stream: &pw::stream::Stream,
    state: &mut ListenerState,
    id: u32,
    param: Option<&Pod>,
) {
    if id != libspa::param::ParamType::Format.as_raw() {
        return;
    }
    let Some(pod) = param else {
        return;
    };
    let mut info = AudioInfoRaw::new();
    if info.parse(pod).is_ok() {
        let pw_rate = info.rate();
        let pw_channels = info.channels();
        let pw_format = info.format();
        if pw_rate != state.config.sample_rate
            || pw_channels != u32::from(state.config.channels)
            || pw_format != SpaAudioFormat::S16LE
        {
            warn!(
                pw_rate,
                pw_channels,
                ?pw_format,
                rdp_rate = state.config.sample_rate,
                rdp_channels = state.config.channels,
                "PipeWire audio format differs from negotiated rdpsnd format"
            );
        } else {
            debug!(
                pw_rate,
                pw_channels,
                ?pw_format,
                "PipeWire audio stream format confirmed"
            );
        }
    }
}

/// Handles a single `PipeWire` audio process callback, pushing aligned PCM slices into `state`.
fn process_audio_buffer(stream: &pw::stream::Stream, state: &mut ListenerState) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let datas = buffer.datas_mut();
    let Some(data) = datas.first_mut() else {
        return;
    };
    let chunk = data.chunk();
    let Ok(offset) = usize::try_from(chunk.offset()) else {
        return;
    };
    let Ok(size) = usize::try_from(chunk.size()) else {
        return;
    };
    if size == 0 {
        return;
    }
    let Some(slice) = data.data() else {
        return;
    };
    let end = offset.saturating_add(size).min(slice.len());
    let Some(pcm) = slice.get(offset..end) else {
        return;
    };
    if !state.logged_first_callback {
        state.logged_first_callback = true;
        let frame_bytes = state.config.bytes_per_frame().max(1);
        let frames = pcm.len().checked_div(frame_bytes).unwrap_or(0);
        info!(
            bytes = pcm.len(),
            frames,
            sample_rate = state.config.sample_rate,
            "First PipeWire audio callback received"
        );
    }
    let now_ms = u32::try_from(state.started_at.elapsed().as_millis() & 0xFFFF_FFFF).unwrap_or(0);
    state.packetizer.push_bytes(pcm, now_ms, |pkt, ts_ms| {
        if state
            .sender
            .send(ServerEvent::Rdpsnd(RdpsndServerMessage::Wave(
                pkt.to_vec(),
                ts_ms,
            )))
            .is_err()
        {
            warn!("RDP server event channel closed while streaming audio");
        }
    });
}

/// Runs the dedicated `PipeWire` sink-monitor capture loop until [`ControlMessage::Stop`].
fn run_audio_capture_loop(
    config: PcmConfig,
    packetizer: AudioPacketizer,
    quantum_frames: usize,
    sender: mpsc::UnboundedSender<ServerEvent>,
    stop_rx: pw::channel::Receiver<ControlMessage>,
    ready_tx: &std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    let mainloop = match pw::main_loop::MainLoopRc::new(None) {
        Ok(ml) => ml,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("creating PipeWire MainLoop: {e}")));
            return;
        }
    };
    let context = match pw::context::ContextRc::new(&mainloop, None) {
        Ok(ctx) => ctx,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("creating PipeWire Context: {e}")));
            return;
        }
    };
    let core = match context.connect(None) {
        Ok(core) => core,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("connecting to PipeWire daemon: {e}")));
            return;
        }
    };

    let latency_prop = format!("{quantum_frames}/{}", config.sample_rate);
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => "Capture",
        *pw::keys::MEDIA_ROLE => "Screen",
        *pw::keys::APP_NAME => "ferrdp",
        *pw::keys::NODE_NAME => "ferrdp-audio-capture",
        *pw::keys::NODE_DESCRIPTION => "ferrdp Remote Audio",
        *pw::keys::STREAM_CAPTURE_SINK => "true",
        *pw::keys::NODE_LATENCY => latency_prop,
    };

    let stream = match pw::stream::StreamBox::new(&core, "ferrdp-audio-capture", props) {
        Ok(s) => s,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("creating PipeWire Stream: {e}")));
            return;
        }
    };

    let state = ListenerState {
        config,
        packetizer,
        sender,
        started_at: Instant::now(),
        logged_first_callback: false,
    };
    let _listener = match stream
        .add_local_listener_with_user_data(state)
        .param_changed(handle_audio_param_changed)
        .process(process_audio_buffer)
        .register()
    {
        Ok(l) => l,
        Err(e) => {
            let _ = ready_tx.send(Err(format!("registering PipeWire listener: {e}")));
            return;
        }
    };

    let pod_bytes = match build_audio_format_pod(config) {
        Ok(b) => b,
        Err(err) => {
            let _ = ready_tx.send(Err(err));
            return;
        }
    };
    let Some(pod) = Pod::from_bytes(&pod_bytes) else {
        let _ = ready_tx.send(Err("invalid PipeWire audio pod".to_string()));
        return;
    };

    let mut params = [pod];
    if let Err(e) = stream.connect(
        libspa::utils::Direction::Input,
        None,
        pw::stream::StreamFlags::AUTOCONNECT
            | pw::stream::StreamFlags::MAP_BUFFERS
            | pw::stream::StreamFlags::RT_PROCESS,
        &mut params,
    ) {
        let _ = ready_tx.send(Err(format!("connecting PipeWire audio stream: {e}")));
        return;
    }

    let mainloop_weak = mainloop.downgrade();
    let _stop_attached = stop_rx.attach(mainloop.loop_(), move |msg| match msg {
        ControlMessage::Stop => {
            if let Some(ml) = mainloop_weak.upgrade() {
                ml.quit();
            }
        }
    });

    let _ = ready_tx.send(Ok(()));
    mainloop.run();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snaps_target_latency_to_power_of_two_quantum() {
        assert_eq!(preferred_quantum_frames(48_000, 5), 256);
        assert_eq!(preferred_quantum_frames(48_000, 10), 512);
        assert_eq!(preferred_quantum_frames(48_000, 20), 1024);
        assert_eq!(preferred_quantum_frames(44_100, 5), 256);
    }

    #[test]
    fn passes_through_small_and_1024_frame_callbacks_without_runt_splits() {
        let cfg = PcmConfig {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
        };
        let mut chunker = PcmChunker::new(cfg, MAX_PACKET_FRAMES);
        let mut emitted = Vec::new();
        // 512 stereo 16-bit frames = 2048 bytes (~10.67 ms at 48 kHz).
        let q512_bytes = 512 * 4;
        // 1024 stereo 16-bit frames = 4096 bytes (~21.33 ms at 48 kHz).
        let q1024_bytes = 1024 * 4;

        // Initial silence is gated immediately.
        chunker.push_bytes(&vec![0u8; q512_bytes * 2], 0, |pkt, ts| {
            emitted.push((pkt.len(), ts));
        });
        assert_eq!(emitted, Vec::<(usize, u32)>::new());

        // 512-frame callback emits as one packet without re-chunking wait.
        chunker.push_bytes(&vec![0x11u8; q512_bytes], 21, |pkt, ts| {
            emitted.push((pkt.len(), ts));
        });
        // 1024-frame callback emits intact as a single 4096-byte packet (no 3840+256 runt split).
        chunker.push_bytes(&vec![0x22u8; q1024_bytes], 32, |pkt, ts| {
            emitted.push((pkt.len(), ts));
        });
        assert_eq!(emitted, vec![(q512_bytes, 21), (q1024_bytes, 32)]);
    }

    #[test]
    fn offers_aac_before_pcm_when_available_and_honors_pcm_override() {
        let with_aac = build_offered_formats(true, false, false, 128_000);
        assert_eq!(with_aac.len(), 6);
        assert_eq!(with_aac[0].format, WaveFormat::AAC_MS);
        assert_eq!(with_aac[0].n_samples_per_sec, 44_100);
        assert_eq!(with_aac[0].n_avg_bytes_per_sec, 16_000);
        assert_eq!(with_aac[0].data, None);
        assert_eq!(with_aac[1].format, WaveFormat::AAC_MS);
        assert_eq!(with_aac[1].n_samples_per_sec, 48_000);
        assert_eq!(with_aac[2].format, WaveFormat::PCM);

        let forced_pcm = build_offered_formats(true, false, true, 128_000);
        assert_eq!(forced_pcm.len(), 4);
        assert!(forced_pcm.iter().all(|f| f.format == WaveFormat::PCM));

        let no_aac = build_offered_formats(false, true, false, 128_000);
        assert_eq!(no_aac.len(), 4);
        assert_eq!(no_aac[0].n_samples_per_sec, 48_000);
    }

    #[test]
    fn packetizes_pcm_chunks_into_aac_frames_and_gates_silence() {
        if !fdk_aac_dyn::is_available() {
            return;
        }
        let cfg = PcmConfig {
            sample_rate: 44_100,
            channels: 2,
            bits_per_sample: 16,
        };
        let encoder = AacEncoder::new(AacEncoderConfig {
            sample_rate: cfg.sample_rate,
            channels: cfg.channels,
            bitrate_bps: 128_000,
        })
        .expect("fdk-aac encoder should initialize");
        let mut packetizer = AacPacketizer::new(cfg, encoder);

        let mut packets = Vec::new();
        // Initial silence must be gated with zero emitted packets.
        packetizer.push_bytes(&vec![0u8; 4096 * 2], 0, |pkt, ts| {
            packets.push((pkt.len(), ts));
        });
        assert_eq!(packets, Vec::<(usize, u32)>::new());

        // Feed 4096 frames (8 * 512-frame PipeWire callbacks) of audible stereo PCM.
        let mut chunk = Vec::with_capacity(512 * 4);
        for i in 0..512i16 {
            let sample = i.saturating_mul(40);
            chunk.extend_from_slice(&sample.to_le_bytes());
            chunk.extend_from_slice(&sample.to_le_bytes());
        }
        for idx in 0..8u32 {
            packetizer.push_bytes(&chunk, idx.saturating_mul(11), |pkt, ts| {
                packets.push((pkt.len(), ts));
            });
        }
        assert!(
            packets.len() >= 3,
            "expected at least 3 AAC access units from 4096 frames, got {}",
            packets.len()
        );
        assert!(
            packets.iter().all(|(len, _)| *len > 0 && *len < 1500),
            "each compressed AAC access unit should be compact: {packets:?}"
        );
    }
}
