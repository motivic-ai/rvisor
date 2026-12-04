//! Internal object catalog and shared state for [`WorkerDataDaemon`](super::WorkerDataDaemon).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::error::WorkerDataError;
use crate::shm_queue::{LocalMultiReaderQueue, MAX_VISIBILITY_TIMEOUT_MS};
use crate::shm_ring::LocalRing;

use super::handle::SessionPermit;
use super::{UpstreamDataRelay, WorkerDataConfig, WorkerDataStats};

#[derive(Clone, Debug)]
pub(super) struct SocketOwner {
    pub(super) path: PathBuf,
    /// `(st_dev, st_ino)` of the Unix socket bound by this daemon; unlink on shutdown only
    /// proceeds if the path on disk still refers to this exact inode.
    pub(super) inode: Option<(u64, u64)>,
}

pub(super) struct ObjectCatalog {
    pub(super) next_id: u64,
    pub(super) rings_by_name: HashMap<String, u64>,
    pub(super) rings: HashMap<u64, Arc<LocalRing>>,
    pub(super) queues_by_name: HashMap<String, u64>,
    pub(super) queues: HashMap<u64, Arc<LocalMultiReaderQueue>>,
}

impl ObjectCatalog {
    pub(super) fn new() -> Self {
        Self {
            next_id: 1,
            rings_by_name: HashMap::new(),
            rings: HashMap::new(),
            queues_by_name: HashMap::new(),
            queues: HashMap::new(),
        }
    }
}

pub(super) struct DaemonShared {
    pub(super) config: WorkerDataConfig,
    pub(super) catalog: RwLock<ObjectCatalog>,
    pub(super) upstream: RwLock<Option<Arc<dyn UpstreamDataRelay>>>,
    /// Daemon-wide monotonic queue delivery ID generator preventing cross-queue ID collisions.
    pub(super) next_delivery_id: Arc<AtomicU64>,
    pub(super) accepted_sessions: AtomicU64,
    pub(super) active_sessions: AtomicU64,
    pub(super) requests_handled: AtomicU64,
    pub(super) shutdown: AtomicBool,
}

impl DaemonShared {
    pub(super) fn new(config: WorkerDataConfig) -> Self {
        Self {
            config,
            catalog: RwLock::new(ObjectCatalog::new()),
            upstream: RwLock::new(None),
            next_delivery_id: Arc::new(AtomicU64::new(1)),
            accepted_sessions: AtomicU64::new(0),
            active_sessions: AtomicU64::new(0),
            requests_handled: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
        }
    }

    pub(super) fn try_acquire_session_slot(self: &Arc<Self>) -> Option<SessionPermit> {
        loop {
            let cur = self.active_sessions.load(Ordering::Acquire);
            if cur as usize >= self.config.max_sessions {
                return None;
            }
            if self
                .active_sessions
                .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(SessionPermit {
                    shared: Arc::clone(self),
                });
            }
        }
    }

    pub(super) fn create_or_open_ring(
        &self,
        name: &str,
        requested_capacity: u32,
    ) -> Result<(u64, Arc<LocalRing>), WorkerDataError> {
        if name.is_empty() {
            return Err(WorkerDataError::InvalidRequest(
                "ring name must not be empty".into(),
            ));
        }
        if requested_capacity > self.config.max_ring_capacity {
            return Err(WorkerDataError::InvalidRequest(format!(
                "requested ring capacity {requested_capacity} exceeds max_ring_capacity {}",
                self.config.max_ring_capacity
            )));
        }
        {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&id) = cat.rings_by_name.get(name)
                && let Some(ring) = cat.rings.get(&id)
            {
                return Ok((id, Arc::clone(ring)));
            }
        }
        let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = cat.rings_by_name.get(name)
            && let Some(ring) = cat.rings.get(&id)
        {
            return Ok((id, Arc::clone(ring)));
        }
        if cat.rings.len() >= self.config.max_rings {
            return Err(WorkerDataError::InvalidRequest(format!(
                "ring limit {} reached",
                self.config.max_rings
            )));
        }
        let cap = if requested_capacity == 0 {
            self.config.default_ring_capacity
        } else {
            requested_capacity
        };
        let ring = Arc::new(LocalRing::with_max_readers(
            cap,
            self.config.max_readers_per_ring,
        )?);
        let id = cat.next_id;
        cat.next_id += 1;
        cat.rings_by_name.insert(name.to_owned(), id);
        cat.rings.insert(id, Arc::clone(&ring));
        Ok((id, ring))
    }

    pub(super) fn get_ring(&self, ring_id: u64) -> Result<Arc<LocalRing>, WorkerDataError> {
        self.catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .rings
            .get(&ring_id)
            .cloned()
            .ok_or_else(|| WorkerDataError::NotFound(format!("ring {ring_id}")))
    }

    pub(super) fn create_or_open_queue(
        &self,
        name: &str,
        requested_capacity: u32,
        default_visibility_ms: u64,
    ) -> Result<(u64, Arc<LocalMultiReaderQueue>), WorkerDataError> {
        if name.is_empty() {
            return Err(WorkerDataError::InvalidRequest(
                "queue name must not be empty".into(),
            ));
        }
        if requested_capacity > self.config.max_queue_capacity {
            return Err(WorkerDataError::InvalidRequest(format!(
                "requested queue capacity {requested_capacity} exceeds max_queue_capacity {}",
                self.config.max_queue_capacity
            )));
        }
        if default_visibility_ms > MAX_VISIBILITY_TIMEOUT_MS {
            return Err(WorkerDataError::InvalidRequest(format!(
                "default visibility timeout {default_visibility_ms}ms exceeds maximum {MAX_VISIBILITY_TIMEOUT_MS}ms"
            )));
        }
        {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&id) = cat.queues_by_name.get(name)
                && let Some(q) = cat.queues.get(&id)
            {
                return Ok((id, Arc::clone(q)));
            }
        }
        let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = cat.queues_by_name.get(name)
            && let Some(q) = cat.queues.get(&id)
        {
            return Ok((id, Arc::clone(q)));
        }
        if cat.queues.len() >= self.config.max_queues {
            return Err(WorkerDataError::InvalidRequest(format!(
                "queue limit {} reached",
                self.config.max_queues
            )));
        }
        let cap = if requested_capacity == 0 {
            self.config.default_queue_capacity
        } else {
            requested_capacity
        } as usize;
        let vis = if default_visibility_ms == 0 {
            self.config.default_visibility_timeout
        } else {
            Duration::from_millis(default_visibility_ms)
        };
        let queue = Arc::new(LocalMultiReaderQueue::with_delivery_id_generator(
            cap,
            vis,
            Arc::clone(&self.next_delivery_id),
        )?);
        let id = cat.next_id;
        cat.next_id += 1;
        cat.queues_by_name.insert(name.to_owned(), id);
        cat.queues.insert(id, Arc::clone(&queue));
        Ok((id, queue))
    }

    pub(super) fn get_queue(
        &self,
        queue_id: u64,
    ) -> Result<Arc<LocalMultiReaderQueue>, WorkerDataError> {
        self.catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .queues
            .get(&queue_id)
            .cloned()
            .ok_or_else(|| WorkerDataError::NotFound(format!("queue {queue_id}")))
    }

    pub(super) fn stats(&self) -> WorkerDataStats {
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        WorkerDataStats {
            accepted_sessions: self.accepted_sessions.load(Ordering::Relaxed),
            active_sessions: self.active_sessions.load(Ordering::Relaxed),
            requests_handled: self.requests_handled.load(Ordering::Relaxed),
            local_rings: cat.rings.len(),
            local_queues: cat.queues.len(),
        }
    }
}
