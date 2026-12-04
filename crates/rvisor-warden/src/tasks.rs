//! Bounded host-thread pool for guest tasks.
//!
//! Init runs on `warden-vcpu-0` (`runtime.rs`); cloned tasks run on `warden-task`
//! threads here, dropping `Arc<Kernel>` and quiescence registration before parking.
//! On backends implementing `Platform::reset_vcpu`, a parked thread keeps its reset
//! vCPU for the next task; otherwise the vCPU is destroyed before parking.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_core::{Platform, PlatformError, VcpuConfig, VcpuId};
use rvisor_kernel_sys::{Kernel, NewTask, TaskSpawner, run_guest_task};
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};

use crate::runtime::next_vcpu_id;

const MAX_IDLE_TASK_THREADS: usize = 8;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum TaskPoolMode {
    Off,
    Threads,
    Default,
}

impl TaskPoolMode {
    fn from_env() -> Self {
        static MODE: OnceLock<TaskPoolMode> = OnceLock::new();
        *MODE.get_or_init(|| match std::env::var("RVISOR_TASK_POOL").as_deref() {
            Ok("off") => Self::Off,
            Ok("threads") => Self::Threads,
            _ => Self::Default,
        })
    }
}

struct Work {
    kernel: Arc<Kernel>,
    task: NewTask,
}

struct PoolState {
    live: usize,
    idle: Vec<mpsc::SyncSender<Work>>,
}

pub(crate) struct WardenSpawner<P: Platform + 'static> {
    platform: Arc<P>,
    quiescence: Arc<QuiescenceDomain>,
    pool: Arc<(Mutex<PoolState>, Condvar)>,
    threads: Mutex<Vec<JoinHandle<()>>>,
    mode: TaskPoolMode,
    reuse_vcpu: Arc<AtomicBool>,
}

impl<P: Platform + 'static> WardenSpawner<P> {
    pub(crate) fn new(platform: Arc<P>, quiescence: Arc<QuiescenceDomain>) -> Arc<Self> {
        Self::with_mode(platform, quiescence, TaskPoolMode::from_env())
    }

    fn with_mode(
        platform: Arc<P>,
        quiescence: Arc<QuiescenceDomain>,
        mode: TaskPoolMode,
    ) -> Arc<Self> {
        Arc::new(Self {
            platform,
            quiescence,
            pool: Arc::new((
                Mutex::new(PoolState {
                    live: 0,
                    idle: Vec::new(),
                }),
                Condvar::new(),
            )),
            threads: Mutex::new(Vec::new()),
            mode,
            reuse_vcpu: Arc::new(AtomicBool::new(mode == TaskPoolMode::Default)),
        })
    }

    pub(crate) fn join_all(&self, timeout: Duration) -> usize {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.pool;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        while state.live != 0 {
            let now = Instant::now();
            if now >= deadline {
                return state.live;
            }
            state = cv
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        let idle = std::mem::take(&mut state.idle);
        drop(state);
        drop(idle);
        let handles = std::mem::take(&mut *self.threads.lock().unwrap_or_else(|e| e.into_inner()));
        for h in handles {
            let _ = h.join();
        }
        0
    }
}

impl<P: Platform + 'static> Drop for WardenSpawner<P> {
    fn drop(&mut self) {
        let idle = std::mem::take(&mut self.pool.0.lock().unwrap_or_else(|e| e.into_inner()).idle);
        drop(idle);
    }
}

struct LiveGuard(Weak<(Mutex<PoolState>, Condvar)>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        if let Some(pool) = self.0.upgrade() {
            let (lock, cv) = &*pool;
            let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
            state.live -= 1;
            if state.live == 0 {
                cv.notify_all();
            }
        }
    }
}

struct TaskThread<P: Platform + 'static> {
    platform: Arc<P>,
    vcpu: Option<VcpuId>,
    // Declared before `kernel` so quiescence registration drops before `Arc<Kernel>`.
    thread: RegisteredThread,
    kernel: Arc<Kernel>,
}

impl<P: Platform + 'static> Drop for TaskThread<P> {
    fn drop(&mut self) {
        if let Some(v) = self.vcpu.take() {
            let _ = self.platform.destroy_vcpu(v);
        }
        if thread::panicking() {
            self.kernel.kill_all(&self.thread);
        }
    }
}

struct HeldVcpu<P: Platform + 'static> {
    platform: Arc<P>,
    vcpu: Option<VcpuId>,
}

impl<P: Platform + 'static> Drop for HeldVcpu<P> {
    fn drop(&mut self) {
        if let Some(v) = self.vcpu.take() {
            let _ = self.platform.destroy_vcpu(v);
        }
    }
}

fn worker_loop<P: Platform + 'static>(
    platform: Arc<P>,
    quiescence: Arc<QuiescenceDomain>,
    park: bool,
    reuse_vcpu: Arc<AtomicBool>,
    mut live_guard: LiveGuard,
    mut work: Work,
) {
    let pool = live_guard.0.clone();
    let mut held = HeldVcpu {
        platform: Arc::clone(&platform),
        vcpu: None,
    };
    loop {
        let completed_vcpu = {
            let mut t = TaskThread {
                platform: Arc::clone(&platform),
                vcpu: None,
                thread: quiescence.register(),
                kernel: work.kernel,
            };
            let vcpu = match held.vcpu.take() {
                Some(v) => Ok(v),
                None => platform.new_vcpu(&VcpuConfig {
                    id: next_vcpu_id(),
                    cpu_features: Default::default(),
                }),
            };
            match vcpu {
                Ok(vcpu) => {
                    t.vcpu = Some(vcpu);
                    let kernel = Arc::clone(&t.kernel);
                    match run_guest_task(&kernel, work.task, vcpu, &mut t.thread) {
                        Ok(_) => t.vcpu.take(),
                        Err(err) => {
                            if kernel.fatal_error().is_none() {
                                eprintln!(
                                    "rvisor-warden: guest run loop error after init exited: {err}"
                                );
                            }
                            None
                        }
                    }
                }
                Err(err) => {
                    eprintln!("rvisor-warden: no vCPU for a new guest task, killing it: {err}");
                    t.kernel.discard_task(work.task, &t.thread);
                    None
                }
            }
        };
        // Park before decrementing `live` so `live == 0` implies every worker is in `idle` or exiting.
        let rx = if park {
            pool.upgrade().and_then(|p| {
                let mut state = p.0.lock().unwrap_or_else(|e| e.into_inner());
                if state.idle.len() < MAX_IDLE_TASK_THREADS {
                    let (tx, rx) = mpsc::sync_channel(1);
                    state.idle.push(tx);
                    Some(rx)
                } else {
                    None
                }
            })
        } else {
            None
        };
        if let Some(v) = completed_vcpu {
            let keep = rx.is_some()
                && reuse_vcpu.load(Ordering::Acquire)
                && match platform.reset_vcpu(v) {
                    Ok(()) => true,
                    Err(PlatformError::Unsupported) => {
                        reuse_vcpu.store(false, Ordering::Release);
                        false
                    }
                    Err(_) => false,
                };
            if keep {
                held.vcpu = Some(v);
            } else {
                let _ = platform.destroy_vcpu(v);
            }
        }
        drop(live_guard);
        let Some(rx) = rx else { return };
        let Ok(next) = rx.recv() else { return };
        live_guard = LiveGuard(pool.clone());
        work = next;
    }
}

impl<P: Platform + 'static> TaskSpawner for WardenSpawner<P> {
    fn spawn(&self, kernel: Arc<Kernel>, task: NewTask) -> Result<(), NewTask> {
        let mut work = Work { kernel, task };
        let idle = {
            let mut state = self.pool.0.lock().unwrap_or_else(|e| e.into_inner());
            state.live += 1;
            state.idle.pop()
        };
        if let Some(tx) = idle {
            match tx.send(work) {
                Ok(()) => return Ok(()),
                Err(mpsc::SendError(w)) => work = w,
            }
        }

        let live_guard = LiveGuard(Arc::downgrade(&self.pool));
        let platform = Arc::clone(&self.platform);
        let quiescence = Arc::clone(&self.quiescence);
        let park = self.mode != TaskPoolMode::Off;
        let reuse_vcpu = Arc::clone(&self.reuse_vcpu);
        // The closure owns the task; a failed `spawn` hands it back through this slot.
        let slot = Arc::new(Mutex::new(Some(work)));
        let thread_slot = Arc::clone(&slot);
        let res = thread::Builder::new()
            .name("warden-task".into())
            .spawn(move || {
                let Some(work) = thread_slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                else {
                    return;
                };
                worker_loop(platform, quiescence, park, reuse_vcpu, live_guard, work);
            });
        match res {
            Ok(h) => {
                let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
                threads.retain(|t| !t.is_finished());
                threads.push(h);
                Ok(())
            }
            Err(_) => match slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                Some(work) => Err(work.task),
                None => Ok(()),
            },
        }
    }

    fn spawn_service(&self, name: &'static str, f: Box<dyn FnOnce() + Send>) -> bool {
        thread::Builder::new().name(name.into()).spawn(f).is_ok()
    }
}

#[cfg(test)]
#[path = "tasks_tests.rs"]
mod tests;
