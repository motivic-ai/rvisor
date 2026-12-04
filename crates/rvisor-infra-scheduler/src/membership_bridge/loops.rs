//! Background bridge handle and TCP / in-process membership synchronization loops.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rvisor_infra_membership::{
    EventSubscription, MembershipClient, MembershipError, MembershipEvent, MembershipNode,
    RecvTimeoutError, WorkerRecord,
};

use super::MembershipWorkerSink;
use super::config::{
    AtomicBridgeStats, MembershipBridgeConfig, MembershipBridgeStats, MembershipSource,
};
use super::state::{AppliedTransition, MembershipWorkerBridge};

///
/// Dropping the handle automatically signals shutdown and joins the background
/// thread cleanly so no threads leak across tests or restarts.
pub struct MembershipBridgeHandle {
    pub(super) stop: Arc<AtomicBool>,
    pub(super) wake: Arc<(Mutex<bool>, Condvar)>,
    pub(super) stats: Arc<AtomicBridgeStats>,
    pub(super) active_sub: Arc<Mutex<Option<Arc<EventSubscription>>>>,
    pub(super) thread: Mutex<Option<JoinHandle<()>>>,
}

impl MembershipBridgeHandle {
    /// Snapshot the bridge's current connection state and counters.
    pub fn stats(&self) -> MembershipBridgeStats {
        self.stats.snapshot()
    }

    /// Returns `true` when the bridge currently holds an active synchronized membership stream.
    pub fn is_connected(&self) -> bool {
        self.stats.connected.load(Ordering::Acquire)
    }

    /// Signal the background bridge loop to stop and join its thread cleanly (idempotent).
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        {
            let (lock, cv) = &*self.wake;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            *guard = true;
            cv.notify_all();
        }
        if let Some(sub) = self
            .active_sub
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            sub.close();
        }
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        self.stats.set_connected(false);
    }
}

impl Drop for MembershipBridgeHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(super) fn run_bridge_loop<S: MembershipWorkerSink>(
    config: MembershipBridgeConfig,
    sink: S,
    stop: Arc<AtomicBool>,
    wake: Arc<(Mutex<bool>, Condvar)>,
    shared_stats: Arc<AtomicBridgeStats>,
    active_sub: Arc<Mutex<Option<Arc<EventSubscription>>>>,
) {
    let mut bridge = MembershipWorkerBridge::new(config.default_shape_class);
    match config.source.clone() {
        MembershipSource::Tcp(addrs) => {
            run_tcp_bridge_loop(
                &config,
                &addrs,
                &sink,
                &mut bridge,
                &stop,
                &wake,
                &shared_stats,
            );
        }
        MembershipSource::InProcess(node) => {
            run_in_process_bridge_loop(
                &config,
                &node,
                &sink,
                &mut bridge,
                &stop,
                &wake,
                &shared_stats,
                &active_sub,
            );
        }
    }
    shared_stats.set_connected(false);
    shared_stats.sync_from(&bridge.stats);
}

fn sleep_interruptible(wake: &(Mutex<bool>, Condvar), stop: &AtomicBool, dur: Duration) {
    if dur.is_zero() || stop.load(Ordering::Acquire) {
        return;
    }
    let deadline = Instant::now() + dur;
    let (lock, cv) = wake;
    let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
    while !*stopped && !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let (next, res) = cv
            .wait_timeout(stopped, deadline.saturating_duration_since(now))
            .unwrap_or_else(|e| e.into_inner());
        stopped = next;
        if res.timed_out() {
            break;
        }
    }
}

fn find_leader_client(
    addrs: &[SocketAddr],
    preferred_idx: &mut usize,
    rpc_timeout: Duration,
    stop: &AtomicBool,
) -> Option<(SocketAddr, MembershipClient)> {
    let n = addrs.len();
    for offset in 0..n {
        if stop.load(Ordering::Acquire) {
            return None;
        }
        let idx = (*preferred_idx + offset) % n;
        let addr = addrs[idx];
        let Ok(mut client) = MembershipClient::connect_timeout(addr, rpc_timeout) else {
            continue;
        };
        if stop.load(Ordering::Acquire) {
            return None;
        }
        if let Ok(pong) = client.ping()
            && pong.is_leader
        {
            *preferred_idx = idx;
            return Some((addr, client));
        }
    }
    None
}

fn run_tcp_bridge_loop<S: MembershipWorkerSink>(
    config: &MembershipBridgeConfig,
    addrs: &[SocketAddr],
    sink: &S,
    bridge: &mut MembershipWorkerBridge,
    stop: &AtomicBool,
    wake: &(Mutex<bool>, Condvar),
    shared_stats: &AtomicBridgeStats,
) {
    let mut preferred_idx = 0usize;
    let mut backoff = config.initial_reconnect_backoff;
    let mut ever_connected = false;

    while !stop.load(Ordering::Acquire) {
        let Some((leader_addr, mut rpc_client)) =
            find_leader_client(addrs, &mut preferred_idx, config.rpc_timeout, stop)
        else {
            shared_stats.set_connected(false);
            if !stop.load(Ordering::Acquire) {
                if ever_connected {
                    bridge.stats.reconnects = bridge.stats.reconnects.saturating_add(1);
                    shared_stats.sync_from(&bridge.stats);
                }
                sleep_interruptible(wake, stop, backoff);
                backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
            }
            continue;
        };

        if stop.load(Ordering::Acquire) {
            break;
        }

        // 1. Open dedicated event subscription FIRST (registers on the leader's EventHub
        //    before the linearizable snapshot so zero commits can slip through the gap).
        let sub_client = match MembershipClient::connect_timeout(leader_addr, config.rpc_timeout) {
            Ok(c) => c,
            Err(_) => {
                preferred_idx = (preferred_idx + 1) % addrs.len();
                sleep_interruptible(wake, stop, backoff);
                backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
                continue;
            }
        };
        if stop.load(Ordering::Acquire) {
            break;
        }
        let mut event_stream = match sub_client.subscribe_events(false) {
            Ok(s) => s,
            Err(_) => {
                preferred_idx = (preferred_idx + 1) % addrs.len();
                sleep_interruptible(wake, stop, backoff);
                backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
                continue;
            }
        };
        if stop.load(Ordering::Acquire) {
            event_stream.close();
            break;
        }

        // 2. Take an authoritative linearizable snapshot INCLUDING departed tombstones
        //    so `bridge.observed` records `(worker_id, lease_term, Departed)` before
        //    draining any queued events from the subscribe-to-snapshot window.
        let snapshot = match rpc_client.list_workers(true) {
            Ok(workers) => workers,
            Err(_) => {
                event_stream.close();
                preferred_idx = (preferred_idx + 1) % addrs.len();
                if !stop.load(Ordering::Acquire) {
                    if ever_connected {
                        bridge.stats.reconnects = bridge.stats.reconnects.saturating_add(1);
                        shared_stats.sync_from(&bridge.stats);
                    }
                    sleep_interruptible(wake, stop, backoff);
                    backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
                }
                continue;
            }
        };
        if stop.load(Ordering::Acquire) {
            event_stream.close();
            break;
        }

        // 3. Reconcile snapshot into target tables and mark connected.
        let now = Instant::now();
        apply_snapshot_to_sink(bridge, &snapshot, sink, now, stop);
        if stop.load(Ordering::Acquire) {
            event_stream.close();
            break;
        }
        ever_connected = true;
        backoff = config.initial_reconnect_backoff;
        shared_stats.set_connected(true);
        shared_stats.sync_from(&bridge.stats);

        // 4. Consume real-time pushed events while periodically reconciling snapshots
        //    (observing C0 lease renewals + verifying quorum leadership via ReadIndex)
        //    on EVERY iteration so sustained event churn never starves `rpc_client`.
        let mut last_snapshot_refresh = Instant::now();
        let mut last_probe = last_snapshot_refresh;
        while !stop.load(Ordering::Acquire) {
            let refresh_interval =
                bridge.effective_snapshot_refresh_interval(config.snapshot_refresh_interval);
            let until_refresh = refresh_interval.saturating_sub(last_snapshot_refresh.elapsed());
            let until_probe = config
                .leader_probe_interval
                .saturating_sub(last_probe.elapsed());
            let poll_wait = config
                .event_poll_timeout
                .min(until_refresh)
                .min(until_probe)
                .max(Duration::from_millis(1));

            match event_stream.recv_timeout(poll_wait) {
                Ok(ev) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let ev_now = Instant::now();
                    apply_event_to_sink(bridge, &ev, sink, ev_now, stop);
                    shared_stats.sync_from(&bridge.stats);
                }
                Err(MembershipError::Timeout) => {}
                Err(_) => {
                    break;
                }
            }

            if stop.load(Ordering::Acquire) {
                break;
            }

            let refresh_interval =
                bridge.effective_snapshot_refresh_interval(config.snapshot_refresh_interval);
            if last_snapshot_refresh.elapsed() >= refresh_interval {
                match rpc_client.list_workers(true) {
                    Ok(fresh) => {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let snap_now = Instant::now();
                        apply_snapshot_to_sink(bridge, &fresh, sink, snap_now, stop);
                        shared_stats.sync_from(&bridge.stats);
                        let done = Instant::now();
                        last_snapshot_refresh = done;
                        last_probe = done;
                    }
                    Err(_) => {
                        // Leader stepped down, partitioned, or died: reconnect and resync.
                        break;
                    }
                }
            } else if last_probe.elapsed() >= config.leader_probe_interval {
                last_probe = Instant::now();
                match rpc_client.ping() {
                    Ok(pong) if pong.is_leader => {}
                    _ => {
                        // Leader stepped down, partitioned, or died: reconnect and resync.
                        break;
                    }
                }
            }
        }

        event_stream.close();
        shared_stats.set_connected(false);
        if !stop.load(Ordering::Acquire) {
            bridge.stats.reconnects = bridge.stats.reconnects.saturating_add(1);
            shared_stats.sync_from(&bridge.stats);
            preferred_idx = (preferred_idx + 1) % addrs.len();
            sleep_interruptible(wake, stop, backoff);
            backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_in_process_bridge_loop<S: MembershipWorkerSink>(
    config: &MembershipBridgeConfig,
    node: &Arc<MembershipNode>,
    sink: &S,
    bridge: &mut MembershipWorkerBridge,
    stop: &AtomicBool,
    wake: &(Mutex<bool>, Condvar),
    shared_stats: &AtomicBridgeStats,
    active_sub: &Arc<Mutex<Option<Arc<EventSubscription>>>>,
) {
    let mut backoff = config.initial_reconnect_backoff;

    while !stop.load(Ordering::Acquire) && !node.is_stopped() {
        let sub = Arc::new(node.subscribe());
        {
            let mut slot = active_sub.lock().unwrap_or_else(|e| e.into_inner());
            if stop.load(Ordering::Acquire) {
                sub.close();
                break;
            }
            *slot = Some(Arc::clone(&sub));
        }

        // Snapshot WITH departed tombstones (`include_departed = true`). Because C0 retains
        // departed workers with their highest `LeaseTerm` and `bridge` enforces monotonic
        // `(LeaseTerm, WorkerPhase, lease_renewal_seq)` fencing, any pre-snapshot event
        // already reflected in `snapshot` (including a `WorkerJoined` + `WorkerDeparted`
        // pair committed between `subscribe` and snapshot) is cleanly deduplicated/fenced
        // without transient resurrection.
        let Ok((snapshot, _snapshot_seq)) = node.snapshot_workers_with_event_seq(true) else {
            active_sub.lock().unwrap_or_else(|e| e.into_inner()).take();
            sub.close();
            shared_stats.set_connected(false);
            sleep_interruptible(wake, stop, backoff);
            backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
            continue;
        };
        if stop.load(Ordering::Acquire) {
            active_sub.lock().unwrap_or_else(|e| e.into_inner()).take();
            sub.close();
            break;
        }

        let now = Instant::now();
        apply_snapshot_to_sink(bridge, &snapshot, sink, now, stop);
        if stop.load(Ordering::Acquire) {
            active_sub.lock().unwrap_or_else(|e| e.into_inner()).take();
            sub.close();
            break;
        }
        backoff = config.initial_reconnect_backoff;
        shared_stats.set_connected(true);
        shared_stats.sync_from(&bridge.stats);

        let mut last_snapshot_refresh = Instant::now();
        while !stop.load(Ordering::Acquire) && !node.is_stopped() {
            if sub.dropped_count() > 0 {
                // Subscriber lagged behind queue cap -> close and trigger full snapshot resync.
                break;
            }

            let refresh_interval =
                bridge.effective_snapshot_refresh_interval(config.snapshot_refresh_interval);
            let until_refresh = refresh_interval.saturating_sub(last_snapshot_refresh.elapsed());
            let poll_wait = config
                .event_poll_timeout
                .min(until_refresh)
                .max(Duration::from_millis(1));

            match sub.recv_timeout(poll_wait) {
                Ok(ev) => {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let ev_now = Instant::now();
                    apply_event_to_sink(bridge, &ev, sink, ev_now, stop);
                    shared_stats.sync_from(&bridge.stats);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Closed) => break,
            }

            if stop.load(Ordering::Acquire) || node.is_stopped() {
                break;
            }

            let refresh_interval =
                bridge.effective_snapshot_refresh_interval(config.snapshot_refresh_interval);
            if last_snapshot_refresh.elapsed() >= refresh_interval {
                match node.snapshot_workers_with_event_seq(true) {
                    Ok((fresh, _)) => {
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let snap_now = Instant::now();
                        apply_snapshot_to_sink(bridge, &fresh, sink, snap_now, stop);
                        shared_stats.sync_from(&bridge.stats);
                        last_snapshot_refresh = Instant::now();
                    }
                    Err(_) => break,
                }
            }
        }

        active_sub.lock().unwrap_or_else(|e| e.into_inner()).take();
        sub.close();
        shared_stats.set_connected(false);
        if !stop.load(Ordering::Acquire) && !node.is_stopped() {
            bridge.stats.reconnects = bridge.stats.reconnects.saturating_add(1);
            shared_stats.sync_from(&bridge.stats);
            sleep_interruptible(wake, stop, backoff);
            backoff = (backoff.saturating_mul(2)).min(config.max_reconnect_backoff);
        }
    }
}

pub(super) fn apply_snapshot_to_sink<S: MembershipWorkerSink>(
    bridge: &mut MembershipWorkerBridge,
    snapshot: &[WorkerRecord],
    sink: &S,
    now: Instant,
    stop: &AtomicBool,
) {
    if stop.load(Ordering::Acquire) {
        return;
    }
    let mut deltas = Vec::new();
    sink.with_tables(&mut |table, reservations| {
        if stop.load(Ordering::Acquire) {
            return;
        }
        let (_, applied) = bridge.apply_snapshot_with_deltas(snapshot, table, reservations, now);
        deltas = applied;
    });
    if deltas.is_empty() || stop.load(Ordering::Acquire) {
        return;
    }
    dispatch_deltas_to_sink(&deltas, sink, stop);
}

pub(super) fn apply_event_to_sink<S: MembershipWorkerSink>(
    bridge: &mut MembershipWorkerBridge,
    ev: &MembershipEvent,
    sink: &S,
    now: Instant,
    stop: &AtomicBool,
) {
    if stop.load(Ordering::Acquire) {
        return;
    }
    let mut applied = None;
    sink.with_tables(&mut |table, reservations| {
        if stop.load(Ordering::Acquire) {
            return;
        }
        applied = bridge.apply_event_with_delta(ev, table, reservations, now);
    });
    let Some(delta) = applied else {
        return;
    };
    dispatch_deltas_to_sink(&[delta], sink, stop);
}

fn dispatch_deltas_to_sink<S: MembershipWorkerSink>(
    deltas: &[AppliedTransition],
    sink: &S,
    stop: &AtomicBool,
) {
    for delta in deltas {
        if stop.load(Ordering::Acquire) {
            return;
        }
        match delta {
            AppliedTransition::Synced {
                record,
                locality,
                lease_expires_at,
                became_draining,
            } => {
                sink.on_worker_synced(record.as_ref(), *locality, *lease_expires_at);
                if *became_draining && !stop.load(Ordering::Acquire) {
                    sink.on_worker_draining(record.worker_id, record.lease_term);
                }
            }
            AppliedTransition::Cordoned | AppliedTransition::Uncordoned => {}
            AppliedTransition::Draining {
                worker_id,
                lease_term,
            } => {
                sink.on_worker_draining(*worker_id, *lease_term);
            }
            AppliedTransition::Departed {
                worker_id,
                lease_term,
            } => {
                sink.on_worker_departed(*worker_id, *lease_term);
            }
            AppliedTransition::RegionStatusChanged(region_event) => {
                sink.on_region_status_changed(region_event);
            }
        }
    }
    if !stop.load(Ordering::Acquire) {
        sink.notify_change();
    }
}
