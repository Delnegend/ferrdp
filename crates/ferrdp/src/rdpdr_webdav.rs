// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! Localhost-only `WebDAV` bridge exposing `MS-RDPEFS` (`rdpdr`) redirected client drives
//! to Linux file managers (Dolphin `webdav://`, Nautilus `dav://`, `curl`, etc.) with
//! zero kernel FUSE dependencies and automatic cleanup on disconnect.

use std::fmt::Write as _;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;
use std::thread::{self, JoinHandle};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tracing::{debug, warn};

use crate::rdpdr::{DirEntryInfo, DriveInfo, RdpdrClientHandle};

/// Maximum accepted HTTP request header section size (`16 KiB`).
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
/// Maximum accepted single `PUT` upload body size (`256 MiB`).
const MAX_PUT_BODY_BYTES: usize = 256 * 1024 * 1024;

/// Running localhost `WebDAV` server exposing redirected client drives for one RDP connection.
pub struct WebDavBridgeHandle {
    /// Bound loopback URL (`webdav://127.0.0.1:<port>/`).
    url: String,
    /// Shared `RDPDR` handle queried for drive listings.
    rdpdr: RdpdrClientHandle,
    /// Runtime directory holding `drives.txt` while drives are mounted.
    runtime_dir: PathBuf,
    /// Oneshot trigger stopping the `WebDAV` thread cleanly on disconnect.
    stop_tx: Option<oneshot::Sender<()>>,
    /// Dedicated background worker thread hosting the localhost `WebDAV` listener.
    thread: Option<JoinHandle<()>>,
}

impl WebDavBridgeHandle {
    /// Starts a localhost-only `WebDAV` bridge bound to an ephemeral `127.0.0.1:0` port.
    pub fn start(rdpdr: RdpdrClientHandle) -> Option<Self> {
        let (stop_tx, stop_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<u16, String>>(1);
        let worker_rdpdr = rdpdr.clone();

        let thread = thread::Builder::new()
            .name("ferrdp_rdpdr_dav".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    let _ = ready_tx.send(Err("creating WebDAV tokio runtime".to_string()));
                    return;
                };
                rt.block_on(run_webdav_server(worker_rdpdr, stop_rx, ready_tx));
            })
            .ok()?;

        match ready_rx.recv() {
            Ok(Ok(port)) => {
                let url = format!("webdav://127.0.0.1:{port}/");
                let runtime_dir = default_drives_runtime_dir();
                Some(Self {
                    url,
                    rdpdr,
                    runtime_dir,
                    stop_tx: Some(stop_tx),
                    thread: Some(thread),
                })
            }
            Ok(Err(err)) => {
                warn!(error = %err, "Failed starting RDPDR localhost WebDAV bridge");
                let _ = thread.join();
                None
            }
            Err(_) => {
                let _ = thread.join();
                None
            }
        }
    }

    /// Returns the localhost `WebDAV` URL (e.g. `webdav://127.0.0.1:41234/`).
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Updates `$XDG_RUNTIME_DIR/ferrdp-drives/drives.txt` with the currently active drives.
    pub fn refresh_runtime_files(&self) {
        let drives = self.rdpdr.list_drives();
        if drives.is_empty() {
            let _ = fs::remove_dir_all(&self.runtime_dir);
            return;
        }
        if fs::create_dir_all(&self.runtime_dir).is_err() {
            return;
        }
        let mut summary = String::new();
        let _ = writeln!(summary, "url={}", self.url);
        for d in &drives {
            let _ = writeln!(summary, "drive={} {}{}/", d.name, self.url, d.name);
        }
        let _ = fs::write(self.runtime_dir.join("drives.txt"), summary);
    }
}

impl Drop for WebDavBridgeHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_dir_all(&self.runtime_dir);
    }
}

/// Returns `$XDG_RUNTIME_DIR/ferrdp-drives` (or `/tmp/ferrdp-drives` fallback).
fn default_drives_runtime_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("ferrdp-drives");
    }
    std::env::temp_dir().join("ferrdp-drives")
}

/// Runs the localhost `WebDAV` accept loop until `stop_rx` fires.
async fn run_webdav_server(
    rdpdr: RdpdrClientHandle,
    mut stop_rx: oneshot::Receiver<()>,
    ready_tx: std::sync::mpsc::SyncSender<Result<u16, String>>,
) {
    let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    let listener = match TcpListener::bind(bind_addr).await {
        Ok(l) => l,
        Err(err) => {
            let _ = ready_tx.send(Err(format!("binding WebDAV localhost listener: {err}")));
            return;
        }
    };
    let port = match listener.local_addr() {
        Ok(addr) => addr.port(),
        Err(err) => {
            let _ = ready_tx.send(Err(format!("reading WebDAV bound port: {err}")));
            return;
        }
    };
    let _ = ready_tx.send(Ok(port));

    loop {
        tokio::select! {
            _ = &mut stop_rx => {
                debug!("Stopping RDPDR WebDAV loopback bridge");
                break;
            }
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else {
                    break;
                };
                let handle = rdpdr.clone();
                tokio::spawn(async move {
                    handle_webdav_connection(stream, handle).await;
                });
            }
        }
    }
}

/// Percent-decodes a URL path segment safely into UTF-8.
fn percent_decode_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while let Some(&b) = bytes.get(i) {
        if b == b'%'
            && let (Some(&hi), Some(&lo)) = (
                bytes.get(i.saturating_add(1)),
                bytes.get(i.saturating_add(2)),
            )
            && let (Some(h), Some(l)) = (hex_val(hi), hex_val(lo))
        {
            out.push((h << 4) | l);
            i = i.saturating_add(3);
            continue;
        }
        out.push(b);
        i = i.saturating_add(1);
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Converts an ASCII hex digit byte into its numeric nibble `0..=15`.
const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b.saturating_sub(b'0')),
        b'a'..=b'f' => Some(b.saturating_sub(b'a').saturating_add(10)),
        b'A'..=b'F' => Some(b.saturating_sub(b'A').saturating_add(10)),
        _ => None,
    }
}

/// Splits a URL path such as `"/Shared/docs/a.txt"` into `(drive_name, rdp_backslash_path)`.
pub fn parse_webdav_target(url_path: &str) -> Option<(String, String)> {
    let decoded = percent_decode_path(url_path);
    let trimmed = decoded.trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split('/');
    let drive = parts.next()?.to_owned();
    let mut rel = String::new();
    for seg in parts {
        if seg.is_empty() || seg == "." || seg == ".." {
            continue;
        }
        rel.push('\\');
        rel.push_str(seg);
    }
    if rel.is_empty() {
        rel.push('\\');
    }
    Some((drive, rel))
}

/// Escapes XML special characters for `WebDAV` `207 Multi-Status` responses.
fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

/// Builds a `WebDAV` `207 Multi-Status` XML document listing root drives.
pub fn build_root_propfind_xml(drives: &[DriveInfo]) -> String {
    let mut xml =
        String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">");
    xml.push_str("<D:response><D:href>/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>");
    for drive in drives {
        let escaped = xml_escape(&drive.name);
        let _ = write!(
            xml,
            "<D:response><D:href>/{escaped}/</D:href><D:propstat><D:prop><D:displayname>{escaped}</D:displayname><D:resourcetype><D:collection/></D:resourcetype></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
        );
    }
    xml.push_str("</D:multistatus>");
    xml
}

/// Builds a `WebDAV` `207 Multi-Status` XML document listing directory entries under `base_href`.
pub fn build_dir_propfind_xml(base_href: &str, entries: &[DirEntryInfo]) -> String {
    let normalized_base = if base_href.ends_with('/') {
        base_href.to_owned()
    } else {
        format!("{base_href}/")
    };
    let escaped_base = xml_escape(&normalized_base);
    let mut xml =
        String::from("<?xml version=\"1.0\" encoding=\"utf-8\"?><D:multistatus xmlns:D=\"DAV:\">");
    let _ = write!(
        xml,
        "<D:response><D:href>{escaped_base}</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
    );
    for entry in entries {
        let escaped_name = xml_escape(&entry.name);
        if entry.is_dir {
            let _ = write!(
                xml,
                "<D:response><D:href>{escaped_base}{escaped_name}/</D:href><D:propstat><D:prop><D:displayname>{escaped_name}</D:displayname><D:resourcetype><D:collection/></D:resourcetype></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>"
            );
        } else {
            let _ = write!(
                xml,
                "<D:response><D:href>{escaped_base}{escaped_name}</D:href><D:propstat><D:prop><D:displayname>{escaped_name}</D:displayname><D:getcontentlength>{}</D:getcontentlength><D:resourcetype/></D:prop><D:status>HTTP/1.1 200 OK</D:status></D:propstat></D:response>",
                entry.size
            );
        }
    }
    xml.push_str("</D:multistatus>");
    xml
}

/// Writes an HTTP/1.1 response over `stream`.
async fn send_http_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    if !body.is_empty() {
        let _ = stream.write_all(body).await;
    }
}

/// Handles a `PROPFIND` request against `/` or `/<drive>/<dir>`.
async fn handle_propfind(stream: &mut TcpStream, rdpdr: &RdpdrClientHandle, target: &str) {
    if let Some((drive_name, rdp_path)) = parse_webdav_target(target) {
        let Some(drive) = rdpdr.find_drive(&drive_name) else {
            send_http_response(
                stream,
                "404 Not Found",
                "text/plain",
                "",
                b"drive not found",
            )
            .await;
            return;
        };
        match rdpdr.list_dir(drive.device_id, &rdp_path).await {
            Ok(entries) => {
                let xml = build_dir_propfind_xml(target, &entries);
                send_http_response(
                    stream,
                    "207 Multi-Status",
                    "application/xml; charset=utf-8",
                    "",
                    xml.as_bytes(),
                )
                .await;
            }
            Err(_) => {
                send_http_response(stream, "404 Not Found", "text/plain", "", b"").await;
            }
        }
    } else {
        let xml = build_root_propfind_xml(&rdpdr.list_drives());
        send_http_response(
            stream,
            "207 Multi-Status",
            "application/xml; charset=utf-8",
            "",
            xml.as_bytes(),
        )
        .await;
    }
}

/// Handles a `GET` or `HEAD` file/root download request.
async fn handle_get_or_head(
    stream: &mut TcpStream,
    rdpdr: &RdpdrClientHandle,
    target: &str,
    head_only: bool,
) {
    let Some((drive_name, rdp_path)) = parse_webdav_target(target) else {
        let xml = build_root_propfind_xml(&rdpdr.list_drives());
        let body = if head_only {
            b"".as_slice()
        } else {
            xml.as_bytes()
        };
        send_http_response(stream, "200 OK", "application/xml; charset=utf-8", "", body).await;
        return;
    };
    let Some(drive) = rdpdr.find_drive(&drive_name) else {
        send_http_response(stream, "404 Not Found", "text/plain", "", b"").await;
        return;
    };
    match rdpdr.read_file(drive.device_id, &rdp_path).await {
        Ok(data) => {
            let body = if head_only { b"".as_slice() } else { &data };
            send_http_response(stream, "200 OK", "application/octet-stream", "", body).await;
        }
        Err(_) => {
            send_http_response(stream, "404 Not Found", "text/plain", "", b"").await;
        }
    }
}

/// Handles a `PUT` upload request writing bytes back to the redirected client drive.
async fn handle_put(
    stream: &mut TcpStream,
    rdpdr: &RdpdrClientHandle,
    target: &str,
    content_length: usize,
    initial_body: &[u8],
) {
    if content_length > MAX_PUT_BODY_BYTES {
        send_http_response(stream, "413 Payload Too Large", "text/plain", "", b"").await;
        return;
    }
    let Some((drive_name, rdp_path)) = parse_webdav_target(target) else {
        send_http_response(stream, "400 Bad Request", "text/plain", "", b"").await;
        return;
    };
    let Some(drive) = rdpdr.find_drive(&drive_name) else {
        send_http_response(stream, "404 Not Found", "text/plain", "", b"").await;
        return;
    };
    let mut body = initial_body.to_vec();
    let mut temp = [0u8; 4096];
    while body.len() < content_length {
        let remaining = content_length.saturating_sub(body.len());
        let read_cap = remaining.min(temp.len());
        let Some(dst) = temp.get_mut(..read_cap) else {
            break;
        };
        match stream.read(dst).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Some(chunk) = temp.get(..n) {
                    body.extend_from_slice(chunk);
                }
            }
        }
    }
    body.truncate(content_length);
    match rdpdr.write_file(drive.device_id, &rdp_path, &body).await {
        Ok(()) => {
            send_http_response(stream, "201 Created", "text/plain", "", b"").await;
        }
        Err(_) => {
            send_http_response(stream, "500 Internal Server Error", "text/plain", "", b"").await;
        }
    }
}

/// Handles one incoming localhost HTTP/`WebDAV` request.
async fn handle_webdav_connection(mut stream: TcpStream, rdpdr: RdpdrClientHandle) {
    let mut buf = Vec::with_capacity(2048);
    let mut temp = [0u8; 2048];
    let header_end = loop {
        match stream.read(&mut temp).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if let Some(chunk) = temp.get(..n) {
                    buf.extend_from_slice(chunk);
                }
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos.saturating_add(4);
                }
                if buf.len() >= MAX_HTTP_HEADER_BYTES {
                    send_http_response(
                        &mut stream,
                        "431 Request Header Fields Too Large",
                        "text/plain",
                        "",
                        b"",
                    )
                    .await;
                    return;
                }
            }
        }
    };

    let header_text = String::from_utf8_lossy(buf.get(..header_end).unwrap_or(&[]));
    let mut lines = header_text.lines();
    let Some(req_line) = lines.next() else {
        return;
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return;
    };
    let content_length: usize = lines
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);

    match method {
        "OPTIONS" => {
            send_http_response(
                &mut stream,
                "200 OK",
                "text/plain",
                "DAV: 1\r\nAllow: OPTIONS, GET, HEAD, PUT, PROPFIND\r\n",
                b"",
            )
            .await;
        }
        "PROPFIND" => handle_propfind(&mut stream, &rdpdr, target).await,
        "GET" => handle_get_or_head(&mut stream, &rdpdr, target, false).await,
        "HEAD" => handle_get_or_head(&mut stream, &rdpdr, target, true).await,
        "PUT" => {
            let initial = buf.get(header_end..).unwrap_or(&[]);
            handle_put(&mut stream, &rdpdr, target, content_length, initial).await;
        }
        _ => {
            send_http_response(
                &mut stream,
                "405 Method Not Allowed",
                "text/plain",
                "Allow: OPTIONS, GET, HEAD, PUT, PROPFIND\r\n",
                b"",
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_webdav_paths_and_strips_traversal() {
        assert_eq!(parse_webdav_target("/"), None);
        assert_eq!(
            parse_webdav_target("/Shared/"),
            Some(("Shared".to_owned(), "\\".to_owned()))
        );
        assert_eq!(
            parse_webdav_target("/C/Users/My%20Docs/../notes.txt"),
            Some(("C".to_owned(), "\\Users\\My Docs\\notes.txt".to_owned()))
        );
    }

    #[test]
    fn renders_valid_webdav_propfind_xml() {
        let root_xml = build_root_propfind_xml(&[DriveInfo {
            device_id: 1,
            name: "C&D".to_owned(),
        }]);
        assert!(root_xml.contains("<D:href>/C&amp;D/</D:href>"));

        let dir_xml = build_dir_propfind_xml(
            "/C/",
            &[
                DirEntryInfo {
                    name: "sub".to_owned(),
                    size: 0,
                    is_dir: true,
                },
                DirEntryInfo {
                    name: "file.bin".to_owned(),
                    size: 4096,
                    is_dir: false,
                },
            ],
        );
        assert!(dir_xml.contains("<D:href>/C/sub/</D:href>"));
        assert!(dir_xml.contains("<D:getcontentlength>4096</D:getcontentlength>"));
    }
}
