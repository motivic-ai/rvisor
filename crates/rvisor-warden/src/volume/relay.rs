use std::path::Path;
use std::sync::{Arc, Mutex};

use rvisor_blob::{BlobId, BlobStore};
use rvisor_protocol::JobId;
use rvisor_warden_volume::{
    BlobReader, BlobUploader, SessionId, VolumeClientError, VolumeMessage, VolumeRequest,
    VolumeRequestEnvelope, VolumeResponse,
};
use rvisor_worker_pager::PagerError;

use crate::error::WardenError;
use crate::pager_session::{WardenPagerBlobStore, WardenPagerBudget, WardenPagerReconnectConfig};

/// Private extent blob bridge onto [`WardenPagerBlobStore`]; swappable once `rvisor-worker-pager`
/// exports a public bridge (issue #1377).
pub(super) struct PagerVolumeBridge {
    pub(super) pager: Arc<WardenPagerBlobStore>,
}

impl BlobUploader for PagerVolumeBridge {
    fn upload_extent_data(&self, bytes: &[u8]) -> Result<(BlobId, u32, u32), VolumeClientError> {
        let len = u32::try_from(bytes.len())
            .ok()
            .filter(|len| *len != 0)
            .ok_or_else(|| {
                VolumeClientError::InvalidArgument(format!(
                    "extent upload of {} bytes is empty or exceeds u32",
                    bytes.len()
                ))
            })?;
        let (blob_id, _meta) = self
            .pager
            .put_data_blob(bytes)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        Ok((blob_id, 0, len))
    }
}

impl BlobReader for PagerVolumeBridge {
    fn read_extent(
        &self,
        blob: &BlobId,
        offset: u32,
        len: u32,
    ) -> Result<Vec<u8>, VolumeClientError> {
        let bytes = self
            .pager
            .get_range(blob, u64::from(offset), len as usize)
            .map_err(|e| VolumeClientError::BlobIo(e.to_string()))?;
        if bytes.len() != len as usize {
            return Err(VolumeClientError::BlobIo(format!(
                "extent read at {offset} returned {} of {len} bytes",
                bytes.len()
            )));
        }
        Ok(bytes)
    }
}

/// Connect the pager session a sandbox with shared volumes uses for blobs and volume RPCs.
pub(crate) fn connect_volume_pager(
    job_id: JobId,
    socket: &Path,
) -> Result<Arc<WardenPagerBlobStore>, WardenError> {
    WardenPagerBlobStore::connect_unix(
        job_id,
        socket,
        WardenPagerBudget::default(),
        WardenPagerReconnectConfig::default(),
    )
    .map(Arc::new)
    .map_err(|err| WardenError::Internal(format!("pager connect failed: {err}")))
}

fn map_relay_error(err: PagerError) -> VolumeClientError {
    match err {
        PagerError::Unauthorized(msg) => VolumeClientError::PermissionDenied(msg),
        other => VolumeClientError::Disconnected(other.to_string()),
    }
}

pub(super) trait VolumeRelayClient: Send + Sync {
    fn volume_relay_call(
        &self,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<(Vec<u8>, u64), PagerError>;

    fn reconnect_count(&self) -> u64;
}

impl VolumeRelayClient for Arc<WardenPagerBlobStore> {
    fn volume_relay_call(
        &self,
        volume_id: u64,
        seq: u64,
        payload: &[u8],
    ) -> Result<(Vec<u8>, u64), PagerError> {
        WardenPagerBlobStore::volume_relay_call(self, volume_id, seq, payload)
    }

    fn reconnect_count(&self) -> u64 {
        WardenPagerBlobStore::reconnect_count(self)
    }
}

enum OutboundVolumeFrame {
    OpenSession,
    SessionOp(SessionId),
    Other,
}

fn classify_outbound_frame(frame: &[u8]) -> OutboundVolumeFrame {
    match VolumeMessage::decode_frame(frame) {
        Ok((
            _,
            VolumeMessage::Request(VolumeRequestEnvelope {
                session_id,
                request,
                ..
            }),
        )) => match request {
            VolumeRequest::OpenSession { .. } | VolumeRequest::OpenSnapshotSession { .. } => {
                OutboundVolumeFrame::OpenSession
            }
            VolumeRequest::PollRecalls { .. }
            | VolumeRequest::WaitRecalls { .. }
            | VolumeRequest::AnnouncePause { .. } => OutboundVolumeFrame::Other,
            VolumeRequest::Lookup { .. }
            | VolumeRequest::Readdir { .. }
            | VolumeRequest::Getattr { .. }
            | VolumeRequest::Setattr { .. }
            | VolumeRequest::Create { .. }
            | VolumeRequest::Mkdir { .. }
            | VolumeRequest::Symlink { .. }
            | VolumeRequest::Unlink { .. }
            | VolumeRequest::Rename { .. }
            | VolumeRequest::Truncate { .. }
            | VolumeRequest::AcquireLease { .. }
            | VolumeRequest::ReleaseLease { .. }
            | VolumeRequest::Publish { .. }
            | VolumeRequest::Lock { .. }
            | VolumeRequest::QueryLock { .. }
            | VolumeRequest::HandoverLocks { .. }
            | VolumeRequest::AcquireDirLease { .. }
            | VolumeRequest::ReleaseDirLease { .. }
            | VolumeRequest::PublishDirBatch { .. }
            | VolumeRequest::ReportRecallProgress { .. }
            | VolumeRequest::CheckWritableSharedMmap { .. }
            | VolumeRequest::GetExtents { .. }
            | VolumeRequest::SnapshotVolume { .. } => OutboundVolumeFrame::SessionOp(session_id),
        },
        _ => OutboundVolumeFrame::Other,
    }
}

fn decode_session_opened(reply: &[u8]) -> Option<SessionId> {
    match VolumeMessage::decode_frame(reply) {
        Ok((_, VolumeMessage::Response(Ok(VolumeResponse::SessionOpened { session_id, .. })))) => {
            Some(session_id)
        }
        _ => None,
    }
}

/// Tracks the last confirmed `(reconnect_gen, session_id)` so stale `SessionOp` frames
/// rejected with `Unauthorized` after a pager restart trigger `VolumeSession` reopen.
pub(super) struct ReconnectAwareRelay<C> {
    client: C,
    pub(super) confirmed: Mutex<Option<(u64, SessionId)>>,
}

impl<C: VolumeRelayClient> ReconnectAwareRelay<C> {
    pub(super) fn new(client: C) -> Self {
        Self {
            client,
            confirmed: Mutex::new(None),
        }
    }

    pub(super) fn call(
        &self,
        volume_id: u64,
        seq: u64,
        frame: &[u8],
    ) -> Result<Vec<u8>, VolumeClientError> {
        let opening = seq == 0
            && matches!(
                classify_outbound_frame(frame),
                OutboundVolumeFrame::OpenSession
            );
        // Held across the call so concurrent opens record in the order the pager saw them.
        let mut opened = opening.then(|| self.confirmed.lock().unwrap_or_else(|e| e.into_inner()));
        match self.client.volume_relay_call(volume_id, seq, frame) {
            Ok((reply, sent_gen)) => {
                if let Some(confirmed) = opened.as_mut()
                    && let Some(session_id) = decode_session_opened(&reply)
                {
                    **confirmed = Some((sent_gen, session_id));
                }
                Ok(reply)
            }
            Err(PagerError::Unauthorized(msg)) if opening => {
                Err(VolumeClientError::PermissionDenied(msg))
            }
            Err(PagerError::Unauthorized(msg)) => match classify_outbound_frame(frame) {
                OutboundVolumeFrame::SessionOp(session_id) => {
                    let current_gen = self.client.reconnect_count();
                    let confirmed = *self.confirmed.lock().unwrap_or_else(|e| e.into_inner());
                    if confirmed == Some((current_gen, session_id)) {
                        Err(VolumeClientError::PermissionDenied(msg))
                    } else {
                        Err(VolumeClientError::Disconnected(msg))
                    }
                }
                OutboundVolumeFrame::OpenSession | OutboundVolumeFrame::Other => {
                    Err(VolumeClientError::PermissionDenied(msg))
                }
            },
            Err(other) => Err(map_relay_error(other)),
        }
    }
}
