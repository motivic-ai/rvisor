//! External GC root provider traits and in-memory test implementations (`A:F18.1`, `B:F13`).

use std::collections::BTreeMap;
use std::sync::RwLock;

use rvisor_blob::BlobId;
use rvisor_protocol::JobId;

use crate::error::RegistryError;

/// Source of live job root blobs (manifests and cold-boot specs) read from
/// log shards' placement tables at mark time (`A:F18.1`).
///
/// Nothing is written per job to the registry; the collector pulls live roots
/// directly from shard placement tables during mark. Any error returned here
/// causes GC to abort fail-closed and delete zero blobs.
pub trait LiveRootSource: Send + Sync {
    /// Return every manifest and spec [`BlobId`] referenced by currently live jobs.
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError>;
}

/// Live volume roots reported by the shared volume service at mark time (`B:F13`).
///
/// Both the copy-on-write volume tree root index blobs and any unflushed log tail
/// blobs referenced by pending publishes are treated as GC roots.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct VolumeRoots {
    /// Current copy-on-write tree root index blobs (`VolumeTreeNode` / root envelopes).
    pub root_index_blobs: Vec<BlobId>,
    /// Data or index blobs referenced only in the volume log's unflushed tail.
    pub unflushed_tail_blobs: Vec<BlobId>,
}

impl VolumeRoots {
    /// Returns `true` if neither `root_index_blobs` nor `unflushed_tail_blobs` contains any entries.
    pub fn is_empty(&self) -> bool {
        self.root_index_blobs.is_empty() && self.unflushed_tail_blobs.is_empty()
    }

    /// Iterate over all root blobs (both tree root indices and unflushed tail blobs).
    pub fn iter_all(&self) -> impl Iterator<Item = BlobId> + '_ {
        self.root_index_blobs
            .iter()
            .copied()
            .chain(self.unflushed_tail_blobs.iter().copied())
    }
}

/// Source of live volume roots queried at mark time (`B:F13`).
///
/// Any error returned here causes GC to abort fail-closed and delete zero blobs.
pub trait VolumeRootSource: Send + Sync {
    /// Return current live volume tree root index blobs and unflushed log tail blobs.
    fn live_volume_roots(&self) -> Result<VolumeRoots, RegistryError>;
}

#[derive(Default)]
struct InMemoryLiveState {
    jobs: BTreeMap<JobId, Vec<BlobId>>,
    injected_error: Option<String>,
}

/// Thread-safe in-memory [`LiveRootSource`] keyed by [`JobId`], modeling shard placement tables.
#[derive(Default)]
pub struct InMemoryLiveRootSource {
    inner: RwLock<InMemoryLiveState>,
}

impl std::fmt::Debug for InMemoryLiveRootSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.live_job_count();
        f.debug_struct("InMemoryLiveRootSource")
            .field("live_jobs", &count)
            .finish()
    }
}

impl InMemoryLiveRootSource {
    /// Create an empty live-job root source.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record or replace the live root blobs (manifest / spec) for `job_id`.
    pub fn set_job_roots(&self, job_id: JobId, roots: Vec<BlobId>) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.jobs.insert(job_id, roots);
    }

    /// Record or replace a single live manifest or spec root for `job_id`.
    pub fn set_job_manifest(&self, job_id: JobId, manifest: BlobId) {
        self.set_job_roots(job_id, vec![manifest]);
    }

    /// Remove `job_id` when the job exits. Returns its previously recorded roots, if any.
    pub fn remove_job(&self, job_id: JobId) -> Option<Vec<BlobId>> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.jobs.remove(&job_id)
    }

    /// Look up the currently recorded roots for `job_id`.
    pub fn job_roots(&self, job_id: JobId) -> Option<Vec<BlobId>> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.jobs.get(&job_id).cloned()
    }

    /// Return the number of currently tracked live jobs.
    pub fn live_job_count(&self) -> usize {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard.jobs.len()
    }

    /// Snapshot all live `(JobId, Vec<BlobId>)` entries.
    pub fn snapshot_all(&self) -> Vec<(JobId, Vec<BlobId>)> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        guard
            .jobs
            .iter()
            .map(|(&id, roots)| (id, roots.clone()))
            .collect()
    }

    /// Inject or clear an error returned by [`LiveRootSource::live_job_roots`] for fail-closed tests.
    pub fn set_error(&self, message: Option<String>) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.injected_error = message;
    }
}

impl LiveRootSource for InMemoryLiveRootSource {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if let Some(msg) = &guard.injected_error {
            return Err(RegistryError::RootSource {
                source: "live_jobs",
                message: msg.clone(),
            });
        }
        let mut out = Vec::new();
        for roots in guard.jobs.values() {
            out.extend_from_slice(roots);
        }
        Ok(out)
    }
}

#[derive(Default)]
struct InMemoryVolumeState {
    volumes: BTreeMap<String, VolumeRoots>,
    standalone: VolumeRoots,
    injected_error: Option<String>,
}

/// Thread-safe in-memory [`VolumeRootSource`] for tests and local standalone servers.
#[derive(Default)]
pub struct InMemoryVolumeRootSource {
    inner: RwLock<InMemoryVolumeState>,
}

impl std::fmt::Debug for InMemoryVolumeRootSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("InMemoryVolumeRootSource")
            .field("volume_count", &guard.volumes.len())
            .finish()
    }
}

impl InMemoryVolumeRootSource {
    /// Create an empty volume root source.
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the standalone (unnamed) volume roots.
    pub fn set_roots(&self, roots: VolumeRoots) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.standalone = roots;
    }

    /// Record or replace the roots for a named volume.
    pub fn set_volume(&self, volume_id: impl Into<String>, roots: VolumeRoots) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.volumes.insert(volume_id.into(), roots);
    }

    /// Remove a named volume from the live root set.
    pub fn remove_volume(&self, volume_id: &str) -> Option<VolumeRoots> {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.volumes.remove(volume_id)
    }

    /// Append a root index blob to the standalone volume roots.
    pub fn add_root_index(&self, id: BlobId) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.standalone.root_index_blobs.push(id);
    }

    /// Append an unflushed tail blob to the standalone volume roots.
    pub fn add_unflushed_tail(&self, id: BlobId) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.standalone.unflushed_tail_blobs.push(id);
    }

    /// Inject or clear an error returned by [`VolumeRootSource::live_volume_roots`] for fail-closed tests.
    pub fn set_error(&self, message: Option<String>) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        guard.injected_error = message;
    }
}

impl VolumeRootSource for InMemoryVolumeRootSource {
    fn live_volume_roots(&self) -> Result<VolumeRoots, RegistryError> {
        let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
        if let Some(msg) = &guard.injected_error {
            return Err(RegistryError::RootSource {
                source: "volumes",
                message: msg.clone(),
            });
        }

        let mut merged = guard.standalone.clone();
        for vol in guard.volumes.values() {
            merged
                .root_index_blobs
                .extend_from_slice(&vol.root_index_blobs);
            merged
                .unflushed_tail_blobs
                .extend_from_slice(&vol.unflushed_tail_blobs);
        }
        Ok(merged)
    }
}
