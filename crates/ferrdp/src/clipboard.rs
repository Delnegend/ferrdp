// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

use std::fmt;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardGeneralCapabilityFlags, FileContentsRequest,
    FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId,
    OwnedFormatDataResponse,
};
use ironrdp_pdu::ironrdp_core::impl_as_any;
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use tokio::sync::mpsc;
use tracing::debug;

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

/// `ironrdp-cliprdr` backend bridging RDP clipboard PDUs with Wayland via `wl-paste`/`wl-copy`.
pub struct WaylandClipboardBackend {
    /// Event sender back into `ironrdp-server`.
    sender: Option<mpsc::UnboundedSender<ServerEvent>>,
    /// Most recent UTF-8 clipboard text synchronized in either direction.
    last_text: Arc<Mutex<String>>,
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
            last_text: Arc::new(Mutex::new(String::new())),
            temp_dir: std::env::temp_dir().to_string_lossy().into_owned(),
        }
    }

    /// Sends a clipboard message into the `ironrdp-server` event loop if connected.
    fn send(&self, msg: ClipboardMessage) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(ServerEvent::Clipboard(msg));
        }
    }
}

impl CliprdrBackend for WaylandClipboardBackend {
    fn temporary_directory(&self) -> &str {
        &self.temp_dir
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
    }

    fn on_ready(&mut self) {
        debug!("RDP clipboard channel ready");
    }

    fn on_request_format_list(&mut self) {
        let Some(sender) = self.sender.clone() else {
            return;
        };
        let last_text = Arc::clone(&self.last_text);
        let _ = thread::Builder::new()
            .name("ferrdp_clip_paste".to_string())
            .spawn(move || {
                if let Some(text) = read_wayland_clipboard_text() {
                    if let Ok(mut guard) = last_text.lock() {
                        *guard = text;
                    }
                    let _ =
                        sender.send(ServerEvent::Clipboard(ClipboardMessage::SendInitiateCopy(
                            vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)],
                        )));
                }
            });
    }

    fn on_process_negotiated_capabilities(
        &mut self,
        _capabilities: ClipboardGeneralCapabilityFlags,
    ) {
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        if available_formats
            .iter()
            .any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT)
        {
            self.send(ClipboardMessage::SendInitiatePaste(
                ClipboardFormatId::CF_UNICODETEXT,
            ));
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        if request.format != ClipboardFormatId::CF_UNICODETEXT {
            self.send(ClipboardMessage::SendFormatData(
                OwnedFormatDataResponse::new_error(),
            ));
            return;
        }
        let Some(sender) = self.sender.clone() else {
            return;
        };
        let last_text = Arc::clone(&self.last_text);
        let _ = thread::Builder::new()
            .name("ferrdp_clip_req".to_string())
            .spawn(move || {
                let fallback = last_text
                    .lock()
                    .map_or_else(|_| String::new(), |g| g.clone());
                let text = read_wayland_clipboard_text().unwrap_or(fallback);
                let utf16 = encode_utf16le_nul(&text);
                let _ = sender.send(ServerEvent::Clipboard(ClipboardMessage::SendFormatData(
                    OwnedFormatDataResponse::new_data(utf16),
                )));
            });
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        if response.is_error() {
            return;
        }
        if let Some(text) = decode_utf16le_nul(response.data()) {
            if let Ok(mut guard) = self.last_text.lock() {
                guard.clone_from(&text);
            }
            let _ = thread::Builder::new()
                .name("ferrdp_clip_copy".to_string())
                .spawn(move || {
                    write_wayland_clipboard_text(&text);
                });
        }
    }

    fn on_file_contents_request(&mut self, _request: FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _response: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _data_id: LockDataId) {}
    fn on_unlock(&mut self, _data_id: LockDataId) {}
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

/// Reads plain text from the local Wayland clipboard using `wl-paste`.
fn read_wayland_clipboard_text() -> Option<String> {
    let output = Command::new("wl-paste")
        .arg("--no-newline")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Writes plain text to the local Wayland clipboard using `wl-copy`.
fn write_wayland_clipboard_text(text: &str) {
    if let Ok(mut child) = Command::new("wl-copy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_utf16le_clipboard_text() {
        let encoded = encode_utf16le_nul("Hello ferrdp 🦀");
        assert_eq!(
            decode_utf16le_nul(&encoded).as_deref(),
            Some("Hello ferrdp 🦀")
        );
    }
}
