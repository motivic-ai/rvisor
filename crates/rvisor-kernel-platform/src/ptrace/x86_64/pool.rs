//! Background pool of pre-booted stub processes.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::Duration;

use super::platform::PtracePlatform;
use super::spawner::{PooledStub, spawn_raw_stub};
use super::stub_asm::StubTemplate;

/// Initial and maximum backoff when the pool refill thread hits a spawn error.
const REFILL_BACKOFF_INITIAL: Duration = Duration::from_millis(10);
const REFILL_BACKOFF_MAX: Duration = Duration::from_secs(1);

pub(super) fn env_stub_pool_size() -> Option<usize> {
    static ENV: OnceLock<Option<usize>> = OnceLock::new();
    *ENV.get_or_init(|| {
        crate::env_parse::read_stub_pool_env(
            "RVISOR_PTRACE_STUB_POOL",
            PtracePlatform::MAX_STUB_POOL_SIZE,
        )
    })
}

struct StubPoolState {
    ready: VecDeque<PooledStub>,
    shutdown: bool,
    last_failed: bool,
    take_gen: u64,
}

struct StubPoolShared {
    /// Leaf lock: never held across `spawn_raw_stub`, `PooledStub::drop`, or any
    /// other platform/space lock.
    state: Mutex<StubPoolState>,
    cv: Condvar,
    target: usize,
    template: StubTemplate,
}

impl StubPoolShared {
    fn lock(&self) -> std::sync::MutexGuard<'_, StubPoolState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Small pool of pre-booted, never-used stub processes refilled off the caller's path.
pub(super) struct StubPool {
    shared: Arc<StubPoolShared>,
    refill_thread: Option<std::thread::JoinHandle<()>>,
}

impl StubPool {
    pub(super) fn new(target: usize, template: StubTemplate) -> Option<Self> {
        let target = target.min(PtracePlatform::MAX_STUB_POOL_SIZE);
        if target == 0 {
            return None;
        }
        let shared = Arc::new(StubPoolShared {
            state: Mutex::new(StubPoolState {
                ready: VecDeque::with_capacity(target),
                shutdown: false,
                last_failed: false,
                take_gen: 0,
            }),
            cv: Condvar::new(),
            target,
            template,
        });
        let bg = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("rvisor-ptrace-pool".into())
            .spawn(move || refill_loop(bg))
            .ok()?;
        Some(Self {
            shared,
            refill_thread: Some(handle),
        })
    }

    /// Take one ready stub without ever waiting for a refill.
    pub(super) fn take(&self) -> Option<PooledStub> {
        let mut st = self.shared.lock();
        st.take_gen = st.take_gen.wrapping_add(1);
        st.last_failed = false;
        let stub = st.ready.pop_front();
        let should_wake = !st.shutdown && st.ready.len() < self.shared.target;
        drop(st);
        if should_wake {
            self.shared.cv.notify_one();
        }
        stub
    }

    pub(super) fn pooled_pids(&self) -> Vec<i32> {
        self.shared.lock().ready.iter().map(|s| s.tgid).collect()
    }

    #[cfg(test)]
    pub(super) fn target(&self) -> usize {
        self.shared.target
    }
}

impl Drop for StubPool {
    fn drop(&mut self) {
        let drained: Vec<PooledStub> = {
            let mut st = self.shared.lock();
            st.shutdown = true;
            st.ready.drain(..).collect()
        };
        self.shared.cv.notify_all();
        drop(drained);
        if let Some(handle) = self.refill_thread.take() {
            let _ = handle.join();
        }
        let leftover: Vec<PooledStub> = self.shared.lock().ready.drain(..).collect();
        drop(leftover);
    }
}

fn refill_loop(shared: Arc<StubPoolShared>) {
    let mut backoff = REFILL_BACKOFF_INITIAL;
    let mut seen_take_gen = 0u64;
    loop {
        {
            let mut st = shared.lock();
            loop {
                if st.shutdown {
                    return;
                }
                if st.take_gen != seen_take_gen {
                    seen_take_gen = st.take_gen;
                    backoff = REFILL_BACKOFF_INITIAL;
                }
                if st.ready.len() < shared.target && !st.last_failed {
                    break;
                }
                if st.ready.len() < shared.target && st.last_failed {
                    let (guard, timeout) = shared
                        .cv
                        .wait_timeout(st, backoff)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    st = guard;
                    if st.shutdown {
                        return;
                    }
                    if st.take_gen != seen_take_gen {
                        seen_take_gen = st.take_gen;
                        st.last_failed = false;
                        backoff = REFILL_BACKOFF_INITIAL;
                    } else if timeout.timed_out() {
                        st.last_failed = false;
                        backoff = (backoff * 2).min(REFILL_BACKOFF_MAX);
                    }
                    continue;
                }
                st = shared
                    .cv
                    .wait(st)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }

        // Spawn outside `shared.state` so `take()` and `drop()` never wait on a spawn.
        let spawned = spawn_raw_stub(shared.template);

        let mut st = shared.lock();
        match spawned {
            Ok(stub) => {
                backoff = REFILL_BACKOFF_INITIAL;
                st.last_failed = false;
                if st.shutdown || st.ready.len() >= shared.target {
                    drop(st);
                    drop(stub);
                } else {
                    st.ready.push_back(stub);
                }
            }
            Err(_) => {
                st.last_failed = true;
            }
        }
    }
}
