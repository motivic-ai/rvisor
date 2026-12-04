use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use rvisor_blob::{BlobId, LeafManifest};
use rvisor_protocol::JobId;

use crate::error::{ErrorCode, PagerError};
use crate::presence::format_blob_filename;

use super::LazyVerifyFailureHook;
use super::state::CacheState;

pub(super) struct InflightOp<T> {
    state: Mutex<InflightState<T>>,
    cv: Condvar,
}

enum InflightState<T> {
    Running,
    Done(Result<T, (ErrorCode, String)>),
}

impl<T> InflightOp<T> {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(InflightState::Running),
            cv: Condvar::new(),
        }
    }

    pub(super) fn wait(&self) -> Result<T, PagerError>
    where
        T: Clone,
    {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            match &*guard {
                InflightState::Running => {
                    guard = self.cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
                InflightState::Done(Ok(val)) => return Ok(val.clone()),
                InflightState::Done(Err((code, msg))) => {
                    return Err(PagerError::from_wire(*code, msg.clone()));
                }
            }
        }
    }

    pub(super) fn complete(&self, res: Result<T, (ErrorCode, String)>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        *guard = InflightState::Done(res);
        self.cv.notify_all();
    }
}

pub(super) struct LazyVerifyTask {
    pub(super) blob_id: BlobId,
    pub(super) unit_offset: u64,
    pub(super) bytes: Vec<u8>,
    pub(super) manifest: Arc<LeafManifest>,
}

struct LazyVerifierQueue {
    tasks: VecDeque<LazyVerifyTask>,
    in_flight: usize,
    shutdown: bool,
}

pub(super) struct LazyVerifier {
    queue: Arc<(Mutex<LazyVerifierQueue>, Condvar)>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl LazyVerifier {
    pub(super) fn spawn(
        state: Arc<Mutex<CacheState>>,
        manifests_dir: PathBuf,
        lazy_verify_failures: Arc<AtomicU64>,
        verify_failures: Arc<AtomicU64>,
        hook: Option<LazyVerifyFailureHook>,
    ) -> Self {
        let queue = Arc::new((
            Mutex::new(LazyVerifierQueue {
                tasks: VecDeque::new(),
                in_flight: 0,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let q = Arc::clone(&queue);
        let handle = thread::Builder::new()
            .name("pager-lazy-verify".into())
            .spawn(move || {
                lazy_verify_loop(
                    q,
                    state,
                    manifests_dir,
                    lazy_verify_failures,
                    verify_failures,
                    hook,
                );
            })
            .expect("spawn pager lazy verifier thread");
        Self {
            queue,
            thread: Mutex::new(Some(handle)),
        }
    }

    pub(super) fn enqueue(&self, task: LazyVerifyTask) {
        let (lock, cv) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.shutdown {
            guard.tasks.push_back(task);
            cv.notify_one();
        }
    }

    pub(super) fn flush(&self) {
        let (lock, cv) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while !guard.tasks.is_empty() || guard.in_flight > 0 {
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub(super) fn shutdown(&self) {
        let (lock, cv) = &*self.queue;
        {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            guard.shutdown = true;
            cv.notify_all();
        }
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

fn lazy_verify_loop(
    queue: Arc<(Mutex<LazyVerifierQueue>, Condvar)>,
    state: Arc<Mutex<CacheState>>,
    manifests_dir: PathBuf,
    lazy_verify_failures: Arc<AtomicU64>,
    verify_failures: Arc<AtomicU64>,
    hook: Option<LazyVerifyFailureHook>,
) {
    let (lock, cv) = &*queue;
    loop {
        let task = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(t) = guard.tasks.pop_front() {
                    guard.in_flight += 1;
                    break Some(t);
                }
                if guard.shutdown {
                    break None;
                }
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        };

        let Some(task) = task else {
            break;
        };

        if task
            .manifest
            .verify_range(task.unit_offset, &task.bytes)
            .is_err()
        {
            lazy_verify_failures.fetch_add(1, Ordering::Relaxed);
            verify_failures.fetch_add(1, Ordering::Relaxed);

            let affected_jobs = quarantine(&state, &manifests_dir, &task.blob_id);
            if let Some(cb) = &hook {
                cb(task.blob_id, affected_jobs);
            }
        }

        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight -= 1;
        if guard.tasks.is_empty() && guard.in_flight == 0 {
            cv.notify_all();
        }
    }
}

/// Drop a blob that failed lazy verification from the cache, returning the jobs pinning it.
pub(super) fn quarantine(
    state: &Mutex<CacheState>,
    manifests_dir: &Path,
    blob_id: &BlobId,
) -> Vec<JobId> {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    let jobs: Vec<JobId> = guard
        .pins
        .get(blob_id)
        .map(|set| set.iter().copied().collect())
        .unwrap_or_default();
    if let Some(entry) = guard.entries.remove(blob_id) {
        guard.accounted_bytes = guard.accounted_bytes.saturating_sub(entry.committed_bytes);
        guard.file_gone(blob_id);
        // Remove the presence record first, matching `select_evictions_locked`, and unlink under
        // the state lock so a concurrent resolver cannot open or lose a replacement inode.
        let _ = fs::remove_file(&entry.presence_path);
        let _ = fs::remove_file(&entry.path);
    }
    if let Ok(stem) = format_blob_filename(blob_id) {
        let _ = fs::remove_file(manifests_dir.join(format!("{stem}.lm")));
    }
    guard.metadata.remove(blob_id);
    jobs
}

pub(super) struct ActiveFetchGuard<'a> {
    pub(super) state: &'a Mutex<CacheState>,
    pub(super) blob_id: BlobId,
    pub(super) pin_to_rollback: Option<JobId>,
    pub(super) armed: bool,
}

impl ActiveFetchGuard<'_> {
    pub(super) fn commit(&mut self) {
        self.pin_to_rollback = None;
        self.release_active_fetch();
        self.armed = false;
    }

    fn release_active_fetch(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.dec_active_fetch(self.blob_id);
        if let Some(job_id) = self.pin_to_rollback {
            guard.unpin_blob(job_id, self.blob_id);
        }
    }
}

impl Drop for ActiveFetchGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.release_active_fetch();
        }
    }
}
