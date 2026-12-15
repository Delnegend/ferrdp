// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Server-side `MS-RDPEAI` (`AUDIO_INPUT`) microphone redirection Dynamic Virtual Channel
//! bridged to a `PipeWire` virtual audio source (`Audio/Source/Virtual`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ironrdp_core::impl_as_any;
use ironrdp_dvc::{DrdynvcServer, DvcMessage, DvcProcessor, DvcServerProcessor};
use ironrdp_pdu::PduResult;
use ironrdp_server::{DvcServerFactory, ServerEvent, ServerEventSender};
use libspa::pod::Pod;
use pipewire as pw;
use pw::properties::properties;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::pw_util::{PipeWireThread, build_s16le_format_pod};
use crate::util::RawPdu;

/// Official `MS-RDPEAI` Dynamic Virtual Channel name.
pub const AUDIO_INPUT_CHANNEL_NAME: &str = "AUDIO_INPUT";

/// `MS-RDPEAI` PDU type: protocol version negotiation (`MSG_SNDIN_VERSION`).
const MSG_SNDIN_VERSION: u8 = 0x01;
/// `MS-RDPEAI` PDU type: supported sound formats exchange (`MSG_SNDIN_FORMATS`).
const MSG_SNDIN_FORMATS: u8 = 0x02;
/// `MS-RDPEAI` PDU type: server request to open client microphone (`MSG_SNDIN_OPEN`).
const MSG_SNDIN_OPEN: u8 = 0x03;
/// `MS-RDPEAI` PDU type: client reply to `MSG_SNDIN_OPEN` (`MSG_SNDIN_OPEN_REPLY`).
const MSG_SNDIN_OPEN_REPLY: u8 = 0x04;
/// `MS-RDPEAI` PDU type: incoming audio data notification (`MSG_SNDIN_DATA_INCOMING`).
const MSG_SNDIN_DATA_INCOMING: u8 = 0x05;
/// `MS-RDPEAI` PDU type: compressed or PCM microphone audio payload (`MSG_SNDIN_DATA`).
const MSG_SNDIN_DATA: u8 = 0x06;
/// `MS-RDPEAI` PDU type: active capture format change (`MSG_SNDIN_FORMATCHANGE`).
const MSG_SNDIN_FORMATCHANGE: u8 = 0x07;

/// `MS-RDPEAI` protocol version 1 (universally supported by Windows, macOS, and `FreeRDP` clients).
const RDPEAI_VERSION_1: u32 = 1;
/// Standard linear PCM wave format tag (`WAVE_FORMAT_PCM`).
const WAVE_FORMAT_PCM: u16 = 0x0001;
/// Maximum ring-buffer depth in milliseconds before dropping oldest samples to bound latency.
const MAX_RING_BUFFER_MS: u32 = 200;
/// Target frames-per-packet duration in milliseconds requested in `MSG_SNDIN_OPEN`.
const OPEN_PACKET_MS: u32 = 20;

/// Uncompressed `AUDIO_FORMAT` descriptor used in `MS-RDPEAI` `MSG_SNDIN_FORMATS` and `MSG_SNDIN_OPEN`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioInputFormat {
    /// WAVE format tag (`0x0001` = PCM).
    pub format_tag: u16,
    /// Number of channels (`1` = mono, `2` = stereo).
    pub channels: u16,
    /// Sample rate in Hz (e.g. `48_000` or `44_100`).
    pub sample_rate: u32,
    /// Average bytes per second (`sample_rate * block_align`).
    pub avg_bytes_per_sec: u32,
    /// Bytes per multi-channel frame (`channels * bits_per_sample / 8`).
    pub block_align: u16,
    /// Sample bit depth (`16`).
    pub bits_per_sample: u16,
    /// Optional codec-specific extra bytes.
    pub extra_data: Vec<u8>,
}

impl AudioInputFormat {
    /// Constructs a 16-bit linear PCM [`AudioInputFormat`].
    pub fn pcm(channels: u16, sample_rate: u32) -> Self {
        let block_align = channels.saturating_mul(2);
        Self {
            format_tag: WAVE_FORMAT_PCM,
            channels,
            sample_rate,
            avg_bytes_per_sec: sample_rate.saturating_mul(u32::from(block_align)),
            block_align,
            bits_per_sample: 16,
            extra_data: Vec::new(),
        }
    }

    /// Returns `true` when this format is a 16-bit PCM configuration supported by our `PipeWire` source.
    pub const fn is_supported_pcm(&self) -> bool {
        self.format_tag == WAVE_FORMAT_PCM
            && self.bits_per_sample == 16
            && (self.channels == 1 || self.channels == 2)
            && matches!(
                self.sample_rate,
                16_000 | 22_050 | 24_000 | 32_000 | 44_100 | 48_000
            )
    }

    /// Returns the encoded wire size of this `AUDIO_FORMAT` structure in bytes.
    pub const fn wire_size(&self) -> usize {
        18usize.saturating_add(self.extra_data.len())
    }

    /// Writes this `AUDIO_FORMAT` structure into `dst`.
    fn write_to(&self, dst: &mut Vec<u8>) {
        dst.extend_from_slice(&self.format_tag.to_le_bytes());
        dst.extend_from_slice(&self.channels.to_le_bytes());
        dst.extend_from_slice(&self.sample_rate.to_le_bytes());
        dst.extend_from_slice(&self.avg_bytes_per_sec.to_le_bytes());
        dst.extend_from_slice(&self.block_align.to_le_bytes());
        dst.extend_from_slice(&self.bits_per_sample.to_le_bytes());
        let cb_size = u16::try_from(self.extra_data.len()).unwrap_or(0);
        dst.extend_from_slice(&cb_size.to_le_bytes());
        dst.extend_from_slice(&self.extra_data);
    }

    /// Parses one `AUDIO_FORMAT` structure starting at `*pos` in `buf`.
    fn read_from(buf: &[u8], pos: &mut usize) -> Option<Self> {
        let header = buf.get(*pos..pos.saturating_add(18))?;
        let format_tag = u16::from_le_bytes([*header.first()?, *header.get(1)?]);
        let channels = u16::from_le_bytes([*header.get(2)?, *header.get(3)?]);
        let sample_rate = u32::from_le_bytes([
            *header.get(4)?,
            *header.get(5)?,
            *header.get(6)?,
            *header.get(7)?,
        ]);
        let avg_bytes_per_sec = u32::from_le_bytes([
            *header.get(8)?,
            *header.get(9)?,
            *header.get(10)?,
            *header.get(11)?,
        ]);
        let block_align = u16::from_le_bytes([*header.get(12)?, *header.get(13)?]);
        let bits_per_sample = u16::from_le_bytes([*header.get(14)?, *header.get(15)?]);
        let cb_size = usize::from(u16::from_le_bytes([*header.get(16)?, *header.get(17)?]));
        let data_start = pos.saturating_add(18);
        let data_end = data_start.saturating_add(cb_size);
        let extra_data = buf.get(data_start..data_end)?.to_vec();
        *pos = data_end;
        Some(Self {
            format_tag,
            channels,
            sample_rate,
            avg_bytes_per_sec,
            block_align,
            bits_per_sample,
            extra_data,
        })
    }
}

/// Encodes `MSG_SNDIN_VERSION` (`5` bytes).
pub fn encode_version_pdu(version: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(5);
    out.push(MSG_SNDIN_VERSION);
    out.extend_from_slice(&version.to_le_bytes());
    out
}

/// Encodes `MSG_SNDIN_FORMATS` containing the server's preferred PCM microphone formats.
pub fn encode_formats_pdu(formats: &[AudioInputFormat]) -> Vec<u8> {
    let formats_bytes: usize = formats.iter().map(AudioInputFormat::wire_size).sum();
    let total_size = 9usize.saturating_add(formats_bytes);
    let mut out = Vec::with_capacity(total_size);
    out.push(MSG_SNDIN_FORMATS);
    let count = u32::try_from(formats.len()).unwrap_or(0);
    let total_u32 = u32::try_from(total_size).unwrap_or(0);
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&total_u32.to_le_bytes());
    for fmt in formats {
        fmt.write_to(&mut out);
    }
    out
}

/// Decodes a client `MSG_SNDIN_FORMATS` PDU body (starting after `MessageId`) into formats.
pub fn decode_client_formats(body: &[u8]) -> Option<Vec<AudioInputFormat>> {
    let header = body.get(..8)?;
    let count = usize::try_from(u32::from_le_bytes([
        *header.first()?,
        *header.get(1)?,
        *header.get(2)?,
        *header.get(3)?,
    ]))
    .ok()?
    .min(64);
    let _cb_size_packet = u32::from_le_bytes([
        *header.get(4)?,
        *header.get(5)?,
        *header.get(6)?,
        *header.get(7)?,
    ]);
    let mut pos = 8usize;
    let mut formats = Vec::with_capacity(count);
    for _ in 0..count {
        formats.push(AudioInputFormat::read_from(body, &mut pos)?);
    }
    Some(formats)
}

/// Encodes `MSG_SNDIN_OPEN` requesting microphone capture at `initial_format_idx`.
pub fn encode_open_pdu(
    frames_per_packet: u32,
    initial_format_idx: u32,
    capture_format: &AudioInputFormat,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(9usize.saturating_add(capture_format.wire_size()));
    out.push(MSG_SNDIN_OPEN);
    out.extend_from_slice(&frames_per_packet.to_le_bytes());
    out.extend_from_slice(&initial_format_idx.to_le_bytes());
    capture_format.write_to(&mut out);
    out
}

/// Selects the highest-preference supported 16-bit PCM format from the client's offered list,
/// returning `(client_index, format)`.
pub fn pick_best_client_format(
    client_formats: &[AudioInputFormat],
) -> Option<(u32, AudioInputFormat)> {
    let preferred = [
        (48_000u32, 1u16),
        (48_000, 2),
        (44_100, 1),
        (44_100, 2),
        (32_000, 1),
        (24_000, 1),
        (16_000, 1),
    ];
    for (rate, ch) in preferred {
        if let Some((idx, fmt)) = client_formats
            .iter()
            .enumerate()
            .find(|(_, f)| f.is_supported_pcm() && f.sample_rate == rate && f.channels == ch)
            && let Ok(idx_u32) = u32::try_from(idx)
        {
            return Some((idx_u32, fmt.clone()));
        }
    }
    client_formats
        .iter()
        .enumerate()
        .find(|(_, f)| f.is_supported_pcm())
        .and_then(|(idx, fmt)| u32::try_from(idx).ok().map(|i| (i, fmt.clone())))
}

/// Bounded PCM byte ring buffer decoupling incoming DVC audio callbacks from `PipeWire`'s
/// real-time virtual microphone output loop.
#[derive(Clone)]
pub struct MicRingBuffer {
    /// Synchronized FIFO byte queue.
    queue: Arc<Mutex<VecDeque<u8>>>,
    /// Hard byte cap (~200 ms of PCM) preventing unbounded latency growth.
    max_bytes: usize,
}

impl MicRingBuffer {
    /// Creates a ring buffer sized for up to `MAX_RING_BUFFER_MS` of `format`.
    pub fn new(format: &AudioInputFormat) -> Self {
        let frame_bytes = usize::from(format.channels).saturating_mul(2).max(2);
        let frames_cap = u64::from(format.sample_rate)
            .saturating_mul(u64::from(MAX_RING_BUFFER_MS))
            .checked_div(1000)
            .unwrap_or(9600);
        let max_bytes = usize::try_from(frames_cap)
            .unwrap_or(9600)
            .saturating_mul(frame_bytes)
            .max(frame_bytes);
        Self {
            queue: Arc::new(Mutex::new(VecDeque::with_capacity(max_bytes))),
            max_bytes,
        }
    }

    /// Appends incoming PCM bytes, trimming oldest frame-aligned samples if the buffer exceeds capacity.
    pub fn push(&self, pcm: &[u8], frame_bytes: usize) {
        if pcm.is_empty() {
            return;
        }
        let Ok(mut guard) = self.queue.lock() else {
            return;
        };
        guard.extend(pcm.iter().copied());
        if guard.len() > self.max_bytes {
            let overflow = guard.len().saturating_sub(self.max_bytes);
            let align = frame_bytes.max(1);
            let drop_bytes = overflow
                .saturating_add(align.saturating_sub(1))
                .checked_div(align)
                .unwrap_or(0)
                .saturating_mul(align)
                .min(guard.len());
            guard.drain(..drop_bytes);
        }
    }

    /// Pops up to `dst.len()` PCM bytes into `dst`, zero-filling any remaining bytes with silence.
    pub fn pop_into(&self, dst: &mut [u8]) -> usize {
        let mut copied = 0usize;
        if let Ok(mut guard) = self.queue.lock() {
            let avail = guard.len().min(dst.len());
            for slot in dst.iter_mut().take(avail) {
                if let Some(byte) = guard.pop_front() {
                    *slot = byte;
                    copied = copied.saturating_add(1);
                }
            }
        }
        if let Some(tail) = dst.get_mut(copied..) {
            tail.fill(0);
        }
        copied
    }
}

/// Live `PipeWire` virtual microphone node (`Audio/Source/Virtual`) fed by incoming RDP audio.
struct VirtualMicSource {
    /// Ring buffer receiving PCM bytes from `MSG_SNDIN_DATA`.
    ring: MicRingBuffer,
    /// Bytes per multi-channel PCM frame.
    frame_bytes: usize,
    /// Dedicated `PipeWire` mainloop worker stopped automatically on drop.
    _worker: PipeWireThread,
}

impl VirtualMicSource {
    /// Spawns a `PipeWire` `Audio/Source/Virtual` node matching `format`.
    fn start(format: &AudioInputFormat) -> Result<Self, String> {
        let ring = MicRingBuffer::new(format);
        let ring_clone = ring.clone();
        let format_clone = format.clone();
        let frame_bytes = usize::from(format.channels).saturating_mul(2).max(2);

        let worker = PipeWireThread::spawn(
            "ferrdp_mic_pw",
            "virtual mic",
            move |_ml, context, run_loop| {
                run_virtual_mic_loop(context, &format_clone, &ring_clone, run_loop)
            },
        )?;

        Ok(Self {
            ring,
            frame_bytes,
            _worker: worker,
        })
    }

    /// Feeds raw S16LE PCM samples from `MSG_SNDIN_DATA` into the virtual microphone ring buffer.
    fn push_pcm(&self, pcm: &[u8]) {
        self.ring.push(pcm, self.frame_bytes);
    }
}

/// `PipeWire` output callback filling one virtual microphone buffer from the ring buffer.
fn process_virtual_mic_buffer(
    stream: &pw::stream::Stream,
    (ring, frame_bytes, default_bytes): &mut (MicRingBuffer, usize, usize),
) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let datas = buffer.datas_mut();
    let Some(data) = datas.first_mut() else {
        return;
    };
    let Some(slice) = data.data() else {
        return;
    };
    let aligned_max = slice
        .len()
        .checked_div(*frame_bytes)
        .unwrap_or(0)
        .saturating_mul(*frame_bytes);
    let write_len = (*default_bytes).min(aligned_max);
    if write_len == 0 {
        return;
    }
    if let Some(dst) = slice.get_mut(..write_len) {
        let _ = ring.pop_into(dst);
    }
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = i32::try_from(*frame_bytes).unwrap_or(4);
    *chunk.size_mut() = u32::try_from(write_len).unwrap_or(0);
}

/// Runs the `PipeWire` virtual microphone mainloop, streaming ring-buffer PCM into output buffers.
fn run_virtual_mic_loop(
    context: &pw::context::ContextRc,
    format: &AudioInputFormat,
    ring: &MicRingBuffer,
    run_loop: &mut dyn FnMut(),
) -> Result<(), String> {
    let core = context
        .connect(None)
        .map_err(|e| format!("connecting PipeWire mic core: {e}"))?;

    let channel_pos = if format.channels == 1 {
        "MONO"
    } else {
        "FL,FR"
    };
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CLASS => "Audio/Source/Virtual",
        *pw::keys::APP_NAME => "ferrdp",
        *pw::keys::NODE_NAME => "ferrdp-microphone",
        *pw::keys::NODE_DESCRIPTION => "ferrdp Remote Microphone",
        "audio.position" => channel_pos,
    };

    let stream = pw::stream::StreamBox::new(&core, "ferrdp-microphone", props)
        .map_err(|e| format!("creating PipeWire virtual mic Stream: {e}"))?;

    let frame_bytes = usize::from(format.channels).saturating_mul(2).max(2);
    let target_frames = u64::from(format.sample_rate)
        .saturating_mul(u64::from(OPEN_PACKET_MS))
        .checked_div(1000)
        .unwrap_or(960);
    let default_chunk_bytes = usize::try_from(target_frames)
        .unwrap_or(960)
        .saturating_mul(frame_bytes);
    let callback_ring = ring.clone();

    let _listener = stream
        .add_local_listener_with_user_data((callback_ring, frame_bytes, default_chunk_bytes))
        .process(process_virtual_mic_buffer)
        .register()
        .map_err(|e| format!("registering PipeWire mic listener: {e}"))?;

    let pod_bytes = build_s16le_format_pod(format.sample_rate, format.channels, "virtual mic")?;
    let pod = Pod::from_bytes(&pod_bytes).ok_or_else(|| "invalid PipeWire mic pod".to_string())?;

    let mut params = [pod];
    stream
        .connect(
            libspa::utils::Direction::Output,
            None,
            pw::stream::StreamFlags::MAP_BUFFERS | pw::stream::StreamFlags::RT_PROCESS,
            &mut params,
        )
        .map_err(|e| format!("connecting PipeWire virtual mic stream: {e}"))?;

    run_loop();
    Ok(())
}

/// Server-side `MS-RDPEAI` (`AUDIO_INPUT`) DVC processor managing microphone negotiation
/// and routing incoming PCM packets into a `PipeWire` virtual microphone source.
pub struct AudioInputProcessor {
    /// Preferred 16-bit PCM capture formats advertised to the RDP client.
    server_formats: Vec<AudioInputFormat>,
    /// Client-advertised formats retained for `MSG_SNDIN_FORMATCHANGE` lookups.
    client_formats: Vec<AudioInputFormat>,
    /// Active negotiated capture format pending or confirmed by `MSG_SNDIN_OPEN_REPLY`.
    active_format: Option<AudioInputFormat>,
    /// Active `PipeWire` virtual microphone source, created once `MSG_SNDIN_OPEN_REPLY` succeeds.
    virtual_mic: Option<VirtualMicSource>,
}

impl AudioInputProcessor {
    /// Creates a new `AUDIO_INPUT` processor offering 48 kHz and 44.1 kHz mono/stereo 16-bit PCM.
    pub fn new() -> Self {
        Self {
            server_formats: vec![
                AudioInputFormat::pcm(1, 48_000),
                AudioInputFormat::pcm(2, 48_000),
                AudioInputFormat::pcm(1, 44_100),
                AudioInputFormat::pcm(2, 44_100),
            ],
            client_formats: Vec::new(),
            active_format: None,
            virtual_mic: None,
        }
    }

    /// Starts or restarts the `PipeWire` virtual microphone node for `format`.
    fn start_virtual_mic(&mut self, format: &AudioInputFormat) {
        self.virtual_mic = None;
        match VirtualMicSource::start(format) {
            Ok(mic) => {
                info!(
                    sample_rate = format.sample_rate,
                    channels = format.channels,
                    "Started PipeWire virtual microphone (ferrdp-microphone) for RDP AUDIO_INPUT"
                );
                self.virtual_mic = Some(mic);
            }
            Err(err) => {
                warn!(
                    error = %err,
                    "Could not create PipeWire virtual microphone; incoming AUDIO_INPUT will be dropped"
                );
            }
        }
    }
}

impl_as_any!(AudioInputProcessor);

impl DvcProcessor for AudioInputProcessor {
    fn channel_name(&self) -> &'static str {
        AUDIO_INPUT_CHANNEL_NAME
    }

    fn start(&mut self, _channel_id: u32) -> PduResult<Vec<DvcMessage>> {
        debug!("Opening MS-RDPEAI AUDIO_INPUT microphone DVC channel");
        Ok(vec![Box::new(RawPdu {
            name: "MSG_SNDIN_VERSION",
            bytes: encode_version_pdu(RDPEAI_VERSION_1),
        })])
    }

    fn process(&mut self, _channel_id: u32, payload: &[u8]) -> PduResult<Vec<DvcMessage>> {
        let Some(&msg_id) = payload.first() else {
            return Ok(Vec::new());
        };
        let body = payload.get(1..).unwrap_or(&[]);

        match msg_id {
            MSG_SNDIN_VERSION => {
                let client_ver = body
                    .get(..4)
                    .and_then(|b| <[u8; 4]>::try_from(b).ok())
                    .map_or(0, u32::from_le_bytes);
                debug!(
                    client_ver,
                    "Received AUDIO_INPUT client version; sending supported PCM formats"
                );
                return Ok(vec![Box::new(RawPdu {
                    name: "MSG_SNDIN_FORMATS",
                    bytes: encode_formats_pdu(&self.server_formats),
                })]);
            }
            MSG_SNDIN_FORMATS => {
                let Some(formats) = decode_client_formats(body) else {
                    warn!("Failed decoding client AUDIO_INPUT formats PDU");
                    return Ok(Vec::new());
                };
                debug!(count = formats.len(), "Received client AUDIO_INPUT formats");
                self.client_formats = formats;
                if let Some((idx, chosen)) = pick_best_client_format(&self.client_formats) {
                    let frames_per_packet = u32::try_from(
                        u64::from(chosen.sample_rate)
                            .saturating_mul(u64::from(OPEN_PACKET_MS))
                            .checked_div(1000)
                            .unwrap_or(960),
                    )
                    .unwrap_or(960);
                    info!(
                        format_idx = idx,
                        sample_rate = chosen.sample_rate,
                        channels = chosen.channels,
                        frames_per_packet,
                        "Opening client RDP microphone (AUDIO_INPUT)"
                    );
                    let open_bytes = encode_open_pdu(frames_per_packet, idx, &chosen);
                    self.active_format = Some(chosen);
                    return Ok(vec![Box::new(RawPdu {
                        name: "MSG_SNDIN_OPEN",
                        bytes: open_bytes,
                    })]);
                }
                warn!("No compatible 16-bit PCM microphone format offered by RDP client");
            }
            MSG_SNDIN_OPEN_REPLY => {
                let result = body
                    .get(..4)
                    .and_then(|b| <[u8; 4]>::try_from(b).ok())
                    .map_or(u32::MAX, u32::from_le_bytes);
                if result == 0 {
                    if let Some(fmt) = self.active_format.clone() {
                        self.start_virtual_mic(&fmt);
                    }
                } else {
                    warn!(
                        result = format_args!("{result:#010x}"),
                        "Client declined AUDIO_INPUT microphone open request"
                    );
                    self.virtual_mic = None;
                }
            }
            MSG_SNDIN_DATA_INCOMING => {}
            MSG_SNDIN_DATA => {
                if let Some(ref mic) = self.virtual_mic {
                    mic.push_pcm(body);
                }
            }
            MSG_SNDIN_FORMATCHANGE => {
                if let Some(idx_bytes) = body.get(..4).and_then(|b| <[u8; 4]>::try_from(b).ok()) {
                    let idx = usize::try_from(u32::from_le_bytes(idx_bytes)).unwrap_or(usize::MAX);
                    if let Some(new_fmt) = self.client_formats.get(idx).cloned()
                        && new_fmt.is_supported_pcm()
                    {
                        info!(
                            sample_rate = new_fmt.sample_rate,
                            channels = new_fmt.channels,
                            "RDP AUDIO_INPUT client switched microphone format"
                        );
                        self.active_format = Some(new_fmt.clone());
                        if self.virtual_mic.is_some() {
                            self.start_virtual_mic(&new_fmt);
                        }
                    }
                }
            }
            other => {
                debug!(
                    msg_id = format_args!("{other:#04x}"),
                    "Ignoring unknown AUDIO_INPUT message"
                );
            }
        }

        Ok(Vec::new())
    }

    fn close(&mut self, _channel_id: u32) {
        if self.virtual_mic.take().is_some() {
            debug!("Closed PipeWire virtual microphone on AUDIO_INPUT channel close");
        }
    }
}

impl DvcServerProcessor for AudioInputProcessor {}

/// Factory registered via `RdpServer::builder().with_dvc_factory(...)` for `AUDIO_INPUT`.
pub struct AudioInputDvcFactory;

impl ServerEventSender for AudioInputDvcFactory {
    fn set_sender(&mut self, _sender: mpsc::UnboundedSender<ServerEvent>) {}
}

impl DvcServerFactory for AudioInputDvcFactory {
    fn attach_dvc(&self, dvc: DrdynvcServer) -> DrdynvcServer {
        dvc.with_dynamic_channel(AudioInputProcessor::new())
    }
}

#[cfg(test)]
mod tests {
    use ironrdp_core::encode_vec;

    use super::*;

    #[test]
    fn roundtrips_formats_open_and_version_pdus() {
        let ver = encode_version_pdu(RDPEAI_VERSION_1);
        assert_eq!(ver, [MSG_SNDIN_VERSION, 1, 0, 0, 0]);

        let offered = vec![
            AudioInputFormat::pcm(2, 44_100),
            AudioInputFormat::pcm(1, 48_000),
        ];
        let encoded = encode_formats_pdu(&offered);
        assert_eq!(encoded[0], MSG_SNDIN_FORMATS);
        let decoded = decode_client_formats(&encoded[1..]).expect("decode formats");
        assert_eq!(decoded, offered);

        // Prefers 48 kHz mono (index 1) over 44.1 kHz stereo (index 0).
        let (idx, best) = pick_best_client_format(&decoded).expect("pick format");
        assert_eq!(idx, 1);
        assert_eq!(best.sample_rate, 48_000);
        assert_eq!(best.channels, 1);

        let open = encode_open_pdu(960, idx, &best);
        assert_eq!(open[0], MSG_SNDIN_OPEN);
        assert_eq!(&open[1..5], &960u32.to_le_bytes());
        assert_eq!(&open[5..9], &1u32.to_le_bytes());
        assert_eq!(open.len(), 9 + 18);
    }

    #[test]
    fn drives_audio_input_handshake_state_machine() {
        let mut proc = AudioInputProcessor::new();
        let start_msgs = proc.start(1).expect("start");
        assert_eq!(start_msgs.len(), 1);
        let ver_wire = encode_vec(start_msgs[0].as_ref()).expect("encode version");
        assert_eq!(ver_wire, [MSG_SNDIN_VERSION, 1, 0, 0, 0]);

        // Client replies with MSG_SNDIN_VERSION -> server sends MSG_SNDIN_FORMATS.
        let fmt_msgs = proc
            .process(1, &[MSG_SNDIN_VERSION, 1, 0, 0, 0])
            .expect("process version");
        assert_eq!(fmt_msgs.len(), 1);
        let fmt_wire = encode_vec(fmt_msgs[0].as_ref()).expect("encode formats");
        assert_eq!(fmt_wire[0], MSG_SNDIN_FORMATS);

        // Client replies with MSG_SNDIN_FORMATS -> server sends MSG_SNDIN_OPEN.
        let client_fmts = encode_formats_pdu(&[AudioInputFormat::pcm(1, 48_000)]);
        let open_msgs = proc.process(1, &client_fmts).expect("process formats");
        assert_eq!(open_msgs.len(), 1);
        let open_wire = encode_vec(open_msgs[0].as_ref()).expect("encode open");
        assert_eq!(open_wire[0], MSG_SNDIN_OPEN);
    }

    #[test]
    fn ring_buffer_caps_latency_and_zero_fills_underrun() {
        let fmt = AudioInputFormat::pcm(1, 16_000);
        let ring = MicRingBuffer::new(&fmt);
        // Push more than 200 ms of PCM (16_000 * 2 * 0.2 = 6400 bytes).
        ring.push(&vec![0xAAu8; 8000], 2);
        ring.push(&[0x11, 0x22, 0x33, 0x44], 2);

        let mut out = vec![0xFFu8; 6408];
        let copied = ring.pop_into(&mut out);
        assert_eq!(copied, 6400);
        // Latest bytes preserved at end of popped window, underrun tail zero-filled.
        assert_eq!(&out[6396..6400], &[0x11, 0x22, 0x33, 0x44]);
        assert_eq!(&out[6400..6408], &[0u8; 8]);
    }
}
