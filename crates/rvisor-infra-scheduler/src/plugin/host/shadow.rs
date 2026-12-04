//! Background shadow-mode plugin runner and agreement/diff report capture.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crate::plugin::replay::{RecordedBatch, ShadowDiffReport, ShadowMetrics};

use super::{ActivePluginSlot, MAX_RETAINED_HISTORY, PluginHostConfig, execute_slot_batch};

pub(super) struct ShadowJob {
    pub(super) recorded: RecordedBatch,
    pub(super) live_plugin_name: String,
    pub(super) live_fuel: u64,
    pub(super) live_latency_ns: u64,
    pub(super) shadow_slot: Arc<ActivePluginSlot>,
    pub(super) config: PluginHostConfig,
}

struct ShadowQueueState {
    jobs: VecDeque<ShadowJob>,
    in_flight: usize,
    shutdown: bool,
    metrics: ShadowMetrics,
    reports: VecDeque<ShadowDiffReport>,
}

/// Persistent background runner executing shadow plugins in parallel on cloned batch inputs.
/// Lazily spawns its worker thread only when shadow mode is actually enabled.
pub(super) struct ShadowRunner {
    state: Arc<(Mutex<ShadowQueueState>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl ShadowRunner {
    pub(super) fn new_lazy() -> Self {
        let state = Arc::new((
            Mutex::new(ShadowQueueState {
                jobs: VecDeque::new(),
                in_flight: 0,
                shutdown: false,
                metrics: ShadowMetrics::default(),
                reports: VecDeque::new(),
            }),
            Condvar::new(),
        ));
        Self {
            state,
            thread: Mutex::new(None),
        }
    }

    pub(super) fn ensure_started(&self) {
        let mut handle_guard = self.thread.lock().unwrap_or_else(|e| e.into_inner());
        if handle_guard.is_some() {
            return;
        }
        let (lock, _) = &*self.state;
        if lock.lock().unwrap_or_else(|e| e.into_inner()).shutdown {
            return;
        }
        let worker_state = Arc::clone(&self.state);
        let handle = thread::Builder::new()
            .name("rvisor-sched-shadow".into())
            .spawn(move || run_shadow_loop(worker_state))
            .expect("spawn scheduler shadow thread");
        *handle_guard = Some(handle);
    }

    pub(super) fn enqueue(&self, job: ShadowJob) {
        self.ensure_started();
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return;
        }
        // Keep queue bounded so a very slow candidate shadow plugin never OOMs the host.
        if guard.jobs.len() >= MAX_RETAINED_HISTORY {
            guard.jobs.pop_front();
        }
        guard.jobs.push_back(job);
        cv.notify_one();
    }

    pub(super) fn flush(&self) {
        if self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while (!guard.jobs.is_empty() || guard.in_flight > 0) && !guard.shutdown {
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(super) fn metrics(&self) -> ShadowMetrics {
        let (lock, _) = &*self.state;
        lock.lock().unwrap_or_else(|e| e.into_inner()).metrics
    }

    pub(super) fn take_reports(&self) -> Vec<ShadowDiffReport> {
        let (lock, _) = &*self.state;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.reports.drain(..).collect()
    }
}

impl Drop for ShadowRunner {
    fn drop(&mut self) {
        {
            let (lock, cv) = &*self.state;
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            guard.jobs.clear();
            cv.notify_all();
        }
        let handle = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.join();
        }
    }
}

fn run_shadow_loop(state: Arc<(Mutex<ShadowQueueState>, Condvar)>) {
    let (lock, cv) = &*state;
    loop {
        let job = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = guard.jobs.pop_front() {
                    guard.in_flight += 1;
                    break job;
                }
                if guard.shutdown {
                    return;
                }
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };

        let now = Instant::now();
        let (table, reservations) = job.recorded.materialize(now);
        let shadow_res = execute_slot_batch(
            &job.shadow_slot,
            &table,
            &reservations,
            &job.recorded.requests,
            job.recorded.seed,
            job.recorded.batch_id,
            now,
            job.config,
            None,
        );
        let report = ShadowDiffReport::build(
            job.recorded.batch_id,
            job.live_plugin_name,
            &job.recorded.live_outcomes,
            job.live_fuel,
            job.live_latency_ns,
            &shadow_res.decisions,
            shadow_res.trace,
        );

        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.metrics.record(&report);
            if guard.reports.len() >= MAX_RETAINED_HISTORY {
                guard.reports.pop_front();
            }
            guard.reports.push_back(report);
            guard.in_flight = guard.in_flight.saturating_sub(1);
            cv.notify_all();
        }
    }
}
