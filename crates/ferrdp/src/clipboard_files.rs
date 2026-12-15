// SPDX-License-Identifier: LGPL-2.1-only OR LGPL-3.0-only OR LicenseRef-KDE-Accepted-LGPL

//! File clipboard transfer helpers for `MS-RDPECLIP` (`FileGroupDescriptorW`,
//! `FileContentsRequest`, and `FileContentsResponse`) bridged to Wayland `text/uri-list`.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor,
};
use tracing::warn;

/// Maximum number of file descriptors collected from a single local directory tree copy.
const MAX_LOCAL_FILES: usize = 10_000;

/// Maximum bytes returned in a single outbound `FileContentsResponse` chunk (`4 MiB`).
const MAX_OUTBOUND_CHUNK_BYTES: usize = 4 * 1024 * 1024;

/// Chunk size requested per `FileContentsRequest` when downloading remote files (`256 KiB`).
const REMOTE_DOWNLOAD_CHUNK_BYTES: u32 = 256 * 1024;

/// Maximum size accepted for a single downloaded remote file (`512 MiB`).
const MAX_REMOTE_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Maximum total size accepted across all files in one remote clipboard paste (`1 GiB`).
const MAX_REMOTE_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;

/// Difference in 100-nanosecond ticks between Windows FILETIME epoch (1601) and Unix epoch (1970).
const FILETIME_UNIX_EPOCH_TICKS: u64 = 116_444_736_000_000_000;

/// Indexed local file entry backing an outbound `FileGroupDescriptorW` clipboard copy.
#[derive(Debug, Clone)]
pub struct LocalClipboardFile {
    /// Absolute local filesystem path.
    pub path: PathBuf,
    /// File size in bytes (`0` for directories).
    pub size: u64,
    /// `true` when this entry represents a directory.
    pub is_dir: bool,
    /// Wire-format descriptor advertised to the RDP client.
    pub descriptor: FileDescriptor,
}

/// Converts a `SystemTime` into a Windows 64-bit `FILETIME` (100 ns ticks since 1601-01-01).
pub fn system_time_to_filetime(time: SystemTime) -> Option<u64> {
    let dur = time.duration_since(UNIX_EPOCH).ok()?;
    let ticks_from_secs = dur.as_secs().checked_mul(10_000_000)?;
    let ticks_from_nanos = u64::from(dur.subsec_nanos() / 100);
    FILETIME_UNIX_EPOCH_TICKS
        .checked_add(ticks_from_secs)?
        .checked_add(ticks_from_nanos)
}

/// Decodes a percent-encoded `file://` URI path into a local [`PathBuf`].
pub fn parse_file_uri(line: &str) -> Option<PathBuf> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let rest = trimmed.strip_prefix("file://")?;
    let path_part = if let Some(stripped) = rest.strip_prefix("localhost/") {
        format!("/{stripped}")
    } else if rest.starts_with('/') {
        rest.to_owned()
    } else {
        return None;
    };

    let decoded = crate::util::percent_decode_bytes(&path_part);
    let text = String::from_utf8(decoded).ok()?;
    Some(PathBuf::from(text))
}

/// Formats a list of local filesystem paths into a Wayland `text/uri-list` payload.
pub fn encode_uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for path in paths {
        let raw = path.to_string_lossy();
        out.push_str("file://");
        for &byte in raw.as_bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
                out.push(char::from(byte));
            } else {
                let hi = hex_char(byte >> 4);
                let lo = hex_char(byte & 0x0F);
                out.push('%');
                out.push(hi);
                out.push(lo);
            }
        }
        out.push_str("\r\n");
    }
    out
}

/// Formats a nibble (`0..=15`) as an uppercase ASCII hex character.
const fn hex_char(nibble: u8) -> char {
    match nibble & 0x0F {
        0 => '0',
        1 => '1',
        2 => '2',
        3 => '3',
        4 => '4',
        5 => '5',
        6 => '6',
        7 => '7',
        8 => '8',
        9 => '9',
        10 => 'A',
        11 => 'B',
        12 => 'C',
        13 => 'D',
        14 => 'E',
        _ => 'F',
    }
}

/// Builds an indexed list of [`LocalClipboardFile`] entries from a Wayland `text/uri-list` payload,
/// recursively expanding directories so Windows Explorer preserves folder hierarchies.
pub fn collect_local_files_from_uri_list(uri_list: &str) -> Vec<LocalClipboardFile> {
    let mut entries = Vec::new();
    for line in uri_list.lines() {
        let Some(path) = parse_file_uri(line) else {
            continue;
        };
        collect_path_recursive(&path, None, &mut entries);
        if entries.len() >= MAX_LOCAL_FILES {
            break;
        }
    }
    entries
}

/// Recursively appends `path` (and its children if it is a directory) to `out`.
fn collect_path_recursive(
    path: &Path,
    relative_dir: Option<&str>,
    out: &mut Vec<LocalClipboardFile>,
) {
    if out.len() >= MAX_LOCAL_FILES {
        return;
    }
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    let Some(name_os) = path.file_name() else {
        return;
    };
    let name = name_os.to_string_lossy().into_owned();
    if name.is_empty() {
        return;
    }

    let is_dir = meta.is_dir();
    let size = if is_dir { 0 } else { meta.len() };
    let attrs = if is_dir {
        ClipboardFileAttributes::DIRECTORY
    } else if meta.permissions().readonly() {
        ClipboardFileAttributes::READONLY | ClipboardFileAttributes::ARCHIVE
    } else {
        ClipboardFileAttributes::ARCHIVE
    };

    let mut desc = FileDescriptor::new(&name).with_attributes(attrs);
    if !is_dir {
        desc = desc.with_file_size(size);
    }
    if let Ok(modified) = meta.modified()
        && let Some(ft) = system_time_to_filetime(modified)
    {
        desc = desc.with_last_write_time(ft);
    }
    if let Some(rel) = relative_dir {
        desc = desc.with_relative_path(rel);
    }

    out.push(LocalClipboardFile {
        path: path.to_path_buf(),
        size,
        is_dir,
        descriptor: desc,
    });

    if !is_dir {
        return;
    }

    let next_rel = relative_dir.map_or_else(|| name.clone(), |parent| format!("{parent}\\{name}"));
    let Ok(read_dir) = fs::read_dir(path) else {
        return;
    };
    let mut children: Vec<PathBuf> = read_dir
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    children.sort();
    for child in children {
        if out.len() >= MAX_LOCAL_FILES {
            break;
        }
        collect_path_recursive(&child, Some(&next_rel), out);
    }
}

/// Serves a single RDP `FileContentsRequest` (`SIZE` or `RANGE`) against `files`.
pub fn serve_file_contents_request(
    files: &[LocalClipboardFile],
    request: &FileContentsRequest,
) -> FileContentsResponse<'static> {
    let Ok(index) = usize::try_from(request.index) else {
        return FileContentsResponse::new_error(request.stream_id);
    };
    let Some(entry) = files.get(index) else {
        return FileContentsResponse::new_error(request.stream_id);
    };

    if request.flags.contains(FileContentsFlags::SIZE) {
        let size = fs::metadata(&entry.path).map_or(entry.size, |m| m.len());
        return FileContentsResponse::new_size_response(request.stream_id, size);
    }

    if request.flags.contains(FileContentsFlags::RANGE) {
        if entry.is_dir {
            return FileContentsResponse::new_error(request.stream_id);
        }
        let max_len = usize::try_from(request.requested_size)
            .unwrap_or(MAX_OUTBOUND_CHUNK_BYTES)
            .min(MAX_OUTBOUND_CHUNK_BYTES);
        let Ok(mut file) = File::open(&entry.path) else {
            return FileContentsResponse::new_error(request.stream_id);
        };
        if file.seek(SeekFrom::Start(request.position)).is_err() {
            return FileContentsResponse::new_error(request.stream_id);
        }
        let mut buf = vec![0u8; max_len];
        let Ok(read_len) = file.read(&mut buf) else {
            return FileContentsResponse::new_error(request.stream_id);
        };
        buf.truncate(read_len);
        return FileContentsResponse::new_data_response(request.stream_id, buf);
    }

    FileContentsResponse::new_error(request.stream_id)
}

/// Validates and joins a wire-format relative file descriptor path safely inside `base_dir`.
///
/// Rejects path traversal (`..`), absolute/root components, and empty filenames.
pub fn safe_staging_path(base_dir: &Path, descriptor: &FileDescriptor) -> Option<PathBuf> {
    let mut joined = base_dir.to_path_buf();
    if let Some(rel) = &descriptor.relative_path {
        for segment in rel.split(['\\', '/']) {
            if segment.is_empty() || segment == "." {
                continue;
            }
            if segment == ".." {
                return None;
            }
            joined.push(segment);
        }
    }

    let name = descriptor.name.trim();
    if name.is_empty() {
        return None;
    }
    for segment in name.split(['\\', '/']) {
        if segment.is_empty() || segment == "." || segment == ".." {
            return None;
        }
        joined.push(segment);
    }

    // Verify no sneaky root or parent component slipped through.
    let rel_check = joined.strip_prefix(base_dir).ok()?;
    if rel_check.as_os_str().is_empty()
        || rel_check
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return None;
    }
    Some(joined)
}

/// Pending file queued for chunked download from the remote RDP client.
#[derive(Debug)]
struct QueuedRemoteFile {
    /// Wire index in the remote `PackedFileList`.
    index: i32,
    /// Target path inside the temporary staging directory.
    dest_path: PathBuf,
    /// Expected file size in bytes (fetched via `SIZE` request when `None`).
    expected_size: Option<u64>,
    /// Bytes written to `dest_path` so far.
    written: u64,
}

/// Step currently in flight for a remote-to-local file download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InFlightKind {
    /// Waiting for an 8-byte `FileContentsFlags::SIZE` reply.
    Size,
    /// Waiting for a `FileContentsFlags::RANGE` data chunk.
    Range,
}

/// Drives sequential chunked downloads of a remote `FileGroupDescriptorW` file list
/// into a temporary staging directory, producing top-level `file://` URIs when complete.
pub struct RemoteFileDownloader {
    /// Root staging directory holding downloaded files (deleted on drop).
    staging_dir: PathBuf,
    /// Optional clipboard lock data ID attached to all `FileContentsRequest` PDUs.
    clip_data_id: Option<u32>,
    /// Top-level staged paths (files/folders) to publish as `text/uri-list` on completion.
    top_level_paths: Vec<PathBuf>,
    /// Remaining regular files awaiting download.
    queue: Vec<QueuedRemoteFile>,
    /// Index of the file currently being downloaded inside `queue`.
    current_pos: usize,
    /// Monotonic `stream_id` allocator for `FileContentsRequest`.
    next_stream_id: u32,
    /// Active in-flight `(stream_id, kind)` awaiting a `FileContentsResponse`.
    in_flight: Option<(u32, InFlightKind)>,
    /// Cumulative bytes downloaded across all files in this batch.
    total_downloaded: u64,
}

impl RemoteFileDownloader {
    /// Initializes a staging directory, creates any advertised subdirectories, and prepares
    /// regular files for chunked download.
    pub fn start(
        base_temp_dir: &Path,
        batch_id: u64,
        files: &[FileDescriptor],
        clip_data_id: Option<u32>,
    ) -> Option<Self> {
        let staging_dir = base_temp_dir.join(format!("ferrdp-clip-{batch_id}"));
        let _ = fs::remove_dir_all(&staging_dir);
        fs::create_dir_all(&staging_dir).ok()?;

        let mut top_level_set: HashSet<PathBuf> = HashSet::new();
        let mut top_level_paths = Vec::new();
        let mut queue = Vec::new();
        let mut declared_total: u64 = 0;

        for (raw_idx, desc) in files.iter().enumerate() {
            let Ok(index) = i32::try_from(raw_idx) else {
                break;
            };
            let Some(dest_path) = safe_staging_path(&staging_dir, desc) else {
                warn!(name = %desc.name, "Skipping unsafe remote clipboard file path");
                continue;
            };

            if let Ok(rel) = dest_path.strip_prefix(&staging_dir)
                && let Some(first_comp) = rel.components().next()
            {
                let top = staging_dir.join(first_comp.as_os_str());
                if top_level_set.insert(top.clone()) {
                    top_level_paths.push(top);
                }
            }

            let is_dir = desc
                .attributes
                .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY));
            if is_dir {
                let _ = fs::create_dir_all(&dest_path);
                continue;
            }

            if let Some(size) = desc.file_size {
                if size > MAX_REMOTE_FILE_BYTES {
                    warn!(name = %desc.name, size, "Skipping remote clipboard file exceeding size cap");
                    continue;
                }
                declared_total = declared_total.saturating_add(size);
                if declared_total > MAX_REMOTE_TOTAL_BYTES {
                    warn!("Stopping remote clipboard file queue at total size limit");
                    break;
                }
            }

            if let Some(parent) = dest_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            // Create/truncate the file immediately so zero-byte files exist on disk.
            if File::create(&dest_path).is_err() {
                continue;
            }

            if desc.file_size == Some(0) {
                continue;
            }

            queue.push(QueuedRemoteFile {
                index,
                dest_path,
                expected_size: desc.file_size,
                written: 0,
            });
        }

        Some(Self {
            staging_dir,
            clip_data_id,
            top_level_paths,
            queue,
            current_pos: 0,
            next_stream_id: 1,
            in_flight: None,
            total_downloaded: 0,
        })
    }

    /// Produces the next `FileContentsRequest` to send, or `None` once all files are complete.
    pub fn next_request(&mut self) -> Option<FileContentsRequest> {
        while let Some(item) = self.queue.get(self.current_pos) {
            if let Some(expected) = item.expected_size
                && item.written >= expected
            {
                self.current_pos = self.current_pos.saturating_add(1);
                continue;
            }

            let stream_id = self.next_stream_id;
            self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);

            if let Some(expected) = item.expected_size {
                let remaining = expected.saturating_sub(item.written);
                let chunk = u32::try_from(remaining.min(u64::from(REMOTE_DOWNLOAD_CHUNK_BYTES)))
                    .unwrap_or(REMOTE_DOWNLOAD_CHUNK_BYTES);
                self.in_flight = Some((stream_id, InFlightKind::Range));
                return Some(FileContentsRequest {
                    stream_id,
                    index: item.index,
                    flags: FileContentsFlags::RANGE,
                    position: item.written,
                    requested_size: chunk,
                    data_id: self.clip_data_id,
                });
            }

            self.in_flight = Some((stream_id, InFlightKind::Size));
            return Some(FileContentsRequest {
                stream_id,
                index: item.index,
                flags: FileContentsFlags::SIZE,
                position: 0,
                requested_size: 8,
                data_id: self.clip_data_id,
            });
        }
        self.in_flight = None;
        None
    }

    /// Processes an incoming `FileContentsResponse` and returns the next request if more
    /// chunks remain, or `Ok(None)` when the entire batch is ready to publish to Wayland.
    pub fn handle_response(
        &mut self,
        response: &FileContentsResponse<'_>,
    ) -> Option<FileContentsRequest> {
        let (expected_stream, kind) = self.in_flight.take()?;
        if response.stream_id() != expected_stream {
            return self.next_request();
        }
        if response.is_error() {
            self.current_pos = self.current_pos.saturating_add(1);
            return self.next_request();
        }

        if let Some(item) = self.queue.get_mut(self.current_pos) {
            match kind {
                InFlightKind::Size => {
                    if let Ok(size) = response.data_as_size()
                        && size <= MAX_REMOTE_FILE_BYTES
                        && self.total_downloaded.saturating_add(size) <= MAX_REMOTE_TOTAL_BYTES
                    {
                        item.expected_size = Some(size);
                        if size == 0 {
                            self.current_pos = self.current_pos.saturating_add(1);
                        }
                    } else {
                        self.current_pos = self.current_pos.saturating_add(1);
                    }
                }
                InFlightKind::Range => {
                    let bytes = response.data();
                    if bytes.is_empty() {
                        self.current_pos = self.current_pos.saturating_add(1);
                    } else {
                        let chunk_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                        let new_total = self.total_downloaded.saturating_add(chunk_len);
                        if new_total > MAX_REMOTE_TOTAL_BYTES {
                            self.current_pos = self.queue.len();
                        } else if let Ok(mut f) =
                            OpenOptions::new().append(true).open(&item.dest_path)
                            && f.write_all(bytes).is_ok()
                        {
                            item.written = item.written.saturating_add(chunk_len);
                            self.total_downloaded = new_total;
                        } else {
                            self.current_pos = self.current_pos.saturating_add(1);
                        }
                    }
                }
            }
        }

        self.next_request()
    }

    /// Returns the staged top-level paths ready to publish as a Wayland `text/uri-list`.
    pub fn top_level_paths(&self) -> &[PathBuf] {
        &self.top_level_paths
    }
}

impl Drop for RemoteFileDownloader {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.staging_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_percent_encoded_file_uris() {
        let paths = vec![
            PathBuf::from("/tmp/hello world.txt"),
            PathBuf::from("/tmp/100%_test#1.png"),
        ];
        let encoded = encode_uri_list(&paths);
        let decoded: Vec<PathBuf> = encoded.lines().filter_map(parse_file_uri).collect();
        assert_eq!(decoded, paths);
    }

    #[test]
    fn rejects_path_traversal_in_remote_descriptors() {
        let base = Path::new("/tmp/ferrdp-test-stage");
        let evil_parent = FileDescriptor::new("passwd").with_relative_path("..\\..\\etc");
        assert_eq!(safe_staging_path(base, &evil_parent), None);

        let evil_name = FileDescriptor::new("../escape.txt");
        assert_eq!(safe_staging_path(base, &evil_name), None);

        let ok = FileDescriptor::new("notes.txt").with_relative_path("docs\\sub");
        assert_eq!(
            safe_staging_path(base, &ok),
            Some(base.join("docs").join("sub").join("notes.txt"))
        );
    }

    #[test]
    fn collects_and_serves_local_directory_tree_and_downloads_chunks() {
        let src_root = tempfile::tempdir().unwrap();
        let sub = src_root.path().join("folder");
        fs::create_dir_all(&sub).unwrap();
        let file_path = sub.join("hello.txt");
        fs::write(&file_path, b"Hello clipboard files!").unwrap();

        let uri_list = encode_uri_list(&[sub]);
        let local_files = collect_local_files_from_uri_list(&uri_list);
        assert_eq!(local_files.len(), 2);
        assert!(local_files[0].is_dir);
        assert!(!local_files[1].is_dir);
        assert_eq!(local_files[1].descriptor.name, "hello.txt");
        assert_eq!(
            local_files[1].descriptor.relative_path.as_deref(),
            Some("folder")
        );

        let stage_root = tempfile::tempdir().unwrap();
        let descs: Vec<FileDescriptor> = local_files.iter().map(|f| f.descriptor.clone()).collect();
        let mut dl = RemoteFileDownloader::start(stage_root.path(), 1, &descs, None).unwrap();
        let mut req = dl.next_request();
        while let Some(r) = req {
            let resp = serve_file_contents_request(&local_files, &r);
            assert!(!resp.is_error());
            req = dl.handle_response(&resp);
        }

        let top = dl.top_level_paths();
        assert_eq!(top.len(), 1);
        let downloaded = fs::read(top[0].join("hello.txt")).unwrap();
        assert_eq!(downloaded, b"Hello clipboard files!");
    }

    proptest::proptest! {
        #[test]
        fn proptest_safe_staging_path_never_escapes_base(
            name_bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..64),
            rel_bytes in proptest::option::of(proptest::collection::vec(proptest::prelude::any::<u8>(), 0..64)),
        ) {
            let base = Path::new("/tmp/ferrdp-proptest-stage");
            let name = String::from_utf8_lossy(&name_bytes).into_owned();
            let mut desc = FileDescriptor::new(name);
            if let Some(rb) = rel_bytes {
                desc = desc.with_relative_path(String::from_utf8_lossy(&rb).into_owned());
            }
            if let Some(resolved) = safe_staging_path(base, &desc) {
                proptest::prop_assert!(resolved.starts_with(base));
                let rel = resolved.strip_prefix(base).unwrap();
                for comp in rel.components() {
                    proptest::prop_assert!(
                        matches!(comp, std::path::Component::Normal(_)),
                        "unexpected non-normal component {comp:?} in {resolved:?}"
                    );
                }
            }
        }

        #[test]
        fn proptest_parse_file_uri_never_panics(
            raw in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..128),
        ) {
            let text = String::from_utf8_lossy(&raw);
            let _ = parse_file_uri(&text);
            let prefixed = format!("file:///{text}");
            let _ = parse_file_uri(&prefixed);
        }
    }
}
