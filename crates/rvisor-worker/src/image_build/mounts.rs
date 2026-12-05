//! Worker-side resolved `RUN --mount=...` descriptors and RAII [`StepMountSession`]
//! managing [`BuildCacheStore`] leases and materialized cache directories.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_blob::{BlobId, BlobStore};
use rvisor_image::{
    BuildCacheStore, CacheMountKey, CacheMountLease, CacheSharing, ImageConfig, ImageError,
    ImageInodeId, ImageReader, IngestOptions, InodeKind, RunMount, RunStepContext, TargetPlatform,
    ingest_dir,
};
use rvisor_protocol::ProjectId;

static CACHE_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Resolved `RUN --mount=type=cache,...` descriptor passed to [`super::StepSandbox`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StepCacheMount {
    /// Normalized absolute mount target path inside the guest sandbox.
    pub target: String,
    /// Host-side directory provisioned for this build step's cache mount.
    pub host_dir: PathBuf,
    /// Whether the cache mount is read-only inside the guest sandbox.
    pub read_only: bool,
    /// Logical cache identifier (`CacheMountSpec::id`).
    pub id: String,
    /// BuildKit concurrency sharing mode (`shared`, `private`, or `locked`).
    pub sharing: CacheSharing,
}

/// Resolved `RUN --mount=type=bind,...` descriptor passed to [`super::StepSandbox`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StepBindMount {
    /// Normalized absolute mount target path inside the guest sandbox.
    pub target: String,
    /// Source path within the build context or `from` stage/image.
    pub source: String,
    /// Optional stage name/index or external image (`None` means the build context).
    pub from: Option<String>,
    /// Resolved `RVIM` source image [`BlobId`] when available (e.g. build context or pinned base).
    pub source_image: Option<BlobId>,
    /// Whether the bind mount is read-only (`!BindMountSpec::read_write`).
    pub read_only: bool,
}

/// Resolved `RUN --mount=type=tmpfs,...` descriptor passed to [`super::StepSandbox`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StepTmpfsMount {
    /// Normalized absolute mount target path inside the guest sandbox.
    pub target: String,
    /// Optional tmpfs size limit in bytes.
    pub size_bytes: Option<u64>,
}

/// Worker-side resolved mount descriptor passed in [`super::StepSandboxRequest::mounts`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StepMount {
    /// Persistent named build cache mount (`type=cache`).
    Cache(StepCacheMount),
    /// Bind mount from the build context or another stage/image (`type=bind`).
    Bind(StepBindMount),
    /// Ephemeral in-memory tmpfs mount (`type=tmpfs`).
    Tmpfs(StepTmpfsMount),
}

impl StepMount {
    /// Return the normalized guest target path for this mount.
    pub fn target(&self) -> &str {
        match self {
            Self::Cache(c) => &c.target,
            Self::Bind(b) => &b.target,
            Self::Tmpfs(t) => &t.target,
        }
    }
}

struct ActiveCacheMount {
    lease: CacheMountLease,
    host_dir: PathBuf,
    read_only: bool,
}

/// RAII guard holding acquired [`CacheMountLease`]s and per-step host cache staging
/// directories for one uncached `RUN` step.
///
/// Dropping a [`StepMountSession`] without calling [`Self::commit`] releases every held
/// cache lease in deterministic order and removes all temporary staging directories,
/// ensuring step failures, cancellations, timeouts, and panics never leak locks or disk space.
pub struct StepMountSession {
    mounts: Vec<StepMount>,
    cache_store: Option<BuildCacheStore>,
    active_caches: Vec<ActiveCacheMount>,
    staging_root: Option<PathBuf>,
}

impl std::fmt::Debug for StepMountSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StepMountSession")
            .field("mounts", &self.mounts)
            .field("active_cache_count", &self.active_caches.len())
            .field("staging_root", &self.staging_root)
            .finish()
    }
}

impl StepMountSession {
    /// Parse `ctx.mounts`, acquire any `type=cache` leases from `cache_store`, materialize
    /// existing cache trees from `ctx.store`, and build the resolved [`StepMount`] list.
    pub fn prepare(
        ctx: &RunStepContext<'_>,
        cache_store: Option<&BuildCacheStore>,
        tenant_id: ProjectId,
        target_platform: &str,
    ) -> Result<Self, ImageError> {
        Self::prepare_with_context(
            ctx,
            cache_store,
            ctx.store,
            tenant_id,
            target_platform,
            None,
            None,
        )
    }

    /// Extended preparation used by [`super::sandbox::SandboxStepRunner`] so cache trees are
    /// read from the durable `cache_blob_store` (shared store) and bind mounts can attach the
    /// build context / pinned stage-base `BlobId`s.
    pub(super) fn prepare_with_context(
        ctx: &RunStepContext<'_>,
        cache_store: Option<&BuildCacheStore>,
        cache_blob_store: &dyn BlobStore,
        tenant_id: ProjectId,
        target_platform: &str,
        context_blob: Option<BlobId>,
        stage_base_blobs: Option<&BTreeMap<String, BlobId>>,
    ) -> Result<Self, ImageError> {
        let parsed = ctx.parsed_mounts()?;
        if parsed.is_empty() {
            return Ok(Self {
                mounts: Vec::new(),
                cache_store: None,
                active_caches: Vec::new(),
                staging_root: None,
            });
        }

        let has_cache = parsed.iter().any(|m| matches!(m, RunMount::Cache(_)));
        let platform = if has_cache {
            Some(TargetPlatform::parse(target_platform)?)
        } else {
            None
        };

        let mut session = Self {
            mounts: Vec::with_capacity(parsed.len()),
            cache_store: if has_cache {
                cache_store.cloned()
            } else {
                None
            },
            active_caches: Vec::new(),
            staging_root: None,
        };

        let mut prepared_slots: Vec<Option<StepMount>> = vec![None; parsed.len()];
        let mut cache_requests: Vec<(usize, rvisor_image::CacheMountSpec, CacheMountKey)> =
            Vec::new();

        for (idx, mount) in parsed.into_iter().enumerate() {
            match mount {
                RunMount::Cache(spec) => {
                    if cache_store.is_none() {
                        return Err(ImageError::BuildPlan(format!(
                            "stage {} step {} RUN --mount=type=cache (id={:?}, target={:?}) requires BuildCacheStore to be configured on ImageBuildJobRunner",
                            ctx.stage_index, ctx.step_index, spec.id, spec.target
                        )));
                    }
                    let key = CacheMountKey::new(
                        tenant_id,
                        spec.id.as_str(),
                        platform.clone().expect("parsed when has_cache"),
                    );
                    cache_requests.push((idx, spec, key));
                }
                RunMount::Bind(spec) => {
                    let source_image = match spec.from.as_deref() {
                        None => context_blob,
                        Some(from_ref) => {
                            stage_base_blobs.and_then(|map| map.get(from_ref).copied())
                        }
                    };
                    prepared_slots[idx] = Some(StepMount::Bind(StepBindMount {
                        target: spec.target,
                        source: spec.source,
                        from: spec.from,
                        source_image,
                        read_only: !spec.read_write,
                    }));
                }
                RunMount::Tmpfs(spec) => {
                    prepared_slots[idx] = Some(StepMount::Tmpfs(StepTmpfsMount {
                        target: spec.target,
                        size_bytes: spec.size,
                    }));
                }
            }
        }

        // Acquire cache leases in canonical `CacheMountKey` order (eliminating AB-BA deadlocks
        // across concurrent steps) and reject duplicate keys within a single RUN step (eliminating
        // `sharing=locked` self-deadlocks and conflicting double commits).
        cache_requests.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.cmp(&b.0)));
        for pair in cache_requests.windows(2) {
            if pair[0].2 == pair[1].2 {
                return Err(ImageError::BuildPlan(format!(
                    "stage {} step {} RUN specifies duplicate cache mount id {:?} (targets {:?} and {:?})",
                    ctx.stage_index,
                    ctx.step_index,
                    pair[0].1.id,
                    pair[0].1.target,
                    pair[1].1.target
                )));
            }
        }

        if let Some(store) = cache_store {
            for (idx, spec, key) in cache_requests {
                let lease = store.acquire(&key, spec.sharing, spec.read_only)?;
                let staging_root = session.ensure_staging_root(tenant_id)?;
                let host_dir = staging_root.join(format!("cache-{idx}"));
                fs::create_dir_all(&host_dir)?;

                if let Some(base_blob) = lease.base_blob() {
                    materialize_rvim_tree(cache_blob_store, &base_blob, &host_dir)?;
                }

                prepared_slots[idx] = Some(StepMount::Cache(StepCacheMount {
                    target: spec.target,
                    host_dir: host_dir.clone(),
                    read_only: spec.read_only,
                    id: spec.id,
                    sharing: spec.sharing,
                }));
                session.active_caches.push(ActiveCacheMount {
                    lease,
                    host_dir,
                    read_only: spec.read_only,
                });
            }
        }

        session.mounts = prepared_slots
            .into_iter()
            .map(|slot| slot.expect("every parsed mount slot populated"))
            .collect();

        Ok(session)
    }

    /// Return the resolved [`StepMount`] descriptors to forward to [`super::StepSandbox`].
    pub fn mounts(&self) -> &[StepMount] {
        &self.mounts
    }

    /// Ingest every writable cache mount directory into `blob_store` and commit its new `RVIM`
    /// tree [`BlobId`] to [`BuildCacheStore`], releasing all held leases in deterministic order.
    ///
    /// Read-only cache leases are released without mutating [`BuildCacheStore`].
    pub fn commit(
        mut self,
        blob_store: &dyn BlobStore,
        ingest_options: &IngestOptions,
    ) -> Result<(), ImageError> {
        let active_caches = std::mem::take(&mut self.active_caches);
        if active_caches.is_empty() {
            return Ok(());
        }
        let Some(ref cache_store) = self.cache_store else {
            return Ok(());
        };
        for active in active_caches {
            if active.read_only {
                drop(active.lease);
                continue;
            }
            let ingested = ingest_dir(
                blob_store,
                &active.host_dir,
                ImageConfig::default(),
                ingest_options,
            )?;
            cache_store.commit(active.lease, ingested.image_id)?;
        }
        Ok(())
    }

    fn ensure_staging_root(&mut self, tenant_id: ProjectId) -> Result<&Path, ImageError> {
        if self.staging_root.is_none() {
            let seq = CACHE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "rvisor-build-cache-t{tenant_id}-p{}-{seq}",
                std::process::id(),
            ));
            fs::create_dir_all(&dir)?;
            self.staging_root = Some(dir);
        }
        Ok(self.staging_root.as_deref().expect("initialized above"))
    }
}

impl Drop for StepMountSession {
    fn drop(&mut self) {
        // Release held leases in deterministic order before removing host staging dirs.
        self.active_caches.clear();
        if let Some(ref root) = self.staging_root {
            let _ = fs::remove_dir_all(root);
        }
    }
}

fn materialize_rvim_tree(
    store: &dyn BlobStore,
    tree_blob: &BlobId,
    dest_dir: &Path,
) -> Result<(), ImageError> {
    let reader = ImageReader::load(store, tree_blob)?;
    materialize_dir_recursive(store, &reader, reader.root_inode(), dest_dir)
}

fn materialize_dir_recursive(
    store: &dyn BlobStore,
    reader: &ImageReader,
    dir_ino: ImageInodeId,
    dest_dir: &Path,
) -> Result<(), ImageError> {
    for entry in reader.readdir(dir_ino)? {
        let name = entry.name_str().ok_or_else(|| {
            ImageError::InvalidFormat("cache tree contains non-UTF-8 directory entry name".into())
        })?;
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.as_bytes().contains(&0)
        {
            return Err(ImageError::InvalidFormat(format!(
                "cache tree contains unsafe directory entry name {name:?}"
            )));
        }
        let child_path = dest_dir.join(name);
        match entry.kind {
            InodeKind::Directory => {
                fs::create_dir_all(&child_path)?;
                materialize_dir_recursive(store, reader, entry.inode, &child_path)?;
            }
            InodeKind::Regular => {
                let data = reader.read_file(store, entry.inode)?;
                fs::write(&child_path, data)?;
            }
            InodeKind::Symlink => {
                let target = reader.readlink(entry.inode)?;
                create_symlink(target, &child_path)?;
            }
            other => {
                return Err(ImageError::BuildPlan(format!(
                    "unsupported inode kind {other:?} in build cache tree at {name:?}"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn create_symlink(target: &[u8], link_path: &Path) -> Result<(), ImageError> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    std::os::unix::fs::symlink(OsStr::from_bytes(target), link_path)?;
    Ok(())
}

#[cfg(not(unix))]
fn create_symlink(_target: &[u8], link_path: &Path) -> Result<(), ImageError> {
    Err(ImageError::BuildPlan(format!(
        "symlink materialization at {} is only supported on Unix hosts",
        link_path.display()
    )))
}
