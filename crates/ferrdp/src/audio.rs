// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::fmt;
use std::sync::{Arc, Mutex, Once};
use std::thread::{self, JoinHandle};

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

/// Default audio packet duration sent over `rdpsnd` (20 ms = 960 frames at 48 kHz).
pub const DEFAULT_PACKET_MS: u32 = 20;

/// Number of consecutive silent packets to emit before gating idle silence (~240 ms tail).
const SILENCE_TAIL_PACKETS: u32 = 12;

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

/// Accumulates arbitrary-sized `PipeWire` PCM chunks into steady fixed-duration
/// packets with monotonic timestamps and idle silence gating.
pub struct PcmChunker {
    /// Active PCM sample rate, channels, and bit depth.
    config: PcmConfig,
    /// Number of PCM frames per emitted `rdpsnd` wave packet.
    packet_frames: usize,
    /// Number of bytes per emitted `rdpsnd` wave packet.
    packet_bytes: usize,
    /// Buffered leftover PCM bytes awaiting a full packet boundary.
    pending: Vec<u8>,
    /// Cumulative PCM frames emitted or gated for timestamp calculation.
    total_frames_processed: u64,
    /// Count of consecutive all-zero packets seen since the last non-silent packet.
    consecutive_silent_packets: u32,
}

impl PcmChunker {
    /// Creates a new [`PcmChunker`] targeting `packet_ms` milliseconds per packet.
    pub fn new(config: PcmConfig, packet_ms: u32) -> Self {
        let packet_frames = config.frames_for_ms(packet_ms).max(1);
        let packet_bytes = packet_frames.saturating_mul(config.bytes_per_frame());
        Self {
            config,
            packet_frames,
            packet_bytes,
            pending: Vec::with_capacity(packet_bytes.saturating_mul(2)),
            total_frames_processed: 0,
            consecutive_silent_packets: SILENCE_TAIL_PACKETS,
        }
    }

    /// Appends raw PCM bytes and invokes `emit` for each complete non-gated packet.
    pub fn push_bytes(&mut self, bytes: &[u8], mut emit: impl FnMut(&[u8], u32)) {
        if bytes.is_empty() || self.packet_bytes == 0 {
            return;
        }

        let frame_bytes = self.config.bytes_per_frame();
        if frame_bytes == 0 {
            return;
        }
        let aligned_len = bytes
            .len()
            .saturating_sub(bytes.len().checked_rem(frame_bytes).unwrap_or(0));
        let Some(aligned) = bytes.get(..aligned_len) else {
            return;
        };
        self.pending.extend_from_slice(aligned);

        let mut consumed = 0usize;
        while self.pending.len().saturating_sub(consumed) >= self.packet_bytes {
            let chunk_end = consumed.saturating_add(self.packet_bytes);
            let Some(chunk) = self.pending.get(consumed..chunk_end) else {
                break;
            };
            let timestamp_ms = self.current_timestamp_ms();
            self.total_frames_processed = self
                .total_frames_processed
                .saturating_add(u64::try_from(self.packet_frames).unwrap_or(u64::MAX));

            if chunk.iter().all(|&b| b == 0) {
                if self.consecutive_silent_packets < SILENCE_TAIL_PACKETS {
                    self.consecutive_silent_packets =
                        self.consecutive_silent_packets.saturating_add(1);
                    emit(chunk, timestamp_ms);
                }
            } else {
                self.consecutive_silent_packets = 0;
                emit(chunk, timestamp_ms);
            }

            consumed = chunk_end;
        }

        if consumed > 0 {
            self.pending.drain(..consumed);
        }
    }

    /// Computes the wrapping 32-bit `rdpsnd` timestamp in milliseconds for the next packet.
    fn current_timestamp_ms(&self) -> u32 {
        let ms = self
            .total_frames_processed
            .saturating_mul(1000)
            .checked_div(u64::from(self.config.sample_rate))
            .unwrap_or(0);
        u32::try_from(ms & 0xFFFF_FFFF).unwrap_or(0)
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
    /// Creates a new `rdpsnd` handler advertising standard 16-bit PCM formats.
    fn new(sender: Option<mpsc::UnboundedSender<ServerEvent>>) -> Self {
        Self {
            formats: vec![
                pcm_audio_format(2, 48_000, 16),
                pcm_audio_format(2, 44_100, 16),
                pcm_audio_format(1, 48_000, 16),
                pcm_audio_format(1, 44_100, 16),
            ],
            sender,
            running: None,
        }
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
                "unsupported negotiated PCM format: {config:?}"
            ))));
        }

        let Some(sender) = self.sender.clone() else {
            return Err(Box::new(AudioInitError(
                "RDP server event sender not initialized".to_string(),
            )));
        };

        PW_INIT.call_once(pw::init);

        let (stop_tx, stop_rx) = pw::channel::channel::<ControlMessage>();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);

        let thread = thread::Builder::new()
            .name("ferrdp_audio_pw".to_string())
            .spawn(move || {
                run_audio_capture_loop(config, sender, stop_rx, &ready_tx);
            })
            .map_err(|e| -> Box<dyn RdpsndError> {
                Box::new(AudioInitError(format!(
                    "spawning PipeWire audio thread: {e}"
                )))
            })?;

        match ready_rx.recv() {
            Ok(Ok(())) => {
                info!(
                    sample_rate = config.sample_rate,
                    channels = config.channels,
                    bits = config.bits_per_sample,
                    "Started PipeWire rdpsnd audio capture"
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
    /// Fixed-duration packet chunker and silence gate.
    chunker: PcmChunker,
    /// Server event channel receiving `RdpsndServerMessage::Wave` packets.
    sender: mpsc::UnboundedSender<ServerEvent>,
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
    state.chunker.push_bytes(pcm, |pkt, ts_ms| {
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

    let latency_frames = config.frames_for_ms(DEFAULT_PACKET_MS);
    let latency_prop = format!("{latency_frames}/{}", config.sample_rate);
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
        chunker: PcmChunker::new(config, DEFAULT_PACKET_MS),
        sender,
    };
    let _listener = match stream
        .add_local_listener_with_user_data(state)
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
    fn chunker_splits_20ms_packets_and_gates_silence() {
        let cfg = PcmConfig {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
        };
        let mut chunker = PcmChunker::new(cfg, DEFAULT_PACKET_MS);
        let mut emitted = Vec::new();

        // Initial silence is gated.
        chunker.push_bytes(&vec![0u8; 3840 * 2], |pkt, ts| {
            emitted.push((pkt.len(), ts));
        });
        assert_eq!(emitted, Vec::<(usize, u32)>::new());

        // Non-zero audio emits immediately at its monotonic timestamp.
        chunker.push_bytes(&vec![0x11u8; 3840], |pkt, ts| emitted.push((pkt.len(), ts)));
        assert_eq!(emitted, vec![(3840, 40)]);
    }
}
