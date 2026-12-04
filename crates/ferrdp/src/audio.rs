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

static PW_INIT: Once = Once::new();

/// Default audio packet duration sent over `rdpsnd` (20 ms = 960 frames at 48 kHz).
pub const DEFAULT_PACKET_MS: u32 = 20;

/// Number of consecutive silent packets to emit before gating idle silence (~240 ms tail).
const SILENCE_TAIL_PACKETS: u32 = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PcmConfig {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
}

impl PcmConfig {
    pub const fn bytes_per_frame(self) -> usize {
        (self.channels as usize) * ((self.bits_per_sample as usize) / 8)
    }

    pub const fn frames_for_ms(self, duration_ms: u32) -> usize {
        ((self.sample_rate as u64 * duration_ms as u64) / 1000) as usize
    }

    pub const fn is_valid(self) -> bool {
        self.bits_per_sample == 16
            && (self.channels == 1 || self.channels == 2)
            && matches!(
                self.sample_rate,
                16_000 | 22_050 | 24_000 | 32_000 | 44_100 | 48_000
            )
    }
}

/// Accumulates arbitrary-sized PipeWire PCM chunks into steady fixed-duration
/// packets with monotonic timestamps and idle silence gating.
pub struct PcmChunker {
    config: PcmConfig,
    packet_frames: usize,
    packet_bytes: usize,
    pending: Vec<u8>,
    total_frames_processed: u64,
    consecutive_silent_packets: u32,
}

impl PcmChunker {
    pub fn new(config: PcmConfig, packet_ms: u32) -> Self {
        let packet_frames = config.frames_for_ms(packet_ms).max(1);
        let packet_bytes = packet_frames * config.bytes_per_frame();
        Self {
            config,
            packet_frames,
            packet_bytes,
            pending: Vec::with_capacity(packet_bytes * 2),
            total_frames_processed: 0,
            consecutive_silent_packets: SILENCE_TAIL_PACKETS,
        }
    }

    pub fn push_bytes(&mut self, bytes: &[u8], mut emit: impl FnMut(&[u8], u32)) {
        if bytes.is_empty() || self.packet_bytes == 0 {
            return;
        }

        let frame_bytes = self.config.bytes_per_frame();
        let aligned_len = bytes.len() - (bytes.len() % frame_bytes);
        self.pending.extend_from_slice(&bytes[..aligned_len]);

        let mut consumed = 0;
        while self.pending.len() - consumed >= self.packet_bytes {
            let chunk = &self.pending[consumed..consumed + self.packet_bytes];
            let timestamp_ms = self.current_timestamp_ms();
            self.total_frames_processed = self
                .total_frames_processed
                .saturating_add(self.packet_frames as u64);

            if chunk.iter().all(|&b| b == 0) {
                if self.consecutive_silent_packets < SILENCE_TAIL_PACKETS {
                    self.consecutive_silent_packets += 1;
                    emit(chunk, timestamp_ms);
                }
            } else {
                self.consecutive_silent_packets = 0;
                emit(chunk, timestamp_ms);
            }

            consumed += self.packet_bytes;
        }

        if consumed > 0 {
            self.pending.drain(..consumed);
        }
    }

    fn current_timestamp_ms(&self) -> u32 {
        let ms = (self.total_frames_processed * 1000) / u64::from(self.config.sample_rate);
        (ms & 0xFFFF_FFFF) as u32
    }
}

#[derive(Debug)]
struct AudioInitError(String);

impl fmt::Display for AudioInitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AudioInitError {}

enum ControlMessage {
    Stop,
}

struct RunningCapture {
    stop_tx: pw::channel::Sender<ControlMessage>,
    thread: JoinHandle<()>,
}

/// Factory wired into `ironrdp_server::RdpServer::builder().with_sound_factory(...)`.
pub struct PipeWireSoundFactory {
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<ServerEvent>>>>,
}

impl PipeWireSoundFactory {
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

pub struct PipeWireSoundHandler {
    formats: Vec<AudioFormat>,
    sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    running: Option<RunningCapture>,
}

impl fmt::Debug for PipeWireSoundHandler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PipeWireSoundHandler")
            .field("formats", &self.formats.len())
            .field("running", &self.running.is_some())
            .finish()
    }
}

impl PipeWireSoundHandler {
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

fn pcm_audio_format(channels: u16, sample_rate: u32, bits_per_sample: u16) -> AudioFormat {
    let block_align = channels * (bits_per_sample / 8);
    AudioFormat {
        format: WaveFormat::PCM,
        n_channels: channels,
        n_samples_per_sec: sample_rate,
        n_avg_bytes_per_sec: sample_rate * u32::from(block_align),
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
                run_audio_capture_loop(config, sender, stop_rx, ready_tx);
            })
            .map_err(|e| {
                Box::new(AudioInitError(format!(
                    "spawning PipeWire audio thread: {e}"
                ))) as Box<dyn RdpsndError>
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

struct ListenerState {
    chunker: PcmChunker,
    sender: mpsc::UnboundedSender<ServerEvent>,
}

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

fn run_audio_capture_loop(
    config: PcmConfig,
    sender: mpsc::UnboundedSender<ServerEvent>,
    stop_rx: pw::channel::Receiver<ControlMessage>,
    ready_tx: std::sync::mpsc::SyncSender<Result<(), String>>,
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
        .process(|stream, state| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let datas = buffer.datas_mut();
            let Some(data) = datas.first_mut() else {
                return;
            };
            let chunk = data.chunk();
            let offset = chunk.offset() as usize;
            let size = chunk.size() as usize;
            if size == 0 {
                return;
            }
            let Some(slice) = data.data() else {
                return;
            };
            let end = offset.saturating_add(size).min(slice.len());
            if offset >= end {
                return;
            }
            state.chunker.push_bytes(&slice[offset..end], |pkt, ts_ms| {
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
        })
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
            emitted.push((pkt.len(), ts))
        });
        assert!(emitted.is_empty());

        // Non-zero audio emits immediately at its monotonic timestamp.
        chunker.push_bytes(&vec![0x11u8; 3840], |pkt, ts| emitted.push((pkt.len(), ts)));
        assert_eq!(emitted, vec![(3840, 40)]);
    }
}
