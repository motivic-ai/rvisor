//! Asynchronous dying-stub reaper queue ([`DyingStubs`]) and pre-booted
//! fresh-stub pool ([`StubPool`]) for arm64 systrap.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

#[cfg(test)]
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::PlatformError;

use super::super::SeccompTrapConfig;
use super::spawner::NotifWatcherShared;
use super::stub::StubProcess;

/// Destroyed stubs left for a later sweep beyond which `destroy_address_space` reaps itself.
pub(super) const MAX_DYING_STUBS: usize = 8;

/// Stubs already killed by `destroy_address_space` (guest memory unmapped, `SIGKILL` sent)
/// and not yet reaped. Swept without blocking on every space creation and destruction.
#[derive(Default)]
pub(super) struct DyingStubs(Mutex<Vec<StubProcess>>);

impl DyingStubs {
    /// Add `killed` (if any), reap every stub that has exited, and return the ones the
    /// caller must drop (reaping them) outside the lock: those exited, plus the oldest
    /// if more than [`MAX_DYING_STUBS`] remain.
    pub(super) fn sweep(&self, killed: Option<StubProcess>) -> Vec<StubProcess> {
        let mut dying = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        dying.extend(killed);
        let mut done: Vec<StubProcess> = dying.extract_if(.., |s| s.poll_stub_exited()).collect();
        if dying.len() > MAX_DYING_STUBS {
            done.push(dying.remove(0));
        }
        done
    }

    pub(super) fn take_all(&self) -> Vec<StubProcess> {
        std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

/// Initial and maximum backoff when the pool refill thread hits a spawn error.
pub(super) const REFILL_BACKOFF_INITIAL: Duration = Duration::from_millis(50);
pub(super) const REFILL_BACKOFF_MAX: Duration = Duration::from_secs(2);

pub(super) struct StubPoolState {
    pub(super) ready: VecDeque<StubProcess>,
    pub(super) shutdown: bool,
    pub(super) last_failed: bool,
    pub(super) take_gen: u64,
    #[cfg(test)]
    pub(super) in_flight: bool,
    #[cfg(test)]
    pub(super) fail_next_spawns: usize,
    #[cfg(test)]
    pub(super) refill_attempts: u64,
    #[cfg(test)]
    pub(super) refill_successes: u64,
    #[cfg(test)]
    pub(super) take_hits: u64,
    #[cfg(test)]
    pub(super) take_misses: u64,
}

pub(super) struct StubPoolShared {
    /// Leaf lock: never held across `StubProcess::spawn`, `StubProcess::drop`, or any other
    /// platform/stub lock.
    pub(super) state: Mutex<StubPoolState>,
    pub(super) cv: Condvar,
    pub(super) target: usize,
    pub(super) config: SeccompTrapConfig,
    pub(super) notif_watcher: Arc<NotifWatcherShared>,
}

impl StubPoolShared {
    pub(super) fn lock(&self) -> std::sync::MutexGuard<'_, StubPoolState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Small pool of pre-booted, never-used stub processes refilled off the caller's path.
pub(super) struct StubPool {
    pub(super) shared: Arc<StubPoolShared>,
    pub(super) refill_thread: Option<JoinHandle<()>>,
}

impl StubPool {
    pub(super) fn new(
        target: usize,
        config: SeccompTrapConfig,
        notif_watcher: Arc<NotifWatcherShared>,
    ) -> Option<Self> {
        let target = target.min(SeccompTrapConfig::MAX_STUB_POOL_SIZE);
        if target == 0 {
            return None;
        }
        let shared = Arc::new(StubPoolShared {
            state: Mutex::new(StubPoolState {
                ready: VecDeque::with_capacity(target),
                shutdown: false,
                last_failed: false,
                take_gen: 0,
                #[cfg(test)]
                in_flight: false,
                #[cfg(test)]
                fail_next_spawns: 0,
                #[cfg(test)]
                refill_attempts: 0,
                #[cfg(test)]
                refill_successes: 0,
                #[cfg(test)]
                take_hits: 0,
                #[cfg(test)]
                take_misses: 0,
            }),
            cv: Condvar::new(),
            target,
            config,
            notif_watcher,
        });
        let bg = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rvisor-systrap-pool".into())
            .spawn(move || refill_loop(bg))
            .ok()?;
        Some(Self {
            shared,
            refill_thread: Some(handle),
        })
    }

    /// Take one ready stub without ever waiting for a refill.
    pub(super) fn take(&self) -> Option<StubProcess> {
        let mut st = self.shared.lock();
        st.take_gen = st.take_gen.wrapping_add(1);
        st.last_failed = false;
        let stub = st.ready.pop_front();
        #[cfg(test)]
        {
            if stub.is_some() {
                st.take_hits += 1;
            } else {
                st.take_misses += 1;
            }
        }
        let should_wake = !st.shutdown && st.ready.len() < self.shared.target;
        drop(st);
        if should_wake {
            self.shared.cv.notify_one();
        }
        stub
    }

    pub(super) fn pooled_pids(&self) -> Vec<i32> {
        self.shared.lock().ready.iter().map(|s| s.pid).collect()
    }
}

impl Drop for StubPool {
    fn drop(&mut self) {
        let drained: Vec<StubProcess> = {
            let mut st = self.shared.lock();
            st.shutdown = true;
            st.ready.drain(..).collect()
        };
        self.shared.cv.notify_all();
        drop(drained);
        if let Some(handle) = self.refill_thread.take() {
            let _ = handle.join();
        }
        let leftover: Vec<StubProcess> = self.shared.lock().ready.drain(..).collect();
        drop(leftover);
    }
}

fn spawn_for_pool(shared: &StubPoolShared) -> Result<StubProcess, PlatformError> {
    #[cfg(test)]
    {
        let mut st = shared.lock();
        st.refill_attempts += 1;
        if st.fail_next_spawns > 0 {
            st.fail_next_spawns -= 1;
            return Err(PlatformError::Backend(Errno::EAGAIN.raw()));
        }
    }
    StubProcess::spawn(shared.config, Arc::clone(&shared.notif_watcher), false)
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
                    #[cfg(test)]
                    {
                        st.in_flight = true;
                    }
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
        let spawned = spawn_for_pool(&shared);

        let mut st = shared.lock();
        #[cfg(test)]
        {
            st.in_flight = false;
        }
        match spawned {
            Ok(stub) => {
                backoff = REFILL_BACKOFF_INITIAL;
                st.last_failed = false;
                #[cfg(test)]
                {
                    st.refill_successes += 1;
                }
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
