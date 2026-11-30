//! One host thread and vCPU per guest task (the interim task model).
//!
//! The init task runs on `warden-vcpu-0` (see `runtime.rs`); every task created
//! by `clone` runs on its own `warden-task` thread spawned here. Each
//! thread creates, runs, and destroys its vCPU itself, since x86-64
//! `PtracePlatform` pins a vCPU to its creating thread.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_core::{Platform, VcpuConfig, VcpuId};
use rvisor_kernel_sys::{Kernel, NewTask, TaskSpawner, run_guest_task};
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};

use crate::runtime::next_vcpu_id;

pub(crate) struct WardenSpawner<P: Platform + 'static> {
    platform: Arc<P>,
    quiescence: Arc<QuiescenceDomain>,
    live: Arc<(Mutex<usize>, Condvar)>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl<P: Platform + 'static> WardenSpawner<P> {
    pub(crate) fn new(platform: Arc<P>, quiescence: Arc<QuiescenceDomain>) -> Arc<Self> {
        Arc::new(Self {
            platform,
            quiescence,
            live: Arc::new((Mutex::new(0), Condvar::new())),
            threads: Mutex::new(Vec::new()),
        })
    }

    /// Wait up to `timeout` for every spawned task thread to finish and join
    /// them. Returns how many are still running (leaked) at the deadline.
    pub(crate) fn join_all(&self, timeout: Duration) -> usize {
        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*self.live;
        let mut live = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *live != 0 {
            let now = Instant::now();
            if now >= deadline {
                return *live;
            }
            live = cv
                .wait_timeout(live, deadline - now)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        drop(live);
        let handles = std::mem::take(&mut *self.threads.lock().unwrap_or_else(|e| e.into_inner()));
        for h in handles {
            let _ = h.join();
        }
        0
    }
}

/// Owns a task thread's vCPU and quiescence registration. On unwind it destroys
/// the vCPU and kills the sandbox, since the panicking task can no longer exit
/// cleanly (its parent would wait forever).
struct TaskThread<P: Platform + 'static> {
    platform: Arc<P>,
    kernel: Arc<Kernel>,
    vcpu: Option<VcpuId>,
    thread: RegisteredThread,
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

/// Decrements the live count even if the task thread panics.
struct LiveGuard(Arc<(Mutex<usize>, Condvar)>);

impl Drop for LiveGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.0;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        cv.notify_all();
    }
}

impl<P: Platform + 'static> TaskSpawner for WardenSpawner<P> {
    fn spawn(&self, kernel: Arc<Kernel>, task: NewTask) -> Result<(), NewTask> {
        *self.live.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        let guard = LiveGuard(Arc::clone(&self.live));
        let platform = Arc::clone(&self.platform);
        let quiescence = Arc::clone(&self.quiescence);
        // The closure owns the task; a failed `spawn` hands it back through this slot.
        let slot = Arc::new(Mutex::new(Some(task)));
        let thread_slot = Arc::clone(&slot);
        let res = thread::Builder::new()
            .name("warden-task".into())
            .spawn(move || {
                let _guard = guard;
                let Some(task) = thread_slot.lock().unwrap_or_else(|e| e.into_inner()).take()
                else {
                    return;
                };
                let mut t = TaskThread {
                    platform: Arc::clone(&platform),
                    kernel,
                    vcpu: None,
                    thread: quiescence.register(),
                };
                match platform.new_vcpu(&VcpuConfig {
                    id: next_vcpu_id(),
                    cpu_features: Default::default(),
                }) {
                    Ok(vcpu) => {
                        t.vcpu = Some(vcpu);
                        let kernel = Arc::clone(&t.kernel);
                        let _ = run_guest_task(&kernel, task, vcpu, &mut t.thread);
                    }
                    Err(_) => t.kernel.discard_task(task, &t.thread),
                }
            });
        match res {
            Ok(h) => {
                let mut threads = self.threads.lock().unwrap_or_else(|e| e.into_inner());
                threads.retain(|t| !t.is_finished());
                threads.push(h);
                Ok(())
            }
            Err(_) => match slot.lock().unwrap_or_else(|e| e.into_inner()).take() {
                Some(task) => Err(task),
                None => Ok(()),
            },
        }
    }

    fn spawn_service(&self, name: &'static str, f: Box<dyn FnOnce() + Send>) -> bool {
        thread::Builder::new().name(name.into()).spawn(f).is_ok()
    }
}
