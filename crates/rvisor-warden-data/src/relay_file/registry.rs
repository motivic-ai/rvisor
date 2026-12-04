//! Sandbox-wide object registry and shared connection/actor state for [`super::WorkerRelayDataFile`].

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use rvisor_kernel_fs::{EpollRegistry, PollEvents};
use rvisor_kernel_table::{DeferredList, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_protocol::JobId;
use rvisor_protocol::wire::rvdt::{
    DATA_OBJECT_ID_LOCAL_BIT as LOCAL_OBJECT_ID_BIT, STATUS_INVALID_ARGUMENT, STATUS_KIND_MISMATCH,
    STATUS_UNAUTHORIZED,
};

use super::super::client::WardenDataClient;
use super::super::error::WardenDataError;
use super::super::scope::ScopeState;
use super::conn::RelayConn;
use super::{LOCAL_OBJECT_ID_BASE, MAX_TRACKED_ENTRIES};

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub(super) enum LocalObjectKind {
    Ring,
    Queue,
}

/// Tracked object specification retained per sandbox so open `/run/rvisor/data` handles can
/// seamlessly re-register Ring/Queue objects after a `WorkerDataDaemon` restart or upgrade while
/// preserving guest-visible `object_id` values.
#[derive(Clone, Debug)]
pub(super) struct TrackedObjectSpec {
    pub(super) kind: LocalObjectKind,
    pub(super) canonical_key: String,
    pub(super) capacity: u32,
    pub(super) default_visibility_ms: u64,
}

impl TrackedObjectSpec {
    pub(super) fn open(&self, client: &mut WardenDataClient) -> Result<u64, WardenDataError> {
        match self.kind {
            LocalObjectKind::Ring => client
                .ring_create_or_open(&self.canonical_key, self.capacity)
                .map(|info| info.ring_id),
            LocalObjectKind::Queue => client
                .queue_create_or_open(
                    &self.canonical_key,
                    self.capacity,
                    Duration::from_millis(self.default_visibility_ms),
                )
                .map(|info| info.queue_id),
        }
    }
}

pub(super) struct ObjectRegistry {
    next_guest_id: u64,
    pub(super) by_guest_id: HashMap<u64, TrackedObjectSpec>,
    pub(super) by_key: HashMap<(LocalObjectKind, String), u64>,
    // One slot per unconfirmed name, shared by concurrent opens of that name.
    pub(super) pending: HashMap<(LocalObjectKind, String), PendingCreate>,
}

#[derive(Default)]
pub(super) struct PendingCreate {
    callers: usize,
    outcome_unknown: bool,
}

impl ObjectRegistry {
    pub(super) fn new() -> Self {
        Self {
            next_guest_id: LOCAL_OBJECT_ID_BASE,
            by_guest_id: HashMap::new(),
            by_key: HashMap::new(),
            pending: HashMap::new(),
        }
    }

    pub(super) fn reserve_create(&mut self, key: &(LocalObjectKind, String)) -> bool {
        if self.by_key.contains_key(key) {
            return true;
        }
        if self.by_key.len() + self.pending.len() >= MAX_TRACKED_ENTRIES
            && !self.pending.contains_key(key)
        {
            return false;
        }
        self.pending.entry(key.clone()).or_default().callers += 1;
        true
    }

    pub(super) fn failed_create(&mut self, key: &(LocalObjectKind, String), unknown: bool) {
        if let Some(slot) = self.pending.get_mut(key) {
            slot.callers -= 1;
            slot.outcome_unknown |= unknown;
            if slot.callers == 0 && !slot.outcome_unknown {
                self.pending.remove(key);
            }
        }
    }

    /// Record an opened object spec and return `(guest_object_id, created)` where `created` is
    /// `true` iff this sandbox had not yet opened `(kind, canonical_key)`.
    ///
    /// Prefers `initial_daemon_id` as the guest-visible `object_id` when unused (preserving
    /// daemon-wide distinct IDs across sandboxes), and allocates a non-colliding fallback ID if
    /// a post-restart daemon reuses an ID already assigned to another tracked object.
    pub(super) fn record_object(
        &mut self,
        initial_daemon_id: u64,
        spec: TrackedObjectSpec,
    ) -> (u64, bool) {
        let key = (spec.kind, spec.canonical_key.clone());
        self.pending.remove(&key);
        if let Some(&existing_id) = self.by_key.get(&key) {
            return (existing_id, false);
        }
        let preferred_id = if initial_daemon_id != 0 && initial_daemon_id < LOCAL_OBJECT_ID_BIT {
            LOCAL_OBJECT_ID_BIT | initial_daemon_id
        } else {
            0
        };
        let guest_id = if preferred_id >= LOCAL_OBJECT_ID_BASE
            && !self.by_guest_id.contains_key(&preferred_id)
        {
            self.next_guest_id = self.next_guest_id.max(preferred_id.saturating_add(1));
            preferred_id
        } else {
            while self.by_guest_id.contains_key(&self.next_guest_id) {
                self.next_guest_id = self.next_guest_id.saturating_add(1);
            }
            let id = self.next_guest_id;
            self.next_guest_id = self.next_guest_id.saturating_add(1);
            id
        };
        self.by_key.insert(key, guest_id);
        self.by_guest_id.insert(guest_id, spec);
        (guest_id, true)
    }

    pub(super) fn clear(&mut self) {
        self.by_guest_id.clear();
        self.by_key.clear();
        self.pending.clear();
    }
}

/// Returns `None` when capacity is exhausted, before publishing a request to the daemon.
pub(super) fn open_reserved_object(
    objects: &RwLock<ObjectRegistry>,
    client: &mut WardenDataClient,
    spec: TrackedObjectSpec,
) -> Result<Option<(u64, u64, bool)>, WardenDataError> {
    let key = (spec.kind, spec.canonical_key.clone());
    if !objects
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .reserve_create(&key)
    {
        return Ok(None);
    }
    let opened = spec.open(client);
    let mut registry = objects.write().unwrap_or_else(|e| e.into_inner());
    match opened {
        Ok(id) => {
            let (guest_id, created) = registry.record_object(id, spec);
            Ok(Some((guest_id, id, created)))
        }
        Err(err) => {
            registry.failed_create(
                &key,
                client.answer_lost() || matches!(err, WardenDataError::UpstreamOutcomeUnknown(_)),
            );
            Err(err)
        }
    }
}

pub(super) struct RelayShared {
    pub(super) tasks: Arc<TaskTables>,
    pub(super) epoll: Arc<EpollRegistry>,
    pub(super) relay_sock: PathBuf,
    pub(super) job_id: JobId,
    /// Optional per-sandbox isolation scope (pinned namespace, upstream object/session grants,
    /// and optional `LeaseGuardian`). Present whenever `namespace` or a `DataScope` is configured.
    pub(super) scope: Option<Arc<ScopeState>>,
    pub(super) conns: RwLock<HashMap<u64, Arc<RelayConn>>>,
    /// Number of open FDs currently holding a live `WardenDataClient` (`st.client.is_some()`).
    pub(super) active_conns: AtomicUsize,
    /// Number of non-detached open FDs (live OR awaiting reconnect), bounded by `MAX_CONNS`.
    pub(super) reserved_conns: AtomicUsize,
    pub(super) next_conn_id: AtomicU64,
    /// Sandbox-wide authorized `(guest_object_id -> TrackedObjectSpec)` opened via
    /// `CreateOrOpenObject`, enabling transparent re-registration after daemon restart/upgrade.
    pub(super) objects: RwLock<ObjectRegistry>,
    /// Deterministic string -> `u64` mapping for `reader_id` and `consumer_id` strings.
    pub(super) actor_ids: RwLock<HashMap<String, u64>>,
    pub(super) next_actor_id: AtomicU64,
}

impl RelayShared {
    #[inline]
    pub(super) const fn is_local_object(object_id: u64) -> bool {
        object_id >= LOCAL_OBJECT_ID_BASE
    }

    #[inline]
    pub(super) fn namespace(&self) -> Option<&str> {
        self.scope.as_ref().map(|s| s.namespace())
    }

    #[inline]
    pub(super) fn is_guardian_frozen(&self) -> bool {
        self.scope.as_ref().is_some_and(|s| s.is_guardian_frozen())
    }

    pub(super) fn conn(&self, id: u64) -> Option<Arc<RelayConn>> {
        self.conns
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
    }

    pub(super) fn remove(&self, id: u64, thread: &RegisteredThread) {
        let conn = self
            .conns
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some(conn) = conn {
            let (had_client, had_slot) = {
                let mut st = conn.state();
                st.needs_reconnect = false;
                st.client_object_ids.clear();
                let had_slot = std::mem::replace(&mut st.slot_reserved, false);
                let had_client = if let Some(mut client) = st.client.take() {
                    client.close();
                    true
                } else {
                    false
                };
                (had_client, had_slot)
            };
            if had_client {
                self.active_conns.fetch_sub(1, Ordering::AcqRel);
            }
            if had_slot {
                self.reserved_conns.fetch_sub(1, Ordering::AcqRel);
            }
            self.tasks.wait_table().destroy_queue(conn.queue, thread);
        }
    }

    pub(super) fn notify(&self, conn: &RelayConn, ev: PollEvents, thread: &RegisteredThread) {
        let mut deferred = DeferredList::new();
        let _ = self
            .tasks
            .wait_table()
            .notify(conn.queue, ev.bits(), thread, &mut deferred);
        if !deferred.is_empty() {
            self.epoll.drain_deferred(thread, &mut deferred);
        }
    }

    pub(super) fn check_and_get_object(
        &self,
        guest_object_id: u64,
        expected: LocalObjectKind,
    ) -> Result<TrackedObjectSpec, (u16, String)> {
        let reg = self.objects.read().unwrap_or_else(|e| e.into_inner());
        match reg.by_guest_id.get(&guest_object_id) {
            None => Err((
                STATUS_UNAUTHORIZED,
                format!("object_id {guest_object_id} is not authorized for this sandbox"),
            )),
            Some(spec) if spec.kind != expected => Err((
                STATUS_KIND_MISMATCH,
                format!(
                    "object_id {guest_object_id} has kind {:?}, expected {expected:?}",
                    spec.kind
                ),
            )),
            Some(spec) => Ok(spec.clone()),
        }
    }

    pub(super) fn snapshot_objects(&self) -> Vec<(u64, TrackedObjectSpec)> {
        let reg = self.objects.read().unwrap_or_else(|e| e.into_inner());
        let mut out: Vec<(u64, TrackedObjectSpec)> = reg
            .by_guest_id
            .iter()
            .map(|(&id, spec)| (id, spec.clone()))
            .collect();
        out.sort_by_key(|(id, _)| *id);
        out
    }

    pub(super) fn resolve_actor_id(&self, name: &str) -> Result<u64, (u16, String)> {
        {
            let map = self.actor_ids.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&id) = map.get(name) {
                return Ok(id);
            }
        }
        let mut map = self.actor_ids.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = map.get(name) {
            return Ok(id);
        }
        if map.len() >= MAX_TRACKED_ENTRIES {
            return Err((
                STATUS_INVALID_ARGUMENT,
                "sandbox tracked reader/consumer ID limit reached".into(),
            ));
        }
        let id = self.next_actor_id.fetch_add(1, Ordering::Relaxed);
        map.insert(name.to_owned(), id);
        Ok(id)
    }

    pub(super) fn clear_grants(&self) {
        self.objects
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.actor_ids
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if let Some(ref scope) = self.scope {
            scope.clear_grants();
        }
    }
}
