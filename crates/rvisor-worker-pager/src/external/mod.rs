//! Worker-authorized external bucket mount resolution, listing, writes, and strictly
//! tenant-isolated caching.
//!
//! External bucket objects are addressed by guessable `(bucket, key)` names rather than
//! unguessable content hashes. The pager enforces:
//! 1. **Authoritative worker registration:** only `grant_id`s registered for a sandbox's `JobId`
//!    by `rvisor-worker` are permitted (the warden supplies nothing the pager trusts).
//! 2. **Strict prefix validation:** keys and listing prefixes must stay within `grant.prefix`
//!    with no traversal (`..`).
//! 3. **Strict tenant-scoped cache paths:** bytes are cached under
//!    `<cache_dir>/ext/<tenant_id>/<64-hex-hash(bucket, key, pin)>` so two tenants can never
//!    share a cache file or satisfy each other's lookups.
//! 4. **Content pinning:** versioned buckets pin by `VersionId`, unversioned buckets pin by
//!    `If-Match: "<etag>"`; overwritten objects surface cleanly as
//!    [`PagerError::ExternalContentChanged`], never torn data.

mod cache;
mod fetcher;
mod ops;

use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

#[cfg(not(unix))]
use std::io::{Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};

use rvisor_blob::{BucketMountGrant, ExternalPin, hash_data, hex_encode};
use rvisor_protocol::{JobId, PlacementEpoch, ProjectId};

pub use cache::ExternalCache;
pub use fetcher::{ExternalFetcher, ExternalRangeStoreFetcher};

/// Platform `O_NONBLOCK` flag passed to `OpenOptionsExt::custom_flags` so cache-file opens never
/// stall for `lease-break-time` when a descriptor holder acquires an `F_SETLEASE` lease.
#[cfg(target_os = "linux")]
const O_NONBLOCK_FLAG: i32 = 0o4000;
#[cfg(target_os = "macos")]
const O_NONBLOCK_FLAG: i32 = 0x0004;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
const O_NONBLOCK_FLAG: i32 = 0o4000;

/// Worker-supplied authoritative registration describing a sandbox's identity and permissions.
///
/// The pager checks every external resolve, peer transfer, and volume relay call against this
/// registration rather than trusting claims from the warden.
#[derive(Clone, Debug)]
pub struct SandboxRegistration {
    /// Globally unique job identifier of the sandbox.
    pub job_id: JobId,
    /// Owning tenant identifier.
    pub tenant_id: ProjectId,
    /// Authoritative per-job placement epoch stamped onto outbound volume relay calls.
    pub placement_epoch: PlacementEpoch,
    /// External bucket mount grants authorized for this sandbox.
    pub bucket_grants: Vec<BucketMountGrant>,
    /// Shared volume IDs this sandbox is allowed to call through the volume relay.
    pub volume_allowlist: Vec<u64>,
    /// Optional kernel-authenticated peer UID checked via `SO_PEERCRED` on Unix socket attach.
    pub expected_peer_uid: Option<u32>,
    /// Optional kernel-authenticated peer PID checked via `SO_PEERCRED` on Unix socket attach.
    pub expected_peer_pid: Option<i32>,
}

impl SandboxRegistration {
    /// Construct a minimal registration with no external grants or volumes.
    pub fn new(job_id: JobId, tenant_id: ProjectId, placement_epoch: PlacementEpoch) -> Self {
        Self {
            job_id,
            tenant_id,
            placement_epoch,
            bucket_grants: Vec::new(),
            volume_allowlist: Vec::new(),
            expected_peer_uid: None,
            expected_peer_pid: None,
        }
    }

    /// Attach external bucket mount grants.
    pub fn with_bucket_grants(mut self, grants: Vec<BucketMountGrant>) -> Self {
        self.bucket_grants = grants;
        self
    }

    /// Attach allowed shared volume IDs.
    pub fn with_volume_allowlist(mut self, allowlist: Vec<u64>) -> Self {
        self.volume_allowlist = allowlist;
        self
    }

    /// Require `SO_PEERCRED` UID/PID validation on incoming Unix socket connections.
    pub fn with_expected_peer_cred(mut self, uid: Option<u32>, pid: Option<i32>) -> Self {
        self.expected_peer_uid = uid;
        self.expected_peer_pid = pid;
        self
    }

    /// Find an authorized [`BucketMountGrant`] for `grant_id` belonging to this sandbox.
    pub fn find_grant(&self, grant_id: u32) -> Option<&BucketMountGrant> {
        self.bucket_grants
            .iter()
            .find(|g| g.grant_id == grant_id && g.tenant_id == self.tenant_id)
    }

    /// Returns `true` if `volume_id` is in this sandbox's worker-registered allowlist.
    pub fn is_volume_allowed(&self, volume_id: u64) -> bool {
        self.volume_allowlist.contains(&volume_id)
    }
}

/// Resolved external object range returned by [`ExternalCache::resolve`].
#[derive(Debug)]
pub struct ResolvedExternalRange {
    /// Read-only file handle referring to the tenant-scoped sparse cache file.
    pub file: File,
    /// Starting byte offset of the present fetch-unit span.
    pub present_offset: u64,
    /// Byte length of the present fetch-unit span.
    pub present_len: u64,
    /// Total byte length of the external object.
    pub total_len: u64,
    /// Tenant-scoped cache file path (`<cache_dir>/ext/<tenant_id>/<hash>`).
    pub cache_path: PathBuf,
}

/// Compute the deterministic 64-hex hash of `(bucket, key, pin)` used as the filename under
/// `<cache_dir>/ext/<tenant_id>/`.
pub fn external_object_hash(bucket: &str, key: &str, pin: &ExternalPin) -> String {
    let mut buf = Vec::with_capacity(bucket.len() + key.len() + 64);
    buf.extend_from_slice(b"rvisor-ext-v1\0");
    buf.extend_from_slice(&(bucket.len() as u32).to_le_bytes());
    buf.extend_from_slice(bucket.as_bytes());
    buf.extend_from_slice(&(key.len() as u32).to_le_bytes());
    buf.extend_from_slice(key.as_bytes());
    match pin {
        ExternalPin::VersionId(v) => {
            buf.push(1);
            buf.extend_from_slice(&(v.len() as u32).to_le_bytes());
            buf.extend_from_slice(v.as_bytes());
        }
        ExternalPin::Etag(e) => {
            buf.push(2);
            let norm = normalize_etag_str(e);
            buf.extend_from_slice(&(norm.len() as u32).to_le_bytes());
            buf.extend_from_slice(norm.as_bytes());
        }
    }
    let id = hash_data(&buf);
    hex_encode(&id.digest)
}

/// Point-in-time metrics and budget accounting snapshot for [`ExternalCache`].
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ExternalCacheStats {
    /// Number of currently tracked cached external objects across all tenants.
    pub cached_objects: usize,
    /// Total accounted bytes across all cached external objects.
    pub accounted_bytes: u64,
    /// Configured global byte budget (`None` = unlimited).
    pub max_cache_bytes: Option<u64>,
    /// Configured per-tenant byte budget (`None` = unlimited).
    pub max_tenant_bytes: Option<u64>,
    /// Total fetch-unit cache hits.
    pub hits: u64,
    /// Total fetch-unit cache misses.
    pub misses: u64,
    /// Total objects evicted by LRU eviction.
    pub evictions: u64,
    /// Total bytes reclaimed by LRU eviction.
    pub evicted_bytes: u64,
    /// Total resolves refused with [`crate::PagerError::QuotaExceeded`].
    pub quota_denials: u64,
    /// Total leased cache files detached after `O_NONBLOCK` returned `WouldBlock`.
    pub lease_detachments: u64,
    /// Number of pre-existing external cache files discovered during startup scan.
    pub recovered_objects: usize,
    /// Total bytes discovered during startup scan.
    pub recovered_bytes: u64,
}

pub(super) fn normalize_etag_str(raw: &str) -> &str {
    raw.trim().trim_matches('"')
}

pub(super) struct InUse;

/// Open `path` read-only with `O_NONBLOCK` and probe an exclusive `flock`.
///
/// Succeeds with `Ok(Some(file))` only if no reader holds a shared/exclusive `flock` and no
/// write lease blocks the open. Returns `Ok(None)` if the file is already gone (`NotFound`), or
/// `Err(InUse)` if locked, leased (`WouldBlock`), or on any other error (fail-closed).
pub(super) fn lock_unheld_nonblock(path: &Path) -> Result<Option<File>, InUse> {
    let file = match open_ro_nonblock(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(InUse),
    };
    file.try_lock().map_err(|_| InUse)?;
    Ok(Some(file))
}

/// Open `path` read-only with `O_NONBLOCK` and take a non-blocking shared `flock` so eviction
/// skips the file while the caller holds the returned descriptor.
pub(super) fn open_shared_nonblock(path: &Path) -> std::io::Result<File> {
    let file = open_ro_nonblock(path)?;
    let _ = file.try_lock_shared();
    Ok(file)
}

pub(super) fn open_ro_nonblock(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(O_NONBLOCK_FLAG);
    opts.open(path)
}

pub(super) fn open_rw_nonblock(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    opts.custom_flags(O_NONBLOCK_FLAG);
    opts.open(path)
}

#[cfg(unix)]
pub(super) fn file_dev_ino(meta: &fs::Metadata) -> Option<(u64, u64)> {
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
pub(super) fn file_dev_ino(_meta: &fs::Metadata) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
pub(super) fn write_all_at_offset(file: &File, data: &[u8], offset: u64) -> std::io::Result<()> {
    file.write_all_at(data, offset)
}

#[cfg(not(unix))]
pub(super) fn write_all_at_offset(
    mut file: &File,
    data: &[u8],
    offset: u64,
) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)
}

#[cfg(test)]
mod tests;
