//! Self-fencing and atomic sandbox lifecycle / journal transitions on `WorkerShared`.

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;

use rvisor_protocol::{
    Attempt, BlobId, ExitReason, ExitRecord, JobId, JobRuntime, PlacementEpoch, ReadyOutcome,
    RequestId, SpawnReadyEvent, WorkerMessage,
};

use crate::bare;
use crate::hooks::GpuCleanupReason;
use crate::journal::{ExitOutboxRecord, now_unix_ms};
use crate::supervisor::{SandboxControl, sanitize_startup_error};
use crate::wire::FrameWriter;
use crate::worker::lifecycle::run_self_fence_cleanup;
use crate::worker::state::RequestOutcome;
use crate::worker::{MAX_COMPLETED_ERROR_MESSAGE_BYTES, remove_job_dir, truncate_utf8};

use super::{WorkerShared, resolve_exit_result};

impl WorkerShared {
    /// Immediately self-fence the worker:
    /// - Phase 1 (pure lock-only, zero I/O): mark `self_fenced = true`, arm
    ///   `force_fence_killed` and a zero-slack hard-kill deadline across ALL
    ///   active sandboxes so every supervisor thread `SIGKILL`s its warden in
    ///   parallel, and revoke TLS signing keys.
    /// - Phase 2 (off-critical-path background cleanup): send best-effort
    ///   short-timeout `Terminate(0)` frames (for re-attached wardens), drain
    ///   pre-started idle wardens, and notify the GPU adapter of the drain.
    pub(crate) fn trigger_self_fence(self: &Arc<Self>, reason: &str) {
        self.trigger_self_fence_inner(reason, true);
    }

    pub(in crate::worker) fn trigger_self_fence_no_rejoin(self: &Arc<Self>, reason: &str) {
        self.trigger_self_fence_inner(reason, false);
    }

    pub(in crate::worker) fn trigger_self_fence_inner(
        self: &Arc<Self>,
        reason: &str,
        rejoin_after: bool,
    ) {
        let live_controls: Vec<Arc<SandboxControl>> = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let already_fenced = state.self_fenced;
            state.self_fenced = true;
            if rejoin_after {
                state.rejoin_on_fence = true;
            }
            state.pending_lease_renews.clear();
            let controls: Vec<_> = state
                .sandboxes
                .values()
                .map(|entry| Arc::clone(&entry.control))
                .collect();
            if already_fenced && controls.is_empty() {
                drop(state);
                if rejoin_after {
                    self.notify_lease_updated();
                }
                return;
            }
            controls
        };

        eprintln!(
            "rvisor-worker: self-fencing ({reason}); stopping {} active sandbox(es)",
            live_controls.len()
        );

        // Phase 1: zero blocking I/O across all active sandboxes.
        for control in &live_controls {
            control.mark_force_fence_killed();
        }
        self.hooks.tls_signer.revoke_all();

        // Phase 2: off-critical-path socket notification, pool drain, and GPU cleanup.
        // Increment `self_fence_cleanup_active` BEFORE waking `lease_cv` so the lease
        // monitor waits for cleanup to finish before closing the session to rejoin.
        self.self_fence_cleanup_active
            .fetch_add(1, Ordering::AcqRel);
        self.notify_lease_updated();

        let cleanup_shared = Arc::clone(self);
        let fallback_controls = live_controls.clone();
        match thread::Builder::new()
            .name("self-fence-cleanup".into())
            .spawn(move || {
                struct CleanupGuard(Arc<WorkerShared>);
                impl Drop for CleanupGuard {
                    fn drop(&mut self) {
                        self.0
                            .self_fence_cleanup_active
                            .fetch_sub(1, Ordering::AcqRel);
                        self.0.notify_lease_updated();
                    }
                }
                let _guard = CleanupGuard(Arc::clone(&cleanup_shared));
                run_self_fence_cleanup(&cleanup_shared, live_controls);
            }) {
            Ok(handle) => self.track_session_thread(handle),
            Err(_) => {
                // Every operation inside `run_self_fence_cleanup` is bounded
                // (25ms write timeout / async GPU detach), so inline fallback stays safe.
                run_self_fence_cleanup(self, fallback_controls);
                self.self_fence_cleanup_active
                    .fetch_sub(1, Ordering::AcqRel);
                self.notify_lease_updated();
            }
        }
    }

    pub(in crate::worker) fn should_rejoin_after_fence(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.self_fenced && state.rejoin_on_fence
    }

    /// Persist the OS process identity (`pid`, `/proc/<pid>/stat` start ticks) of a
    /// supervised child so restart recovery can verify and terminate an unresponsive
    /// process before reporting it killed (#2551).
    pub(crate) fn record_sandbox_process_identity(
        &self,
        job_id: JobId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        pid: u32,
        start_ticks: u64,
    ) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = state.sandboxes.get_mut(&job_id) else {
            return;
        };
        if entry.record.attempt != attempt || entry.record.epoch != epoch {
            return;
        }
        if entry.record.process_pid == pid && entry.record.process_start_ticks == start_ticks {
            return;
        }
        entry.record.process_pid = pid;
        entry.record.process_start_ticks = start_ticks;
        let _ = self.persist_locked(&state);
    }

    /// Atomically transition a starting sandbox to `RequestOutcome::Running`
    /// ONLY if the worker has not self-fenced and the sandbox is still registered.
    /// Returns `false` if the worker self-fenced concurrently, instructing the
    /// supervisor to kill the child and suppress `SpawnReadyEvent::Ready`.
    pub(crate) fn mark_sandbox_running_if_unfenced(
        &self,
        job_id: JobId,
        request_id: RequestId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        control_endpoint: String,
    ) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.self_fenced || !state.sandboxes.contains_key(&job_id) {
            return false;
        }
        state.request_index.insert(
            (request_id, attempt),
            RequestOutcome::Running {
                job_id,
                epoch,
                control_endpoint,
            },
        );
        true
    }

    /// Journal the failure and its `Failed` exit in one write, then send the failed ready
    /// event, then wake the outbox: the scheduler logs why before it logs the exit.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_startup_failure(
        &self,
        reply_writer: &FrameWriter,
        correlation_id: u64,
        job_id: JobId,
        request_id: RequestId,
        attempt: Attempt,
        epoch: PlacementEpoch,
        deadline_unix_ms: u64,
        code: i32,
        message: String,
    ) {
        eprintln!("rvisor-worker: job {job_id} startup failed: {message}");
        let mut host_prefixes: Vec<&Path> = vec![
            self.journal.dir(),
            self.blob_dir.as_path(),
            self.warden_bin.as_path(),
        ];
        if let Some(cache_dir) = self.vivid.as_ref().and_then(|v| v.cache_dir()) {
            host_prefixes.push(cache_dir);
        }
        let sanitized = sanitize_startup_error(&message, &host_prefixes);
        let failed_event = WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id,
            job_id,
            attempt,
            epoch,
            outcome: ReadyOutcome::Failed {
                code,
                message: sanitized.clone(),
            },
        });
        let (console, runtime, cleaning) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let cleaning = self.hooks.gpu_cleanup.begin_cleanup(job_id);
            let mut console = None;
            let mut runtime = JobRuntime::Warden;
            let effective_deadline = if let Some(entry) = state.sandboxes.remove(&job_id) {
                state.release(entry.record.limits);
                console = entry.console;
                runtime = entry.record.runtime;
                entry.record.deadline_unix_ms
            } else {
                deadline_unix_ms
            };
            state.exposure.unregister_job(job_id);
            state.job_activity.unregister(job_id);
            let now_ms = now_unix_ms();
            if effective_deadline > now_ms {
                state.request_index.insert(
                    (request_id, attempt),
                    RequestOutcome::Failed {
                        job_id,
                        epoch,
                        code,
                        message: truncate_utf8(sanitized, MAX_COMPLETED_ERROR_MESSAGE_BYTES),
                        deadline_unix_ms: effective_deadline,
                    },
                );
            } else {
                state.request_index.remove(&(request_id, attempt));
            }
            state.prune_expired_entries(now_ms);
            state.record_exited_sandbox(job_id, epoch);
            let exit = ExitRecord {
                record_version: rvisor_protocol::RECORD_VERSION,
                job_id,
                reason: ExitReason::Failed,
                worker_id: state.worker_id,
                epoch,
                attempt,
                exit_code: code,
                exited_at_unix_ms: now_ms,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            state.exit_outbox.insert(
                (job_id, attempt, epoch),
                ExitOutboxRecord {
                    record: exit,
                    result: BlobId::ZERO,
                },
            );
            if let Err(err) = self.persist_locked(&state) {
                eprintln!(
                    "rvisor-worker: failed to persist worker journal on startup failure: {err}"
                );
            }
            (console, runtime, cleaning)
        };
        self.finish_console(console.as_ref(), ExitReason::Failed, code);
        // Before the failure report reaches the control plane, mirroring `record_sandbox_exit`.
        self.detach_net(job_id);
        let _ = reply_writer.send(&failed_event, correlation_id);
        self.outbox_cv.notify_all();
        let _ = self.hooks.tls_signer.revoke_job_keys(job_id);
        let _ = self
            .hooks
            .gpu_cleanup
            .on_job_cleanup(job_id, GpuCleanupReason::StartupFailed);
        drop(cleaning);
        self.finish_job_series(job_id, attempt, epoch, runtime);
        self.run_on_exit_committed_hooks(job_id, attempt.0, epoch);
    }

    pub(crate) fn rollback_reattached_in_memory(&self, job_id: JobId) {
        let attempt = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let attempt = if let Some(entry) = state.sandboxes.remove(&job_id) {
                state.release(entry.record.limits);
                state
                    .request_index
                    .remove(&(entry.record.request_id, entry.record.attempt));
                Some(entry.record.attempt)
            } else {
                None
            };
            state.exposure.unregister_job(job_id);
            state.job_activity.unregister(job_id);
            attempt
        };
        if let Some(attempt) = attempt {
            self.job_series.discard_live(job_id, attempt);
        }
    }

    pub(crate) fn detach_net(&self, job_id: JobId) {
        if let Some(net) = &self.net {
            net.detach(job_id);
        }
    }

    pub(crate) fn record_sandbox_exit(
        &self,
        control: &SandboxControl,
        mut record: ExitRecord,
        socket_path: &Path,
        exit_journal_path: &Path,
    ) -> ExitReason {
        control.wait_stop_published();
        // The exit is reported only once the output is drained, so whoever sees the job
        // exited can read all of it.
        let console = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .sandboxes
                .get(&record.job_id)
                .and_then(|entry| entry.console.clone())
        };
        self.drain_console(console.as_ref());
        crate::stage_trace::emit("exit_recorded", record.job_id);
        // Before the exit reaches the outbox, so no exit report precedes the unregistration.
        self.detach_net(record.job_id);
        let _ = fs::remove_file(crate::net::nic_socket_path(socket_path));
        let (persisted, runtime, cleaning) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let cleaning = self.hooks.gpu_cleanup.begin_cleanup(record.job_id);
            let stop_manifest = control.finalize_exit(&mut record);
            let now_ms = now_unix_ms();
            let (tenant_id, is_image_build, runtime) =
                if let Some(entry) = state.sandboxes.remove(&record.job_id) {
                    state.release(entry.record.limits);
                    if entry.record.deadline_unix_ms > now_ms {
                        state.request_index.insert(
                            (entry.record.request_id, entry.record.attempt),
                            RequestOutcome::Exited {
                                job_id: record.job_id,
                                epoch: record.epoch,
                                deadline_unix_ms: entry.record.deadline_unix_ms,
                            },
                        );
                    } else {
                        state
                            .request_index
                            .remove(&(entry.record.request_id, entry.record.attempt));
                    }
                    (
                        entry.tenant_id,
                        entry.record.is_image_build,
                        entry.record.runtime,
                    )
                } else {
                    (0, false, JobRuntime::Warden)
                };
            let result = resolve_exit_result(
                is_image_build,
                &mut record,
                exit_journal_path,
                stop_manifest,
            );
            state.exposure.unregister_job(record.job_id);
            state.job_activity.unregister(record.job_id);
            state.prune_expired_entries(now_ms);
            state.record_exited_sandbox(record.job_id, record.epoch);
            if let Some(console) = console.clone() {
                state.keep_exited_console(record.job_id, record.epoch, tenant_id, console);
            }
            state.exit_outbox.insert(
                (record.job_id, record.attempt, record.epoch),
                ExitOutboxRecord { record, result },
            );
            (self.persist_locked(&state), runtime, cleaning)
        };
        self.complete_console_exit(console.as_ref(), record.reason, record.exit_code);

        let _ = self.hooks.tls_signer.revoke_job_keys(record.job_id);
        let gpu_reason = if matches!(record.reason, ExitReason::Killed | ExitReason::Signaled) {
            GpuCleanupReason::SandboxKilled
        } else {
            GpuCleanupReason::SandboxExited
        };
        let _ = self
            .hooks
            .gpu_cleanup
            .on_job_cleanup(record.job_id, gpu_reason);
        drop(cleaning);
        self.finish_job_series(record.job_id, record.attempt, record.epoch, runtime);
        self.run_on_exit_committed_hooks(record.job_id, record.attempt.0, record.epoch);

        match persisted {
            Ok(()) => {
                // Remove per-sandbox files ONLY after the worker journal has durably
                // captured the ExitRecord in `exit_outbox`.
                let _ = fs::remove_file(socket_path);
                remove_job_dir(&bare::job_dir(exit_journal_path));
                let _ = fs::remove_file(exit_journal_path);
            }
            Err(err) => {
                // Keep `exit_journal_path` (and socket) intact on disk so a restart
                // can still recover the `ExitRecord` from the warden's exit journal.
                eprintln!(
                    "rvisor-worker: failed to persist worker journal on sandbox exit \
                     (preserving exit journal {}): {err}",
                    exit_journal_path.display()
                );
            }
        }

        self.outbox_cv.notify_all();
        record.reason
    }
}
