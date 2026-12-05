//! Chunked OCI blob upload session manager backed by spooled temporary files.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobId, BlobStore, hash_data};
use rvisor_protocol::ProjectId;
use sha2::{Digest, Sha256};

use super::{OciError, OciErrorCode, format_sha256_digest, parse_sha256_digest};

#[cfg(test)]
#[path = "uploads_test.rs"]
mod tests;

/// Public snapshot of an active chunked OCI upload session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UploadSessionInfo {
    pub uuid: String,
    pub tenant_id: ProjectId,
    pub repo: String,
    pub bytes_written: u64,
}

impl UploadSessionInfo {
    /// Format the OCI `Range` response header value (`0-<end>`).
    ///
    /// Per the OCI Distribution Specification, an empty session reports `0-0` and a session with
    /// `N > 0` bytes reports `0-(N-1)`.
    pub fn range_header(&self) -> String {
        if self.bytes_written == 0 {
            "0-0".to_owned()
        } else {
            format!("0-{}", self.bytes_written - 1)
        }
    }
}

/// Result of completing a verified OCI blob upload (chunked or monolithic).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletedUpload {
    pub digest: String,
    pub blob_id: BlobId,
    pub size: u64,
}

struct UploadSession {
    uuid: String,
    tenant_id: ProjectId,
    repo: String,
    path: PathBuf,
    file: File,
    bytes_written: u64,
    hasher: Sha256,
}

impl UploadSession {
    fn info(&self) -> UploadSessionInfo {
        UploadSessionInfo {
            uuid: self.uuid.clone(),
            tenant_id: self.tenant_id,
            repo: self.repo.clone(),
            bytes_written: self.bytes_written,
        }
    }
}

impl Drop for UploadSession {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Manages active OCI Distribution v2 chunked upload sessions using disk-spooled staging files.
///
/// Chunks appended via `PATCH` are streamed directly to a per-session temporary file inside
/// `staging_dir` and incrementally hashed with SHA-256 without buffering multi-MiB uploads in RAM.
/// Temporary files are cleaned up automatically on completion, cancellation, verification error,
/// or drop.
pub struct UploadManager {
    staging_dir: PathBuf,
    max_blob_bytes: u64,
    next_seq: AtomicU64,
    sessions: Mutex<HashMap<String, UploadSession>>,
}

impl UploadManager {
    /// Create a new [`UploadManager`] storing temporary upload files under `staging_dir`.
    pub fn new(staging_dir: PathBuf, max_blob_bytes: u64) -> Result<Self, OciError> {
        fs::create_dir_all(&staging_dir).map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to create upload staging directory: {err}"),
            )
        })?;
        Ok(Self {
            staging_dir,
            max_blob_bytes,
            next_seq: AtomicU64::new(1),
            sessions: Mutex::new(HashMap::new()),
        })
    }

    /// Return the number of currently active upload sessions.
    pub fn active_count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Start a new chunked upload session owned by `(tenant_id, repo)`.
    pub fn start(&self, tenant_id: ProjectId, repo: &str) -> Result<UploadSessionInfo, OciError> {
        let uuid = self.allocate_uuid();
        let path = self.staging_dir.join(format!("upload-{uuid}.part"));
        let file = OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|err| {
                OciError::new(
                    OciErrorCode::Internal,
                    format!("failed to create upload staging file: {err}"),
                )
            })?;

        let session = UploadSession {
            uuid: uuid.clone(),
            tenant_id,
            repo: repo.to_owned(),
            path,
            file,
            bytes_written: 0,
            hasher: Sha256::new(),
        };
        let info = session.info();

        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(uuid, session);
        Ok(info)
    }

    /// Query the current offset and metadata of an active upload session.
    pub fn status(
        &self,
        uuid: &str,
        tenant_id: ProjectId,
        repo: &str,
    ) -> Result<UploadSessionInfo, OciError> {
        let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = lookup_owned_session(&guard, uuid, tenant_id, repo)?;
        Ok(session.info())
    }

    /// Append a chunk to an active upload session, validating optional `Content-Range` and
    /// enforcing `max_blob_bytes`.
    pub fn append_chunk(
        &self,
        uuid: &str,
        tenant_id: ProjectId,
        repo: &str,
        content_range: Option<&str>,
        data: &[u8],
    ) -> Result<UploadSessionInfo, OciError> {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let session = lookup_owned_session_mut(&mut guard, uuid, tenant_id, repo)?;
        append_to_session(session, content_range, data, self.max_blob_bytes)?;
        Ok(session.info())
    }

    /// Finalize an upload session, optionally appending a final chunk, verifying the incremental
    /// SHA-256 digest against `expected_digest`, and storing the verified blob in `blob_store`.
    ///
    /// On digest mismatch or storage failure, the upload session is closed and its spooled
    /// temporary file is removed. On `Content-Range` or size-limit validation failure, the error
    /// is returned before consuming the session.
    #[allow(clippy::too_many_arguments)]
    pub fn finish(
        &self,
        uuid: &str,
        tenant_id: ProjectId,
        repo: &str,
        expected_digest: &str,
        content_range: Option<&str>,
        final_chunk: &[u8],
        blob_store: &dyn BlobStore,
    ) -> Result<CompletedUpload, OciError> {
        let expected_bytes = parse_sha256_digest(expected_digest)?;

        let mut session = {
            let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let session = lookup_owned_session_mut(&mut guard, uuid, tenant_id, repo)?;
            if !final_chunk.is_empty() || content_range.is_some() {
                append_to_session(session, content_range, final_chunk, self.max_blob_bytes)?;
            }
            guard
                .remove(uuid)
                .expect("session verified present under lock")
        };

        // From this point on, `session` is owned locally and its `Drop` removes the staging file
        // on every return path.
        let actual_bytes: [u8; 32] = session.hasher.clone().finalize().into();
        if actual_bytes != expected_bytes {
            return Err(OciError::new(
                OciErrorCode::DigestInvalid,
                format!(
                    "uploaded blob digest {} does not match expected {expected_digest}",
                    format_sha256_digest(&actual_bytes),
                ),
            ));
        }

        session.file.flush().map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to flush upload staging file: {err}"),
            )
        })?;
        session.file.seek(SeekFrom::Start(0)).map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to seek upload staging file: {err}"),
            )
        })?;

        let size = session.bytes_written;
        let len_usize = usize::try_from(size).map_err(|_| {
            OciError::new(
                OciErrorCode::PayloadTooLarge,
                "uploaded blob exceeds addressable memory",
            )
        })?;
        let mut bytes = Vec::with_capacity(len_usize);
        session.file.read_to_end(&mut bytes).map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to read upload staging file: {err}"),
            )
        })?;
        if bytes.len() as u64 != size {
            return Err(OciError::new(
                OciErrorCode::SizeInvalid,
                format!(
                    "upload staging file length mismatch: expected {size}, read {}",
                    bytes.len()
                ),
            ));
        }

        let blob_id = hash_data(&bytes);
        blob_store.put(&blob_id, &bytes).map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to store verified OCI blob: {err}"),
            )
        })?;

        Ok(CompletedUpload {
            digest: expected_digest.to_owned(),
            blob_id,
            size,
        })
    }

    /// Cancel an active upload session and remove its spooled staging file.
    pub fn cancel(&self, uuid: &str, tenant_id: ProjectId, repo: &str) -> Result<(), OciError> {
        let mut guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let _ = lookup_owned_session(&guard, uuid, tenant_id, repo)?;
        let _removed = guard.remove(uuid);
        Ok(())
    }

    /// Verify a monolithic upload payload against `expected_digest` and store it in `blob_store`.
    pub fn store_monolithic(
        &self,
        expected_digest: &str,
        data: &[u8],
        blob_store: &dyn BlobStore,
    ) -> Result<CompletedUpload, OciError> {
        let expected_bytes = parse_sha256_digest(expected_digest)?;
        let size = data.len() as u64;
        if size > self.max_blob_bytes {
            return Err(OciError::new(
                OciErrorCode::PayloadTooLarge,
                format!(
                    "blob size {size} exceeds maximum allowed {} bytes",
                    self.max_blob_bytes
                ),
            ));
        }

        let mut hasher = Sha256::new();
        hasher.update(data);
        let actual_bytes: [u8; 32] = hasher.finalize().into();
        if actual_bytes != expected_bytes {
            return Err(OciError::new(
                OciErrorCode::DigestInvalid,
                format!(
                    "uploaded blob digest {} does not match expected {expected_digest}",
                    format_sha256_digest(&actual_bytes),
                ),
            ));
        }

        let blob_id = hash_data(data);
        blob_store.put(&blob_id, data).map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to store monolithic OCI blob: {err}"),
            )
        })?;

        Ok(CompletedUpload {
            digest: expected_digest.to_owned(),
            blob_id,
            size,
        })
    }

    fn allocate_uuid(&self) -> String {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut h = Sha256::new();
        h.update(pid.to_le_bytes());
        h.update(seq.to_le_bytes());
        h.update(nanos.to_le_bytes());
        let d = h.finalize();
        // Format as canonical UUID v4-shaped identifier (36 chars).
        let b6 = (d[6] & 0x0f) | 0x40;
        let b8 = (d[8] & 0x3f) | 0x80;
        format!(
            "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            d[0],
            d[1],
            d[2],
            d[3],
            d[4],
            d[5],
            b6,
            d[7],
            b8,
            d[9],
            d[10],
            d[11],
            d[12],
            d[13],
            d[14],
            d[15],
        )
    }
}

fn lookup_owned_session<'a>(
    sessions: &'a HashMap<String, UploadSession>,
    uuid: &str,
    tenant_id: ProjectId,
    repo: &str,
) -> Result<&'a UploadSession, OciError> {
    let Some(session) = sessions.get(uuid) else {
        return Err(OciError::new(
            OciErrorCode::BlobUploadUnknown,
            format!("upload session '{uuid}' not found"),
        ));
    };
    if session.tenant_id != tenant_id || session.repo != repo {
        return Err(OciError::new(
            OciErrorCode::BlobUploadUnknown,
            format!("upload session '{uuid}' not found"),
        ));
    }
    Ok(session)
}

fn lookup_owned_session_mut<'a>(
    sessions: &'a mut HashMap<String, UploadSession>,
    uuid: &str,
    tenant_id: ProjectId,
    repo: &str,
) -> Result<&'a mut UploadSession, OciError> {
    let Some(session) = sessions.get_mut(uuid) else {
        return Err(OciError::new(
            OciErrorCode::BlobUploadUnknown,
            format!("upload session '{uuid}' not found"),
        ));
    };
    if session.tenant_id != tenant_id || session.repo != repo {
        return Err(OciError::new(
            OciErrorCode::BlobUploadUnknown,
            format!("upload session '{uuid}' not found"),
        ));
    }
    Ok(session)
}

fn append_to_session(
    session: &mut UploadSession,
    content_range: Option<&str>,
    data: &[u8],
    max_blob_bytes: u64,
) -> Result<(), OciError> {
    if let Some(raw_range) = content_range {
        let (start, end) = parse_upload_content_range(raw_range)?;
        if start != session.bytes_written {
            return Err(OciError::new(
                OciErrorCode::RangeNotSatisfiable,
                format!(
                    "Content-Range start {start} does not match current upload offset {}",
                    session.bytes_written
                ),
            ));
        }
        let expected_len = end
            .checked_sub(start)
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| {
                OciError::new(OciErrorCode::RangeNotSatisfiable, "Content-Range overflow")
            })?;
        if expected_len != data.len() as u64 {
            return Err(OciError::new(
                OciErrorCode::RangeNotSatisfiable,
                format!(
                    "Content-Range length {expected_len} does not match chunk length {}",
                    data.len()
                ),
            ));
        }
    }

    let new_total = session
        .bytes_written
        .checked_add(data.len() as u64)
        .ok_or_else(|| {
            OciError::new(
                OciErrorCode::PayloadTooLarge,
                "upload size arithmetic overflow",
            )
        })?;
    if new_total > max_blob_bytes {
        return Err(OciError::new(
            OciErrorCode::PayloadTooLarge,
            format!("upload size {new_total} exceeds maximum allowed {max_blob_bytes} bytes"),
        ));
    }

    if !data.is_empty() {
        session.file.write_all(data).map_err(|err| {
            OciError::new(
                OciErrorCode::Internal,
                format!("failed to write upload chunk: {err}"),
            )
        })?;
        session.hasher.update(data);
        session.bytes_written = new_total;
    }

    Ok(())
}

/// Parse an OCI upload `Content-Range` header of the form `<start>-<end>` (with optional leading
/// `"bytes "` prefix).
pub(crate) fn parse_upload_content_range(raw: &str) -> Result<(u64, u64), OciError> {
    let trimmed = raw.trim();
    let range_part = if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("bytes ") {
        trimmed[6..].trim()
    } else {
        trimmed
    };
    let Some((start_str, end_str)) = range_part.split_once('-') else {
        return Err(OciError::new(
            OciErrorCode::RangeNotSatisfiable,
            format!("malformed Content-Range header '{raw}'"),
        ));
    };
    if start_str.is_empty()
        || end_str.is_empty()
        || !start_str.bytes().all(|b| b.is_ascii_digit())
        || !end_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(OciError::new(
            OciErrorCode::RangeNotSatisfiable,
            format!("malformed Content-Range header '{raw}'"),
        ));
    }
    let start = start_str.parse::<u64>().map_err(|_| {
        OciError::new(
            OciErrorCode::RangeNotSatisfiable,
            format!("invalid Content-Range start '{start_str}'"),
        )
    })?;
    let end = end_str.parse::<u64>().map_err(|_| {
        OciError::new(
            OciErrorCode::RangeNotSatisfiable,
            format!("invalid Content-Range end '{end_str}'"),
        )
    })?;
    if end < start {
        return Err(OciError::new(
            OciErrorCode::RangeNotSatisfiable,
            format!("Content-Range end {end} precedes start {start}"),
        ));
    }
    Ok((start, end))
}
