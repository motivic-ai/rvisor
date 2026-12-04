//! Multi-session `PagerDaemon` and `run_pager_main` entry point for `rvisor-worker --personality
//! pager` and standalone `rvisor-worker-pager`.

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::SocketAddr;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobId, DEFAULT_BLOB_CAP, DEFAULT_FETCH_UNIT, DEFAULT_FILL_UNIT, DEFAULT_LEAF_SIZE,
    ExternalRangeStore, LocalDirStore, S3Config, S3Store, Tier, TieredStore, hex_encode,
};
use rvisor_protocol::{BINARY_VERSION_TAG, JobId, PlacementEpoch, TenantId};
use rvisor_ring::{
    DEFAULT_SPIN_ITERS, RingEndpoint, RingError, RingPair, RingPairConfig, SpinPolicy,
};

use crate::cache::{
    CacheAccountingMode, CacheConfig, CacheStats, LazyVerifyFailureHook, PagerBlobStore,
    PagerCache, VerifyMode,
};
use crate::client::default_pager_ring_config;
use crate::error::PagerError;
use crate::external::{
    ExternalCache, ExternalFetcher, ExternalRangeStoreFetcher, SandboxRegistration,
};
use crate::mtls::{
    DEFAULT_SVID_RELOAD_INTERVAL_MS, DEFAULT_VOLUME_TLS_SERVER_NAME,
    build_peer_stream_mtls_configs, build_volume_relay_client_tls, load_svid_from_pem_files,
    parse_server_name,
};
use crate::peer::{PeerRegistry, PeerStreamConfig, PeerStreamServer};
use crate::proto::{
    MIN_PAGER_PROTO_VERSION, PagerRequest, PagerResponse, decode_request, encode_response,
    negotiate_version,
};
use crate::relay::{SocketVolumeRelayBackend, VolumeRelay, VolumeRelayBackend};
use crate::upload::{
    ClockFn, DEFAULT_FRESHNESS_WINDOW_F_MS, PagerUploader, UploadConfig, UploadStats,
};
use crate::workingset::{PrefetchPool, WorkingSetList, WorkingSetRecorder};

/// Poll interval used by session loops so `PagerDaemon::shutdown` / `Drop` terminates idle
/// session threads promptly without sacrificing adaptive-spin hot-path latency.
const SESSION_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Socket I/O timeout during initial `RingPair` Unix-socket handshake.
const HANDSHAKE_SOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Complete configuration for [`PagerDaemon`].
#[derive(Clone)]
pub struct PagerConfig {
    /// Host cache root directory (`blobs/`, `presence/`, `manifests/`, `ext/`, `boot_id`).
    pub cache_dir: PathBuf,
    /// Strict byte budget for cached committed fetch units (default 256 MiB).
    pub max_cache_bytes: u64,
    /// Most bytes of cache files one job may be handed over its life (default `None`:
    /// `max_cache_bytes`); see [`CacheConfig::max_job_bytes`].
    pub max_job_bytes: Option<u64>,
    /// Optional per-tenant byte budget for the main blob cache (default `None` = unlimited);
    /// see [`CacheConfig::max_tenant_bytes`].
    pub max_tenant_bytes: Option<u64>,
    /// Accounting mode for per-job and per-tenant cache budgets (default
    /// [`CacheAccountingMode::FullBlob`]).
    pub accounting_mode: CacheAccountingMode,
    /// Optional global byte budget for the external bucket cache (`<cache_dir>/ext/`; default
    /// `None` = unlimited).
    pub max_ext_cache_bytes: Option<u64>,
    /// Optional per-tenant byte budget for the external bucket cache
    /// (`<cache_dir>/ext/<tenant>/`; default `None` = unlimited).
    pub max_ext_tenant_bytes: Option<u64>,
    /// Fill unit of the blob cache in bytes (default [`DEFAULT_FILL_UNIT`], one blob). The
    /// external bucket cache, whose objects are not packed blobs, fills in units of this size or
    /// [`DEFAULT_FETCH_UNIT`], whichever is smaller.
    pub fetch_unit_bytes: usize,
    /// Cryptographic leaf verification mode (default [`VerifyMode::Eager`]).
    pub verify_mode: VerifyMode,
    /// Upload deduplication freshness window `F` in milliseconds (default 60_000 ms).
    pub freshness_window_f_ms: u64,
    /// Verification leaf size used when hashing uploaded blobs (default [`DEFAULT_LEAF_SIZE`]).
    pub upload_leaf_size: u32,
    /// Maximum byte length allowed for a single `PutMemfd` upload (default [`DEFAULT_BLOB_CAP`]).
    pub max_upload_bytes: usize,
    /// Number of background worker threads for asynchronous `Prefetch` requests (default 4).
    pub prefetch_workers: usize,
    /// Shared-memory ring configuration used for Unix-socket sessions.
    pub ring_config: RingPairConfig,
    /// Optional host boot-ID override (useful for reboot-discard tests).
    pub boot_id_override: Option<String>,
    /// Optional wall-clock override for upload freshness checks (useful for deterministic tests).
    pub clock: Option<ClockFn>,
    /// Optional callback invoked on late digest mismatch in [`VerifyMode::Lazy`].
    pub lazy_verify_failure_hook: Option<LazyVerifyFailureHook>,
}

impl fmt::Debug for PagerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PagerConfig")
            .field("cache_dir", &self.cache_dir)
            .field("max_cache_bytes", &self.max_cache_bytes)
            .field("max_job_bytes", &self.max_job_bytes)
            .field("max_tenant_bytes", &self.max_tenant_bytes)
            .field("accounting_mode", &self.accounting_mode)
            .field("max_ext_cache_bytes", &self.max_ext_cache_bytes)
            .field("max_ext_tenant_bytes", &self.max_ext_tenant_bytes)
            .field("fetch_unit_bytes", &self.fetch_unit_bytes)
            .field("verify_mode", &self.verify_mode)
            .field("freshness_window_f_ms", &self.freshness_window_f_ms)
            .field("upload_leaf_size", &self.upload_leaf_size)
            .field("max_upload_bytes", &self.max_upload_bytes)
            .field("prefetch_workers", &self.prefetch_workers)
            .field("ring_config", &self.ring_config)
            .field("boot_id_override", &self.boot_id_override)
            .field("custom_clock", &self.clock.is_some())
            .field(
                "lazy_verify_failure_hook",
                &self.lazy_verify_failure_hook.is_some(),
            )
            .finish()
    }
}

impl PagerConfig {
    /// Construct a [`PagerConfig`] with production defaults rooted at `cache_dir`.
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            max_cache_bytes: 256 * 1024 * 1024,
            max_job_bytes: None,
            max_tenant_bytes: None,
            accounting_mode: CacheAccountingMode::FullBlob,
            max_ext_cache_bytes: None,
            max_ext_tenant_bytes: None,
            fetch_unit_bytes: DEFAULT_FILL_UNIT,
            verify_mode: VerifyMode::Eager,
            freshness_window_f_ms: DEFAULT_FRESHNESS_WINDOW_F_MS,
            upload_leaf_size: DEFAULT_LEAF_SIZE,
            max_upload_bytes: DEFAULT_BLOB_CAP,
            prefetch_workers: 4,
            ring_config: default_pager_ring_config(),
            boot_id_override: None,
            clock: None,
            lazy_verify_failure_hook: None,
        }
    }
}

struct HeldSandboxSocket {
    socket_path: PathBuf,
    addr_file: Option<PathBuf>,
    announce_stdout: bool,
}

struct SandboxListener {
    socket_path: Option<PathBuf>,
    thread: Option<JoinHandle<()>>,
    held: Option<HeldSandboxSocket>,
}

struct DaemonShared {
    config: PagerConfig,
    cache: Arc<PagerCache>,
    uploader: PagerUploader,
    external: ExternalCache,
    peers: Arc<PeerRegistry>,
    prefetch_pool: PrefetchPool,
    relay: RwLock<Option<VolumeRelay>>,
    sandboxes: RwLock<HashMap<JobId, SandboxRegistration>>,
    recorders: Mutex<HashMap<JobId, WorkingSetRecorder>>,
    /// Registered sessions per job. The last session holds this lock through job-wide release.
    active_sessions: Mutex<HashMap<JobId, usize>>,
    shutdown: AtomicBool,
    listener: Mutex<SandboxListener>,
    session_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl DaemonShared {
    fn lookup_sandbox(&self, job_id: JobId) -> Result<SandboxRegistration, PagerError> {
        self.sandboxes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&job_id)
            .cloned()
            .ok_or_else(|| {
                PagerError::Unauthorized(format!("sandbox {job_id:?} is not registered with pager"))
            })
    }

    fn record_fault_if_active(&self, job_id: JobId, blob_id: BlobId, offset: u64, len: u64) {
        let mut recorders = self.recorders.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(rec) = recorders.get_mut(&job_id) {
            rec.record(blob_id, offset, len);
        }
    }

    fn register_sandbox(&self, reg: SandboxRegistration) -> Result<(), PagerError> {
        self.external.register_sandbox_grants(&reg)?;
        self.cache.register_job_tenant(reg.job_id, reg.tenant_id);
        self.sandboxes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(reg.job_id, reg);
        Ok(())
    }

    fn unregister_sandbox(&self, job_id: JobId) {
        self.sandboxes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job_id);
        self.recorders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job_id);
        if let Some(relay) = self
            .relay
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            relay.revoke_sandbox(job_id);
        }
        self.peers.release_for_job(job_id);
        self.cache.release_job(job_id);
    }

    fn release_held_sandbox_socket(self: &Arc<Self>) -> Result<(), PagerError> {
        let mut state = self.listener.lock().unwrap_or_else(|e| e.into_inner());
        if self.shutdown.load(Ordering::Acquire) {
            return Err(PagerError::Closed);
        }
        let Some(held) = state.held.as_ref() else {
            return Ok(());
        };

        let path = held.socket_path.clone();
        prepare_unix_socket_path(&path)?;
        let listener = UnixListener::bind(&path)?;

        if let Some(addr_path) = &held.addr_file
            && let Err(err) = write_addr_file(addr_path, &path.display().to_string())
        {
            drop(listener);
            let _ = fs::remove_file(&path);
            return Err(err);
        }

        let shared = Arc::clone(self);
        let sessions = Arc::clone(&self.session_threads);
        let handle = match thread::Builder::new()
            .name("pager-unix-accept".into())
            .spawn(move || accept_unix_loop(listener, shared, sessions))
        {
            Ok(h) => h,
            Err(e) => {
                let _ = fs::remove_file(&path);
                if let Some(addr_path) = &held.addr_file {
                    let _ = fs::remove_file(addr_path);
                }
                return Err(PagerError::Io(e));
            }
        };

        let announce_stdout = held.announce_stdout;
        state.socket_path = Some(path.clone());
        state.thread = Some(handle);
        state.held = None;

        if announce_stdout {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "listening={}", path.display());
            let _ = out.flush();
        }
        Ok(())
    }
}

/// Multi-session per-machine pager daemon serving shared sparse blob cache, external bucket
/// mounts, private-copy uploads, live-migration peer transfers, working-set prefetch, and
/// authenticated shared-volume call relay.
pub struct PagerDaemon {
    shared: Arc<DaemonShared>,
    admin_socket_path: Mutex<Option<PathBuf>>,
    admin_thread: Mutex<Option<JoinHandle<()>>>,
}

impl fmt::Debug for PagerDaemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PagerDaemon")
            .field("config", &self.shared.config)
            .field("cache_stats", &self.cache_stats())
            .field("upload_stats", &self.upload_stats())
            .finish()
    }
}

impl Drop for PagerDaemon {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl PagerDaemon {
    /// Construct a new [`PagerDaemon`] with the default [`ExternalRangeStore`]-backed external
    /// bucket fetcher.
    pub fn new(config: PagerConfig, store: Arc<dyn PagerBlobStore>) -> Result<Self, PagerError> {
        let ext_fetcher: Arc<dyn ExternalFetcher> = Arc::new(ExternalRangeStoreFetcher::new(
            Arc::new(ExternalRangeStore::new()),
        ));
        Self::with_external_fetcher(config, store, ext_fetcher)
    }

    /// Construct a new [`PagerDaemon`] with a custom [`ExternalFetcher`] implementation.
    pub fn with_external_fetcher(
        config: PagerConfig,
        store: Arc<dyn PagerBlobStore>,
        external_fetcher: Arc<dyn ExternalFetcher>,
    ) -> Result<Self, PagerError> {
        let cache_cfg = CacheConfig {
            cache_dir: config.cache_dir.clone(),
            max_cache_bytes: config.max_cache_bytes,
            max_job_bytes: config.max_job_bytes,
            max_tenant_bytes: config.max_tenant_bytes,
            accounting_mode: config.accounting_mode,
            fetch_unit_bytes: config.fetch_unit_bytes,
            verify_mode: config.verify_mode,
            boot_id_override: config.boot_id_override.clone(),
            lazy_verify_failure_hook: config.lazy_verify_failure_hook.clone(),
        };
        let cache = Arc::new(PagerCache::open(cache_cfg, Arc::clone(&store))?);

        let upload_cfg = UploadConfig {
            freshness_window_f_ms: config.freshness_window_f_ms,
            leaf_size: config.upload_leaf_size,
            max_upload_bytes: config.max_upload_bytes,
            clock: config.clock.clone(),
            ..UploadConfig::default()
        };
        let uploader = PagerUploader::new(upload_cfg, Arc::clone(&store));
        let external = ExternalCache::with_budgets(
            &config.cache_dir,
            config.fetch_unit_bytes.min(DEFAULT_FETCH_UNIT),
            config.max_ext_cache_bytes,
            config.max_ext_tenant_bytes,
            external_fetcher,
        )?;
        let prefetch_pool = PrefetchPool::spawn(Arc::clone(&cache), config.prefetch_workers)?;

        let shared = Arc::new(DaemonShared {
            config,
            cache,
            uploader,
            external,
            peers: Arc::new(PeerRegistry::new()),
            prefetch_pool,
            relay: RwLock::new(None),
            sandboxes: RwLock::new(HashMap::new()),
            recorders: Mutex::new(HashMap::new()),
            active_sessions: Mutex::new(HashMap::new()),
            shutdown: AtomicBool::new(false),
            listener: Mutex::new(SandboxListener {
                socket_path: None,
                thread: None,
                held: None,
            }),
            session_threads: Arc::new(Mutex::new(Vec::new())),
        });

        Ok(Self {
            shared,
            admin_socket_path: Mutex::new(None),
            admin_thread: Mutex::new(None),
        })
    }

    /// Install a [`VolumeRelayBackend`] (M9 V8) for forwarding authorized `VolumeRelay` calls.
    pub fn set_volume_relay(&self, backend: Arc<dyn VolumeRelayBackend>) {
        *self.shared.relay.write().unwrap_or_else(|e| e.into_inner()) =
            Some(VolumeRelay::new(backend));
    }

    /// Builder-style helper installing a [`VolumeRelayBackend`].
    pub fn with_volume_relay(self, backend: Arc<dyn VolumeRelayBackend>) -> Self {
        self.set_volume_relay(backend);
        self
    }

    /// Register a sandbox's authoritative identity, bucket grants, and volume allowlist.
    ///
    /// Called by `rvisor-worker` at spawn time (and again after a pager restart).
    pub fn register_sandbox(&self, reg: SandboxRegistration) -> Result<(), PagerError> {
        self.shared.register_sandbox(reg)
    }

    /// Unregister `job_id`, releasing all held blob pins, its `max_job_bytes` charge, volume
    /// session bindings, and uncached peer transfers owned by that sandbox.
    pub fn unregister_sandbox(&self, job_id: JobId) {
        self.shared.unregister_sandbox(job_id);
    }

    /// Begin recording unique `(BlobId, offset, len)` faults resolved by `job_id`.
    pub fn start_recording(&self, job_id: JobId) {
        self.shared
            .recorders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(job_id, WorkingSetRecorder::new());
    }

    /// Stop recording faults for `job_id` and return the captured [`WorkingSetList`].
    pub fn stop_recording(&self, job_id: JobId) -> Option<WorkingSetList> {
        self.shared
            .recorders
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&job_id)
            .map(WorkingSetRecorder::finish)
    }

    /// Decode a [`WorkingSetList`] index blob from the backing store and enqueue all its ranges
    /// onto this daemon's background prefetch pool.
    pub fn apply_working_set_prefetch(&self, ws_blob_id: &BlobId) -> Result<usize, PagerError> {
        let list = WorkingSetList::load_from(self.shared.cache.store().as_ref(), ws_blob_id)?;
        let count = list.entries.len();
        self.shared.prefetch_pool.enqueue(list.entries);
        Ok(count)
    }

    /// Bind a Unix domain socket at `socket_path` and spawn a background listener accepting
    /// `RingPair` connections from registered sandboxes.
    pub fn bind_unix(&self, socket_path: impl AsRef<Path>) -> Result<PathBuf, PagerError> {
        let mut state = self
            .shared
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.socket_path.is_some() || state.held.is_some() {
            return Err(PagerError::InvalidConfig(
                "pager Unix listener is already bound".into(),
            ));
        }

        let path = socket_path.as_ref().to_path_buf();
        prepare_unix_socket_path(&path)?;
        let listener = UnixListener::bind(&path)?;

        let shared = Arc::clone(&self.shared);
        let sessions = Arc::clone(&self.shared.session_threads);
        let handle = match thread::Builder::new()
            .name("pager-unix-accept".into())
            .spawn(move || accept_unix_loop(listener, shared, sessions))
        {
            Ok(h) => h,
            Err(e) => {
                let _ = fs::remove_file(&path);
                return Err(PagerError::Io(e));
            }
        };

        state.socket_path = Some(path.clone());
        state.thread = Some(handle);
        Ok(path)
    }

    /// Defer binding the sandbox Unix domain socket at `socket_path` until the admin socket
    /// receives `READY`. Any stale socket file or address file from a prior process is removed
    /// immediately so neither exists while held and reconnecting sandboxes get a plain connection
    /// failure.
    fn hold_unix(
        &self,
        socket_path: PathBuf,
        addr_file: Option<PathBuf>,
    ) -> Result<(), PagerError> {
        let mut state = self
            .shared
            .listener
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.socket_path.is_some() || state.held.is_some() {
            return Err(PagerError::InvalidConfig(
                "pager Unix listener is already bound".into(),
            ));
        }

        prepare_unix_socket_path(&socket_path)?;
        if let Some(addr_path) = &addr_file {
            match fs::remove_file(addr_path) {
                Ok(()) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(PagerError::Io(e)),
            }
        }
        state.held = Some(HeldSandboxSocket {
            socket_path,
            addr_file,
            announce_stdout: true,
        });
        Ok(())
    }

    /// Bind a worker-only admin Unix domain socket at `socket_path` (permissions `0o600`)
    /// allowing an external `rvisor-worker` process to register and unregister sandboxes (with
    /// tenant ID, placement epoch, and volume allowlist) over [`PagerAdminClient`].
    ///
    /// Never expose this socket inside a sandbox jail.
    pub fn bind_admin_unix(&self, socket_path: impl AsRef<Path>) -> Result<PathBuf, PagerError> {
        let mut path_slot = self
            .admin_socket_path
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if path_slot.is_some() {
            return Err(PagerError::InvalidConfig(
                "pager admin Unix listener is already bound".into(),
            ));
        }

        let path = socket_path.as_ref().to_path_buf();
        prepare_unix_socket_path(&path)?;

        let listener = UnixListener::bind(&path)?;
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;
        *path_slot = Some(path.clone());
        drop(path_slot);

        let shared = Arc::clone(&self.shared);
        let handle = thread::Builder::new()
            .name("pager-admin-accept".into())
            .spawn(move || accept_admin_loop(listener, shared))?;

        *self.admin_thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);

        Ok(path)
    }

    /// Attach a pre-established [`RingEndpoint`] directly to this daemon bound to `job_id`.
    ///
    /// `job_id` must already be registered via [`Self::register_sandbox`].
    pub fn attach_session(&self, job_id: JobId, endpoint: RingEndpoint) -> Result<(), PagerError> {
        let _ = self.shared.lookup_sandbox(job_id)?;
        let shared = Arc::clone(&self.shared);
        let handle = thread::Builder::new()
            .name(format!("pager-sess-{}-{}", job_id.shard, job_id.sequence))
            .spawn(move || {
                serve_session(shared, Some(job_id), endpoint);
            })?;
        push_session_handle(&self.shared.session_threads, handle);
        Ok(())
    }

    /// Connect outbound to a jailed warden's listening Unix socket, perform `RingPair::send_to_peer`,
    /// and serve `job_id` on a background session thread.
    pub fn connect_warden_unix(
        &self,
        job_id: JobId,
        warden_socket: impl AsRef<Path>,
    ) -> Result<(), PagerError> {
        let _ = self.shared.lookup_sandbox(job_id)?;
        let stream = UnixStream::connect(warden_socket)?;
        let endpoint = RingPair::send_to_peer(&stream, self.shared.config.ring_config)?;
        self.attach_session(job_id, endpoint)
    }

    /// Access the underlying [`PagerCache`].
    pub fn cache(&self) -> &Arc<PagerCache> {
        &self.shared.cache
    }

    /// Access the underlying [`ExternalCache`].
    pub fn external_cache(&self) -> &ExternalCache {
        &self.shared.external
    }

    /// Access the underlying [`PeerRegistry`].
    pub fn peers(&self) -> &PeerRegistry {
        &self.shared.peers
    }

    /// Return a cloned [`Arc<PeerRegistry>`] suitable for attaching a [`PeerStreamServer`].
    pub fn peers_arc(&self) -> Arc<PeerRegistry> {
        Arc::clone(&self.shared.peers)
    }

    /// Return current [`CacheStats`] snapshot.
    pub fn cache_stats(&self) -> CacheStats {
        self.shared.cache.stats()
    }

    /// Return current [`UploadStats`] snapshot.
    pub fn upload_stats(&self) -> UploadStats {
        self.shared.uploader.stats()
    }

    /// Block until all queued background prefetch work finishes.
    pub fn wait_prefetch_idle(&self) {
        self.shared.prefetch_pool.wait_idle();
    }

    /// Block until all pending [`VerifyMode::Lazy`] background verifications finish.
    pub fn flush_lazy_verifications(&self) {
        self.shared.cache.flush_lazy_verifications();
    }

    /// Stop the accept listener, background prefetch pool, and all active sandbox session threads
    /// cleanly (preserving cached files and presence bitmaps on disk for subsequent restarts).
    pub fn shutdown(&self) {
        if self.shared.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }

        // Wake the Unix accept thread immediately if bound, and clear any held config
        // atomically under the same lock that admin `READY` acquires.
        let (sock_path, listener_handle) = {
            let mut state = self
                .shared
                .listener
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            state.held = None;
            (state.socket_path.take(), state.thread.take())
        };
        if let Some(path) = &sock_path {
            let _ = UnixStream::connect(path);
        }

        if let Some(handle) = listener_handle {
            let _ = handle.join();
        }

        if let Some(path) = sock_path {
            let _ = fs::remove_file(path);
        }

        let admin_path = self
            .admin_socket_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(path) = &admin_path {
            let _ = UnixStream::connect(path);
        }
        if let Some(handle) = self
            .admin_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
        if let Some(path) = admin_path {
            let _ = fs::remove_file(path);
        }

        self.shared.prefetch_pool.shutdown();

        let handles = std::mem::take(
            &mut *self
                .shared
                .session_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        for h in handles {
            let _ = h.join();
        }
    }
}

fn prepare_unix_socket_path(path: &Path) -> Result<(), PagerError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(PagerError::Io(e)),
    }
}

fn push_session_handle(threads: &Mutex<Vec<JoinHandle<()>>>, handle: JoinHandle<()>) {
    let mut guard = threads.lock().unwrap_or_else(|e| e.into_inner());
    // Reap completed session threads so long-lived daemons never leak JoinHandles.
    let mut i = 0;
    while i < guard.len() {
        if guard[i].is_finished() {
            let finished = guard.swap_remove(i);
            let _ = finished.join();
        } else {
            i += 1;
        }
    }
    guard.push(handle);
}

fn accept_unix_loop(
    listener: UnixListener,
    shared: Arc<DaemonShared>,
    sessions: Arc<Mutex<Vec<JoinHandle<()>>>>,
) {
    if shared.shutdown.load(Ordering::Acquire) {
        return;
    }
    for incoming in listener.incoming() {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        let Ok(stream) = incoming else {
            if shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            continue;
        };
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }

        let conn_shared = Arc::clone(&shared);
        if let Ok(handle) = thread::Builder::new()
            .name("pager-unix-sess".into())
            .spawn(move || {
                let _ = stream.set_read_timeout(Some(HANDSHAKE_SOCK_TIMEOUT));
                let _ = stream.set_write_timeout(Some(HANDSHAKE_SOCK_TIMEOUT));
                let Ok(endpoint) =
                    RingPair::attach_from_peer(&stream, SpinPolicy::Iters(DEFAULT_SPIN_ITERS))
                else {
                    return;
                };
                // Clear socket timeout once RingPair is attached so blocking SCM_RIGHTS works cleanly.
                let _ = stream.set_read_timeout(None);
                let _ = stream.set_write_timeout(None);
                serve_session(conn_shared, None, endpoint);
            })
        {
            push_session_handle(&sessions, handle);
        }
    }
}

/// Counts one acknowledged session until its dispatch loop returns or unwinds.
struct SessionGuard<'a> {
    shared: &'a DaemonShared,
    job_id: JobId,
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        let shared = self.shared;
        if shared.shutdown.load(Ordering::Acquire) {
            return;
        }
        let mut active = shared
            .active_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match active.get_mut(&self.job_id) {
            Some(count) if *count > 1 => {
                *count -= 1;
                return;
            }
            _ => active.remove(&self.job_id),
        };

        shared.peers.release_for_job(self.job_id);
        // A registered sandbox may still hold descriptors, so keep its charge until unregister.
        if shared.lookup_sandbox(self.job_id).is_ok() {
            shared.cache.release_all_pins(self.job_id);
        } else {
            shared.cache.release_job(self.job_id);
        }
    }
}

fn serve_session(
    shared: Arc<DaemonShared>,
    bound_job_id: Option<JobId>,
    mut endpoint: RingEndpoint,
) {
    let mut rx_buf = Vec::with_capacity(4096);

    // Phase 1: Receive and validate `Hello` handshake (version negotiation + identity check).
    let (job_id, negotiated_version) = loop {
        if shared.shutdown.load(Ordering::Acquire) {
            endpoint.close();
            return;
        }
        rx_buf.clear();
        match endpoint.recv_blocking(&mut rx_buf, Some(SESSION_POLL_INTERVAL)) {
            Ok(_) => {}
            Err(RingError::TimedOut) => continue,
            Err(_) => {
                endpoint.close();
                return;
            }
        }

        let frame = match decode_request(&rx_buf) {
            Ok(f) => f,
            Err(err) => {
                let _ = send_error_response(&mut endpoint, MIN_PAGER_PROTO_VERSION, 0, &err);
                endpoint.close();
                return;
            }
        };

        let PagerRequest::Hello {
            min_version,
            max_version,
            job_id: claimed_job_id,
        } = frame.request
        else {
            let err = PagerError::Protocol("first request on pager session must be Hello".into());
            let _ = send_error_response(&mut endpoint, frame.version, frame.req_id, &err);
            endpoint.close();
            return;
        };

        // Never trust a warden claiming a different job_id than a worker-bound session!
        if let Some(expected) = bound_job_id
            && claimed_job_id != expected
        {
            let err = PagerError::Unauthorized(format!(
                "session bound to {expected:?}, rejected claimed job {claimed_job_id:?}"
            ));
            let _ = send_error_response(&mut endpoint, frame.version, frame.req_id, &err);
            endpoint.close();
            return;
        }

        let reg = match shared.lookup_sandbox(claimed_job_id) {
            Ok(r) => r,
            Err(err) => {
                let _ = send_error_response(&mut endpoint, frame.version, frame.req_id, &err);
                endpoint.close();
                return;
            }
        };

        // Enforce kernel-authenticated `SO_PEERCRED` when configured by the worker.
        if reg.expected_peer_uid.is_some() || reg.expected_peer_pid.is_some() {
            match endpoint.peer_cred() {
                Ok(cred) => {
                    if let Some(uid) = reg.expected_peer_uid
                        && cred.uid != uid
                    {
                        let err = PagerError::Unauthorized(format!(
                            "SO_PEERCRED uid mismatch: expected {uid}, got {}",
                            cred.uid
                        ));
                        let _ =
                            send_error_response(&mut endpoint, frame.version, frame.req_id, &err);
                        endpoint.close();
                        return;
                    }
                    if let Some(pid) = reg.expected_peer_pid
                        && cred.pid != pid
                    {
                        let err = PagerError::Unauthorized(format!(
                            "SO_PEERCRED pid mismatch: expected {pid}, got {}",
                            cred.pid
                        ));
                        let _ =
                            send_error_response(&mut endpoint, frame.version, frame.req_id, &err);
                        endpoint.close();
                        return;
                    }
                }
                Err(err) => {
                    let perr = PagerError::from(err);
                    let _ = send_error_response(&mut endpoint, frame.version, frame.req_id, &perr);
                    endpoint.close();
                    return;
                }
            }
        }

        let negotiated = match negotiate_version(min_version, max_version) {
            Ok(v) => v,
            Err(err) => {
                let _ = send_error_response(&mut endpoint, frame.version, frame.req_id, &err);
                endpoint.close();
                return;
            }
        };

        if send_response(
            &mut endpoint,
            negotiated,
            frame.req_id,
            &PagerResponse::HelloAck {
                negotiated_version: negotiated,
            },
            None,
        )
        .is_err()
        {
            endpoint.close();
            return;
        }

        break (claimed_job_id, negotiated);
    };

    *shared
        .active_sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(job_id)
        .or_default() += 1;
    let _session = SessionGuard {
        shared: &shared,
        job_id,
    };

    // Phase 2: Main request/response dispatch loop.
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        rx_buf.clear();
        match endpoint.recv_blocking(&mut rx_buf, Some(SESSION_POLL_INTERVAL)) {
            Ok(_) => {}
            Err(RingError::TimedOut) => continue,
            Err(_) => break,
        }

        let frame = match decode_request(&rx_buf) {
            Ok(f) => f,
            Err(err) => {
                let _ = send_error_response(&mut endpoint, negotiated_version, 0, &err);
                break;
            }
        };

        if frame.version != negotiated_version {
            let err = PagerError::UnsupportedVersion {
                found: frame.version,
                min: negotiated_version,
                max: negotiated_version,
            };
            let _ = send_error_response(&mut endpoint, negotiated_version, frame.req_id, &err);
            break;
        }

        let attached_fd = if frame.request.expected_fd_count() > 0 {
            match endpoint.recv_all_fds(8, 1) {
                Ok((tag, mut fds))
                    if tag.as_slice() == frame.req_id.to_le_bytes() && fds.len() == 1 =>
                {
                    fds.pop()
                }
                _ => {
                    let err = PagerError::Protocol(
                        "missing or mismatched SCM_RIGHTS fd for request".into(),
                    );
                    let _ =
                        send_error_response(&mut endpoint, negotiated_version, frame.req_id, &err);
                    break;
                }
            }
        } else {
            None
        };

        let result = dispatch_request(&shared, job_id, frame.request, attached_fd);
        let send_res = match result {
            Ok((resp, out_fd)) => send_response(
                &mut endpoint,
                negotiated_version,
                frame.req_id,
                &resp,
                out_fd,
            ),
            Err(err) => send_error_response(&mut endpoint, negotiated_version, frame.req_id, &err),
        };
        if send_res.is_err() {
            break;
        }
    }

    endpoint.close();
}

fn dispatch_request(
    shared: &DaemonShared,
    job_id: JobId,
    req: PagerRequest,
    attached_fd: Option<OwnedFd>,
) -> Result<(PagerResponse, Option<OwnedFd>), PagerError> {
    // Re-check worker registration on every request so `unregister_sandbox` revokes access immediately.
    let reg = shared.lookup_sandbox(job_id)?;

    match req {
        PagerRequest::Hello { .. } => Err(PagerError::Protocol(
            "unexpected duplicate Hello request on established session".into(),
        )),
        PagerRequest::ResolveBlob {
            blob_id,
            offset,
            len,
        } => {
            let resolved = shared.cache.resolve(job_id, blob_id, offset, len)?;
            shared.record_fault_if_active(job_id, blob_id, offset, len);
            let fd = OwnedFd::from(resolved.file);
            Ok((
                PagerResponse::Resolved {
                    present_offset: resolved.present_offset,
                    present_len: resolved.present_len,
                    total_len: resolved.total_len,
                },
                Some(fd),
            ))
        }
        PagerRequest::QueryBlobPresence {
            blob_id,
            offset,
            len,
        } => match shared.cache.query_present(job_id, blob_id, offset, len)? {
            Some(resolved) => {
                let fd = OwnedFd::from(resolved.file);
                Ok((
                    PagerResponse::Resolved {
                        present_offset: resolved.present_offset,
                        present_len: resolved.present_len,
                        total_len: resolved.total_len,
                    },
                    Some(fd),
                ))
            }
            None => Ok((PagerResponse::NotPresent, None)),
        },
        PagerRequest::ResolveExternal {
            grant_id,
            key,
            pin,
            offset,
            len,
        } => {
            let resolved = shared
                .external
                .resolve(&reg, grant_id, &key, &pin, offset, len)?;
            let fd = OwnedFd::from(resolved.file);
            Ok((
                PagerResponse::Resolved {
                    present_offset: resolved.present_offset,
                    present_len: resolved.present_len,
                    total_len: resolved.total_len,
                },
                Some(fd),
            ))
        }
        PagerRequest::UnpinBlob { blob_id } => {
            shared.cache.unpin_blob(job_id, blob_id);
            Ok((PagerResponse::Ok, None))
        }
        PagerRequest::RedeclarePins { blobs } => {
            shared.cache.redeclare_pins(job_id, &blobs);
            Ok((PagerResponse::Ok, None))
        }
        PagerRequest::Prefetch { targets } => {
            shared.prefetch_pool.enqueue(targets);
            Ok((PagerResponse::Ok, None))
        }
        PagerRequest::PutMemfd { class, offset, len } => {
            let fd = attached_fd.ok_or_else(|| {
                PagerError::Protocol("PutMemfd missing attached memfd descriptor".into())
            })?;
            let (blob_id, meta) = shared.uploader.put_memfd_fd(class, fd, offset, len)?;
            Ok((PagerResponse::PutComplete { blob_id, meta }, None))
        }
        PagerRequest::PeerServe {
            transfer_key,
            total_len,
        } => {
            let fd = attached_fd.ok_or_else(|| {
                PagerError::Protocol("PeerServe missing attached memfd descriptor".into())
            })?;
            shared
                .peers
                .serve(job_id, reg.tenant_id, transfer_key, fd, total_len)?;
            Ok((PagerResponse::Ok, None))
        }
        PagerRequest::PeerPull {
            transfer_key,
            src_offset,
            dst_offset,
            len,
        } => {
            let fd = attached_fd.ok_or_else(|| {
                PagerError::Protocol(
                    "PeerPull missing attached destination memfd descriptor".into(),
                )
            })?;
            shared.peers.pull(
                reg.tenant_id,
                &transfer_key,
                src_offset,
                fd,
                dst_offset,
                len,
            )?;
            Ok((PagerResponse::Ok, None))
        }
        PagerRequest::PeerRelease { transfer_key } => {
            shared.peers.release(reg.tenant_id, &transfer_key)?;
            Ok((PagerResponse::Ok, None))
        }
        PagerRequest::VolumeRelay {
            volume_id,
            seq,
            payload,
        } => {
            let guard = shared.relay.read().unwrap_or_else(|e| e.into_inner());
            let relay = guard.as_ref().ok_or_else(|| {
                PagerError::InvalidRequest("volume relay backend is not configured".into())
            })?;
            let reply = relay.forward_authorized(&reg, volume_id, seq, &payload)?;
            Ok((PagerResponse::VolumeRelayReply { payload: reply }, None))
        }
    }
}

fn send_response(
    endpoint: &mut RingEndpoint,
    version: u16,
    req_id: u64,
    resp: &PagerResponse,
    out_fd: Option<OwnedFd>,
) -> Result<(), PagerError> {
    let encoded = encode_response(version, req_id, resp)?;
    if let Some(fd) = out_fd {
        endpoint.send_all_fds(&req_id.to_le_bytes(), &[fd.as_fd()])?;
    }
    endpoint.send_blocking(&encoded, Some(Duration::from_secs(10)))?;
    Ok(())
}

fn send_error_response(
    endpoint: &mut RingEndpoint,
    version: u16,
    req_id: u64,
    err: &PagerError,
) -> Result<(), PagerError> {
    let (code, message) = err.to_wire();
    send_response(
        endpoint,
        version,
        req_id,
        &PagerResponse::Error { code, message },
        None,
    )
}

/// CLI / worker-personality entry point (`rvisor-worker --personality pager` and
/// `rvisor-worker-pager` binary).
pub fn run_pager_main(args: &[String]) -> Result<(), PagerError> {
    let mut cache_dir: Option<PathBuf> = None;
    let mut socket_path: Option<PathBuf> = None;
    let mut admin_socket_path: Option<PathBuf> = None;
    let mut hold_sandbox_socket = false;
    let mut addr_file: Option<PathBuf> = None;
    let mut peer_listen: Option<SocketAddr> = None;
    let mut peer_addr_file: Option<PathBuf> = None;
    let mut store_dir: Option<PathBuf> = None;
    let mut volume_addrs: Vec<String> = Vec::new();
    let mut tls_cert: Option<PathBuf> = None;
    let mut tls_key: Option<PathBuf> = None;
    let mut tls_trust_bundle: Option<PathBuf> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut tls_volume_cluster: Option<String> = None;
    let mut tls_volume_server_name: Option<String> = None;
    let mut tls_reload_interval_ms: Option<u64> = None;
    let mut s3_endpoint: Option<String> = None;
    let mut s3_bucket: Option<String> = None;
    let mut s3_region: String = "us-east-1".into();
    let mut s3_credentials_file: Option<PathBuf> = None;
    let mut max_cache_bytes: u64 = 256 * 1024 * 1024;
    let mut max_job_bytes: Option<u64> = None;
    let mut max_tenant_bytes: Option<u64> = None;
    let mut accounting_mode = CacheAccountingMode::FullBlob;
    let mut max_ext_cache_bytes: Option<u64> = None;
    let mut max_ext_tenant_bytes: Option<u64> = None;
    let mut fetch_unit_bytes: usize = DEFAULT_FILL_UNIT;
    let mut verify_mode = VerifyMode::Eager;
    let mut freshness_window_f_ms: u64 = DEFAULT_FRESHNESS_WINDOW_F_MS;
    let mut exit_after_ms: Option<u64> = None;
    let mut exit_on_stdin_eof = false;

    let mut i = 0;
    while i < args.len() {
        let raw = &args[i];
        let (flag, inline_val) = match raw.split_once('=') {
            Some((k, v)) if k.starts_with("--") => (k, Some(v)),
            _ => (raw.as_str(), None),
        };
        let mut next_val = || -> Result<String, PagerError> {
            if let Some(v) = inline_val {
                return Ok(v.to_owned());
            }
            next_arg(args, &mut i, flag)
        };
        let reject_inline = |flag_name: &str| -> Result<(), PagerError> {
            if inline_val.is_some() {
                return Err(PagerError::InvalidConfig(format!(
                    "flag {flag_name} does not take a value"
                )));
            }
            Ok(())
        };

        match flag {
            "-h" | "--help" => {
                reject_inline(flag)?;
                println!(
                    "rvisor-worker-pager ({BINARY_VERSION_TAG})\n\n\
                     USAGE:\n  \
                     rvisor-worker-pager --cache-dir <PATH> [--socket <PATH>] [--admin-socket <PATH>] [--hold-sandbox-socket] [--addr-file <PATH>]\n                      \
                     [--peer-listen <HOST:PORT>] [--peer-addr-file <PATH>]\n                      \
                     [--blob-dir <PATH> | --store-dir <PATH>] [--volume-addr <HOST:PORT[,...]|unix:///PATH>]...\n                      \
                     [--tls-cert <PEM> --tls-key <PEM> --tls-trust-bundle <PEM> --tls-trust-domain <DOM> --tls-region <REG>\n                       \
                     [--tls-volume-cluster <CLUSTER>] [--tls-volume-server-name <SNI>] [--tls-reload-interval-ms <MS>]]\n                      \
                     [--s3-endpoint <URL> --s3-bucket <NAME> [--s3-region <REG>] [--s3-credentials-file <PATH>]]\n                      \
                     [--max-cache-bytes <N>] [--max-job-bytes <N>] [--max-tenant-bytes <N>] [--sparse-accounting]\n                      \
                     [--max-ext-cache-bytes <N>] [--max-ext-tenant-bytes <N>]\n                      \
                     [--fetch-unit-bytes <N>] [--verify-mode <eager|lazy|skip-trusted>]\n                      \
                     [--freshness-window-ms <N>] [--exit-after-ms <N>] [--exit-on-stdin-eof]\n                      \
                     [-V | --version] [-h | --help]\n\n\
                     --hold-sandbox-socket   bind --admin-socket first and defer binding --socket (and writing --addr-file /\n                                             printing listening=...) until the worker sends admin READY (requires --socket and --admin-socket).\n\
                     --s3-credentials-file <PATH>\n                                             file containing KEY=VALUE S3 credentials (AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY);\n                                             when omitted, credentials are read from the AWS_ACCESS_KEY_ID / AWS_SECRET_ACCESS_KEY env vars.\n\
                     --max-job-bytes <N>     bytes of cache files one job may be handed over its whole life\n\
                                             (default: --max-cache-bytes). Each distinct file costs its blob's full length rounded\n\
                                             up to 256 KiB units, plus 8 KiB per file; nothing is refunded until the job is unregistered,\n\
                                             and a resolve past the bound fails.\n\
                     --max-tenant-bytes <N>  per-tenant byte budget across active jobs of a tenant (default: unlimited).\n\
                                             Shared (BlobId, generation) files across jobs of the same tenant are charged once.\n\
                     --sparse-accounting     charge per-job and per-tenant budgets by materialized fetch units instead of full blob size.\n\
                     --tls-reload-interval-ms <MS>\n                                             on-disk SVID PEM hot-reload poll interval in ms (default: 5000, 0 disables;\n                                             on Unix, SIGHUP always triggers an immediate SVID PEM hot-reload when --tls-* is set).",
                );
                return Ok(());
            }
            "-V" | "--version" => {
                reject_inline(flag)?;
                println!("rvisor-worker-pager {BINARY_VERSION_TAG}");
                return Ok(());
            }
            "--cache-dir" => {
                cache_dir = Some(PathBuf::from(next_val()?));
            }
            "--socket" => {
                socket_path = Some(PathBuf::from(next_val()?));
            }
            "--admin-socket" => {
                admin_socket_path = Some(PathBuf::from(next_val()?));
            }
            "--hold-sandbox-socket" => {
                reject_inline(flag)?;
                hold_sandbox_socket = true;
            }
            "--addr-file" => {
                addr_file = Some(PathBuf::from(next_val()?));
            }
            "--peer-listen" => {
                let raw = next_val()?;
                let parsed: SocketAddr = raw.parse().map_err(|e| {
                    PagerError::InvalidConfig(format!(
                        "invalid --peer-listen {raw:?} (expected <ip>:<port>): {e}"
                    ))
                })?;
                peer_listen = Some(parsed);
            }
            "--peer-addr-file" => {
                peer_addr_file = Some(PathBuf::from(next_val()?));
            }
            "--store-dir" | "--blob-dir" => {
                store_dir = Some(PathBuf::from(next_val()?));
            }
            "--volume-addr" => {
                volume_addrs.push(next_val()?);
            }
            "--tls-cert" => {
                tls_cert = Some(PathBuf::from(next_val()?));
            }
            "--tls-key" => {
                tls_key = Some(PathBuf::from(next_val()?));
            }
            "--tls-trust-bundle" => {
                tls_trust_bundle = Some(PathBuf::from(next_val()?));
            }
            "--tls-trust-domain" => {
                tls_trust_domain = Some(next_val()?);
            }
            "--tls-region" => {
                tls_region = Some(next_val()?);
            }
            "--tls-volume-cluster" => {
                tls_volume_cluster = Some(next_val()?);
            }
            "--tls-volume-server-name" => {
                tls_volume_server_name = Some(next_val()?);
            }
            "--tls-reload-interval-ms" => {
                let raw = next_val()?;
                tls_reload_interval_ms = Some(raw.parse().map_err(|e| {
                    PagerError::InvalidConfig(format!(
                        "invalid --tls-reload-interval-ms {raw:?}: {e}"
                    ))
                })?);
            }
            "--s3-endpoint" => {
                s3_endpoint = Some(next_val()?);
            }
            "--s3-bucket" => {
                s3_bucket = Some(next_val()?);
            }
            "--s3-region" => {
                s3_region = next_val()?;
            }
            "--s3-credentials-file" => {
                s3_credentials_file = Some(PathBuf::from(next_val()?));
            }
            "--max-cache-bytes" => {
                let raw = next_val()?;
                max_cache_bytes = raw.parse().map_err(|e| {
                    PagerError::InvalidConfig(format!("invalid --max-cache-bytes {raw:?}: {e}"))
                })?;
            }
            "--max-job-bytes" => {
                let raw = next_val()?;
                max_job_bytes = Some(raw.parse().map_err(|e| {
                    PagerError::InvalidConfig(format!("invalid --max-job-bytes {raw:?}: {e}"))
                })?);
            }
            "--max-tenant-bytes" => {
                let raw = next_val()?;
                max_tenant_bytes = Some(raw.parse().map_err(|e| {
                    PagerError::InvalidConfig(format!("invalid --max-tenant-bytes {raw:?}: {e}"))
                })?);
            }
            "--sparse-accounting" => {
                reject_inline(flag)?;
                accounting_mode = CacheAccountingMode::PresentUnits;
            }
            "--max-ext-cache-bytes" => {
                let raw = next_val()?;
                max_ext_cache_bytes = Some(raw.parse().map_err(|e| {
                    PagerError::InvalidConfig(format!("invalid --max-ext-cache-bytes {raw:?}: {e}"))
                })?);
            }
            "--max-ext-tenant-bytes" => {
                let raw = next_val()?;
                max_ext_tenant_bytes = Some(raw.parse().map_err(|e| {
                    PagerError::InvalidConfig(format!(
                        "invalid --max-ext-tenant-bytes {raw:?}: {e}"
                    ))
                })?);
            }
            "--fetch-unit-bytes" => {
                let raw = next_val()?;
                fetch_unit_bytes = raw.parse().map_err(|e| {
                    PagerError::InvalidConfig(format!("invalid --fetch-unit-bytes {raw:?}: {e}"))
                })?;
            }
            "--verify-mode" => {
                let raw = next_val()?;
                verify_mode = match raw.as_str() {
                    "eager" => VerifyMode::Eager,
                    "lazy" => VerifyMode::Lazy,
                    "skip-trusted" => VerifyMode::SkipTrusted,
                    other => {
                        return Err(PagerError::InvalidConfig(format!(
                            "invalid --verify-mode {other:?}: expected eager, lazy, or skip-trusted"
                        )));
                    }
                };
            }
            "--freshness-window-ms" => {
                let raw = next_val()?;
                freshness_window_f_ms = raw.parse().map_err(|e| {
                    PagerError::InvalidConfig(format!("invalid --freshness-window-ms {raw:?}: {e}"))
                })?;
            }
            "--exit-after-ms" => {
                let raw = next_val()?;
                exit_after_ms = Some(raw.parse().map_err(|e| {
                    PagerError::InvalidConfig(format!("invalid --exit-after-ms {raw:?}: {e}"))
                })?);
            }
            "--exit-on-stdin-eof" => {
                reject_inline(flag)?;
                exit_on_stdin_eof = true;
            }
            other => {
                return Err(PagerError::InvalidConfig(format!(
                    "unknown CLI argument: {other:?} (try --help)"
                )));
            }
        }
        i += 1;
    }

    let cache_dir = cache_dir.ok_or_else(|| {
        PagerError::InvalidConfig("missing required --cache-dir <PATH> argument".into())
    })?;
    if hold_sandbox_socket && admin_socket_path.is_none() {
        return Err(PagerError::InvalidConfig(
            "--hold-sandbox-socket requires --admin-socket <PATH>".into(),
        ));
    }
    if hold_sandbox_socket && socket_path.is_none() {
        return Err(PagerError::InvalidConfig(
            "--hold-sandbox-socket requires --socket <PATH>".into(),
        ));
    }
    if socket_path.is_none()
        && let Some(addr_path) = &addr_file
    {
        return Err(PagerError::InvalidConfig(format!(
            "--addr-file {} requires --socket <PATH>",
            addr_path.display()
        )));
    }
    if peer_listen.is_none()
        && let Some(peer_addr_path) = &peer_addr_file
    {
        return Err(PagerError::InvalidConfig(format!(
            "--peer-addr-file {} requires --peer-listen <HOST:PORT>",
            peer_addr_path.display()
        )));
    }
    let any_tls_flag = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some()
        || tls_volume_cluster.is_some()
        || tls_volume_server_name.is_some()
        || tls_reload_interval_ms.is_some();
    #[cfg(unix)]
    let mut _svid_sighup_reloader = None;
    let (volume_tls, peer_server_tls, _svid_reloader) = if any_tls_flag {
        let cert_path = tls_cert.ok_or_else(|| {
            PagerError::InvalidConfig(
                "TLS enabled: --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, and --tls-region must all be provided".into(),
            )
        })?;
        let key_path = tls_key.ok_or_else(|| {
            PagerError::InvalidConfig(
                "TLS enabled: --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, and --tls-region must all be provided".into(),
            )
        })?;
        let trust_bundle_path = tls_trust_bundle.ok_or_else(|| {
            PagerError::InvalidConfig(
                "TLS enabled: --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, and --tls-region must all be provided".into(),
            )
        })?;
        let trust_domain = tls_trust_domain.ok_or_else(|| {
            PagerError::InvalidConfig(
                "TLS enabled: --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, and --tls-region must all be provided".into(),
            )
        })?;
        let region = tls_region.ok_or_else(|| {
            PagerError::InvalidConfig(
                "TLS enabled: --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, and --tls-region must all be provided".into(),
            )
        })?;
        let sni = parse_server_name(
            tls_volume_server_name
                .as_deref()
                .unwrap_or(DEFAULT_VOLUME_TLS_SERVER_NAME),
        )?;
        let material =
            load_svid_from_pem_files(&cert_path, &key_path, &trust_bundle_path, &trust_domain)?;
        let reload_ms = tls_reload_interval_ms.unwrap_or(DEFAULT_SVID_RELOAD_INTERVAL_MS);
        let reloader = if reload_ms > 0 {
            Some(material.spawn_pem_reloader(
                cert_path.clone(),
                key_path.clone(),
                trust_bundle_path.clone(),
                Duration::from_millis(reload_ms),
            )?)
        } else {
            None
        };
        #[cfg(unix)]
        {
            _svid_sighup_reloader =
                Some(material.spawn_sighup_reloader(cert_path, key_path, trust_bundle_path)?);
        }
        let client_cfg = build_volume_relay_client_tls(
            Arc::clone(&material.resolver),
            material.trust_bundle.clone(),
            trust_domain.clone(),
            region.clone(),
            tls_volume_cluster,
        )?;
        let peer_srv_cfg = if peer_listen.is_some() {
            let (srv_cfg, _) = build_peer_stream_mtls_configs(
                material.resolver,
                material.trust_bundle,
                trust_domain,
                region,
            )?;
            Some(srv_cfg)
        } else {
            None
        };
        (Some((sni, client_cfg)), peer_srv_cfg, reloader)
    } else {
        (None, None, None)
    };

    let volume_backend = if volume_addrs.is_empty() {
        None
    } else {
        let mut backend = SocketVolumeRelayBackend::parse_list(&volume_addrs)?;
        if let Some((sni, client_cfg)) = volume_tls {
            backend = backend.with_tls_config(sni, client_cfg)?;
        }
        Some(Arc::new(backend))
    };

    let store: Arc<dyn PagerBlobStore> = match (store_dir, s3_endpoint, s3_bucket) {
        (Some(dir), Some(ep), Some(bucket)) => {
            let (s3_access_key, s3_secret_key) =
                load_s3_credentials(s3_credentials_file.as_deref())?;
            let local = Arc::new(LocalDirStore::open(dir)?);
            let s3_cfg = S3Config::new(ep, s3_region, bucket, s3_access_key, s3_secret_key);
            let s3 = Arc::new(S3Store::new(s3_cfg)?);
            let tiered = TieredStore::new(vec![
                Tier::cache("local-dir", local),
                Tier::durable("s3", s3),
            ])?;
            Arc::new(tiered)
        }
        (None, Some(ep), Some(bucket)) => {
            let (s3_access_key, s3_secret_key) =
                load_s3_credentials(s3_credentials_file.as_deref())?;
            let s3_cfg = S3Config::new(ep, s3_region, bucket, s3_access_key, s3_secret_key);
            Arc::new(S3Store::new(s3_cfg)?)
        }
        (_, Some(_), None) | (_, None, Some(_)) => {
            return Err(PagerError::InvalidConfig(
                "--s3-endpoint and --s3-bucket must be specified together".into(),
            ));
        }
        (Some(dir), None, None) => {
            if s3_credentials_file.is_some() {
                return Err(PagerError::InvalidConfig(
                    "--s3-credentials-file requires --s3-endpoint and --s3-bucket".into(),
                ));
            }
            Arc::new(LocalDirStore::open(dir)?)
        }
        (None, None, None) => {
            if s3_credentials_file.is_some() {
                return Err(PagerError::InvalidConfig(
                    "--s3-credentials-file requires --s3-endpoint and --s3-bucket".into(),
                ));
            }
            Arc::new(LocalDirStore::open(cache_dir.join("store"))?)
        }
    };

    let mut cfg = PagerConfig::new(cache_dir);
    cfg.max_cache_bytes = max_cache_bytes;
    cfg.max_job_bytes = max_job_bytes;
    cfg.max_tenant_bytes = max_tenant_bytes;
    cfg.accounting_mode = accounting_mode;
    cfg.max_ext_cache_bytes = max_ext_cache_bytes;
    cfg.max_ext_tenant_bytes = max_ext_tenant_bytes;
    cfg.fetch_unit_bytes = fetch_unit_bytes;
    cfg.verify_mode = verify_mode;
    cfg.freshness_window_f_ms = freshness_window_f_ms;

    let daemon = PagerDaemon::new(cfg, store)?;
    if let Some(backend) = volume_backend {
        daemon.set_volume_relay(backend);
    }
    if hold_sandbox_socket && let Some(sock) = socket_path.take() {
        daemon.hold_unix(sock, addr_file.clone())?;
    }
    if let Some(admin_sock) = admin_socket_path {
        daemon.bind_admin_unix(admin_sock)?;
    }
    if let Some(sock) = socket_path {
        let bound = daemon.bind_unix(sock)?;
        if let Some(addr_path) = &addr_file {
            write_addr_file(addr_path, &bound.display().to_string())?;
        }
        println!("listening={}", bound.display());
        let _ = std::io::stdout().flush();
    }
    let peer_server = if let Some(peer_addr) = peer_listen {
        let mut peer_cfg = PeerStreamConfig::default();
        if let Some(tls_cfg) = peer_server_tls {
            peer_cfg = peer_cfg.with_tls_config(tls_cfg);
        }
        let srv = PeerStreamServer::bind_with_config(peer_addr, daemon.peers_arc(), peer_cfg)?;
        let bound = srv.local_addr();
        if let Some(peer_addr_path) = &peer_addr_file {
            write_addr_file(peer_addr_path, &bound.to_string())?;
        }
        println!("peer_listening={bound}");
        let _ = std::io::stdout().flush();
        Some(srv)
    } else {
        None
    };

    let sig_stop = Arc::new(AtomicBool::new(false));
    #[cfg(unix)]
    let signal_ids = {
        let mut ids = Vec::with_capacity(2);
        for sig in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
            if let Ok(id) = signal_hook::flag::register(sig, Arc::clone(&sig_stop)) {
                ids.push(id);
            }
        }
        ids
    };

    if exit_on_stdin_eof {
        let stop = Arc::clone(&sig_stop);
        let _ = thread::Builder::new()
            .name("pager-stdin-eof".into())
            .spawn(move || {
                let mut buf = [0u8; 16];
                let stdin = std::io::stdin();
                loop {
                    match stdin.lock().read(&mut buf) {
                        Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                }
                stop.store(true, Ordering::Release);
            });
    }

    if let Some(ms) = exit_after_ms {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline
            && !sig_stop.load(Ordering::Acquire)
            && !daemon.shared.shutdown.load(Ordering::Acquire)
        {
            let remaining = deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    } else {
        // Stay alive until SIGTERM/SIGINT, stdin EOF (when enabled), or supervisor shutdown.
        while !sig_stop.load(Ordering::Acquire) && !daemon.shared.shutdown.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[cfg(unix)]
    for id in signal_ids {
        signal_hook::low_level::unregister(id);
    }

    drop(peer_server);
    daemon.shutdown();
    Ok(())
}

fn load_s3_credentials(path: Option<&Path>) -> Result<(String, String), PagerError> {
    if let Some(file_path) = path {
        let contents = fs::read_to_string(file_path).map_err(|e| {
            PagerError::InvalidConfig(format!(
                "failed to read --s3-credentials-file {}: {e}",
                file_path.display()
            ))
        })?;
        return parse_s3_credentials_file(&contents, file_path);
    }
    let access_key = std::env::var("AWS_ACCESS_KEY_ID").unwrap_or_default();
    let secret_key = std::env::var("AWS_SECRET_ACCESS_KEY").unwrap_or_default();
    Ok((access_key, secret_key))
}

fn parse_s3_credentials_file(contents: &str, path: &Path) -> Result<(String, String), PagerError> {
    let mut access_key: Option<String> = None;
    let mut secret_key: Option<String> = None;
    for (line_no, raw_line) in contents.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(PagerError::InvalidConfig(format!(
                "malformed line {} in --s3-credentials-file {} (expected KEY=VALUE)",
                line_no + 1,
                path.display()
            )));
        };
        let key = k.trim();
        let val = v.trim().to_owned();
        match key {
            "AWS_ACCESS_KEY_ID" | "access_key_id" | "s3_access_key" => access_key = Some(val),
            "AWS_SECRET_ACCESS_KEY" | "secret_access_key" | "s3_secret_key" => {
                secret_key = Some(val)
            }
            other => {
                return Err(PagerError::InvalidConfig(format!(
                    "unknown key {other:?} on line {} in --s3-credentials-file {}",
                    line_no + 1,
                    path.display()
                )));
            }
        }
    }
    let ak = access_key.filter(|s| !s.is_empty()).ok_or_else(|| {
        PagerError::InvalidConfig(format!(
            "missing or empty AWS_ACCESS_KEY_ID in --s3-credentials-file {}",
            path.display()
        ))
    })?;
    let sk = secret_key.filter(|s| !s.is_empty()).ok_or_else(|| {
        PagerError::InvalidConfig(format!(
            "missing or empty AWS_SECRET_ACCESS_KEY in --s3-credentials-file {}",
            path.display()
        ))
    })?;
    Ok((ak, sk))
}

fn write_addr_file(path: &Path, value: &str) -> Result<(), PagerError> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let pid = std::process::id();
    let (mut file, tmp) = loop {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = dir.join(format!(".pager-addr.tmp-{pid}-{n}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(f) => break (f, candidate),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(PagerError::Io(e)),
        }
    };
    let write_res = (|| -> Result<(), PagerError> {
        writeln!(file, "{value}")?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

const ADMIN_IDLE_POLL: Duration = Duration::from_millis(50);
const ADMIN_IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ADMIN_LINE_BYTES: usize = 16 * 1024;
const MAX_CONCURRENT_ADMIN_CLIENTS: usize = 32;

fn accept_admin_loop(listener: UnixListener, shared: Arc<DaemonShared>) {
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    while !shared.shutdown.load(Ordering::Acquire) {
        workers.retain(|h| !h.is_finished());
        match listener.accept() {
            Ok((stream, _)) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                if workers.len() >= MAX_CONCURRENT_ADMIN_CLIENTS {
                    let mut s = stream;
                    let _ = writeln!(s, "ERR too many concurrent admin clients");
                    let _ = s.flush();
                    continue;
                }
                let shared_conn = Arc::clone(&shared);
                if let Ok(h) = thread::Builder::new()
                    .name("pager-admin-conn".into())
                    .spawn(move || handle_admin_connection(stream, &shared_conn))
                {
                    workers.push(h);
                }
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        }
    }
    for h in workers {
        let _ = h.join();
    }
}

enum AdminLineRead {
    Line(String),
    Eof,
    TooLong,
    Error,
}

fn read_bounded_admin_line(stream: &mut UnixStream, shared: &DaemonShared) -> AdminLineRead {
    let mut buf = Vec::with_capacity(128);

    // Wait for the first byte with short poll intervals so persistent idle clients stay
    // connected indefinitely and `PagerDaemon::shutdown()` wakes and joins promptly.
    let mut first = [0u8; 1];
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return AdminLineRead::Eof;
        }
        let _ = stream.set_read_timeout(Some(ADMIN_IDLE_POLL));
        match stream.read(&mut first) {
            Ok(0) => return AdminLineRead::Eof,
            Ok(_) => {
                if first[0] == b'\n' {
                    return AdminLineRead::Line(String::new());
                }
                buf.push(first[0]);
                break;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => return AdminLineRead::Error,
        }
    }

    // Once a line has begun, require its terminating `\n` within `ADMIN_IO_TIMEOUT` and
    // strictly within `MAX_ADMIN_LINE_BYTES` (never execute partial-EOF or truncated lines).
    let deadline = Instant::now() + ADMIN_IO_TIMEOUT;
    let mut byte = [0u8; 1];
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            return AdminLineRead::Eof;
        }
        let now = Instant::now();
        if now >= deadline {
            return AdminLineRead::Error;
        }
        let step = (deadline - now).min(ADMIN_IDLE_POLL);
        let _ = stream.set_read_timeout(Some(step));
        match stream.read(&mut byte) {
            Ok(0) => {
                // Premature EOF before `\n`: discard incomplete line to prevent executing
                // a truncated command against the wrong job/volume.
                return AdminLineRead::Eof;
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    return match String::from_utf8(buf) {
                        Ok(s) => AdminLineRead::Line(s),
                        Err(_) => AdminLineRead::Error,
                    };
                }
                if buf.len() >= MAX_ADMIN_LINE_BYTES {
                    return AdminLineRead::TooLong;
                }
                buf.push(byte[0]);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => return AdminLineRead::Error,
        }
    }
}

fn handle_admin_connection(mut stream: UnixStream, shared: &Arc<DaemonShared>) {
    let _ = stream.set_write_timeout(Some(ADMIN_IO_TIMEOUT));
    while !shared.shutdown.load(Ordering::Acquire) {
        match read_bounded_admin_line(&mut stream, shared) {
            AdminLineRead::Line(raw) => {
                let resp = dispatch_admin_line(raw.trim(), shared);
                if writeln!(stream, "{resp}").is_err() || stream.flush().is_err() {
                    break;
                }
            }
            AdminLineRead::TooLong => {
                let _ = writeln!(stream, "ERR line exceeds max {MAX_ADMIN_LINE_BYTES} bytes");
                let _ = stream.flush();
                break;
            }
            AdminLineRead::Eof | AdminLineRead::Error => break,
        }
    }
}

fn dispatch_admin_line(line: &str, shared: &Arc<DaemonShared>) -> String {
    let parts: Vec<&str> = line.split_whitespace().collect();
    match parts.as_slice() {
        ["PING"] => "PONG".to_owned(),
        ["READY"] => match shared.release_held_sandbox_socket() {
            Ok(()) => "OK".to_owned(),
            Err(err) => format!("ERR {err}"),
        },
        ["STATS"] => format!("OK {}", encode_stats(&shared.cache.stats())),
        [
            "REGISTER",
            shard_s,
            seq_s,
            tenant_s,
            epoch_s,
            vols_s,
            peer @ ..,
        ] => {
            let (Ok(shard), Ok(seq), Ok(tenant), Ok(epoch)) = (
                shard_s.parse::<u16>(),
                seq_s.parse::<u64>(),
                tenant_s.parse::<u64>(),
                epoch_s.parse::<u64>(),
            ) else {
                return "ERR invalid numeric argument in REGISTER".to_owned();
            };
            let mut volumes = Vec::new();
            if *vols_s != "-" {
                for v in vols_s.split(',').filter(|s| !s.is_empty()) {
                    let Ok(vid) = v.parse::<u64>() else {
                        return format!("ERR invalid volume id {v:?}");
                    };
                    volumes.push(vid);
                }
            }
            let mut reg = SandboxRegistration::new(
                JobId {
                    shard,
                    sequence: seq,
                },
                tenant,
                PlacementEpoch(epoch),
            )
            .with_volume_allowlist(volumes);
            for kv in peer {
                match kv.split_once('=') {
                    Some(("uid", v)) if let Ok(uid) = v.parse() => {
                        reg.expected_peer_uid = Some(uid)
                    }
                    Some(("pid", v)) if let Ok(pid) = v.parse() => {
                        reg.expected_peer_pid = Some(pid)
                    }
                    _ => return format!("ERR invalid REGISTER peer expectation {kv:?}"),
                }
            }
            if let Err(err) = shared.register_sandbox(reg) {
                return format!("ERR {err}");
            }
            "OK".to_owned()
        }
        ["UNREGISTER", shard_s, seq_s] => {
            let (Ok(shard), Ok(seq)) = (shard_s.parse::<u16>(), seq_s.parse::<u64>()) else {
                return "ERR invalid numeric argument in UNREGISTER".to_owned();
            };
            shared.unregister_sandbox(JobId {
                shard,
                sequence: seq,
            });
            "OK".to_owned()
        }
        ["RECORD", shard_s, seq_s] => {
            let (Ok(shard), Ok(sequence)) = (shard_s.parse::<u16>(), seq_s.parse::<u64>()) else {
                return "ERR invalid numeric argument in RECORD".to_owned();
            };
            shared
                .recorders
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(JobId { shard, sequence }, WorkingSetRecorder::new());
            "OK".to_owned()
        }
        ["SAVE", shard_s, seq_s] => {
            let (Ok(shard), Ok(sequence)) = (shard_s.parse::<u16>(), seq_s.parse::<u64>()) else {
                return "ERR invalid numeric argument in SAVE".to_owned();
            };
            let Some(rec) = shared
                .recorders
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&JobId { shard, sequence })
            else {
                return "ERR job is not recording".to_owned();
            };
            let list = rec.finish();
            match list.store_to(shared.cache.store().as_ref()) {
                Ok((id, _)) => format!("OK {} {}", hex_encode(&id.to_bytes()), list.entries.len()),
                Err(err) => format!("ERR {err}"),
            }
        }
        ["PREFETCH", id_s] => {
            let Some(id) = parse_blob_id_hex(id_s) else {
                return "ERR invalid blob id in PREFETCH".to_owned();
            };
            match WorkingSetList::load_from(shared.cache.store().as_ref(), &id) {
                Ok(list) => {
                    let n = list.entries.len();
                    shared.prefetch_pool.enqueue(list.entries);
                    format!("OK {n}")
                }
                Err(err) => format!("ERR {err}"),
            }
        }
        _ => format!("ERR unknown admin command: {line:?}"),
    }
}

/// Worker-side client for the `rvisor-worker-pager --admin-socket` control channel.
#[derive(Debug)]
pub struct PagerAdminClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl PagerAdminClient {
    /// Connect to a running `rvisor-worker-pager` process's `--admin-socket`.
    pub fn connect(path: impl AsRef<Path>) -> Result<Self, PagerError> {
        let stream = UnixStream::connect(path)?;
        let _ = stream.set_read_timeout(Some(ADMIN_IO_TIMEOUT));
        let _ = stream.set_write_timeout(Some(ADMIN_IO_TIMEOUT));
        let writer = stream.try_clone()?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
        })
    }

    fn round_trip(&mut self, cmd: &str) -> Result<String, PagerError> {
        writeln!(self.writer, "{cmd}")?;
        self.writer.flush()?;
        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            return Err(PagerError::Protocol(
                "pager admin socket closed unexpectedly".into(),
            ));
        }
        let trimmed = line.trim().to_owned();
        if let Some(msg) = trimmed.strip_prefix("ERR ") {
            return Err(PagerError::InvalidRequest(msg.to_owned()));
        }
        Ok(trimmed)
    }

    /// Ping the pager admin listener to verify readiness.
    pub fn ping(&mut self) -> Result<(), PagerError> {
        let resp = self.round_trip("PING")?;
        if resp == "PONG" {
            Ok(())
        } else {
            Err(PagerError::Protocol(format!(
                "unexpected admin PING reply: {resp:?}"
            )))
        }
    }

    /// Notify the pager that sandbox registration replay is complete so it may bind and open
    /// its sandbox socket (when started with `--hold-sandbox-socket`).
    ///
    /// Idempotent and a no-op when the sandbox socket is already open.
    pub fn ready(&mut self) -> Result<(), PagerError> {
        self.expect_ok("READY", "READY")
    }

    /// Fetch the pager's [`CacheStats`] (budget accounting, evictions, recovery counters).
    pub fn cache_stats(&mut self) -> Result<CacheStats, PagerError> {
        let resp = self.round_trip("STATS")?;
        let body = resp.strip_prefix("OK ").ok_or_else(|| {
            PagerError::Protocol(format!("unexpected admin STATS reply: {resp:?}"))
        })?;
        decode_stats(body)
    }

    /// Register `job_id` with its authoritative `(tenant_id, placement_epoch, volume_allowlist)`.
    pub fn register_sandbox(
        &mut self,
        job_id: JobId,
        tenant_id: TenantId,
        placement_epoch: PlacementEpoch,
        volume_allowlist: &[u64],
    ) -> Result<(), PagerError> {
        let cmd = register_line(job_id, tenant_id, placement_epoch, volume_allowlist);
        self.expect_ok(&cmd, "REGISTER")
    }

    /// Register `reg` (its job, tenant, epoch, volume allowlist and `SO_PEERCRED` uid / pid
    /// expectations; bucket grants cannot be sent over this socket).
    pub fn register(&mut self, reg: &SandboxRegistration) -> Result<(), PagerError> {
        if !reg.bucket_grants.is_empty() {
            return Err(PagerError::InvalidRequest(
                "bucket grants cannot be registered over the admin socket".into(),
            ));
        }
        let mut cmd = register_line(
            reg.job_id,
            reg.tenant_id,
            reg.placement_epoch,
            &reg.volume_allowlist,
        );
        if let Some(uid) = reg.expected_peer_uid {
            cmd.push_str(&format!(" uid={uid}"));
        }
        if let Some(pid) = reg.expected_peer_pid {
            cmd.push_str(&format!(" pid={pid}"));
        }
        self.expect_ok(&cmd, "REGISTER")
    }

    /// Start recording the ranges `job_id` resolves, in first-touch order.
    pub fn start_recording(&mut self, job_id: JobId) -> Result<(), PagerError> {
        self.expect_ok(
            &format!("RECORD {} {}", job_id.shard, job_id.sequence),
            "RECORD",
        )
    }

    /// Stop recording `job_id` and store what it resolved as a [`WorkingSetList`] index blob in
    /// the pager's backing store; returns the blob's id and its number of ranges.
    pub fn save_recording(&mut self, job_id: JobId) -> Result<(BlobId, usize), PagerError> {
        let resp = self.round_trip(&format!("SAVE {} {}", job_id.shard, job_id.sequence))?;
        let parsed = resp.strip_prefix("OK ").and_then(|rest| {
            let (id, n) = rest.split_once(' ')?;
            Some((parse_blob_id_hex(id)?, n.parse().ok()?))
        });
        parsed.ok_or_else(|| PagerError::Protocol(format!("unexpected admin SAVE reply: {resp:?}")))
    }

    /// Queue every range of the [`WorkingSetList`] `ws_blob_id` on the pager's prefetch pool;
    /// returns how many ranges were queued. The fetches run in the background.
    pub fn prefetch_working_set(&mut self, ws_blob_id: &BlobId) -> Result<usize, PagerError> {
        let resp = self.round_trip(&format!("PREFETCH {}", hex_encode(&ws_blob_id.to_bytes())))?;
        resp.strip_prefix("OK ")
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| {
                PagerError::Protocol(format!("unexpected admin PREFETCH reply: {resp:?}"))
            })
    }

    fn expect_ok(&mut self, cmd: &str, what: &str) -> Result<(), PagerError> {
        let resp = self.round_trip(cmd)?;
        if resp == "OK" {
            Ok(())
        } else {
            Err(PagerError::Protocol(format!(
                "unexpected admin {what} reply: {resp:?}"
            )))
        }
    }

    /// Unregister `job_id`, releasing all held pins and revoking future requests.
    pub fn unregister_sandbox(&mut self, job_id: JobId) -> Result<(), PagerError> {
        let cmd = format!("UNREGISTER {} {}", job_id.shard, job_id.sequence);
        let resp = self.round_trip(&cmd)?;
        if resp == "OK" {
            Ok(())
        } else {
            Err(PagerError::Protocol(format!(
                "unexpected admin UNREGISTER reply: {resp:?}"
            )))
        }
    }
}

fn register_line(
    job_id: JobId,
    tenant_id: TenantId,
    placement_epoch: PlacementEpoch,
    volume_allowlist: &[u64],
) -> String {
    let vols = if volume_allowlist.is_empty() {
        "-".to_owned()
    } else {
        volume_allowlist
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    format!(
        "REGISTER {} {} {} {} {}",
        job_id.shard, job_id.sequence, tenant_id, placement_epoch.0, vols
    )
}

fn parse_blob_id_hex(s: &str) -> Option<BlobId> {
    if s.len() != BlobId::WIRE_LEN * 2 || !s.is_ascii() {
        return None;
    }
    let mut out = [0u8; BlobId::WIRE_LEN];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(BlobId::from_bytes(out))
}

fn encode_stats(s: &CacheStats) -> String {
    let fields = [
        ("cached_blobs", s.cached_blobs as u64),
        ("pinned_blobs", s.pinned_blobs as u64),
        ("accounted_bytes", s.accounted_bytes),
        ("max_cache_bytes", s.max_cache_bytes),
        ("cache_hits", s.cache_hits),
        ("cache_misses", s.cache_misses),
        ("inflight_coalesced", s.inflight_coalesced),
        ("upstream_fetches", s.upstream_fetches),
        ("upstream_bytes_fetched", s.upstream_bytes_fetched),
        ("verify_failures", s.verify_failures),
        ("lazy_verify_failures", s.lazy_verify_failures),
        ("evictions", s.evictions),
        ("evicted_bytes", s.evicted_bytes),
        ("held_blobs", s.held_blobs as u64),
        ("held_bytes", s.held_bytes),
        ("quota_denials", s.quota_denials),
        ("tenant_budget_rejections", s.tenant_budget_rejections),
        ("active_tenants", s.active_tenants as u64),
        ("metadata_entries", s.metadata_entries as u64),
        ("recovered_blobs", s.recovered_blobs as u64),
        ("recovered_units", s.recovered_units),
        ("boot_cache_discarded", u64::from(s.boot_cache_discarded)),
    ];
    fields
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn decode_stats(body: &str) -> Result<CacheStats, PagerError> {
    let mut s = CacheStats::default();
    for kv in body.split_whitespace() {
        let (k, v) = kv
            .split_once('=')
            .ok_or_else(|| PagerError::Protocol(format!("malformed STATS field {kv:?}")))?;
        let n: u64 = v
            .parse()
            .map_err(|_| PagerError::Protocol(format!("malformed STATS value {kv:?}")))?;
        match k {
            "cached_blobs" => s.cached_blobs = n as usize,
            "pinned_blobs" => s.pinned_blobs = n as usize,
            "accounted_bytes" => s.accounted_bytes = n,
            "max_cache_bytes" => s.max_cache_bytes = n,
            "cache_hits" => s.cache_hits = n,
            "cache_misses" => s.cache_misses = n,
            "inflight_coalesced" => s.inflight_coalesced = n,
            "upstream_fetches" => s.upstream_fetches = n,
            "upstream_bytes_fetched" => s.upstream_bytes_fetched = n,
            "verify_failures" => s.verify_failures = n,
            "lazy_verify_failures" => s.lazy_verify_failures = n,
            "evictions" => s.evictions = n,
            "evicted_bytes" => s.evicted_bytes = n,
            "held_blobs" => s.held_blobs = n as usize,
            "held_bytes" => s.held_bytes = n,
            "quota_denials" => s.quota_denials = n,
            "tenant_budget_rejections" => s.tenant_budget_rejections = n,
            "active_tenants" => s.active_tenants = n as usize,
            "metadata_entries" => s.metadata_entries = n as usize,
            "recovered_blobs" => s.recovered_blobs = n as usize,
            "recovered_units" => s.recovered_units = n,
            "boot_cache_discarded" => s.boot_cache_discarded = n != 0,
            _ => {}
        }
    }
    Ok(s)
}

fn next_arg(args: &[String], idx: &mut usize, flag: &str) -> Result<String, PagerError> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| PagerError::InvalidConfig(format!("flag {flag} requires a value")))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::PagerClient;
    use rvisor_blob::{BlobClass, BlobError, BlobMeta, BlobStore, MemoryStore};
    use rvisor_ring::MemfdRegion;

    struct PanicOnRead {
        store: MemoryStore,
        blob: BlobId,
    }

    impl BlobStore for PanicOnRead {
        fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
            self.store.put(id, data)
        }

        fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
            assert_ne!(*id, self.blob, "injected blob read panic");
            self.store.get(id)
        }

        fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
            assert_ne!(*id, self.blob, "injected blob read panic");
            self.store.get_range(id, offset, len)
        }

        fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
            self.store.head(id)
        }

        fn delete(&self, id: &BlobId, version: Option<&str>) -> Result<bool, BlobError> {
            self.store.delete(id, version)
        }

        fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
            self.store.list(class)
        }
    }

    impl PagerBlobStore for PanicOnRead {}

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "rvisor-sess-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn panic_test_daemon(dir: &TempDir, job: JobId) -> (PagerDaemon, BlobId, BlobId) {
        let store = MemoryStore::new();
        let (healthy, _) = store.put_data(b"healthy").unwrap();
        let (fault, _) = store.put_data(b"fault").unwrap();
        let daemon = PagerDaemon::new(
            PagerConfig::new(&dir.0),
            Arc::new(PanicOnRead { store, blob: fault }),
        )
        .unwrap();
        daemon
            .register_sandbox(SandboxRegistration::new(job, 1, PlacementEpoch(1)))
            .unwrap();
        (daemon, healthy, fault)
    }

    const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
    const RECEIVE_TIMEOUT: Duration = Duration::from_secs(60);

    fn join<T>(thread: JoinHandle<T>) -> thread::Result<T> {
        let deadline = Instant::now() + PROBE_TIMEOUT;
        while !thread.is_finished() {
            assert!(Instant::now() < deadline, "thread did not finish");
            thread::sleep(Duration::from_millis(1));
        }
        thread.join()
    }

    struct TestSession {
        client: PagerClient,
        server: JoinHandle<()>,
    }

    impl TestSession {
        fn connect(daemon: &PagerDaemon, job: JobId) -> Self {
            let (client, server) = RingPair::create(default_pager_ring_config()).unwrap();
            let shared = Arc::clone(&daemon.shared);
            let server = thread::spawn(move || serve_session(shared, Some(job), server));
            let client = PagerClient::connect_endpoint(job, client)
                .unwrap()
                .with_timeout(Some(RECEIVE_TIMEOUT));
            Self { client, server }
        }

        fn end(mut self, fault: Option<BlobId>) {
            if let Some(fault) = fault {
                let err = self.client.resolve_blob(fault, 0, 1).unwrap_err();
                assert!(err.is_closed(), "expected closed session, got {err:?}");
                assert!(join(self.server).is_err(), "handler did not panic");
            } else {
                self.client.close();
                join(self.server).unwrap();
            }
        }
    }

    fn hold_resources(client: &mut PagerClient, blob: BlobId) {
        client.resolve_blob(blob, 0, 1).unwrap();
        let fd = MemfdRegion::create("session-transfer", 1).unwrap();
        client.peer_serve("transfer", &fd, 1).unwrap();
    }

    fn assert_job_state(daemon: &PagerDaemon, job: JobId, blob: BlobId, live: Option<usize>) {
        assert_eq!(
            (
                daemon.cache().is_pinned(&blob),
                daemon.peers().len(),
                daemon
                    .shared
                    .active_sessions
                    .lock()
                    .unwrap()
                    .get(&job)
                    .copied()
            ),
            (live.is_some(), usize::from(live.is_some()), live),
            "(blob pinned, peer transfers, registered sessions)"
        );
    }

    fn live_predecessor(panic: bool) {
        let dir = TempDir::new();
        let job = JobId::new(1, 2);
        let (daemon, healthy, fault) = panic_test_daemon(&dir, job);
        let mut a = TestSession::connect(&daemon, job);
        hold_resources(&mut a.client, healthy);
        assert_job_state(&daemon, job, healthy, Some(1));

        let mut b = TestSession::connect(&daemon, job);
        b.client.prefetch(&[]).unwrap();
        b.end(panic.then_some(fault));
        assert_job_state(&daemon, job, healthy, Some(1));
        a.client.prefetch(&[]).unwrap();
        a.end(None);
        assert_job_state(&daemon, job, healthy, None);
    }

    #[test]
    fn session_close_preserves_live_predecessor() {
        live_predecessor(false);
    }

    #[test]
    fn session_panic_preserves_live_predecessor() {
        live_predecessor(true);
    }

    fn oldest_ends_last(panic: bool) {
        let dir = TempDir::new();
        let job = JobId::new(1, 2);
        let (daemon, healthy, fault) = panic_test_daemon(&dir, job);
        let mut a = TestSession::connect(&daemon, job);
        hold_resources(&mut a.client, healthy);
        let mut b = TestSession::connect(&daemon, job);
        b.client.prefetch(&[]).unwrap();
        let mut c = TestSession::connect(&daemon, job);
        c.client.prefetch(&[]).unwrap();

        let fault = panic.then_some(fault);
        c.end(fault);
        b.end(fault);
        // An older handler can still acquire resources after both newer handlers have left.
        hold_resources(&mut a.client, healthy);
        a.end(fault);
        assert_job_state(&daemon, job, healthy, None);
    }

    #[test]
    fn session_oldest_closes_last_releases_job() {
        oldest_ends_last(false);
    }

    #[test]
    fn session_oldest_panics_last_releases_job() {
        oldest_ends_last(true);
    }

    #[test]
    fn session_delayed_registration_counts_both_acknowledged_sessions() {
        let dir = TempDir::new();
        let job = JobId::new(1, 2);
        let (daemon, healthy, fault) = panic_test_daemon(&dir, job);
        let active = daemon.shared.active_sessions.lock().unwrap();
        let mut first = TestSession::connect(&daemon, job);
        let mut second = TestSession::connect(&daemon, job);
        drop(active);

        first.client.prefetch(&[]).unwrap();
        hold_resources(&mut second.client, healthy);
        assert_job_state(&daemon, job, healthy, Some(2));
        first.end(Some(fault));
        assert_job_state(&daemon, job, healthy, Some(1));
        second.end(None);
        assert_job_state(&daemon, job, healthy, None);
    }

    #[test]
    fn session_failed_ack_preserves_current_session() {
        let dir = TempDir::new();
        let job = JobId::new(1, 2);
        let (daemon, healthy, _) = panic_test_daemon(&dir, job);
        let socket = daemon.bind_unix(dir.0.join("pager.sock")).unwrap();
        let mut current = PagerClient::connect_unix(job, &socket)
            .unwrap()
            .with_timeout(Some(RECEIVE_TIMEOUT));
        hold_resources(&mut current, healthy);
        assert_job_state(&daemon, job, healthy, Some(1));

        let (mut client, server) = RingPair::create(default_pager_ring_config()).unwrap();
        let version = current.negotiated_version();
        let hello = crate::proto::encode_request(
            version,
            1,
            &PagerRequest::Hello {
                min_version: version,
                max_version: version,
                job_id: job,
            },
        )
        .unwrap();
        client.try_send(&hello).unwrap();
        client.close();
        let shared = Arc::clone(&daemon.shared);
        join(thread::spawn(move || {
            serve_session(shared, Some(job), server)
        }))
        .unwrap();
        assert_job_state(&daemon, job, healthy, Some(1));
    }

    #[test]
    fn session_panic_releases_job_resources() {
        let dir = TempDir::new();
        let job = JobId::new(1, 2);
        let (daemon, healthy, fault) = panic_test_daemon(&dir, job);
        let mut session = TestSession::connect(&daemon, job);
        hold_resources(&mut session.client, healthy);
        assert_job_state(&daemon, job, healthy, Some(1));
        assert_eq!(daemon.cache_stats().pinned_blobs, 1);
        session.end(Some(fault));
        assert_job_state(&daemon, job, healthy, None);
        assert_eq!(daemon.cache_stats().pinned_blobs, 0);

        let socket = daemon.bind_unix(dir.0.join("pager.sock")).unwrap();
        let mut replacement = PagerClient::connect_unix(job, &socket)
            .unwrap()
            .with_timeout(Some(RECEIVE_TIMEOUT));
        replacement.resolve_blob(healthy, 0, 1).unwrap();
        assert_eq!(daemon.cache_stats().pinned_blobs, 1);
    }

    #[test]
    fn session_panic_preserves_reconnecting_sessions_pin() {
        let dir = TempDir::new();
        let job = JobId::new(1, 2);
        let (daemon, healthy, fault) = panic_test_daemon(&dir, job);
        let socket = daemon.bind_unix(dir.0.join("pager.sock")).unwrap();
        let mut old = TestSession::connect(&daemon, job);
        let fd = MemfdRegion::create("reconnect", 1).unwrap();
        old.client.peer_serve("transfer", &fd, 1).unwrap();
        let active = &daemon.shared.active_sessions;

        let transfers = daemon.peers().hold_transfers();
        let retiring = thread::spawn(move || old.end(Some(fault)));
        let deadline = Instant::now() + PROBE_TIMEOUT;
        while active
            .try_lock()
            .is_ok_and(|table| table.contains_key(&job))
        {
            assert!(
                Instant::now() < deadline,
                "old session did not begin cleanup"
            );
            thread::yield_now();
        }
        let (ack, acknowledged) = std::sync::mpsc::channel();
        let reconnect = thread::spawn(move || {
            let mut replacement = PagerClient::connect_unix(job, socket)
                .unwrap()
                .with_timeout(Some(RECEIVE_TIMEOUT));
            ack.send(()).unwrap();
            replacement.resolve_blob(healthy, 0, 1).unwrap();
            replacement
        });
        acknowledged.recv_timeout(RECEIVE_TIMEOUT).unwrap();
        let registration_blocked =
            matches!(active.try_lock(), Err(std::sync::TryLockError::WouldBlock));
        drop(transfers);

        join(retiring).unwrap();
        let _replacement = join(reconnect).unwrap();
        assert!(
            registration_blocked,
            "registration lock released during job cleanup"
        );
        assert_eq!(active.lock().unwrap().get(&job), Some(&1));
        assert!(daemon.peers().is_empty());
        assert!(
            daemon.cache().is_pinned(&healthy),
            "replacement lost its pin"
        );
    }

    #[test]
    fn stats_round_trip_every_field() {
        let s = CacheStats {
            cached_blobs: 1,
            pinned_blobs: 2,
            accounted_bytes: 3,
            max_cache_bytes: 4,
            cache_hits: 5,
            cache_misses: 6,
            inflight_coalesced: 7,
            upstream_fetches: 8,
            upstream_bytes_fetched: 9,
            verify_failures: 10,
            lazy_verify_failures: 11,
            evictions: 12,
            evicted_bytes: 13,
            held_blobs: 14,
            held_bytes: 15,
            quota_denials: 18,
            tenant_budget_rejections: 20,
            active_tenants: 21,
            metadata_entries: 19,
            recovered_blobs: 16,
            recovered_units: 17,
            boot_cache_discarded: true,
        };
        assert_eq!(decode_stats(&encode_stats(&s)).unwrap(), s);
    }

    #[test]
    fn admin_peer_expectations_and_working_set_round_trip() {
        let dir = std::env::temp_dir().join(format!(
            "rvisor-pager-admin-ws-{}-{}",
            std::process::id(),
            line!()
        ));
        let store = Arc::new(rvisor_blob::MemoryStore::new());
        let daemon = PagerDaemon::new(PagerConfig::new(&dir), store).unwrap();
        let shared = &daemon.shared;
        let job = JobId {
            shard: 1,
            sequence: 2,
        };

        assert_eq!(
            dispatch_admin_line("REGISTER 1 2 3 4 - uid=5 pid=6", shared),
            "OK"
        );
        let reg = shared.lookup_sandbox(job).unwrap();
        assert_eq!(
            (reg.expected_peer_uid, reg.expected_peer_pid),
            (Some(5), Some(6))
        );
        assert!(dispatch_admin_line("REGISTER 1 2 3 4 - gid=5", shared).starts_with("ERR"));
        assert!(dispatch_admin_line("REGISTER 1 2 3 4 - uid=x", shared).starts_with("ERR"));

        assert!(dispatch_admin_line("SAVE 1 2", shared).starts_with("ERR"));
        assert_eq!(dispatch_admin_line("RECORD 1 2", shared), "OK");
        let blob = rvisor_blob::hash_data(b"blob");
        shared.record_fault_if_active(job, blob, 0, 4096);
        shared.record_fault_if_active(job, blob, 0, 4096);
        shared.record_fault_if_active(job, blob, 262_144, 4096);
        let saved = dispatch_admin_line("SAVE 1 2", shared);
        let (id, n) = saved.strip_prefix("OK ").unwrap().split_once(' ').unwrap();
        assert_eq!(n, "2");
        let ws = WorkingSetList::load_from(
            shared.cache.store().as_ref(),
            &parse_blob_id_hex(id).unwrap(),
        )
        .unwrap();
        assert_eq!(ws.entries.len(), 2);
        assert_eq!(ws.entries[1].offset, 262_144);
        assert_eq!(
            dispatch_admin_line(&format!("PREFETCH {id}"), shared),
            "OK 2"
        );
        assert!(dispatch_admin_line("PREFETCH 00", shared).starts_with("ERR"));
        assert_eq!(dispatch_admin_line("READY", shared), "OK");
        assert_eq!(dispatch_admin_line("READY", shared), "OK");
        assert!(dispatch_admin_line("READY extra", shared).starts_with("ERR"));
        daemon.shutdown();
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn cli_rejects_s3_secret_argv_flags_and_supports_flag_equals_syntax() {
        let dir =
            std::env::temp_dir().join(format!("rvisor-pager-cli-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let err_ak = run_pager_main(&[
            format!("--cache-dir={}", dir.display()),
            "--s3-access-key".into(),
            "ak".into(),
        ])
        .unwrap_err();
        assert!(err_ak.to_string().contains("unknown CLI argument"));

        let err_sk = run_pager_main(&[
            format!("--cache-dir={}", dir.display()),
            "--s3-secret-key=sk".into(),
        ])
        .unwrap_err();
        assert!(err_sk.to_string().contains("unknown CLI argument"));

        let err_bool = run_pager_main(&[
            format!("--cache-dir={}", dir.display()),
            "--sparse-accounting=true".into(),
        ])
        .unwrap_err();
        assert!(err_bool.to_string().contains("does not take a value"));

        let err_orphan_creds = run_pager_main(&[
            format!("--cache-dir={}", dir.display()),
            "--s3-credentials-file=/nonexistent/creds".into(),
        ])
        .unwrap_err();
        assert!(
            err_orphan_creds
                .to_string()
                .contains("--s3-credentials-file requires --s3-endpoint and --s3-bucket")
        );

        // --flag=value works end-to-end with short --exit-after-ms.
        run_pager_main(&[
            format!("--cache-dir={}", dir.display()),
            "--max-cache-bytes=16777216".into(),
            "--exit-after-ms=1".into(),
        ])
        .expect("pager --flag=value run");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_s3_credentials_file_formats_and_errors() {
        let p = Path::new("/tmp/s3.creds");
        let (ak, sk) = parse_s3_credentials_file(
            "# comment\n\nAWS_ACCESS_KEY_ID = my-ak \nAWS_SECRET_ACCESS_KEY=my-sk\n",
            p,
        )
        .unwrap();
        assert_eq!(ak, "my-ak");
        assert_eq!(sk, "my-sk");

        let (ak2, sk2) =
            parse_s3_credentials_file("access_key_id=ak2\nsecret_access_key=sk2\n", p).unwrap();
        assert_eq!(ak2, "ak2");
        assert_eq!(sk2, "sk2");

        assert!(parse_s3_credentials_file("AWS_ACCESS_KEY_ID=only-ak\n", p).is_err());
        assert!(
            parse_s3_credentials_file("AWS_ACCESS_KEY_ID=\nAWS_SECRET_ACCESS_KEY=sk\n", p).is_err()
        );
        assert!(
            parse_s3_credentials_file("AWS_ACCESS_KEY_ID=ak\nAWS_SECRET_ACCESS_KEY=\n", p).is_err()
        );
        assert!(parse_s3_credentials_file("BAD_LINE_NO_EQUALS\n", p).is_err());
        assert!(parse_s3_credentials_file("UNKNOWN_KEY=1\n", p).is_err());
    }
}
