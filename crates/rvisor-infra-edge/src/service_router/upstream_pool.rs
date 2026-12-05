use std::collections::{HashMap, HashSet};
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use hyper::body::Incoming;
use hyper::client::conn::{http1 as h1_client, http2 as h2_client};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rvisor_protocol::JobId;
use tokio::net::TcpStream;

use crate::proxy_tier::ServicePool;

/// Maximum idle HTTP/1.1 keep-alive connections cached per replica.
const MAX_IDLE_H1_PER_REPLICA: usize = 32;

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub(super) struct ReplicaKey {
    pub(super) replica_id: JobId,
    pub(super) addr: SocketAddr,
    pub(super) reset_gen: u64,
}

pub(super) struct ReplicaConnSlot {
    /// Lock-free-read fast slot for the persistent HTTP/2 multiplexed upstream sender.
    h2_fast: RwLock<Option<h2_client::SendRequest<Incoming>>>,
    /// Serializes concurrent cold-connects to the same replica so only 1 H2 TCP conn opens.
    h2_connect_lock: tokio::sync::Mutex<()>,
    /// Cached negative hint when a replica rejects `h2c` prior knowledge (HTTP/1.1-only replica).
    h2_unsupported: AtomicBool,
    /// Idle HTTP/1.1 keep-alive senders ready for reuse.
    h1_idle: Mutex<Vec<h1_client::SendRequest<Incoming>>>,
}

impl ReplicaConnSlot {
    pub(super) fn new() -> Self {
        Self {
            h2_fast: RwLock::new(None),
            h2_connect_lock: tokio::sync::Mutex::new(()),
            h2_unsupported: AtomicBool::new(false),
            h1_idle: Mutex::new(Vec::new()),
        }
    }
}

pub(super) struct UpstreamPool {
    connect_timeout: Duration,
    slots: RwLock<HashMap<ReplicaKey, Arc<ReplicaConnSlot>>>,
    last_reconciled_gen: AtomicU64,
    last_multi_gens: RwLock<Vec<(usize, u64)>>,
}

impl UpstreamPool {
    pub(super) fn new(connect_timeout: Duration) -> Self {
        Self {
            connect_timeout,
            slots: RwLock::new(HashMap::new()),
            last_reconciled_gen: AtomicU64::new(0),
            last_multi_gens: RwLock::new(Vec::new()),
        }
    }

    pub(super) fn slot_for(&self, key: ReplicaKey) -> Arc<ReplicaConnSlot> {
        if let Some(slot) = self.slots.read().unwrap().get(&key) {
            return Arc::clone(slot);
        }
        let mut map = self.slots.write().unwrap();
        Arc::clone(
            map.entry(key)
                .or_insert_with(|| Arc::new(ReplicaConnSlot::new())),
        )
    }

    /// Evict cached connection slots for replicas that are no longer present in `pool`
    /// (for example after `reconcile_replica_pool` removes scaled-down or replaced replicas).
    pub(super) fn sync_with_pool(&self, pool: &ServicePool) {
        let topo_gen = pool.topology_generation();
        if self.last_reconciled_gen.load(Ordering::Acquire) >= topo_gen {
            return;
        }
        let live: HashSet<ReplicaKey> = pool
            .replica_reset_generations()
            .into_iter()
            .map(|(replica_id, addr, reset_gen)| ReplicaKey {
                replica_id,
                addr,
                reset_gen,
            })
            .collect();
        {
            let mut map = self.slots.write().unwrap();
            map.retain(|k, _| live.contains(k));
        }
        self.last_reconciled_gen
            .fetch_max(topo_gen, Ordering::Release);
    }

    /// Multi-pool variant of [`Self::sync_with_pool`]: evicts cached connection slots only for
    /// replicas absent from ALL active pools (primary + every configured variant pool), so
    /// requests to one variant never evict another variant's warm upstream connections.
    pub(super) fn sync_with_pools(&self, pools: &[Arc<ServicePool>]) {
        {
            let gens = self.last_multi_gens.read().unwrap();
            if gens.len() == pools.len()
                && gens.iter().zip(pools.iter()).all(|(&(ptr, g), p)| {
                    ptr == (Arc::as_ptr(p) as usize) && g == p.topology_generation()
                })
            {
                return;
            }
        }
        let mut new_gens = Vec::with_capacity(pools.len());
        let mut live: HashSet<ReplicaKey> = HashSet::new();
        for pool in pools {
            new_gens.push((Arc::as_ptr(pool) as usize, pool.topology_generation()));
            for (replica_id, addr, reset_gen) in pool.replica_reset_generations() {
                live.insert(ReplicaKey {
                    replica_id,
                    addr,
                    reset_gen,
                });
            }
        }
        {
            let mut map = self.slots.write().unwrap();
            map.retain(|k, _| live.contains(k));
        }
        *self.last_multi_gens.write().unwrap() = new_gens;
    }

    #[cfg(test)]
    pub(super) fn slot_count(&self) -> usize {
        self.slots.read().unwrap().len()
    }

    pub(super) fn evict_replica(&self, replica_id: JobId) {
        let mut map = self.slots.write().unwrap();
        map.retain(|k, _| k.replica_id != replica_id);
    }

    pub(super) fn evict_all(&self) {
        self.slots.write().unwrap().clear();
    }

    pub(super) fn is_h2_unsupported(&self, key: ReplicaKey) -> bool {
        self.slots
            .read()
            .unwrap()
            .get(&key)
            .is_some_and(|s| s.h2_unsupported.load(Ordering::Acquire))
    }

    pub(super) fn mark_h2_unsupported(&self, key: ReplicaKey) {
        let slot = self.slot_for(key);
        slot.h2_unsupported.store(true, Ordering::Release);
    }

    pub(super) async fn get_h2_sender(
        &self,
        key: ReplicaKey,
    ) -> io::Result<h2_client::SendRequest<Incoming>> {
        let slot = self.slot_for(key);
        // Hot path: read-lock only (zero async mutex contention across multiplexed streams!).
        {
            let guard = slot.h2_fast.read().unwrap();
            if let Some(ref sender) = *guard
                && !sender.is_closed()
            {
                return Ok(sender.clone());
            }
        }

        // Cold path: serialize TCP connect + H2 handshake per replica.
        let _conn_guard = slot.h2_connect_lock.lock().await;
        {
            let guard = slot.h2_fast.read().unwrap();
            if let Some(ref sender) = *guard
                && !sender.is_closed()
            {
                return Ok(sender.clone());
            }
        }

        let stream = connect_tcp_with_timeout(key.addr, self.connect_timeout).await?;
        let mut builder = h2_client::Builder::new(TokioExecutor::new());
        builder
            .initial_connection_window_size(4 * 1024 * 1024)
            .initial_stream_window_size(1024 * 1024);

        let (sender, conn) = tokio::time::timeout(
            self.connect_timeout,
            builder.handshake(TokioIo::new(stream)),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream h2 handshake timeout"))?
        .map_err(|e| io::Error::other(format!("upstream h2 handshake: {e}")))?;

        tokio::spawn(async move {
            let _ = conn.await;
        });

        *slot.h2_fast.write().unwrap() = Some(sender.clone());
        Ok(sender)
    }

    pub(super) fn clear_h2_sender(&self, key: ReplicaKey) {
        if let Some(slot) = self.slots.read().unwrap().get(&key) {
            *slot.h2_fast.write().unwrap() = None;
        }
    }

    pub(super) async fn checkout_h1_sender(
        &self,
        key: ReplicaKey,
    ) -> io::Result<h1_client::SendRequest<Incoming>> {
        let slot = self.slot_for(key);
        loop {
            let maybe = slot.h1_idle.lock().unwrap().pop();
            let Some(mut sender) = maybe else {
                break;
            };
            if !sender.is_closed() && sender.ready().await.is_ok() {
                return Ok(sender);
            }
        }

        let stream = connect_tcp_with_timeout(key.addr, self.connect_timeout).await?;
        let (sender, conn) = tokio::time::timeout(
            self.connect_timeout,
            h1_client::handshake(TokioIo::new(stream)),
        )
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream h1 handshake timeout"))?
        .map_err(|e| io::Error::other(format!("upstream h1 handshake: {e}")))?;

        tokio::spawn(async move {
            let _ = conn.await;
        });
        Ok(sender)
    }

    pub(super) fn return_h1(&self, key: ReplicaKey, sender: h1_client::SendRequest<Incoming>) {
        if sender.is_closed() {
            return;
        }
        if let Some(slot) = self.slots.read().unwrap().get(&key) {
            let mut idle = slot.h1_idle.lock().unwrap();
            if idle.len() < MAX_IDLE_H1_PER_REPLICA {
                idle.push(sender);
            }
        }
    }
}

pub(super) async fn connect_tcp_with_timeout(
    addr: SocketAddr,
    timeout: Duration,
) -> io::Result<TcpStream> {
    let stream = tokio::time::timeout(timeout, TcpStream::connect(addr))
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream connect timeout"))??;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}
