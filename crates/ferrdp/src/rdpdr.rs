// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Server-side `MS-RDPEFS` (`rdpdr`) Drive / Folder Redirection Static Virtual Channel.
//!
//! Handles the full `RDPDR` handshake (`Server Announce`, `Capabilities`, `ClientId Confirm`,
//! `User Logged On`, `DeviceList Announce`/`Remove`) and provides an async IRP request
//! client (`RdpdrClientHandle`) for listing directories, reading files, and writing files
//! on redirected client drives.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ironrdp_core::impl_as_any;
use ironrdp_pdu::PduResult;
use ironrdp_pdu::gcc::ChannelName;
use ironrdp_server::{Acceptor, ServerEvent, StaticChannelFactory};
use ironrdp_svc::{CompressionCondition, SvcMessage, SvcProcessor, SvcServerProcessor};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tracing::{debug, info, warn};

use crate::rdpdr_webdav::WebDavBridgeHandle;
use crate::util::RawPdu;

/// Static Virtual Channel name for `MS-RDPEFS` (`rdpdr`).
pub const RDPDR_CHANNEL_NAME: ChannelName = ChannelName::from_static(b"rdpdr\0\0\0");

/// `RDPDR` core component identifier (`"rD"`).
const RDPDR_CTYP_CORE: u16 = 0x4472;
/// `RDPDR` packet ID: Server Announce Request (`PAKID_CORE_SERVER_ANNOUNCE`).
const PAKID_CORE_SERVER_ANNOUNCE: u16 = 0x496E;
/// `RDPDR` packet ID: Client Announce Reply / Server Client ID Confirm (`PAKID_CORE_CLIENTID_CONFIRM`).
const PAKID_CORE_CLIENTID_CONFIRM: u16 = 0x4343;
/// `RDPDR` packet ID: Client Name Request (`PAKID_CORE_CLIENT_NAME`).
const PAKID_CORE_CLIENT_NAME: u16 = 0x434E;
/// `RDPDR` packet ID: Server Core Capability Request (`PAKID_CORE_SERVER_CAPABILITY`).
const PAKID_CORE_SERVER_CAPABILITY: u16 = 0x5350;
/// `RDPDR` packet ID: Client Core Capability Response (`PAKID_CORE_CLIENT_CAPABILITY`).
const PAKID_CORE_CLIENT_CAPABILITY: u16 = 0x4350;
/// `RDPDR` packet ID: Server User Logged On (`PAKID_CORE_USER_LOGGEDON`).
const PAKID_CORE_USER_LOGGEDON: u16 = 0x554C;
/// `RDPDR` packet ID: Client Device List Announce (`PAKID_CORE_DEVICELIST_ANNOUNCE`).
const PAKID_CORE_DEVICELIST_ANNOUNCE: u16 = 0x4441;
/// `RDPDR` packet ID: Client Device List Remove (`PAKID_CORE_DEVICELIST_REMOVE`).
const PAKID_CORE_DEVICELIST_REMOVE: u16 = 0x444D;
/// `RDPDR` packet ID: Server Device Announce Response (`PAKID_CORE_DEVICE_REPLY`).
const PAKID_CORE_DEVICE_REPLY: u16 = 0x6472;
/// `RDPDR` packet ID: Server Device I/O Request (`PAKID_CORE_DEVICE_IOREQUEST`).
const PAKID_CORE_DEVICE_IOREQUEST: u16 = 0x4952;
/// `RDPDR` packet ID: Client Device I/O Response (`PAKID_CORE_DEVICE_IOCOMPLETION`).
const PAKID_CORE_DEVICE_IOCOMPLETION: u16 = 0x4943;

/// `RDPDR` protocol version major (`1`).
const RDPDR_VERSION_MAJOR: u16 = 0x0001;
/// `RDPDR` protocol version minor (`0x000C` = 1.12).
const RDPDR_VERSION_MINOR: u16 = 0x000C;
/// `RDPDR` device type: filesystem drive (`RDPDR_DTYP_FILESYSTEM`).
const RDPDR_DTYP_FILESYSTEM: u32 = 0x0000_0008;

/// Capability set type: General (`CAP_GENERAL_TYPE`).
const CAP_GENERAL_TYPE: u16 = 0x0001;
/// Capability set type: Drive (`CAP_DRIVE_TYPE`).
const CAP_DRIVE_TYPE: u16 = 0x0004;

/// NTSTATUS: operation succeeded (`STATUS_SUCCESS`).
pub const STATUS_SUCCESS: u32 = 0x0000_0000;
/// NTSTATUS: generic failure (`STATUS_UNSUCCESSFUL`).
const STATUS_UNSUCCESSFUL: u32 = 0xC000_0001;
/// NTSTATUS: no more directory entries (`STATUS_NO_MORE_FILES`).
const STATUS_NO_MORE_FILES: u32 = 0x8000_0006;
/// NTSTATUS: end of file reached (`STATUS_END_OF_FILE`).
const STATUS_END_OF_FILE: u32 = 0xC000_0011;

/// IRP major function: open or create file/directory (`IRP_MJ_CREATE`).
const IRP_MJ_CREATE: u32 = 0x0000_0000;
/// IRP major function: close handle (`IRP_MJ_CLOSE`).
const IRP_MJ_CLOSE: u32 = 0x0000_0002;
/// IRP major function: read file bytes (`IRP_MJ_READ`).
const IRP_MJ_READ: u32 = 0x0000_0003;
/// IRP major function: write file bytes (`IRP_MJ_WRITE`).
const IRP_MJ_WRITE: u32 = 0x0000_0004;
/// IRP major function: directory enumeration (`IRP_MJ_DIRECTORY_CONTROL`).
const IRP_MJ_DIRECTORY_CONTROL: u32 = 0x0000_000C;
/// IRP minor function: query directory (`IRP_MN_QUERY_DIRECTORY`).
const IRP_MN_QUERY_DIRECTORY: u32 = 0x0000_0001;

/// `FileDirectoryInformation` class (`0x01`) for `IRP_MN_QUERY_DIRECTORY`.
const FILE_DIRECTORY_INFORMATION: u32 = 0x0000_0001;
/// File attribute flag indicating a directory (`FILE_ATTRIBUTE_DIRECTORY`).
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
/// Create disposition: open existing (`FILE_OPEN`).
const FILE_OPEN: u32 = 0x0000_0001;
/// Create disposition: overwrite or create (`FILE_OVERWRITE_IF`).
const FILE_OVERWRITE_IF: u32 = 0x0000_0005;
/// Desired access: read data (`FILE_READ_DATA | SYNCHRONIZE`).
const ACCESS_READ: u32 = 0x0010_0001;
/// Desired access: write data (`FILE_WRITE_DATA | SYNCHRONIZE`).
const ACCESS_WRITE: u32 = 0x0010_0002;
/// Share access: read + write + delete.
const SHARE_ALL: u32 = 0x0000_0007;
/// Maximum bytes requested per `IRP_MJ_READ` / `IRP_MJ_WRITE` chunk (`64 KiB`).
const IRP_IO_CHUNK_BYTES: usize = 64 * 1024;
/// Timeout waiting for a single client `IRP` completion PDU.
const IRP_TIMEOUT: Duration = Duration::from_secs(15);

/// Metadata describing one client filesystem drive announced over `RDPDR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveInfo {
    /// Client-assigned `RDPDR` device identifier.
    pub device_id: u32,
    /// Human-readable drive/folder name (sanitized for URL/path display).
    pub name: String,
}

/// One directory entry decoded from a `FileDirectoryInformation` IRP completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryInfo {
    /// Entry filename (never `.` or `..`).
    pub name: String,
    /// File size in bytes (`0` for directories).
    pub size: u64,
    /// `true` when `FILE_ATTRIBUTE_DIRECTORY` is set.
    pub is_dir: bool,
}

/// Completed IRP response payload delivered from `PAKID_CORE_DEVICE_IOCOMPLETION`.
#[derive(Debug, Clone)]
struct IoCompletion {
    /// Windows `NTSTATUS` completion code (`0` = `STATUS_SUCCESS`).
    io_status: u32,
    /// Operation-specific completion bytes following the 16-byte completion header.
    payload: Vec<u8>,
}

/// Appends the 4-byte `RDPDR_HEADER` (`component`, `packet_id`) to `dst`.
fn write_rdpdr_header(dst: &mut Vec<u8>, packet_id: u16) {
    dst.extend_from_slice(&RDPDR_CTYP_CORE.to_le_bytes());
    dst.extend_from_slice(&packet_id.to_le_bytes());
}

/// Encodes `PAKID_CORE_SERVER_ANNOUNCE` (`12` bytes).
pub fn encode_server_announce(client_id: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    write_rdpdr_header(&mut out, PAKID_CORE_SERVER_ANNOUNCE);
    out.extend_from_slice(&RDPDR_VERSION_MAJOR.to_le_bytes());
    out.extend_from_slice(&RDPDR_VERSION_MINOR.to_le_bytes());
    out.extend_from_slice(&client_id.to_le_bytes());
    out
}

/// Encodes `PAKID_CORE_SERVER_CAPABILITY` advertising General v2 and Drive v2 capabilities.
pub fn encode_server_capabilities() -> Vec<u8> {
    let mut out = Vec::with_capacity(60);
    write_rdpdr_header(&mut out, PAKID_CORE_SERVER_CAPABILITY);
    out.extend_from_slice(&2u16.to_le_bytes()); // numCapabilities
    out.extend_from_slice(&0u16.to_le_bytes()); // padding

    // CAP_GENERAL_TYPE (44 bytes total: 8-byte cap header + 36-byte body)
    out.extend_from_slice(&CAP_GENERAL_TYPE.to_le_bytes());
    out.extend_from_slice(&44u16.to_le_bytes());
    out.extend_from_slice(&2u32.to_le_bytes()); // GENERAL_CAPABILITY_VERSION_02
    out.extend_from_slice(&0u32.to_le_bytes()); // osType
    out.extend_from_slice(&0u32.to_le_bytes()); // osVersion
    out.extend_from_slice(&RDPDR_VERSION_MAJOR.to_le_bytes());
    out.extend_from_slice(&RDPDR_VERSION_MINOR.to_le_bytes());
    out.extend_from_slice(&0x0000_FFFFu32.to_le_bytes()); // ioCode1
    out.extend_from_slice(&0u32.to_le_bytes()); // ioCode2
    out.extend_from_slice(&0x0000_0007u32.to_le_bytes()); // extendedPdu
    out.extend_from_slice(&0u32.to_le_bytes()); // extraFlags1
    out.extend_from_slice(&0u32.to_le_bytes()); // extraFlags2
    out.extend_from_slice(&0u32.to_le_bytes()); // specialTypeDeviceCap

    // CAP_DRIVE_TYPE (8 bytes total)
    out.extend_from_slice(&CAP_DRIVE_TYPE.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&2u32.to_le_bytes()); // DRIVE_CAPABILITY_VERSION_02
    out
}

/// Encodes `PAKID_CORE_CLIENTID_CONFIRM` (`12` bytes).
pub fn encode_client_id_confirm(version_major: u16, version_minor: u16, client_id: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    write_rdpdr_header(&mut out, PAKID_CORE_CLIENTID_CONFIRM);
    out.extend_from_slice(&version_major.to_le_bytes());
    out.extend_from_slice(&version_minor.to_le_bytes());
    out.extend_from_slice(&client_id.to_le_bytes());
    out
}

/// Encodes `PAKID_CORE_USER_LOGGEDON` (`4` bytes).
pub fn encode_user_logged_on() -> Vec<u8> {
    let mut out = Vec::with_capacity(4);
    write_rdpdr_header(&mut out, PAKID_CORE_USER_LOGGEDON);
    out
}

/// Encodes `PAKID_CORE_DEVICE_REPLY` (`12` bytes).
pub fn encode_device_reply(device_id: u32, result_code: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(12);
    write_rdpdr_header(&mut out, PAKID_CORE_DEVICE_REPLY);
    out.extend_from_slice(&device_id.to_le_bytes());
    out.extend_from_slice(&result_code.to_le_bytes());
    out
}

/// Encodes a UTF-16LE NUL-terminated string for `RDPDR` paths.
fn encode_utf16le_nul(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len().saturating_mul(2).saturating_add(2));
    for unit in s.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// Decodes a UTF-16LE byte slice (stopping at the first NUL code unit).
fn decode_utf16le(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for &[lo, hi] in bytes.as_chunks::<2>().0 {
        let unit = u16::from_le_bytes([lo, hi]);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

/// Sanitizes an announced client drive name for safe display and `WebDAV` URL routing.
fn sanitize_drive_name(raw: &str, device_id: u32) -> String {
    let clean: String = raw
        .chars()
        .filter(|&ch| !ch.is_control() && ch != '/' && ch != '\\')
        .collect();
    let trimmed = clean.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        format!("drive-{device_id}")
    } else {
        trimmed.to_owned()
    }
}

/// Reads a little-endian `u32` at `offset` in `buf`.
fn read_u32_at(buf: &[u8], offset: usize) -> Option<u32> {
    let slice = buf.get(offset..offset.saturating_add(4))?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(u32::from_le_bytes(arr))
}

/// Reads a little-endian `u64` at `offset` in `buf`.
fn read_u64_at(buf: &[u8], offset: usize) -> Option<u64> {
    let slice = buf.get(offset..offset.saturating_add(8))?;
    let arr: [u8; 8] = slice.try_into().ok()?;
    Some(u64::from_le_bytes(arr))
}

/// Decodes `PAKID_CORE_DEVICELIST_ANNOUNCE` body into `(device_id, Option<DriveInfo>)` pairs.
pub fn decode_device_list_announce(body: &[u8]) -> Option<Vec<(u32, Option<DriveInfo>)>> {
    let count = usize::try_from(read_u32_at(body, 0)?).ok()?.min(128);
    let mut pos = 4usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let device_type = read_u32_at(body, pos)?;
        let device_id = read_u32_at(body, pos.saturating_add(4))?;
        let dos_raw = body.get(pos.saturating_add(8)..pos.saturating_add(16))?;
        let data_len = usize::try_from(read_u32_at(body, pos.saturating_add(16))?).ok()?;
        let data_start = pos.saturating_add(20);
        let data_end = data_start.saturating_add(data_len);
        let data = body.get(data_start..data_end)?;
        pos = data_end;

        if device_type == RDPDR_DTYP_FILESYSTEM {
            let dos_end = dos_raw
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(dos_raw.len());
            let dos_name = String::from_utf8_lossy(dos_raw.get(..dos_end).unwrap_or(&[]));
            let preferred = if data.len() >= 2 {
                let utf16 = decode_utf16le(data);
                if utf16.is_empty() {
                    dos_name.into_owned()
                } else {
                    utf16
                }
            } else {
                dos_name.into_owned()
            };
            let name = sanitize_drive_name(&preferred, device_id);
            out.push((device_id, Some(DriveInfo { device_id, name })));
        } else {
            out.push((device_id, None));
        }
    }
    Some(out)
}

/// Encodes the 24-byte `DR_DEVICE_IOREQUEST` header prefix into `dst`.
fn write_io_request_header(
    dst: &mut Vec<u8>,
    device_id: u32,
    file_id: u32,
    completion_id: u32,
    major_function: u32,
    minor_function: u32,
) {
    write_rdpdr_header(dst, PAKID_CORE_DEVICE_IOREQUEST);
    dst.extend_from_slice(&device_id.to_le_bytes());
    dst.extend_from_slice(&file_id.to_le_bytes());
    dst.extend_from_slice(&completion_id.to_le_bytes());
    dst.extend_from_slice(&major_function.to_le_bytes());
    dst.extend_from_slice(&minor_function.to_le_bytes());
}

/// Encodes an `IRP_MJ_CREATE` request to open or create `rdp_path` on `device_id`.
pub fn encode_irp_create(
    device_id: u32,
    completion_id: u32,
    rdp_path: &str,
    desired_access: u32,
    create_disposition: u32,
    create_options: u32,
) -> Vec<u8> {
    let path_utf16 = encode_utf16le_nul(rdp_path);
    let path_len = u32::try_from(path_utf16.len()).unwrap_or(0);
    let mut out = Vec::with_capacity(56usize.saturating_add(path_utf16.len()));
    write_io_request_header(&mut out, device_id, 0, completion_id, IRP_MJ_CREATE, 0);
    out.extend_from_slice(&desired_access.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes()); // allocationSize
    out.extend_from_slice(&0u32.to_le_bytes()); // fileAttributes
    out.extend_from_slice(&SHARE_ALL.to_le_bytes());
    out.extend_from_slice(&create_disposition.to_le_bytes());
    out.extend_from_slice(&create_options.to_le_bytes());
    out.extend_from_slice(&path_len.to_le_bytes());
    out.extend_from_slice(&path_utf16);
    out
}

/// Encodes an `IRP_MJ_CLOSE` request releasing `file_id` on `device_id`.
pub fn encode_irp_close(device_id: u32, file_id: u32, completion_id: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(56);
    write_io_request_header(&mut out, device_id, file_id, completion_id, IRP_MJ_CLOSE, 0);
    out.resize(out.len().saturating_add(32), 0); // 32-byte MS-RDPEFS padding
    out
}

/// Encodes an `IRP_MJ_READ` request for `length` bytes at `offset`.
pub fn encode_irp_read(
    device_id: u32,
    file_id: u32,
    completion_id: u32,
    length: u32,
    offset: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(56);
    write_io_request_header(&mut out, device_id, file_id, completion_id, IRP_MJ_READ, 0);
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&offset.to_le_bytes());
    out.resize(out.len().saturating_add(20), 0); // 20-byte MS-RDPEFS padding
    out
}

/// Encodes an `IRP_MJ_WRITE` request writing `data` at `offset`.
pub fn encode_irp_write(
    device_id: u32,
    file_id: u32,
    completion_id: u32,
    offset: u64,
    data: &[u8],
) -> Vec<u8> {
    let len = u32::try_from(data.len()).unwrap_or(0);
    let mut out = Vec::with_capacity(56usize.saturating_add(data.len()));
    write_io_request_header(&mut out, device_id, file_id, completion_id, IRP_MJ_WRITE, 0);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&offset.to_le_bytes());
    out.resize(out.len().saturating_add(20), 0); // 20-byte MS-RDPEFS padding
    out.extend_from_slice(data);
    out
}

/// Encodes an `IRP_MJ_DIRECTORY_CONTROL` / `IRP_MN_QUERY_DIRECTORY` (`FileDirectoryInformation`) request.
pub fn encode_irp_query_directory(
    device_id: u32,
    file_id: u32,
    completion_id: u32,
    initial_query: bool,
    pattern: &str,
) -> Vec<u8> {
    let path_utf16 = if initial_query {
        encode_utf16le_nul(pattern)
    } else {
        Vec::new()
    };
    let path_len = u32::try_from(path_utf16.len()).unwrap_or(0);
    let mut out = Vec::with_capacity(56usize.saturating_add(path_utf16.len()));
    write_io_request_header(
        &mut out,
        device_id,
        file_id,
        completion_id,
        IRP_MJ_DIRECTORY_CONTROL,
        IRP_MN_QUERY_DIRECTORY,
    );
    out.extend_from_slice(&FILE_DIRECTORY_INFORMATION.to_le_bytes());
    out.push(u8::from(initial_query));
    out.extend_from_slice(&path_len.to_le_bytes());
    out.resize(out.len().saturating_add(23), 0); // 23-byte MS-RDPEFS padding
    out.extend_from_slice(&path_utf16);
    out
}

/// Decodes a `FileDirectoryInformation` completion payload (`length: u32` + structure) into a [`DirEntryInfo`].
pub fn decode_file_directory_info(payload: &[u8]) -> Option<DirEntryInfo> {
    let buf_len = usize::try_from(read_u32_at(payload, 0)?).ok()?;
    let info = payload.get(4..4usize.saturating_add(buf_len))?;
    // FileDirectoryInformation fixed header is 64 bytes:
    //  0: NextEntryOffset (4), 4: FileIndex (4), 8..40: 4x FILETIME (32),
    // 40: EndOfFile (8), 48: AllocationSize (8), 56: FileAttributes (4), 60: FileNameLength (4)
    if info.len() < 64 {
        return None;
    }
    let size = read_u64_at(info, 40)?;
    let attrs = read_u32_at(info, 56)?;
    let name_len = usize::try_from(read_u32_at(info, 60)?).ok()?;
    let name_bytes = info.get(64..64usize.saturating_add(name_len))?;
    let name = decode_utf16le(name_bytes);
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    Some(DirEntryInfo {
        name,
        size,
        is_dir: (attrs & FILE_ATTRIBUTE_DIRECTORY) != 0,
    })
}

/// Maximum number of concurrent queued `RDPDR` IRP writes submitted to `ironrdp-server`.
const MAX_IN_FLIGHT_IRPS: usize = 64;

/// Shared runtime state connecting `RdpdrServerProcessor` and [`RdpdrClientHandle`].
struct RdpdrShared {
    /// Outgoing `ironrdp-server` event sender pushing `ServerEvent::StaticChannelWithCompletion`.
    sender: Mutex<Option<mpsc::UnboundedSender<ServerEvent>>>,
    /// Bounded semaphore gating queued `RDPDR` writes to `ironrdp-server`.
    write_permits: Arc<Semaphore>,
    /// Active redirected client drives indexed by `device_id`.
    drives: Mutex<Vec<DriveInfo>>,
    /// In-flight IRP completion waiters indexed by `completion_id`.
    pending_irps: Mutex<HashMap<u32, oneshot::Sender<IoCompletion>>>,
    /// Monotonic IRP completion ID allocator.
    next_completion_id: AtomicU32,
}

impl RdpdrShared {
    /// Creates empty shared `RDPDR` state.
    fn new() -> Self {
        Self {
            sender: Mutex::new(None),
            write_permits: Arc::new(Semaphore::new(MAX_IN_FLIGHT_IRPS)),
            drives: Mutex::new(Vec::new()),
            pending_irps: Mutex::new(HashMap::new()),
            next_completion_id: AtomicU32::new(1),
        }
    }
}

/// Async handle used by the local `WebDAV` bridge (or tests) to query and transfer files
/// over the active `RDPDR` static virtual channel.
#[derive(Clone)]
pub struct RdpdrClientHandle {
    /// Shared `RDPDR` channel state.
    shared: Arc<RdpdrShared>,
}

impl RdpdrClientHandle {
    /// Returns a snapshot of all currently announced client drives.
    pub fn list_drives(&self) -> Vec<DriveInfo> {
        self.shared
            .drives
            .lock()
            .map_or_else(|_| Vec::new(), |d| d.clone())
    }

    /// Looks up a redirected drive by case-insensitive share name.
    pub fn find_drive(&self, name: &str) -> Option<DriveInfo> {
        self.shared
            .drives
            .lock()
            .ok()?
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(name))
            .cloned()
    }

    /// Sends one `RDPDR` IRP request PDU and awaits its matching client `IO_COMPLETION`.
    async fn send_irp(
        &self,
        completion_id: u32,
        _name: &'static str,
        bytes: Vec<u8>,
    ) -> Result<IoCompletion> {
        let sender = self
            .shared
            .sender
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .context("RDPDR server event sender not initialized")?;

        let permit = Arc::clone(&self.shared.write_permits)
            .acquire_owned()
            .await
            .context("RDPDR write permit semaphore closed")?;

        let (tx, rx) = oneshot::channel();
        if let Ok(mut map) = self.shared.pending_irps.lock() {
            map.insert(completion_id, tx);
        }

        let (write_tx, _write_rx) = oneshot::channel();
        if sender
            .send(ServerEvent::StaticChannelWithCompletion {
                name: RDPDR_CHANNEL_NAME,
                payload: bytes,
                completion: write_tx,
                permit,
                is_current: Box::new(|| true),
            })
            .is_err()
        {
            if let Ok(mut map) = self.shared.pending_irps.lock() {
                map.remove(&completion_id);
            }
            bail!("RDPDR channel closed before IRP could be sent");
        }

        let res = tokio::time::timeout(IRP_TIMEOUT, rx).await;
        if let Ok(mut map) = self.shared.pending_irps.lock() {
            map.remove(&completion_id);
        }
        res.context("timed out waiting for RDPDR IRP completion")?
            .context("RDPDR IRP waiter dropped")
    }

    /// Allocates a fresh non-zero IRP completion identifier.
    fn next_id(&self) -> u32 {
        self.shared
            .next_completion_id
            .fetch_add(1, Ordering::Relaxed)
            .max(1)
    }

    /// Closes an open remote `file_id` on `device_id`.
    async fn close_file(&self, device_id: u32, file_id: u32) {
        let cid = self.next_id();
        let pdu = encode_irp_close(device_id, file_id, cid);
        let _ = self.send_irp(cid, "DR_CLOSE_REQ", pdu).await;
    }

    /// Lists directory entries at `rdp_dir_path` (e.g. `"\\"` or `"\\docs"`) on `device_id`.
    pub async fn list_dir(&self, device_id: u32, rdp_dir_path: &str) -> Result<Vec<DirEntryInfo>> {
        let cid = self.next_id();
        let create_pdu = encode_irp_create(
            device_id,
            cid,
            rdp_dir_path,
            ACCESS_READ,
            FILE_OPEN,
            0x0000_0001, // FILE_DIRECTORY_FILE
        );
        let created = self.send_irp(cid, "DR_CREATE_REQ", create_pdu).await?;
        if created.io_status != STATUS_SUCCESS {
            bail!(
                "RDPDR open directory failed with NTSTATUS {:#010x}",
                created.io_status
            );
        }
        let file_id = read_u32_at(&created.payload, 0)
            .context("missing fileId in RDPDR CREATE completion")?;

        let pattern = if rdp_dir_path == "\\" || rdp_dir_path.is_empty() {
            "\\*".to_owned()
        } else {
            format!("{}\\*", rdp_dir_path.trim_end_matches('\\'))
        };

        let mut entries = Vec::new();
        let mut initial = true;
        for _ in 0..4096u32 {
            let qid = self.next_id();
            let q_pdu = encode_irp_query_directory(device_id, file_id, qid, initial, &pattern);
            initial = false;
            let comp = match self.send_irp(qid, "DR_QUERY_DIR_REQ", q_pdu).await {
                Ok(c) => c,
                Err(err) => {
                    self.close_file(device_id, file_id).await;
                    return Err(err);
                }
            };
            if comp.io_status == STATUS_NO_MORE_FILES {
                break;
            }
            if comp.io_status != STATUS_SUCCESS {
                break;
            }
            if let Some(entry) = decode_file_directory_info(&comp.payload) {
                entries.push(entry);
            }
        }

        self.close_file(device_id, file_id).await;
        Ok(entries)
    }

    /// Reads an entire remote file at `rdp_path` on `device_id` in 64 KiB `IRP_MJ_READ` chunks.
    pub async fn read_file(&self, device_id: u32, rdp_path: &str) -> Result<Vec<u8>> {
        let cid = self.next_id();
        let create_pdu = encode_irp_create(
            device_id,
            cid,
            rdp_path,
            ACCESS_READ,
            FILE_OPEN,
            0x0000_0040, // FILE_NON_DIRECTORY_FILE
        );
        let created = self.send_irp(cid, "DR_CREATE_REQ", create_pdu).await?;
        if created.io_status != STATUS_SUCCESS {
            bail!(
                "RDPDR open file for read failed with NTSTATUS {:#010x}",
                created.io_status
            );
        }
        let file_id = read_u32_at(&created.payload, 0)
            .context("missing fileId in RDPDR CREATE completion")?;

        let mut data = Vec::new();
        let mut offset = 0u64;
        loop {
            let rid = self.next_id();
            let chunk_u32 = u32::try_from(IRP_IO_CHUNK_BYTES).unwrap_or(65_536);
            let read_pdu = encode_irp_read(device_id, file_id, rid, chunk_u32, offset);
            let comp = match self.send_irp(rid, "DR_READ_REQ", read_pdu).await {
                Ok(c) => c,
                Err(err) => {
                    self.close_file(device_id, file_id).await;
                    return Err(err);
                }
            };
            if comp.io_status == STATUS_END_OF_FILE {
                break;
            }
            if comp.io_status != STATUS_SUCCESS {
                self.close_file(device_id, file_id).await;
                bail!("RDPDR read failed with NTSTATUS {:#010x}", comp.io_status);
            }
            let len = usize::try_from(read_u32_at(&comp.payload, 0).unwrap_or(0)).unwrap_or(0);
            if len == 0 {
                break;
            }
            let chunk = comp
                .payload
                .get(4..4usize.saturating_add(len))
                .unwrap_or(&[]);
            data.extend_from_slice(chunk);
            offset = offset.saturating_add(u64::try_from(chunk.len()).unwrap_or(0));
            if chunk.len() < IRP_IO_CHUNK_BYTES {
                break;
            }
        }

        self.close_file(device_id, file_id).await;
        Ok(data)
    }

    /// Writes `data` to `rdp_path` on `device_id` (`FILE_OVERWRITE_IF`) in 64 KiB `IRP_MJ_WRITE` chunks.
    pub async fn write_file(&self, device_id: u32, rdp_path: &str, data: &[u8]) -> Result<()> {
        let cid = self.next_id();
        let create_pdu = encode_irp_create(
            device_id,
            cid,
            rdp_path,
            ACCESS_WRITE,
            FILE_OVERWRITE_IF,
            0x0000_0040, // FILE_NON_DIRECTORY_FILE
        );
        let created = self.send_irp(cid, "DR_CREATE_REQ", create_pdu).await?;
        if created.io_status != STATUS_SUCCESS {
            bail!(
                "RDPDR open file for write failed with NTSTATUS {:#010x}",
                created.io_status
            );
        }
        let file_id = read_u32_at(&created.payload, 0)
            .context("missing fileId in RDPDR CREATE completion")?;

        let mut offset = 0u64;
        for chunk in data.chunks(IRP_IO_CHUNK_BYTES) {
            let wid = self.next_id();
            let write_pdu = encode_irp_write(device_id, file_id, wid, offset, chunk);
            let comp = match self.send_irp(wid, "DR_WRITE_REQ", write_pdu).await {
                Ok(c) => c,
                Err(err) => {
                    self.close_file(device_id, file_id).await;
                    return Err(err);
                }
            };
            if comp.io_status != STATUS_SUCCESS {
                self.close_file(device_id, file_id).await;
                bail!("RDPDR write failed with NTSTATUS {:#010x}", comp.io_status);
            }
            offset = offset.saturating_add(u64::try_from(chunk.len()).unwrap_or(0));
        }

        self.close_file(device_id, file_id).await;
        Ok(())
    }
}

/// Server-side `MS-RDPEFS` (`rdpdr`) Static Virtual Channel processor.
pub struct RdpdrServerProcessor {
    /// Shared drives and pending IRP table.
    shared: Arc<RdpdrShared>,
    /// Negotiated client identifier echoed during the handshake.
    client_id: u32,
    /// Client-advertised minor version echoed in `ClientId Confirm`.
    client_minor: u16,
    /// Optional local `WebDAV` loopback bridge exposing announced drives to Linux file managers.
    webdav: Option<WebDavBridgeHandle>,
}

impl RdpdrServerProcessor {
    /// Creates a new `RDPDR` processor backed by `shared`.
    fn new(shared: Arc<RdpdrShared>, enable_webdav: bool) -> Self {
        let webdav = if enable_webdav {
            WebDavBridgeHandle::start(RdpdrClientHandle {
                shared: Arc::clone(&shared),
            })
        } else {
            None
        };
        Self {
            shared,
            client_id: 1,
            client_minor: RDPDR_VERSION_MINOR,
            webdav,
        }
    }

    /// Processes `PAKID_CORE_DEVICELIST_ANNOUNCE` and returns per-device reply PDUs.
    fn handle_device_list_announce(&self, body: &[u8]) -> Vec<SvcMessage> {
        let Some(devices) = decode_device_list_announce(body) else {
            warn!("Failed decoding RDPDR DeviceList Announce");
            return Vec::new();
        };
        let mut replies = Vec::with_capacity(devices.len());
        let mut added_drives = Vec::new();
        for (device_id, maybe_drive) in devices {
            if let Some(drive) = maybe_drive {
                if let Ok(mut list) = self.shared.drives.lock() {
                    list.retain(|d| d.device_id != device_id);
                    list.push(drive.clone());
                }
                added_drives.push(drive);
                replies.push(SvcMessage::from(RawPdu {
                    name: "DR_CORE_DEVICE_ANNOUNCE_RSP",
                    bytes: encode_device_reply(device_id, STATUS_SUCCESS),
                }));
            } else {
                replies.push(SvcMessage::from(RawPdu {
                    name: "DR_CORE_DEVICE_ANNOUNCE_RSP",
                    bytes: encode_device_reply(device_id, STATUS_UNSUCCESSFUL),
                }));
            }
        }
        if !added_drives.is_empty() {
            let url = self.webdav.as_ref().map(WebDavBridgeHandle::url);
            if let Some(ref bridge) = self.webdav {
                bridge.refresh_runtime_files();
            }
            for drive in &added_drives {
                info!(
                    device_id = drive.device_id,
                    drive = %drive.name,
                    webdav_url = ?url,
                    "Accepted redirected RDP client drive"
                );
            }
        }
        replies
    }

    /// Processes `PAKID_CORE_DEVICELIST_REMOVE`, dropping removed drives from the active list.
    fn handle_device_list_remove(&self, body: &[u8]) {
        let count = usize::try_from(read_u32_at(body, 0).unwrap_or(0))
            .unwrap_or(0)
            .min(128);
        let mut removed = Vec::with_capacity(count);
        for idx in 0..count {
            if let Some(id) = read_u32_at(body, 4usize.saturating_add(idx.saturating_mul(4))) {
                removed.push(id);
            }
        }
        if let Ok(mut list) = self.shared.drives.lock() {
            list.retain(|d| !removed.contains(&d.device_id));
        }
        if let Some(ref bridge) = self.webdav {
            bridge.refresh_runtime_files();
        }
        debug!(?removed, "Removed redirected RDP client drives");
    }

    /// Resolves a pending IRP waiter matching `PAKID_CORE_DEVICE_IOCOMPLETION`.
    fn handle_io_completion(&self, body: &[u8]) {
        let Some(completion_id) = read_u32_at(body, 4) else {
            return;
        };
        let Some(io_status) = read_u32_at(body, 8) else {
            return;
        };
        let data = body.get(12..).unwrap_or(&[]).to_vec();
        if let Ok(mut pending) = self.shared.pending_irps.lock()
            && let Some(waiter) = pending.remove(&completion_id)
        {
            let _ = waiter.send(IoCompletion {
                io_status,
                payload: data,
            });
        }
    }
}

impl std::fmt::Debug for RdpdrServerProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RdpdrServerProcessor")
            .field("client_id", &self.client_id)
            .field("client_minor", &self.client_minor)
            .field("webdav", &self.webdav.is_some())
            .finish_non_exhaustive()
    }
}

impl_as_any!(RdpdrServerProcessor);

impl SvcProcessor for RdpdrServerProcessor {
    fn channel_name(&self) -> ChannelName {
        RDPDR_CHANNEL_NAME
    }

    fn compression_condition(&self) -> CompressionCondition {
        CompressionCondition::Never
    }

    fn start(&mut self) -> PduResult<Vec<SvcMessage>> {
        debug!("Starting MS-RDPEFS (rdpdr) static virtual channel");
        Ok(vec![SvcMessage::from(RawPdu {
            name: "DR_CORE_SERVER_ANNOUNCE_REQ",
            bytes: encode_server_announce(self.client_id),
        })])
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let Some(hdr) = payload.get(..4) else {
            return Ok(Vec::new());
        };
        let component = u16::from_le_bytes([*hdr.first().unwrap_or(&0), *hdr.get(1).unwrap_or(&0)]);
        let packet_id = u16::from_le_bytes([*hdr.get(2).unwrap_or(&0), *hdr.get(3).unwrap_or(&0)]);
        if component != RDPDR_CTYP_CORE {
            return Ok(Vec::new());
        }
        let body = payload.get(4..).unwrap_or(&[]);

        match packet_id {
            PAKID_CORE_CLIENTID_CONFIRM => {
                if let Some(minor_bytes) = body.get(2..4).and_then(|s| <[u8; 2]>::try_from(s).ok())
                {
                    self.client_minor = u16::from_le_bytes(minor_bytes);
                }
                if let Some(cid) = read_u32_at(body, 4) {
                    self.client_id = cid;
                }
                debug!(
                    client_id = self.client_id,
                    minor = self.client_minor,
                    "Received RDPDR Client Announce Reply; sending Server Capabilities"
                );
                return Ok(vec![SvcMessage::from(RawPdu {
                    name: "DR_CORE_CAPABILITY_REQ",
                    bytes: encode_server_capabilities(),
                })]);
            }
            PAKID_CORE_CLIENT_NAME => {
                let unicode = read_u32_at(body, 0).unwrap_or(0) != 0;
                let name_len = usize::try_from(read_u32_at(body, 8).unwrap_or(0)).unwrap_or(0);
                if let Some(raw) = body.get(12..12usize.saturating_add(name_len)) {
                    let name = if unicode {
                        decode_utf16le(raw)
                    } else {
                        String::from_utf8_lossy(raw)
                            .trim_end_matches('\0')
                            .to_owned()
                    };
                    debug!(client_name = %name, "Received RDPDR Client Name");
                }
            }
            PAKID_CORE_CLIENT_CAPABILITY => {
                debug!(
                    "Received RDPDR Client Capabilities; sending ClientId Confirm + User Logged On"
                );
                return Ok(vec![
                    SvcMessage::from(RawPdu {
                        name: "DR_CORE_SERVER_CLIENTID_CONFIRM",
                        bytes: encode_client_id_confirm(
                            RDPDR_VERSION_MAJOR,
                            self.client_minor,
                            self.client_id,
                        ),
                    }),
                    SvcMessage::from(RawPdu {
                        name: "DR_CORE_USER_LOGGEDON",
                        bytes: encode_user_logged_on(),
                    }),
                ]);
            }
            PAKID_CORE_DEVICELIST_ANNOUNCE => {
                return Ok(self.handle_device_list_announce(body));
            }
            PAKID_CORE_DEVICELIST_REMOVE => {
                self.handle_device_list_remove(body);
            }
            PAKID_CORE_DEVICE_IOCOMPLETION => {
                self.handle_io_completion(body);
            }
            other => {
                debug!(
                    packet_id = format_args!("{other:#06x}"),
                    "Ignoring unhandled RDPDR packet"
                );
            }
        }

        Ok(Vec::new())
    }
}

impl SvcServerProcessor for RdpdrServerProcessor {}

/// Handle used to inject `RdpServer::event_sender()` into an attached [`RdpdrSvcFactory`].
#[derive(Clone)]
pub struct RdpdrEventSenderHandle {
    /// Shared `RDPDR` state holding the server event sender slot.
    shared: Arc<RdpdrShared>,
}

impl RdpdrEventSenderHandle {
    /// Installs the `RdpServer` event sender for outgoing `RDPDR` IRP writes.
    pub fn set_sender(&self, sender: mpsc::UnboundedSender<ServerEvent>) {
        if let Ok(mut guard) = self.shared.sender.lock() {
            *guard = Some(sender);
        }
    }
}

/// Factory registered via `RdpServer::builder().with_static_channel_factory(...)` for `MS-RDPEFS`.
pub struct RdpdrSvcFactory {
    /// Shared `RDPDR` state attached to each connection's processor.
    shared: Arc<RdpdrShared>,
}

impl RdpdrSvcFactory {
    /// Creates a new `RDPDR` static virtual channel factory and its event-sender handle.
    pub fn new() -> (Self, RdpdrEventSenderHandle) {
        let shared = Arc::new(RdpdrShared::new());
        let handle = RdpdrEventSenderHandle {
            shared: Arc::clone(&shared),
        };
        (Self { shared }, handle)
    }
}

impl StaticChannelFactory for RdpdrSvcFactory {
    fn attach(&self, acceptor: &mut Acceptor) {
        acceptor.attach_static_channel(RdpdrServerProcessor::new(Arc::clone(&self.shared), true));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper building a raw `PAKID_CORE_DEVICELIST_ANNOUNCE` PDU for one drive + one printer.
    fn build_announce_pdu(drive_id: u32, dos: [u8; 8], share_name: &str) -> Vec<u8> {
        let utf16 = encode_utf16le_nul(share_name);
        let mut pdu = Vec::new();
        write_rdpdr_header(&mut pdu, PAKID_CORE_DEVICELIST_ANNOUNCE);
        pdu.extend_from_slice(&2u32.to_le_bytes()); // deviceCount = 2
        // Device 1: filesystem drive
        pdu.extend_from_slice(&RDPDR_DTYP_FILESYSTEM.to_le_bytes());
        pdu.extend_from_slice(&drive_id.to_le_bytes());
        pdu.extend_from_slice(&dos);
        pdu.extend_from_slice(&u32::try_from(utf16.len()).unwrap_or(0).to_le_bytes());
        pdu.extend_from_slice(&utf16);
        // Device 2: printer (type 0x04, should receive STATUS_UNSUCCESSFUL)
        pdu.extend_from_slice(&0x0000_0004u32.to_le_bytes());
        pdu.extend_from_slice(&99u32.to_le_bytes());
        pdu.extend_from_slice(b"PRN1\0\0\0\0");
        pdu.extend_from_slice(&0u32.to_le_bytes());
        pdu
    }

    #[test]
    fn drives_rdpdr_handshake_and_accepts_filesystem_drives() {
        let shared = Arc::new(RdpdrShared::new());
        let mut proc = RdpdrServerProcessor::new(Arc::clone(&shared), false);

        // 1. Server starts with Server Announce.
        let start = proc.start().expect("start");
        assert_eq!(start.len(), 1);
        let announce_wire = start[0].encode_unframed_pdu().expect("encode announce");
        assert_eq!(
            &announce_wire[2..4],
            &PAKID_CORE_SERVER_ANNOUNCE.to_le_bytes()
        );

        // 2. Client Announce Reply -> Server Capabilities.
        let client_reply = encode_client_id_confirm(1, 0x000C, 42);
        let caps = proc.process(&client_reply).expect("client reply");
        assert_eq!(caps.len(), 1);
        let caps_wire = caps[0].encode_unframed_pdu().expect("encode caps");
        assert_eq!(
            &caps_wire[2..4],
            &PAKID_CORE_SERVER_CAPABILITY.to_le_bytes()
        );

        // 3. Client Capabilities -> ClientId Confirm + User Logged On.
        let mut client_caps = Vec::new();
        write_rdpdr_header(&mut client_caps, PAKID_CORE_CLIENT_CAPABILITY);
        client_caps.extend_from_slice(&0u32.to_le_bytes());
        let logged_on = proc.process(&client_caps).expect("client caps");
        assert_eq!(logged_on.len(), 2);
        assert_eq!(
            &logged_on[0].encode_unframed_pdu().expect("confirm")[2..4],
            &PAKID_CORE_CLIENTID_CONFIRM.to_le_bytes()
        );
        assert_eq!(
            &logged_on[1].encode_unframed_pdu().expect("loggedon")[2..4],
            &PAKID_CORE_USER_LOGGEDON.to_le_bytes()
        );

        // 4. DeviceList Announce -> Drive gets STATUS_SUCCESS, printer gets STATUS_UNSUCCESSFUL.
        let announce = build_announce_pdu(7, *b"C\0\0\0\0\0\0\0", "SharedFolder");
        let replies = proc.process(&announce).expect("announce");
        assert_eq!(replies.len(), 2);
        let r0 = replies[0].encode_unframed_pdu().expect("reply 0");
        assert_eq!(&r0[4..8], &7u32.to_le_bytes());
        assert_eq!(&r0[8..12], &STATUS_SUCCESS.to_le_bytes());
        let r1 = replies[1].encode_unframed_pdu().expect("reply 1");
        assert_eq!(&r1[4..8], &99u32.to_le_bytes());
        assert_eq!(&r1[8..12], &STATUS_UNSUCCESSFUL.to_le_bytes());

        let handle = RdpdrClientHandle { shared };
        assert_eq!(
            handle.list_drives(),
            vec![DriveInfo {
                device_id: 7,
                name: "SharedFolder".to_owned(),
            }]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn roundtrips_list_dir_read_and_write_irps() {
        let shared = Arc::new(RdpdrShared::new());
        let (tx, mut rx) = mpsc::unbounded_channel();
        if let Ok(mut g) = shared.sender.lock() {
            *g = Some(tx);
        }
        let mut proc = RdpdrServerProcessor::new(Arc::clone(&shared), false);
        let handle = RdpdrClientHandle {
            shared: Arc::clone(&shared),
        };

        // Drive read_file concurrently while feeding mock client IO_COMPLETION PDUs.
        let read_task = tokio::spawn(async move { handle.read_file(7, "\\hello.txt").await });

        // 1. Receive CREATE request -> reply with file_id = 55.
        let ServerEvent::StaticChannelWithCompletion {
            payload: create_wire,
            ..
        } = rx.recv().await.expect("create req")
        else {
            panic!("expected StaticChannelWithCompletion event");
        };
        let create_cid = read_u32_at(&create_wire, 12).expect("cid");
        let mut create_rsp = Vec::new();
        write_rdpdr_header(&mut create_rsp, PAKID_CORE_DEVICE_IOCOMPLETION);
        create_rsp.extend_from_slice(&7u32.to_le_bytes());
        create_rsp.extend_from_slice(&create_cid.to_le_bytes());
        create_rsp.extend_from_slice(&STATUS_SUCCESS.to_le_bytes());
        create_rsp.extend_from_slice(&55u32.to_le_bytes()); // fileId
        create_rsp.push(1); // FILE_OPENED
        proc.process(&create_rsp).expect("create completion");

        // 2. Receive READ request -> reply with "hello world".
        let ServerEvent::StaticChannelWithCompletion {
            payload: read_wire, ..
        } = rx.recv().await.expect("read req")
        else {
            panic!("expected StaticChannelWithCompletion event");
        };
        let read_cid = read_u32_at(&read_wire, 12).expect("cid");
        let mut read_rsp = Vec::new();
        write_rdpdr_header(&mut read_rsp, PAKID_CORE_DEVICE_IOCOMPLETION);
        read_rsp.extend_from_slice(&7u32.to_le_bytes());
        read_rsp.extend_from_slice(&read_cid.to_le_bytes());
        read_rsp.extend_from_slice(&STATUS_SUCCESS.to_le_bytes());
        read_rsp.extend_from_slice(&11u32.to_le_bytes());
        read_rsp.extend_from_slice(b"hello world");
        proc.process(&read_rsp).expect("read completion");

        // 3. Receive CLOSE request -> reply STATUS_SUCCESS.
        let ServerEvent::StaticChannelWithCompletion {
            payload: close_wire,
            ..
        } = rx.recv().await.expect("close req")
        else {
            panic!("expected StaticChannelWithCompletion event");
        };
        let close_cid = read_u32_at(&close_wire, 12).expect("cid");
        let mut close_rsp = Vec::new();
        write_rdpdr_header(&mut close_rsp, PAKID_CORE_DEVICE_IOCOMPLETION);
        close_rsp.extend_from_slice(&7u32.to_le_bytes());
        close_rsp.extend_from_slice(&close_cid.to_le_bytes());
        close_rsp.extend_from_slice(&STATUS_SUCCESS.to_le_bytes());
        close_rsp.resize(close_rsp.len().saturating_add(5), 0);
        proc.process(&close_rsp).expect("close completion");

        let content = read_task.await.expect("join").expect("read_file ok");
        assert_eq!(content, b"hello world");
    }

    #[test]
    fn golden_rdpdr_handshake_pdu_wire_bytes() {
        // PAKID_CORE_SERVER_ANNOUNCE: "rD" + "nI" + v1.12 + client_id=0x01020304
        assert_eq!(
            encode_server_announce(0x0102_0304),
            vec![
                0x72, 0x44, 0x6E, 0x49, // RDPDR_CTYP_CORE, PAKID_CORE_SERVER_ANNOUNCE
                0x01, 0x00, 0x0C, 0x00, // versionMajor=1, versionMinor=12
                0x04, 0x03, 0x02, 0x01, // clientId
            ]
        );
        // PAKID_CORE_USER_LOGGEDON: 4-byte header only
        assert_eq!(encode_user_logged_on(), vec![0x72, 0x44, 0x4C, 0x55]);
        // PAKID_CORE_DEVICE_REPLY: device_id=7, STATUS_SUCCESS
        assert_eq!(
            encode_device_reply(7, STATUS_SUCCESS),
            vec![
                0x72, 0x44, 0x72, 0x64, // RDPDR_CTYP_CORE, PAKID_CORE_DEVICE_REPLY
                0x07, 0x00, 0x00, 0x00, // deviceId=7
                0x00, 0x00, 0x00, 0x00, // resultCode=STATUS_SUCCESS
            ]
        );
        let caps = encode_server_capabilities();
        assert_eq!(caps.len(), 60);
        assert_eq!(
            &caps[..8],
            &[0x72, 0x44, 0x50, 0x53, 0x02, 0x00, 0x00, 0x00]
        );
    }
}
