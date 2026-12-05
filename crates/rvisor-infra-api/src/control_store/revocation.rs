//! `DictChanges`-driven `<1s` cross-front revocation & cache-invalidation watcher (`#1555`, `#1379`).
//!
//! When any API front revokes a tenant API key, workspace/service token, or scoped router
//! token (or disables a tenant / invalidates a route), it writes a durable [`RevocationEvent`]
//! into `rvisor.control` / `revocations`. Every peer front runs a [`RevocationWatcher`]
//! parked on `Opcode::DictChanges` (server-side condvar wakeup, no slow polling), receiving
//! the notification in milliseconds and immediately invalidating its local caches and
//! notifying stream-termination hooks.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_common::bin::{BinReader, BinWriter};
use rvisor_infra_data::{CreateOrOpenReq, DataClient, ObjectKind};

use crate::router_tokens::RouterTokenStore;
use crate::service_auth::{ServiceTokenScope, ServiceTokenStore};
use crate::tenancy::TenantRegistry;

use super::client::{ControlStore, ControlStoreError};
use super::{CONTROL_REVOCATIONS_DICT, ProjectId};

/// Binary payload magic for encoded [`RevocationEvent`] records (`"RVRV"`).
pub const REVOCATION_EVENT_MAGIC: [u8; 4] = *b"RVRV";

/// Current (and only supported) binary format version for [`RevocationEvent`].
pub const REVOCATION_EVENT_VERSION: u16 = 1;

/// Default bounded capacity for the `revocations` dict in `rvisor.control`.
pub const DEFAULT_REVOCATION_DICT_CAPACITY: u64 = 65_536;

/// Default per-entry TTL (ms) for revocation tombstones (7 days).
pub const DEFAULT_REVOCATION_DICT_TTL_MS: u64 = 7 * 24 * 60 * 60 * 1_000;

/// Default `DictChanges` server-side long-poll wait (ms).
///
/// Revocation writes wake parked `DictChanges` waiters immediately via condvar; this bound
/// only governs how quickly an idle watcher notices a local shutdown signal.
pub const DEFAULT_REVOCATION_WATCH_WAIT_MS: u32 = 250;

const MAX_EVENT_STR_BYTES: usize = 512;
const WATCH_RECONNECT_BACKOFF: Duration = Duration::from_millis(50);
const WATCH_BATCH_LIMIT: u32 = 200;
const RESCAN_PAGE_LIMIT: u32 = 1024;
const RESCAN_GET_BATCH: usize = 64;

/// Optional callback invoked on every received [`RevocationEvent`] (for example to terminate
/// active console/exec/fs streams or observe revocations in tests).
pub type RevocationCallback = Arc<dyn Fn(&RevocationEvent) + Send + Sync>;

/// Cross-front revocation or cache-invalidation event stored in `rvisor.control` / `revocations`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RevocationEvent {
    /// A tenant API key (`key_id`) was revoked.
    TenantApiKey {
        project_id: ProjectId,
        key_id: String,
        revoked_at_unix_ms: u64,
    },
    /// A scoped service router credential (`token_id`) was revoked.
    RouterToken {
        project_id: ProjectId,
        service_id: String,
        token_id: String,
        revoked_at_unix_ms: u64,
    },
    /// A workspace (`service_id = None`) or service-scoped (`service_id = Some(_)`)
    /// bearer token was revoked.
    ServiceToken {
        project_id: ProjectId,
        service_id: Option<String>,
        token_id: String,
        revoked_at_unix_ms: u64,
    },
    /// A tenant/project was disabled across all fronts.
    TenantDisabled {
        project_id: ProjectId,
        revoked_at_unix_ms: u64,
    },
    /// Ingress/route metadata for `(project_id, hostname)` changed and local caches should refresh.
    RouteInvalidated {
        project_id: ProjectId,
        hostname: String,
        updated_at_unix_ms: u64,
    },
}

impl RevocationEvent {
    /// Canonical dict key in `rvisor.control` / `revocations`.
    pub fn dict_key(&self) -> Vec<u8> {
        match self {
            Self::TenantApiKey {
                project_id, key_id, ..
            } => format!("apikey:{project_id}:{key_id}").into_bytes(),
            Self::RouterToken {
                project_id,
                service_id,
                token_id,
                ..
            } => format!("routertok:{project_id}:{service_id}:{token_id}").into_bytes(),
            Self::ServiceToken {
                project_id,
                service_id,
                token_id,
                ..
            } => match service_id {
                Some(svc) => format!("svctok:{project_id}:{svc}:{token_id}").into_bytes(),
                None => format!("wstok:{project_id}:{token_id}").into_bytes(),
            },
            Self::TenantDisabled { project_id, .. } => {
                format!("tenant-disabled:{project_id}").into_bytes()
            }
            Self::RouteInvalidated {
                project_id,
                hostname,
                ..
            } => format!("route:{project_id}:{hostname}").into_bytes(),
        }
    }

    /// Return the owning `ProjectId` (`ProjectId`) of this event.
    pub const fn project_id(&self) -> ProjectId {
        match self {
            Self::TenantApiKey { project_id, .. }
            | Self::RouterToken { project_id, .. }
            | Self::ServiceToken { project_id, .. }
            | Self::TenantDisabled { project_id, .. }
            | Self::RouteInvalidated { project_id, .. } => *project_id,
        }
    }
}

/// Encode a [`RevocationEvent`] into canonical binary form (`b"RVRV"`, version 1).
pub fn encode_revocation_event(event: &RevocationEvent) -> Result<Vec<u8>, ControlStoreError> {
    let mut w = BinWriter::with_capacity(64);
    w.put_bytes(&REVOCATION_EVENT_MAGIC);
    w.put_u16(REVOCATION_EVENT_VERSION);
    match event {
        RevocationEvent::TenantApiKey {
            project_id,
            key_id,
            revoked_at_unix_ms,
        } => {
            w.put_u8(1);
            w.put_u64(*project_id);
            w.put_u64(*revoked_at_unix_ms);
            w.put_str_u16(key_id)
                .map_err(|e| ControlStoreError::Encoding(format!("key_id: {e}")))?;
        }
        RevocationEvent::RouterToken {
            project_id,
            service_id,
            token_id,
            revoked_at_unix_ms,
        } => {
            w.put_u8(2);
            w.put_u64(*project_id);
            w.put_u64(*revoked_at_unix_ms);
            w.put_str_u16(service_id)
                .map_err(|e| ControlStoreError::Encoding(format!("service_id: {e}")))?;
            w.put_str_u16(token_id)
                .map_err(|e| ControlStoreError::Encoding(format!("token_id: {e}")))?;
        }
        RevocationEvent::ServiceToken {
            project_id,
            service_id,
            token_id,
            revoked_at_unix_ms,
        } => {
            w.put_u8(3);
            w.put_u64(*project_id);
            w.put_u64(*revoked_at_unix_ms);
            match service_id {
                Some(svc) => {
                    w.put_u8(1);
                    w.put_str_u16(svc)
                        .map_err(|e| ControlStoreError::Encoding(format!("service_id: {e}")))?;
                }
                None => w.put_u8(0),
            }
            w.put_str_u16(token_id)
                .map_err(|e| ControlStoreError::Encoding(format!("token_id: {e}")))?;
        }
        RevocationEvent::TenantDisabled {
            project_id,
            revoked_at_unix_ms,
        } => {
            w.put_u8(4);
            w.put_u64(*project_id);
            w.put_u64(*revoked_at_unix_ms);
        }
        RevocationEvent::RouteInvalidated {
            project_id,
            hostname,
            updated_at_unix_ms,
        } => {
            w.put_u8(5);
            w.put_u64(*project_id);
            w.put_u64(*updated_at_unix_ms);
            w.put_str_u16(hostname)
                .map_err(|e| ControlStoreError::Encoding(format!("hostname: {e}")))?;
        }
    }
    Ok(w.into_vec())
}

/// Strictly decode a [`RevocationEvent`], rejecting unknown versions, bad discriminants,
/// and trailing bytes.
pub fn decode_revocation_event(bytes: &[u8]) -> Result<RevocationEvent, ControlStoreError> {
    let mut r = BinReader::new(bytes);
    let magic = r
        .get_exact::<4>()
        .map_err(|e| ControlStoreError::Encoding(format!("magic: {e}")))?;
    if magic != REVOCATION_EVENT_MAGIC {
        return Err(ControlStoreError::Encoding(
            "invalid revocation event magic".to_owned(),
        ));
    }
    let version = r
        .get_u16()
        .map_err(|e| ControlStoreError::Encoding(format!("version: {e}")))?;
    if version != REVOCATION_EVENT_VERSION {
        return Err(ControlStoreError::Encoding(format!(
            "unsupported revocation event version {version} (expected {REVOCATION_EVENT_VERSION})"
        )));
    }
    let kind = r
        .get_u8()
        .map_err(|e| ControlStoreError::Encoding(format!("kind: {e}")))?;
    let project_id = r
        .get_u64()
        .map_err(|e| ControlStoreError::Encoding(format!("project_id: {e}")))?;
    let ts_ms = r
        .get_u64()
        .map_err(|e| ControlStoreError::Encoding(format!("timestamp: {e}")))?;

    let event = match kind {
        1 => {
            let key_id = r
                .get_str_u16(MAX_EVENT_STR_BYTES)
                .map_err(|e| ControlStoreError::Encoding(format!("key_id: {e}")))?
                .to_owned();
            RevocationEvent::TenantApiKey {
                project_id,
                key_id,
                revoked_at_unix_ms: ts_ms,
            }
        }
        2 => {
            let service_id = r
                .get_str_u16(MAX_EVENT_STR_BYTES)
                .map_err(|e| ControlStoreError::Encoding(format!("service_id: {e}")))?
                .to_owned();
            let token_id = r
                .get_str_u16(MAX_EVENT_STR_BYTES)
                .map_err(|e| ControlStoreError::Encoding(format!("token_id: {e}")))?
                .to_owned();
            RevocationEvent::RouterToken {
                project_id,
                service_id,
                token_id,
                revoked_at_unix_ms: ts_ms,
            }
        }
        3 => {
            let service_id = match r
                .get_u8()
                .map_err(|e| ControlStoreError::Encoding(format!("service_id tag: {e}")))?
            {
                0 => None,
                1 => Some(
                    r.get_str_u16(MAX_EVENT_STR_BYTES)
                        .map_err(|e| ControlStoreError::Encoding(format!("service_id: {e}")))?
                        .to_owned(),
                ),
                other => {
                    return Err(ControlStoreError::Encoding(format!(
                        "invalid service_id option tag {other}"
                    )));
                }
            };
            let token_id = r
                .get_str_u16(MAX_EVENT_STR_BYTES)
                .map_err(|e| ControlStoreError::Encoding(format!("token_id: {e}")))?
                .to_owned();
            RevocationEvent::ServiceToken {
                project_id,
                service_id,
                token_id,
                revoked_at_unix_ms: ts_ms,
            }
        }
        4 => RevocationEvent::TenantDisabled {
            project_id,
            revoked_at_unix_ms: ts_ms,
        },
        5 => {
            let hostname = r
                .get_str_u16(MAX_EVENT_STR_BYTES)
                .map_err(|e| ControlStoreError::Encoding(format!("hostname: {e}")))?
                .to_owned();
            RevocationEvent::RouteInvalidated {
                project_id,
                hostname,
                updated_at_unix_ms: ts_ms,
            }
        }
        other => {
            return Err(ControlStoreError::Encoding(format!(
                "unknown revocation event kind {other}"
            )));
        }
    };

    r.finish_exact()
        .map_err(|e| ControlStoreError::Encoding(format!("trailing bytes: {e}")))?;
    Ok(event)
}

impl ControlStore {
    /// Durably publish a [`RevocationEvent`] into `rvisor.control` / `revocations`, waking
    /// every peer front's [`RevocationWatcher`] via `DictChanges`.
    pub fn publish_revocation(&self, event: &RevocationEvent) -> Result<u64, ControlStoreError> {
        let key = event.dict_key();
        let val = encode_revocation_event(event)?;
        self.dict_put_bounded(
            CONTROL_REVOCATIONS_DICT,
            DEFAULT_REVOCATION_DICT_CAPACITY,
            DEFAULT_REVOCATION_DICT_TTL_MS,
            &key,
            &val,
            true,
        )
    }
}

/// Configuration for [`RevocationWatcher`].
#[derive(Clone)]
pub struct RevocationWatcherConfig {
    /// Dict name inside `ControlStore::namespace()` (defaults to [`CONTROL_REVOCATIONS_DICT`]).
    pub dict_name: String,
    /// Bounded dict capacity (defaults to [`DEFAULT_REVOCATION_DICT_CAPACITY`]).
    pub capacity: u64,
    /// Per-entry TTL in ms (defaults to [`DEFAULT_REVOCATION_DICT_TTL_MS`]).
    pub ttl_ms: u64,
    /// Long-poll wait duration in ms for each `DictChanges` call (defaults to
    /// [`DEFAULT_REVOCATION_WATCH_WAIT_MS`], 250 ms).
    pub wait_ms: u32,
    /// Optional hook invoked after each revocation event is applied locally.
    pub on_event: Option<RevocationCallback>,
}

impl Default for RevocationWatcherConfig {
    fn default() -> Self {
        Self {
            dict_name: CONTROL_REVOCATIONS_DICT.to_owned(),
            capacity: DEFAULT_REVOCATION_DICT_CAPACITY,
            ttl_ms: DEFAULT_REVOCATION_DICT_TTL_MS,
            wait_ms: DEFAULT_REVOCATION_WATCH_WAIT_MS,
            on_event: None,
        }
    }
}

/// Background `DictChanges` watcher that applies cross-front revocations to local auth
/// caches in `<1s` and cleanly joins on [`Self::shutdown`] / [`Drop`].
pub struct RevocationWatcher {
    stop: Arc<AtomicBool>,
    events_applied: Arc<AtomicU64>,
    ready: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl RevocationWatcher {
    /// Start watching `rvisor.control` / `revocations` via `Opcode::DictChanges`.
    pub fn start(
        store: ControlStore,
        tenants: TenantRegistry,
        router_tokens: RouterTokenStore,
        service_tokens: ServiceTokenStore,
        config: RevocationWatcherConfig,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let events_applied = Arc::new(AtomicU64::new(0));
        let ready = Arc::new(AtomicBool::new(false));

        let bg_stop = Arc::clone(&stop);
        let bg_applied = Arc::clone(&events_applied);
        let bg_ready = Arc::clone(&ready);

        let handle = thread::Builder::new()
            .name("rvisor-api-revocation-watch".to_owned())
            .spawn(move || {
                watch_loop(
                    store,
                    tenants,
                    router_tokens,
                    service_tokens,
                    config,
                    bg_stop,
                    bg_applied,
                    bg_ready,
                );
            })?;

        Ok(Self {
            stop,
            events_applied,
            ready,
            thread: Some(handle),
        })
    }

    /// Number of revocation events applied to local caches by this watcher.
    pub fn events_applied(&self) -> u64 {
        self.events_applied.load(Ordering::Acquire)
    }

    /// Returns `true` once the watcher has completed its initial `DictChanges` handshake.
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Signal the watcher thread to exit and wait for it to finish.
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RevocationWatcher {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn apply_revocation_event(
    event: &RevocationEvent,
    tenants: &TenantRegistry,
    router_tokens: &RouterTokenStore,
    service_tokens: &ServiceTokenStore,
    on_event: Option<&RevocationCallback>,
) {
    match event {
        RevocationEvent::TenantApiKey {
            project_id, key_id, ..
        } => {
            let _ = tenants.revoke_api_key(*project_id, key_id);
        }
        RevocationEvent::RouterToken {
            service_id,
            token_id,
            ..
        } => {
            let _ = router_tokens.revoke(service_id, token_id);
        }
        RevocationEvent::ServiceToken {
            project_id,
            service_id,
            token_id,
            ..
        } => {
            let scope = match service_id {
                Some(svc) => ServiceTokenScope::Service(svc.clone()),
                None => ServiceTokenScope::Workspace,
            };
            let _ = service_tokens.revoke(*project_id, &scope, token_id);
        }
        RevocationEvent::TenantDisabled { project_id, .. } => {
            let _ = tenants.set_tenant_enabled(*project_id, false);
        }
        RevocationEvent::RouteInvalidated { .. } => {}
    }
    if let Some(cb) = on_event {
        cb(event);
    }
}

fn rescan_all_revocations(
    client: &mut DataClient,
    object_id: u64,
    tenants: &TenantRegistry,
    router_tokens: &RouterTokenStore,
    service_tokens: &ServiceTokenStore,
    on_event: Option<&RevocationCallback>,
    events_applied: &AtomicU64,
) -> Result<(), rvisor_infra_data::DataError> {
    let mut keys = Vec::new();
    let mut cursor = 0u64;
    loop {
        let page = client.dict_keys(object_id, b"", cursor, RESCAN_PAGE_LIMIT, false)?;
        keys.extend(page.keys);
        if page.done {
            break;
        }
        cursor = page.next_cursor;
    }
    for chunk in keys.chunks(RESCAN_GET_BATCH) {
        let items = client.dict_get(object_id, chunk, false)?;
        for item_opt in items {
            if let Some(item) = item_opt
                && let Ok(ev) = decode_revocation_event(&item.value)
            {
                apply_revocation_event(&ev, tenants, router_tokens, service_tokens, on_event);
                events_applied.fetch_add(1, Ordering::AcqRel);
            }
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn watch_loop(
    store: ControlStore,
    tenants: TenantRegistry,
    router_tokens: RouterTokenStore,
    service_tokens: ServiceTokenStore,
    config: RevocationWatcherConfig,
    stop: Arc<AtomicBool>,
    events_applied: Arc<AtomicU64>,
    ready: Arc<AtomicBool>,
) {
    let wait_ms = config.wait_ms.max(25);
    let read_timeout = Some(Duration::from_millis(u64::from(wait_ms) + 2_000));
    let write_timeout = Some(Duration::from_secs(2));

    let mut epoch = 0u64;
    let mut after_version = 0u64;
    let mut after_key: Vec<u8> = Vec::new();
    let mut initialized = false;

    while !stop.load(Ordering::Acquire) {
        let Ok((addr, mut client)) = store.connect_dedicated(read_timeout, write_timeout) else {
            thread::sleep(WATCH_RECONNECT_BACKOFF);
            continue;
        };

        let mut req =
            CreateOrOpenReq::named(ObjectKind::Dict, store.namespace(), &config.dict_name);
        req.capacity = config.capacity;
        req.ttl_ms = config.ttl_ms;
        req.durable_default = true;
        let opened = match client.create_or_open(&req) {
            Ok(opened) => opened,
            Err(err) => {
                store.note_dedicated_error(&addr, &err);
                thread::sleep(WATCH_RECONNECT_BACKOFF);
                continue;
            }
        };
        let object_id = opened.object_id;

        if !initialized {
            // Establish baseline cursor and apply any revocations written before this front booted.
            match client.dict_changes(object_id, 0, b"", 1, 0, false) {
                Ok(resp) => {
                    epoch = resp.epoch;
                    after_version = resp.current_version;
                    after_key.clear();
                    match rescan_all_revocations(
                        &mut client,
                        object_id,
                        &tenants,
                        &router_tokens,
                        &service_tokens,
                        config.on_event.as_ref(),
                        &events_applied,
                    ) {
                        Ok(()) => {
                            initialized = true;
                            ready.store(true, Ordering::Release);
                        }
                        Err(err) => {
                            store.note_dedicated_error(&addr, &err);
                            thread::sleep(WATCH_RECONNECT_BACKOFF);
                            continue;
                        }
                    }
                }
                Err(err) => {
                    store.note_dedicated_error(&addr, &err);
                    thread::sleep(WATCH_RECONNECT_BACKOFF);
                    continue;
                }
            }
        }

        while !stop.load(Ordering::Acquire) {
            match client.dict_changes(
                object_id,
                after_version,
                &after_key,
                WATCH_BATCH_LIMIT,
                wait_ms,
                false,
            ) {
                Ok(resp) => {
                    if resp.reset_required || (epoch != 0 && resp.epoch != epoch) {
                        epoch = resp.epoch;
                        after_version = resp.current_version;
                        after_key.clear();
                        if let Err(err) = rescan_all_revocations(
                            &mut client,
                            object_id,
                            &tenants,
                            &router_tokens,
                            &service_tokens,
                            config.on_event.as_ref(),
                            &events_applied,
                        ) {
                            store.note_dedicated_error(&addr, &err);
                            break;
                        }
                        continue;
                    }
                    epoch = resp.epoch;
                    for entry in &resp.entries {
                        if !entry.deleted
                            && let Some(ref val) = entry.value
                            && let Ok(ev) = decode_revocation_event(val)
                        {
                            apply_revocation_event(
                                &ev,
                                &tenants,
                                &router_tokens,
                                &service_tokens,
                                config.on_event.as_ref(),
                            );
                            events_applied.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                    if let Some(last) = resp.entries.last() {
                        if resp.done {
                            after_version = resp.current_version.max(last.version);
                            after_key.clear();
                        } else {
                            after_version = last.version;
                            after_key = last.key.clone();
                        }
                    } else if resp.current_version > after_version {
                        after_version = resp.current_version;
                        after_key.clear();
                    }
                }
                Err(err) => {
                    store.note_dedicated_error(&addr, &err);
                    break;
                }
            }
        }

        if !stop.load(Ordering::Acquire) {
            thread::sleep(WATCH_RECONNECT_BACKOFF);
        }
    }
}

#[cfg(test)]
#[path = "revocation_test.rs"]
mod tests;
