//! One host thread and vCPU per guest task (the interim task model).
//!
//! The init task runs on `warden-vcpu-0` (see `runtime.rs`); every task created
//! by `clone` runs on its own `warden-task` thread spawned here. Each
//! thread creates, runs, and destroys its vCPU itself, since x86-64
//! `PtracePlatform` pins a vCPU to its creating thread.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use rvisor_kernel_core::{Platform, VcpuConfig};
use rvisor_kernel_sys::{Kernel, NewTask, TaskSpawner, run_guest_task};
use rvisor_kernel_table::QuiescenceDomain;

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

    /// Block until every spawned task thread has finished, then join them.
    pub(crate) fn join_all(&self) {
        let (lock, cv) = &*self.live;
        let mut live = lock.lock().unwrap_or_else(|e| e.into_inner());
        while *live != 0 {
            live = cv.wait(live).unwrap_or_else(|e| e.into_inner());
        }
        drop(live);
        let handles = std::mem::take(&mut *self.threads.lock().unwrap_or_else(|e| e.into_inner()));
        for h in handles {
            let _ = h.join();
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
                let mut thread = quiescence.register();
                match platform.new_vcpu(&VcpuConfig {
                    id: next_vcpu_id(),
                    cpu_features: Default::default(),
                }) {
                    Ok(vcpu) => {
                        let _ = run_guest_task(&kernel, task, vcpu, &mut thread);
                        let _ = platform.destroy_vcpu(vcpu);
                    }
                    Err(_) => kernel.discard_task(task, &thread),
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
}
