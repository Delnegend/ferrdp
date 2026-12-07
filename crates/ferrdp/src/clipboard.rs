// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::collections::HashMap;
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
    FileContentsRequest, FileContentsResponse, FileDescriptor, FormatDataRequest,
    FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_pdu::ironrdp_core::impl_as_any;
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use tokio::sync::mpsc;
use tracing::debug;

use crate::clipboard_files::{
    LocalClipboardFile, RemoteFileDownloader, collect_local_files_from_uri_list, encode_uri_list,
    serve_file_contents_request,
};

/// Monotonic batch counter ensuring unique staging directories per remote file copy.
static REMOTE_FILE_BATCH_SEQ: AtomicU64 = AtomicU64::new(1);

/// Registered RDP clipboard format ID advertised for raw PNG images (`"PNG"`).
const PNG_FORMAT_ID: ClipboardFormatId = ClipboardFormatId(0xC100);

/// `BITMAPFILEHEADER` size in bytes stripped/prepended when converting between `image/bmp` and `CF_DIB`.
const BMP_FILE_HEADER_LEN: usize = 14;

/// Minimum valid `BITMAPINFOHEADER` size in bytes (`CF_DIB` payload).
const DIB_MIN_HEADER_LEN: usize = 40;

/// Maximum clipboard image payload size in bytes (`32 MiB`) to bound memory usage.
const MAX_CLIPBOARD_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// Factory wired into `ironrdp_server::RdpServer::builder().with_cliprdr_factory(...)`.
pub struct FerrdpCliprdrFactory {
    /// Shared server event channel populated when `ironrdp-server` initializes the factory.
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<ServerEvent>>>>,
}

impl FerrdpCliprdrFactory {
    /// Creates a new clipboard backend factory.
    pub fn new() -> Self {
        Self {
            sender: Arc::new(Mutex::new(None)),
        }
    }
}

impl ServerEventSender for FerrdpCliprdrFactory {
    fn set_sender(&mut self, sender: mpsc::UnboundedSender<ServerEvent>) {
        if let Ok(mut guard) = self.sender.lock() {
            *guard = Some(sender);
        }
    }
}

impl CliprdrBackendFactory for FerrdpCliprdrFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        let sender = self.sender.lock().ok().and_then(|g| g.clone());
        Box::new(WaylandClipboardBackend::new(sender))
    }
}

impl CliprdrServerFactory for FerrdpCliprdrFactory {}

/// Kind of remote clipboard payload currently requested from the RDP client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingRemoteFormat {
    /// File list (`FileGroupDescriptorW`), handled via `on_remote_file_list`.
    FileList,
    /// Plain Unicode text (`CF_UNICODETEXT`).
    Text,
    /// Raw PNG image bytes (`"PNG"`).
    Png,
    /// Device-independent bitmap (`CF_DIB`), converted to `image/bmp` for Wayland.
    Dib,
}

/// Snapshot of local Wayland clipboard contents cached for RDP `FormatDataRequest` replies.
#[derive(Debug, Default, Clone)]
struct LocalClipboardCache {
    /// Indexed local files backing the active `FileGroupDescriptorW` copy.
    local_files: Vec<LocalClipboardFile>,
    /// Locked local file snapshots keyed by RDP `LockDataId`.
    locked_file_snapshots: HashMap<u32, Vec<LocalClipboardFile>>,
    /// Plain UTF-8 text (LF-normalized) if the local clipboard currently holds text.
    text: Option<String>,
    /// Raw PNG bytes if the local clipboard currently offers `image/png`.
    png: Option<Vec<u8>>,
    /// Raw `CF_DIB` bytes (BMP without the 14-byte file header) if `image/bmp` is offered.
    dib: Option<Vec<u8>>,
    /// Hash of the last payload written by remote-to-local sync to suppress watcher echoes.
    last_remote_hash: Option<u64>,
    /// Hash of the last local snapshot advertised to the RDP client to avoid redundant updates.
    last_advertised_hash: Option<u64>,
}

impl LocalClipboardCache {
    /// Computes the RDP format list matching the currently cached local clipboard payloads.
    fn advertised_formats(&self) -> Vec<ClipboardFormat> {
        let mut formats = Vec::with_capacity(3);
        if self.text.is_some() {
            formats.push(ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT));
        }
        if self.png.is_some() {
            formats.push(
                ClipboardFormat::new(PNG_FORMAT_ID)
                    .with_name(ClipboardFormatName::new_static("PNG")),
            );
        }
        if self.dib.is_some() {
            formats.push(ClipboardFormat::new(ClipboardFormatId::CF_DIB));
        }
        formats
    }
}

/// Handle to the background `wl-paste --watch` child process and reader thread.
struct WatcherHandle {
    /// Flag set on drop to stop the watcher loop cleanly.
    stop: Arc<AtomicBool>,
    /// Running `wl-paste --watch` child process killed on drop.
    child: Arc<Mutex<Option<Child>>>,
    /// Background thread reading change notifications from `wl-paste --watch`.
    thread: Option<JoinHandle<()>>,
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut child) = guard.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// `ironrdp-cliprdr` backend bridging RDP clipboard PDUs with Wayland via `wl-paste`/`wl-copy`.
pub struct WaylandClipboardBackend {
    /// Event sender back into `ironrdp-server`.
    sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    /// Shared local clipboard cache and echo-suppression hashes.
    cache: Arc<Mutex<LocalClipboardCache>>,
    /// Format kind expected in the next `FormatDataResponse` from the RDP client.
    pending_remote: Option<PendingRemoteFormat>,
    /// Active chunked downloader for remote-to-local clipboard files (cleans up staging dir on drop).
    remote_downloader: Option<RemoteFileDownloader>,
    /// Background `wl-paste --watch` monitor active while the RDP clipboard channel is open.
    watcher: Option<WatcherHandle>,
    /// Temporary directory path required by `CliprdrBackend`.
    temp_dir: String,
}

impl fmt::Debug for WaylandClipboardBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WaylandClipboardBackend").finish()
    }
}

impl_as_any!(WaylandClipboardBackend);

impl WaylandClipboardBackend {
    /// Creates a new Wayland clipboard backend bound to the given server event sender.
    fn new(sender: Option<mpsc::UnboundedSender<ServerEvent>>) -> Self {
        Self {
            sender,
            cache: Arc::new(Mutex::new(LocalClipboardCache::default())),
            pending_remote: None,
            remote_downloader: None,
            watcher: None,
            temp_dir: std::env::temp_dir().to_string_lossy().into_owned(),
        }
    }

    /// Sends a clipboard message into the `ironrdp-server` event loop if connected.
    fn send(&self, msg: ClipboardMessage) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(ServerEvent::Clipboard(msg));
        }
    }

    /// Spawns a background `wl-paste --watch` thread pushing local Linux copies to the RDP client.
    fn start_watcher(&mut self) {
        if self.watcher.is_some() {
            return;
        }
        let Some(sender) = self.sender.clone() else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let stop_bg = Arc::clone(&stop);
        let child_bg = Arc::clone(&child_slot);
        let cache = Arc::clone(&self.cache);

        let thread = thread::Builder::new()
            .name("ferrdp_clip_watch".to_string())
            .spawn(move || {
                let Ok(mut child) = Command::new("wl-paste")
                    .args(["--watch", "echo", "1"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                else {
                    debug!("wl-paste --watch unavailable; live Linux->RDP clipboard sync disabled");
                    return;
                };
                let Some(stdout) = child.stdout.take() else {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                };
                if let Ok(mut slot) = child_bg.lock() {
                    *slot = Some(child);
                }

                let reader = BufReader::new(stdout);
                for line in reader.lines() {
                    if stop_bg.load(Ordering::Acquire) || line.is_err() {
                        break;
                    }
                    sync_local_wayland_to_rdp(&cache, &sender, false);
                }

                if let Ok(mut slot) = child_bg.lock()
                    && let Some(mut c) = slot.take()
                {
                    let _ = c.kill();
                    let _ = c.wait();
                }
            })
            .ok();

        if thread.is_some() {
            self.watcher = Some(WatcherHandle {
                stop,
                child: child_slot,
                thread,
            });
        }
    }
}

impl CliprdrBackend for WaylandClipboardBackend {
    fn temporary_directory(&self) -> &str {
        &self.temp_dir
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        debug!("RDP clipboard channel ready");
        self.start_watcher();
    }

    fn on_request_format_list(&mut self) {
        let Some(sender) = self.sender.clone() else {
            return;
        };
        let cache = Arc::clone(&self.cache);
        let _ = thread::Builder::new()
            .name("ferrdp_clip_paste".to_string())
            .spawn(move || {
                sync_local_wayland_to_rdp(&cache, &sender, true);
            });
    }

    fn on_process_negotiated_capabilities(
        &mut self,
        _capabilities: ClipboardGeneralCapabilityFlags,
    ) {
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        if let Some((format_id, kind)) = select_remote_format(available_formats) {
            self.pending_remote = Some(kind);
            self.send(ClipboardMessage::SendInitiatePaste(format_id));
        } else {
            self.pending_remote = None;
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let Some(sender) = self.sender.clone() else {
            return;
        };
        let cache = Arc::clone(&self.cache);
        let requested_format = request.format;
        let _ = thread::Builder::new()
            .name("ferrdp_clip_req".to_string())
            .spawn(move || {
                let payload = fulfill_local_format_request(&cache, requested_format);
                let response = payload.map_or_else(
                    OwnedFormatDataResponse::new_error,
                    OwnedFormatDataResponse::new_data,
                );
                let _ = sender.send(ServerEvent::Clipboard(ClipboardMessage::SendFormatData(
                    response,
                )));
            });
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let kind = self.pending_remote.take();
        if response.is_error() {
            return;
        }
        let Some(kind) = kind else {
            return;
        };

        let cache = Arc::clone(&self.cache);
        match kind {
            PendingRemoteFormat::FileList => {
                // Handled directly by `on_remote_file_list` once `ironrdp-cliprdr` decodes `PackedFileList`.
            }
            PendingRemoteFormat::Text => {
                if let Some(raw_text) = decode_utf16le_nul(response.data()) {
                    let lf_text = normalize_crlf_to_lf(&raw_text);
                    let hash = hash_bytes(lf_text.as_bytes());
                    if let Ok(mut guard) = cache.lock() {
                        guard.text = Some(lf_text.clone());
                        guard.png = None;
                        guard.dib = None;
                        guard.last_remote_hash = Some(hash);
                        guard.last_advertised_hash = Some(hash);
                    }
                    let _ = thread::Builder::new()
                        .name("ferrdp_clip_copy".to_string())
                        .spawn(move || {
                            write_wayland_clipboard_bytes(None, lf_text.as_bytes());
                        });
                }
            }
            PendingRemoteFormat::Png => {
                let png = response.data().to_vec();
                if png.is_empty() || png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                    return;
                }
                let hash = hash_bytes(&png);
                if let Ok(mut guard) = cache.lock() {
                    guard.text = None;
                    guard.png = Some(png.clone());
                    guard.dib = None;
                    guard.last_remote_hash = Some(hash);
                    guard.last_advertised_hash = Some(hash);
                }
                let _ = thread::Builder::new()
                    .name("ferrdp_clip_copy".to_string())
                    .spawn(move || {
                        write_wayland_clipboard_bytes(Some("image/png"), &png);
                    });
            }
            PendingRemoteFormat::Dib => {
                if let Some(bmp) = dib_to_bmp(response.data()) {
                    if bmp.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                        return;
                    }
                    let hash = hash_bytes(&bmp);
                    if let Ok(mut guard) = cache.lock() {
                        guard.text = None;
                        guard.png = None;
                        guard.dib = Some(response.data().to_vec());
                        guard.last_remote_hash = Some(hash);
                        guard.last_advertised_hash = Some(hash);
                    }
                    let _ = thread::Builder::new()
                        .name("ferrdp_clip_copy".to_string())
                        .spawn(move || {
                            write_wayland_clipboard_bytes(Some("image/bmp"), &bmp);
                        });
                }
            }
        }
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        self.pending_remote = None;
        let batch_id = REMOTE_FILE_BATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let Some(mut downloader) =
            RemoteFileDownloader::start(Path::new(&self.temp_dir), batch_id, files, clip_data_id)
        else {
            return;
        };

        if let Some(req) = downloader.next_request() {
            self.remote_downloader = Some(downloader);
            self.send(ClipboardMessage::SendFileContentsRequest(req));
        } else {
            // Only empty files or directories; publish staged paths to Wayland immediately.
            publish_staged_files_to_wayland(&self.cache, downloader.top_level_paths());
            self.remote_downloader = Some(downloader);
        }
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let Some(sender) = self.sender.clone() else {
            return;
        };
        let files = self.cache.lock().ok().map_or_default(|guard| {
            request
                .data_id
                .and_then(|id| guard.locked_file_snapshots.get(&id).cloned())
                .unwrap_or_else(|| guard.local_files.clone())
        });

        let _ = thread::Builder::new()
            .name("ferrdp_clip_file".to_string())
            .spawn(move || {
                let response = serve_file_contents_request(&files, &request);
                let _ = sender.send(ServerEvent::Clipboard(
                    ClipboardMessage::SendFileContentsResponse(response),
                ));
            });
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let next = self
            .remote_downloader
            .as_mut()
            .and_then(|dl| dl.handle_response(&response));
        if let Some(req) = next {
            self.send(ClipboardMessage::SendFileContentsRequest(req));
        } else if let Some(ref dl) = self.remote_downloader {
            publish_staged_files_to_wayland(&self.cache, dl.top_level_paths());
        }
    }

    fn on_lock(&mut self, data_id: LockDataId) {
        if let Ok(mut guard) = self.cache.lock() {
            let snapshot = guard.local_files.clone();
            guard.locked_file_snapshots.insert(data_id.0, snapshot);
        }
    }

    fn on_unlock(&mut self, data_id: LockDataId) {
        if let Ok(mut guard) = self.cache.lock() {
            guard.locked_file_snapshots.remove(&data_id.0);
        }
    }
}

/// Writes staged remote clipboard file paths to Wayland as `text/uri-list` while
/// recording the payload hash to suppress watcher echo loops.
fn publish_staged_files_to_wayland(
    cache: &Arc<Mutex<LocalClipboardCache>>,
    paths: &[std::path::PathBuf],
) {
    if paths.is_empty() {
        return;
    }
    let uri_list = encode_uri_list(paths);
    let hash = hash_bytes(uri_list.as_bytes());
    if let Ok(mut guard) = cache.lock() {
        guard.local_files.clear();
        guard.text = None;
        guard.png = None;
        guard.dib = None;
        guard.last_remote_hash = Some(hash);
        guard.last_advertised_hash = Some(hash);
    }
    let _ = thread::Builder::new()
        .name("ferrdp_clip_files_copy".to_string())
        .spawn(move || {
            write_wayland_clipboard_bytes(Some("text/uri-list"), uri_list.as_bytes());
        });
}

/// Chooses the preferred format to request when the RDP client copies data.
///
/// Prefers `FileGroupDescriptorW` when files are copied, then `CF_UNICODETEXT` when text
/// is offered, falling back to `"PNG"` or `CF_DIB` for image-only copies such as screenshots.
fn select_remote_format(
    available_formats: &[ClipboardFormat],
) -> Option<(ClipboardFormatId, PendingRemoteFormat)> {
    if let Some(file_fmt) = available_formats.iter().find(|f| {
        f.name()
            .is_some_and(|name| name.value() == ClipboardFormatName::FILE_LIST.value())
    }) {
        return Some((file_fmt.id(), PendingRemoteFormat::FileList));
    }
    if available_formats
        .iter()
        .any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT)
    {
        return Some((ClipboardFormatId::CF_UNICODETEXT, PendingRemoteFormat::Text));
    }
    if let Some(png_fmt) = available_formats.iter().find(|f| {
        f.name().is_some_and(|name| {
            let v = name.value();
            v.eq_ignore_ascii_case("PNG") || v.eq_ignore_ascii_case("image/png")
        })
    }) {
        return Some((png_fmt.id(), PendingRemoteFormat::Png));
    }
    if available_formats
        .iter()
        .any(|f| f.id() == ClipboardFormatId::CF_DIB)
    {
        return Some((ClipboardFormatId::CF_DIB, PendingRemoteFormat::Dib));
    }
    None
}

/// Reads the current local Wayland clipboard (files, text, and/or PNG/BMP image), updates `cache`,
/// and advertises available formats to the RDP client unless suppressed as a remote echo.
fn sync_local_wayland_to_rdp(
    cache: &Arc<Mutex<LocalClipboardCache>>,
    sender: &mpsc::UnboundedSender<ServerEvent>,
    force_advertise: bool,
) {
    let types = list_wayland_clipboard_types();
    if types.iter().any(|t| t == "text/uri-list")
        && let Some(raw_uris) = read_wayland_clipboard_bytes(Some("text/uri-list"))
        && let Ok(uri_list) = String::from_utf8(raw_uris)
    {
        let content_hash = hash_bytes(uri_list.as_bytes());
        let local_files = collect_local_files_from_uri_list(&uri_list);
        if !local_files.is_empty() {
            let descriptors: Vec<FileDescriptor> = local_files
                .iter()
                .map(|entry| entry.descriptor.clone())
                .collect();
            let should_send = cache.lock().is_ok_and(|mut guard| {
                if !force_advertise
                    && (guard.last_remote_hash == Some(content_hash)
                        || guard.last_advertised_hash == Some(content_hash))
                {
                    return false;
                }
                guard.local_files = local_files;
                guard.text = None;
                guard.png = None;
                guard.dib = None;
                guard.last_advertised_hash = Some(content_hash);
                true
            });
            if should_send {
                let _ = sender.send(ServerEvent::Clipboard(
                    ClipboardMessage::SendInitiateFileCopy(descriptors),
                ));
            }
            return;
        }
    }

    let has_png = types.iter().any(|t| t == "image/png");
    let has_bmp = types.iter().any(|t| t == "image/bmp");
    let has_text = types.is_empty()
        || types
            .iter()
            .any(|t| t == "text/plain;charset=utf-8" || t == "text/plain" || t == "UTF8_STRING");

    let png = if has_png {
        read_wayland_clipboard_bytes(Some("image/png"))
            .filter(|b| !b.is_empty() && b.len() <= MAX_CLIPBOARD_IMAGE_BYTES)
    } else {
        None
    };
    let bmp = if has_bmp {
        read_wayland_clipboard_bytes(Some("image/bmp"))
            .filter(|b| !b.is_empty() && b.len() <= MAX_CLIPBOARD_IMAGE_BYTES)
    } else {
        None
    };
    let dib = bmp.as_deref().and_then(bmp_to_dib).map(ToOwned::to_owned);
    let text = if has_text && png.is_none() && dib.is_none() {
        read_wayland_clipboard_text()
    } else if has_text {
        read_wayland_clipboard_text().filter(|t| !t.is_empty())
    } else {
        None
    };

    let content_hash = if let Some(ref p) = png {
        hash_bytes(p)
    } else if let Some(ref b) = bmp {
        hash_bytes(b)
    } else if let Some(ref t) = text {
        hash_bytes(t.as_bytes())
    } else {
        return;
    };

    let formats = {
        let Ok(mut guard) = cache.lock() else {
            return;
        };
        if !force_advertise
            && (guard.last_remote_hash == Some(content_hash)
                || guard.last_advertised_hash == Some(content_hash))
        {
            return;
        }
        guard.text = text;
        guard.png = png;
        guard.dib = dib;
        guard.last_advertised_hash = Some(content_hash);
        guard.advertised_formats()
    };

    if !formats.is_empty() {
        let _ = sender.send(ServerEvent::Clipboard(ClipboardMessage::SendInitiateCopy(
            formats,
        )));
    }
}

/// Fulfills an incoming RDP `FormatDataRequest` from cached or fresh local Wayland clipboard data.
fn fulfill_local_format_request(
    cache: &Arc<Mutex<LocalClipboardCache>>,
    format: ClipboardFormatId,
) -> Option<Vec<u8>> {
    if format == ClipboardFormatId::CF_UNICODETEXT {
        let cached = cache.lock().ok().and_then(|g| g.text.clone());
        let text = read_wayland_clipboard_text().or(cached)?;
        return Some(encode_utf16le_nul(&normalize_lf_to_crlf(&text)));
    }
    if format == PNG_FORMAT_ID {
        let cached = cache.lock().ok().and_then(|g| g.png.clone());
        return cached.or_else(|| read_wayland_clipboard_bytes(Some("image/png")));
    }
    if format == ClipboardFormatId::CF_DIB {
        let cached = cache.lock().ok().and_then(|g| g.dib.clone());
        return cached.or_else(|| {
            read_wayland_clipboard_bytes(Some("image/bmp"))
                .as_deref()
                .and_then(bmp_to_dib)
                .map(ToOwned::to_owned)
        });
    }
    None
}

/// Computes a fast 64-bit hash used for clipboard echo and duplicate suppression.
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// Normalizes Unix LF line endings to Windows CRLF for `CF_UNICODETEXT` consumers.
pub fn normalize_lf_to_crlf(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_cr = false;
    for ch in text.chars() {
        if ch == '\n' && !prev_cr {
            out.push('\r');
        }
        out.push(ch);
        prev_cr = ch == '\r';
    }
    out
}

/// Normalizes Windows CRLF line endings to Unix LF when pasting onto Wayland.
pub fn normalize_crlf_to_lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// Prepends a 14-byte `BITMAPFILEHEADER` to a Windows `CF_DIB` payload to build a valid BMP file.
pub fn dib_to_bmp(dib: &[u8]) -> Option<Vec<u8>> {
    if dib.len() < DIB_MIN_HEADER_LEN {
        return None;
    }
    let header_size = u32::from_le_bytes(*dib.get(0..4)?.as_chunks::<4>().0.first()?);
    if usize::try_from(header_size).ok()? < DIB_MIN_HEADER_LEN
        || usize::try_from(header_size).ok()? > dib.len()
    {
        return None;
    }
    let bit_count = u16::from_le_bytes(*dib.get(14..16)?.as_chunks::<2>().0.first()?);
    let compression = u32::from_le_bytes(*dib.get(16..20)?.as_chunks::<4>().0.first()?);
    let clr_used = u32::from_le_bytes(*dib.get(32..36)?.as_chunks::<4>().0.first()?);

    // BI_BITFIELDS (3) on a 40-byte BITMAPINFOHEADER stores 3 RGB channel masks (12 bytes).
    let mask_bytes: u32 = if header_size == 40 && compression == 3 {
        12
    } else {
        0
    };
    let palette_entries: u32 = if clr_used > 0 {
        clr_used
    } else if bit_count <= 8 {
        1u32.checked_shl(u32::from(bit_count)).unwrap_or(0)
    } else {
        0
    };
    let palette_bytes = palette_entries.checked_mul(4)?;
    let header_len_u32 = u32::try_from(BMP_FILE_HEADER_LEN).ok()?;
    let pixel_offset = header_len_u32
        .checked_add(header_size)?
        .checked_add(mask_bytes)?
        .checked_add(palette_bytes)?;
    let total_size = u32::try_from(dib.len().checked_add(BMP_FILE_HEADER_LEN)?).ok()?;
    if pixel_offset > total_size {
        return None;
    }

    let mut bmp = Vec::with_capacity(dib.len().saturating_add(BMP_FILE_HEADER_LEN));
    bmp.extend_from_slice(b"BM");
    bmp.extend_from_slice(&total_size.to_le_bytes());
    bmp.extend_from_slice(&0u32.to_le_bytes());
    bmp.extend_from_slice(&pixel_offset.to_le_bytes());
    bmp.extend_from_slice(dib);
    Some(bmp)
}

/// Strips the 14-byte `BITMAPFILEHEADER` from a BMP file to yield a Windows `CF_DIB` payload.
pub fn bmp_to_dib(bmp: &[u8]) -> Option<&[u8]> {
    if bmp.len() < BMP_FILE_HEADER_LEN.saturating_add(DIB_MIN_HEADER_LEN)
        || bmp.get(0..2) != Some(b"BM".as_slice())
    {
        return None;
    }
    bmp.get(BMP_FILE_HEADER_LEN..)
}

/// Encodes UTF-8 text into NUL-terminated UTF-16LE bytes for `CF_UNICODETEXT`.
pub fn encode_utf16le_nul(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len().saturating_add(1).saturating_mul(2));
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Decodes NUL-terminated UTF-16LE `CF_UNICODETEXT` bytes into UTF-8.
pub fn decode_utf16le_nul(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 2 {
        return None;
    }
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    String::from_utf16(&units).ok()
}

/// Lists MIME types currently offered by the Wayland clipboard via `wl-paste --list-types`.
fn list_wayland_clipboard_types() -> Vec<String> {
    let Ok(output) = Command::new("wl-paste")
        .arg("--list-types")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Reads raw bytes of an optional MIME type from the local Wayland clipboard using `wl-paste`.
fn read_wayland_clipboard_bytes(mime_type: Option<&str>) -> Option<Vec<u8>> {
    let mut cmd = Command::new("wl-paste");
    cmd.arg("--no-newline");
    if let Some(mime) = mime_type {
        cmd.args(["--type", mime]);
    }
    let output = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(output.stdout)
}

/// Reads plain UTF-8 text from the local Wayland clipboard using `wl-paste`.
fn read_wayland_clipboard_text() -> Option<String> {
    let bytes = read_wayland_clipboard_bytes(Some("text/plain;charset=utf-8"))
        .or_else(|| read_wayland_clipboard_bytes(None))?;
    String::from_utf8(bytes).ok()
}

/// Writes bytes (optionally typed by MIME type) to the local Wayland clipboard using `wl-copy`.
fn write_wayland_clipboard_bytes(mime_type: Option<&str>, data: &[u8]) {
    let mut cmd = Command::new("wl-copy");
    if let Some(mime) = mime_type {
        cmd.args(["--type", mime]);
    }
    if let Ok(mut child) = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(data);
        }
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_utf16le_clipboard_text_and_line_endings() {
        let crlf = normalize_lf_to_crlf("line1\nline2\r\nline3");
        assert_eq!(crlf, "line1\r\nline2\r\nline3");
        let encoded = encode_utf16le_nul(&crlf);
        let decoded = decode_utf16le_nul(&encoded).unwrap();
        assert_eq!(normalize_crlf_to_lf(&decoded), "line1\nline2\nline3");
    }

    #[test]
    fn roundtrips_dib_and_bmp_headers() {
        // Minimal 1x1 32-bit BGRA BITMAPINFOHEADER (40 bytes) + 4 pixel bytes.
        let mut dib = vec![0u8; 44];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&1i32.to_le_bytes());
        dib[8..12].copy_from_slice(&1i32.to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[40..44].copy_from_slice(&[0x10, 0x20, 0x30, 0xFF]);

        let bmp = dib_to_bmp(&dib).expect("valid DIB should convert to BMP");
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(u32::from_le_bytes(bmp[2..6].try_into().unwrap()), 58);
        assert_eq!(u32::from_le_bytes(bmp[10..14].try_into().unwrap()), 54);
        assert_eq!(bmp_to_dib(&bmp), Some(dib.as_slice()));
        assert_eq!(dib_to_bmp(&[0u8; 10]), None);
        assert_eq!(bmp_to_dib(b"NOTABMP"), None);
    }

    #[test]
    fn selects_text_over_image_and_png_over_dib() {
        let png_fmt =
            ClipboardFormat::new(PNG_FORMAT_ID).with_name(ClipboardFormatName::new_static("PNG"));
        let dib_fmt = ClipboardFormat::new(ClipboardFormatId::CF_DIB);
        let text_fmt = ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT);

        assert_eq!(
            select_remote_format(&[dib_fmt.clone(), png_fmt.clone(), text_fmt]),
            Some((ClipboardFormatId::CF_UNICODETEXT, PendingRemoteFormat::Text))
        );
        assert_eq!(
            select_remote_format(&[dib_fmt.clone(), png_fmt]),
            Some((PNG_FORMAT_ID, PendingRemoteFormat::Png))
        );
        assert_eq!(
            select_remote_format(&[dib_fmt]),
            Some((ClipboardFormatId::CF_DIB, PendingRemoteFormat::Dib))
        );
    }
}
