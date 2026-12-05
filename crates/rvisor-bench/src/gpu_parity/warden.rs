use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, JobId, PlacementEpoch, RuntimeControlMessage, RuntimeSnapshot,
    RuntimeSnapshotCommitted, RuntimeStartColdBoot, RuntimeStartFromManifest, RuntimeTerminate,
    SnapshotMode, SnapshotParts, SpawnMode,
};

use crate::drain::ChildGuard;
use crate::gpu::{AssembledGuestImage, privileged_cmd};
use crate::gpu_snapshot::{
    ControlWardenSession, REAP_TIMEOUT, StampedLog, new_temp_dir, parse_blob_id_hex, realtime_ns,
    spawn_gpuio_broker, verify_committed_gpu_manifest,
};

use super::report::RunRow;
use super::system::{
    FaultTree, Listing, check_device_memory, check_running, check_survivors, clone_fits,
    device_used_and_total_bytes, device_used_bytes, drop_caches_since, fsync_new_files, list_files,
    log_len, log_snapshot, ms_between, record_tree, set_clock_offsets, set_first_full_check,
    signal, spawn_logged, timed, tree_peak_rss_bytes, tree_pss_bytes, tree_sum, wait_log,
    wait_served_after, wait_serving,
};
use super::{
    GpuParityConfig, LEASE_MS, ProbeLine, RESTORE_START_ID, RestoreFault, STEP_TIMEOUT,
    clone_source_gap, kv_u64, live_interruption_ms, ops_completed_between, ops_of,
    parse_probe_line,
};

pub(super) const NO_NATIVE_SNAPSHOT: &str = "no process snapshot natively";
pub(super) const UNEXPLAINED: &str = "MISSING: no value and no reason";

pub(super) fn run_native(
    ckpt: &Path,
    ptx: &Path,
    cuda_checkpoint: &Path,
    mib: u64,
    row: &mut RunRow,
) -> Result<(), String> {
    row.lacks(
        &[
            "stop_to_durable_ms",
            "restore_to_ready_ms",
            "restore_to_verified_ms",
        ],
        NO_NATIVE_SNAPSHOT,
    );
    let mut cmd = Command::new(ckpt);
    cmd.args(["serve", &mib.to_string()]).env("CKPT_PTX", ptx);
    let (mut child, log) = spawn_logged(cmd)?;
    row.set("device_bytes", wait_serving(&log)? as f64);
    let pid = child.inner_mut().id().to_string();
    let from_line = log_len(&log);
    let request = realtime_ns();
    for (action, key) in [
        ("lock", "driver_lock_ms"),
        ("checkpoint", "driver_checkpoint_ms"),
        ("restore", "driver_restore_ms"),
        ("unlock", "driver_unlock_ms"),
    ] {
        let mut cmd = Command::new(cuda_checkpoint);
        cmd.args(["--action", action, "--pid", &pid]);
        if action == "lock" {
            cmd.args(["--timeout", "15000"]);
        }
        let ms = timed(cmd, &format!("cuda-checkpoint --action {action}"))?;
        row.set(key, ms);
    }
    let ack = realtime_ns();
    row.set("live_request_to_ack_ms", ms_between(request, ack));
    wait_served_after(&log, from_line, ack)?;
    let lines = log_snapshot(&log);
    row.set(
        "live_interruption_ms",
        live_interruption_ms(&ops_of(&lines), request, ack)?,
    );
    set_clock_offsets(row, &lines);
    set_first_full_check(row, "source_full_check_ms", &lines);
    if let Some(b) = tree_peak_rss_bytes(child.inner_mut().id()) {
        row.set("source_peak_rss_bytes", b);
    }
    child.kill_and_wait();
    Ok(())
}

pub(super) struct WardenCtx<'a> {
    pub(super) warden: &'a Path,
    pub(super) broker: &'a Path,
    pub(super) image: &'a AssembledGuestImage,
    pub(super) driver: &'a str,
    pub(super) gpu_spec: &'a str,
    pub(super) gpu_uuid: &'a str,
    /// The store as the image import left it: what a restore's cache drop leaves alone.
    pub(super) image_files: &'a Listing,
    pub(super) config: &'a GpuParityConfig,
}

/// A checkpoint: the wall-clock times of its request, its acknowledgement and the end of this
/// harness's `fsync` of the files it wrote, and the warden tree's peak RSS read at the
/// acknowledgement.
pub(super) struct Taken {
    pub(super) request: u64,
    pub(super) ack: u64,
    pub(super) durable: u64,
    pub(super) files: Vec<PathBuf>,
    pub(super) bytes: u64,
    pub(super) listing_ms: f64,
    pub(super) peak_rss: Option<f64>,
    pub(super) pss: Option<f64>,
}

pub(super) fn snapshot(
    session: &mut ControlWardenSession,
    store: &LocalDirStore,
    ctx: &WardenCtx<'_>,
    mode: SnapshotMode,
    seq: u64,
) -> Result<(RuntimeSnapshotCommitted, Taken), String> {
    let blob_dir = &ctx.image.blob_dir;
    let before = list_files(blob_dir)?;
    let request = realtime_ns();
    session.send(
        &RuntimeControlMessage::Snapshot(RuntimeSnapshot {
            epoch: PlacementEpoch(1),
            mode,
            parts: SnapshotParts(SnapshotParts::FS_AND_MEMORY.0 | SnapshotParts::GPU.0),
        }),
        seq,
    )?;
    let committed = match session.recv()? {
        RuntimeControlMessage::SnapshotCommitted(c) => c,
        RuntimeControlMessage::Error { code, message } => {
            return Err(format!(
                "{mode:?} snapshot refused ({code}): {message} (stderr: {})",
                session.stderr_summary()
            ));
        }
        other => return Err(format!("unexpected {mode:?} snapshot reply: {other:?}")),
    };
    let ack = realtime_ns();
    let pid = session.pid();
    // The walk for Pss holds up the guest's mappings, so only a stopped guest gets one.
    let stopped = mode == SnapshotMode::Stop;
    let ((peak_rss, pss), synced) = thread::scope(|s| {
        let mem = s.spawn(move || {
            (
                tree_peak_rss_bytes(pid),
                stopped.then(|| tree_pss_bytes(pid)).flatten(),
            )
        });
        let synced = fsync_new_files(blob_dir, &before);
        (mem.join().unwrap_or((None, None)), synced)
    });
    let (files, bytes, listing_ms) = synced?;
    let durable = realtime_ns();
    verify_committed_gpu_manifest(store, &committed, ctx.gpu_spec)?;
    let taken = Taken {
        request,
        ack,
        durable,
        files,
        bytes,
        listing_ms,
        peak_rss,
        pss,
    };
    Ok((committed, taken))
}

pub(super) fn set_live_scores(
    row: &mut RunRow,
    lines: &[(u64, String)],
    live: &Taken,
) -> Result<(), String> {
    let ops = ops_of(lines);
    row.set(
        "live_interruption_ms",
        live_interruption_ms(&ops, live.request, live.ack)?,
    );
    row.set("live_request_to_ack_ms", ms_between(live.request, live.ack));
    row.set(
        "live_request_to_durable_ms",
        ms_between(live.request, live.durable),
    );
    row.set(
        "live_ops_before_durable",
        ops_completed_between(&ops, live.request, live.durable) as f64,
    );
    row.set("live_snapshot_bytes", live.bytes as f64);
    Ok(())
}

pub(super) fn set_stop_scores(row: &mut RunRow, stop: &Taken) {
    row.set("stop_request_to_ack_ms", ms_between(stop.request, stop.ack));
    row.set("stop_to_durable_ms", ms_between(stop.request, stop.durable));
    row.set("stop_snapshot_bytes", stop.bytes as f64);
    row.set("stop_snapshot_files", stop.files.len() as f64);
    row.set("stop_durable_listing_ms", stop.listing_ms);
}

/// The last launch completed at or before `real_ns`.
pub(super) fn last_seq_before(lines: &[(u64, String)], real_ns: u64) -> Result<u64, String> {
    ops_of(lines)
        .iter()
        .rev()
        .find(|op| op.2 <= real_ns)
        .map(|op| op.0)
        .ok_or_else(|| "no launch completed before the checkpoint request".to_owned())
}

pub(super) fn last_seq(lines: &[(u64, String)]) -> Result<u64, String> {
    ops_of(lines)
        .last()
        .map(|op| op.0)
        .ok_or_else(|| "the source logged no launch".to_owned())
}

/// Waits for the destination's first launch and the full check after it. Returns the wall-clock
/// completion of each and the log position following the check.
pub(super) fn wait_destination(
    log: &StampedLog,
    last_source_seq: u64,
    timeout: Duration,
) -> Result<(u64, u64, usize), String> {
    wait_log(
        log,
        timeout,
        "a launch and a full check on the destination",
        |lines| {
            let mut first_op = None;
            for (i, (_, l)) in lines.iter().enumerate() {
                match parse_probe_line(l) {
                    ProbeLine::Op {
                        seq, real_done_ns, ..
                    } if first_op.is_none() => {
                        if seq <= last_source_seq {
                            return Some(Err(format!(
                                "the destination's first launch is seq {seq}, not after the source's last ({last_source_seq}): an older state came back"
                            )));
                        }
                        first_op = Some(real_done_ns);
                    }
                    ProbeLine::Full {
                        ok,
                        mismatches,
                        real_done_ns,
                        ..
                    } => {
                        return Some(match (first_op, ok && mismatches == 0) {
                            (Some(op), true) => Ok((op, real_done_ns, i + 1)),
                            _ => Err(format!("full check on the destination failed: `{l}`")),
                        });
                    }
                    _ => {}
                }
            }
            None
        },
    )
}

pub(super) fn launch_after(lines: &[(u64, String)], real_ns: u64) -> bool {
    lines.iter().any(|(_, line)| {
        matches!(parse_probe_line(line), ProbeLine::Op { real_done_ns, .. } if real_done_ns > real_ns)
    })
}

pub(super) fn wait_clone_launch(
    log: &StampedLog,
    from_line: usize,
    after: u64,
    what: &str,
    timeout: Duration,
) -> Result<(), String> {
    wait_log(log, timeout, what, |lines| {
        launch_after(&lines[from_line..], after).then_some(Ok(()))
    })
}

pub(super) fn check_clone_exit(exit: ExitRecord, job_id: JobId) -> Result<(), String> {
    if exit.job_id != job_id || exit.reason != ExitReason::Killed {
        return Err(format!(
            "clone termination expected Killed for {job_id:?}, got {:?} for {:?}",
            exit.reason, exit.job_id
        ));
    }
    Ok(())
}

/// The clone phase orders the source's launches, the clone's and the harness's own readings by
/// the wall clock, as the rest of the scoreboard does. The row fails when the host's wall clock
/// may have moved by more than this against its monotonic clock between two samples of a
/// `ClockWatch` that runs from before the source's broker is spawned until after the row's last
/// restore has been verified, when a probe's realtime moves by more than this against its
/// monotonic clock between two of its stamps in the clone phase, or when the harness reads a
/// line of that phase at a wall-clock time further than this from the line's own. A step whose
/// samples allow no more than this, one that comes and goes between two samples (the sampler
/// sleeps 10 ms after each and may be kept from running), and a probe clock that is wrong by the
/// time its line spent on the way are not seen. A step that is not seen can move the window of
/// the source's gap across a whole stall.
pub(super) const CLOCK_STEP_LIMIT: Duration = Duration::from_millis(100);

/// The lowest and highest wall-clock minus monotonic reading of the host that its samples allow,
/// the first before the watch is returned and then one attempt after every 10 ms of sleep until
/// it is dropped.
pub(super) struct ClockWatch {
    stop: Arc<AtomicBool>,
    range: Arc<Mutex<Option<(i128, i128)>>>,
    t0: Instant,
    pub(super) first_sample: Instant,
}

impl ClockWatch {
    pub(super) fn start() -> Result<Self, String> {
        let t0 = Instant::now();
        let range = Arc::default();
        let first_sample = (0..100)
            .find_map(|_| sample_clock(t0, &range))
            .ok_or("the host's clocks could not be sampled before the row")?;
        let watch = Self {
            stop: Arc::default(),
            range: Arc::clone(&range),
            t0,
            first_sample,
        };
        let stop = Arc::clone(&watch.stop);
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let _ = sample_clock(t0, &range);
                thread::sleep(Duration::from_millis(10));
            }
        });
        Ok(watch)
    }

    /// Fails when the watch had no sample by `source_start`, when no closing sample can be taken
    /// now, or when the samples allow a step. A first sample read at the same instant as
    /// `source_start` passes: `start_watched` takes it first.
    pub(super) fn check(&self, source_start: Instant) -> Result<(), String> {
        if self.first_sample > source_start {
            return Err("the clock watch started after the source".into());
        }
        if !(0..100).any(|_| sample_clock(self.t0, &self.range).is_some()) {
            return Err("could not take a closing sample of the host's clocks".into());
        }
        check_clock_range(*self.range.lock().map_err(|_| "clock watch lock poisoned")?)
    }
}

impl Drop for ClockWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Starts the clock watch, when the row has one, and then the source, in that order. The
/// instant returned is read between the two, for `ClockWatch::check`.
pub(super) fn start_watched<T>(
    watch: bool,
    source: impl FnOnce() -> Result<T, String>,
) -> Result<(Option<ClockWatch>, Instant, T), String> {
    let clock = watch
        .then(ClockWatch::start)
        .transpose()
        .map_err(|e| format!("live snapshot clone: {e}"))?;
    let source_start = Instant::now();
    Ok((clock, source_start, source()?))
}

pub(super) fn sample_clock(t0: Instant, range: &Mutex<Option<(i128, i128)>>) -> Option<Instant> {
    let before = t0.elapsed();
    let real_ns = realtime_ns();
    let after = Instant::now();
    let offsets = clock_offsets(before, real_ns, after - t0)?;
    let mut range = range.lock().ok()?;
    *range = Some(widen(*range, offsets));
    Some(after)
}

/// The least and greatest wall-clock minus monotonic offset a wall-clock reading taken between
/// two monotonic ones can have had. Readings more than a millisecond apart give no sample.
pub(super) fn clock_offsets(
    before: Duration,
    real_ns: u64,
    after: Duration,
) -> Option<(i128, i128)> {
    let real_ns = i128::from(real_ns);
    (after - before <= Duration::from_millis(1)).then(|| {
        (
            real_ns - after.as_nanos() as i128,
            real_ns - before.as_nanos() as i128,
        )
    })
}

pub(super) fn widen(range: Option<(i128, i128)>, (low, high): (i128, i128)) -> (i128, i128) {
    range.map_or((low, high), |(lo, hi)| (lo.min(low), hi.max(high)))
}

pub(super) fn check_clock_range(range: Option<(i128, i128)>) -> Result<(), String> {
    match range {
        None => Err("the host's clocks were not sampled during the row".to_owned()),
        Some((lo, hi)) if (hi - lo).unsigned_abs() > CLOCK_STEP_LIMIT.as_nanos() => Err(format!(
            "the host's wall clock may have moved by {} ns against its monotonic clock during the row",
            hi - lo
        )),
        Some(_) => Ok(()),
    }
}

pub(super) fn check_steady_clock(
    what: &str,
    stamps: impl IntoIterator<Item = (u64, u64)>,
) -> Result<(), String> {
    let mut first = None;
    for (mono_ns, real_ns) in stamps {
        let offset = i128::from(real_ns) - i128::from(mono_ns);
        let step = offset - *first.get_or_insert(offset);
        if step.unsigned_abs() > CLOCK_STEP_LIMIT.as_nanos() {
            return Err(format!(
                "realtime less monotonic changed by {step} ns on {what} during the clone"
            ));
        }
    }
    Ok(())
}

/// A probe's lines: steady stamps, each read by the harness at the wall-clock time it carries.
pub(super) fn check_clocks(what: &str, lines: &[(u64, String)]) -> Result<(), String> {
    check_steady_clock(what, line_stamps(lines))?;
    for (read_ns, line) in lines {
        if let Some(real_ns) = kv_u64(line, "real_done_ns")
            && u128::from(read_ns.abs_diff(real_ns)) > CLOCK_STEP_LIMIT.as_nanos()
        {
            return Err(format!(
                "a line of {what} is stamped {real_ns} ns and was read at {read_ns} ns during the clone"
            ));
        }
    }
    Ok(())
}

/// `(mono_done_ns, real_done_ns)` of every probe line that carries both.
pub(super) fn line_stamps(lines: &[(u64, String)]) -> impl Iterator<Item = (u64, u64)> + '_ {
    lines.iter().filter_map(|(_, line)| {
        Some((kv_u64(line, "mono_done_ns")?, kv_u64(line, "real_done_ns")?))
    })
}

pub(super) fn spawn_warden(
    ctx: &WardenCtx<'_>,
    tmp: &Path,
    n: u32,
) -> Result<(ChildGuard, ControlWardenSession), String> {
    let broker_sock = tmp.join(format!("gpuio-{n}.sock"));
    let broker = spawn_gpuio_broker(ctx.broker, &broker_sock)?;
    let mut session = ControlWardenSession::spawn(
        ctx.warden,
        &tmp.join(format!("control-{n}.sock")),
        &ctx.image.blob_dir,
        &tmp.join(format!("exit-{n}.journal")),
        &broker_sock,
        ctx.driver,
        ctx.gpu_spec,
    )?;
    // Longer than the warden's own limits, so that a refusal arrives as the warden's message.
    session.set_read_timeout(STEP_TIMEOUT);
    Ok((broker, session))
}

/// One restore: the wall-clock request, the runtime's ready, the destination's first launch
/// and its first full check, and the destination's log.
pub(super) struct Restored {
    pub(super) request: u64,
    pub(super) ready_ms: f64,
    pub(super) first_op: u64,
    pub(super) verified: u64,
    pub(super) lines: Vec<(u64, String)>,
    pub(super) disk_read_bytes: Option<f64>,
}

/// Metrics taken from the warden's line about its lazy backings, and the field of each.
pub(super) const BACKING_COUNTERS: &[(&str, &str)] = &[
    ("backing_page_in_calls", "page_in_calls"),
    ("backing_pages_faulted", "pages_faulted"),
    ("backing_blob_reads", "blob_reads"),
    ("backing_read_bytes", "bytes_read"),
    ("resume_longest_gap_ms", "longest_gap_ms"),
];

pub(super) fn backing_counter(line: &str, key: &str) -> Option<f64> {
    line.split_whitespace()
        .find_map(|field| field.strip_prefix(key)?.strip_prefix('='))
        .and_then(|v| v.parse().ok())
}

pub(super) fn set_backing_counters(row: &mut RunRow, line: &str) {
    for &(metric, key) in BACKING_COUNTERS {
        if let Some(v) = backing_counter(line, key) {
            row.set(metric, v);
        }
    }
}

pub(super) fn send_restore(
    session: &mut ControlWardenSession,
    n: u32,
    job_id: JobId,
    manifest: BlobId,
    mode: SpawnMode,
) -> Result<(), String> {
    session.send(
        &RuntimeControlMessage::StartFromManifest(RuntimeStartFromManifest {
            job_id,
            worker_id: u64::from(n),
            attempt: Attempt(n),
            epoch: PlacementEpoch(u64::from(n)),
            manifest,
            spec_blob: BlobId::ZERO,
            mode,
            lease_deadline_ms: LEASE_MS,
        }),
        RESTORE_START_ID,
    )
}

pub(super) enum RestoreTarget<'a> {
    Stop(&'a mut RunRow),
    Live,
    Clone {
        row: &'a mut RunRow,
        source: &'a StampedLog,
        clock: &'a ClockWatch,
        source_start: Instant,
    },
}

/// Starts warden `n` from `manifest` and ends it after the destination checks. The
/// request is taken before the broker and the warden are started, as a `runsc restore` cannot
/// leave its own start out. The destination's first launch has to be after `floor_seq`.
pub(super) fn restore_warden(
    ctx: &WardenCtx<'_>,
    tmp: &Path,
    n: u32,
    job_id: JobId,
    manifest: BlobId,
    floor_seq: u64,
    target: RestoreTarget<'_>,
) -> Result<Restored, String> {
    let (mode, source_line, request) = match &target {
        RestoreTarget::Clone { source, .. } => {
            let lines = source.lock().map_err(|_| "probe log lock poisoned")?;
            (SpawnMode::Clone, lines.len(), realtime_ns())
        }
        _ => (SpawnMode::Resume, 0, realtime_ns()),
    };
    let t0 = Instant::now();
    let (mut broker, mut session) = spawn_warden(ctx, tmp, n)?;
    let log = session.stdout_log();
    let sent = Instant::now();
    send_restore(&mut session, n, job_id, manifest, mode)?;
    match session.recv()? {
        RuntimeControlMessage::Ready => {}
        RuntimeControlMessage::Error { code, message } => {
            let reply_ms = sent.elapsed().as_millis();
            session.wait_resume_failure_lines();
            return Err(format!(
                "StartFromManifest failed ({code}): {message}, {reply_ms} ms after the request (stderr: {})",
                session.stderr_summary()
            ));
        }
        other => return Err(format!("StartFromManifest expected Ready, got {other:?}")),
    }
    let ready_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let message_to_ready_ms = sent.elapsed().as_secs_f64() * 1000.0;
    let helper_ms = session.wait_helper_resume_ms(Duration::from_secs(2))?;
    let backing = if mode == SpawnMode::Resume {
        session.resume_read_line(Duration::from_millis(500))
    } else {
        String::new()
    };
    let (first_op, verified, disk_read_bytes) = verify_restore(
        &log,
        RestoreReady {
            floor_seq,
            source_line,
            request,
            ready_ms,
            message_to_ready_ms,
            helper_ms,
            backing: &backing,
        },
        target,
        || {
            let dest = session.pid();
            (dest, tree_sum(dest, "io", "read_bytes:"))
        },
        set_restore_tree_scores,
        || device_used_bytes(ctx.gpu_uuid, Duration::from_secs(10)),
        STEP_TIMEOUT,
    )?;
    session.send(
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
        2,
    )?;
    let exit = session.wait_exited()?;
    if mode == SpawnMode::Clone {
        check_clone_exit(exit, job_id)?;
    }
    drop(session);
    broker.kill_and_wait();
    Ok(Restored {
        request,
        ready_ms,
        first_op,
        verified,
        lines: log_snapshot(&log),
        disk_read_bytes,
    })
}

pub(super) struct RestoreReady<'a> {
    pub(super) floor_seq: u64,
    pub(super) source_line: usize,
    pub(super) request: u64,
    pub(super) ready_ms: f64,
    pub(super) message_to_ready_ms: f64,
    pub(super) helper_ms: f64,
    pub(super) backing: &'a str,
}

pub(super) fn verify_restore(
    log: &StampedLog,
    ready: RestoreReady<'_>,
    target: RestoreTarget<'_>,
    read_disk_bytes: impl FnOnce() -> (u32, Option<f64>),
    set_tree_scores: impl FnOnce(&mut RunRow, u32, Option<f64>),
    device_used: impl FnOnce() -> Result<u64, String>,
    timeout: Duration,
) -> Result<(u64, u64, Option<f64>), String> {
    let (first_op, verified, after_full) = wait_destination(log, ready.floor_seq, timeout)?;
    let (dest, disk_read_bytes) = read_disk_bytes();
    match target {
        RestoreTarget::Clone {
            row,
            source,
            clock,
            source_start,
        } => {
            clock.check(source_start)?;
            row.set("clone_to_ready_ms", ready.ready_ms);
            row.set("clone_to_verified_ms", ms_between(ready.request, verified));
            row.set("clone_helper_resume_ms", ready.helper_ms);
            if let Some(b) = disk_read_bytes {
                row.set("clone_disk_read_bytes", b);
            } else {
                row.lacks(
                    &["clone_disk_read_bytes"],
                    "no readable /proc/<pid>/io in the clone's process tree",
                );
            }
            wait_clone_launch(
                log,
                after_full,
                verified,
                "the clone's own launch after its first full check",
                timeout,
            )?;
            let gap = wait_log(
                source,
                timeout,
                "a source launch after clone verification",
                |lines| clone_source_gap(lines, ready.source_line, ready.request, verified),
            )?;
            row.set("clone_source_longest_gap_ms", gap);
            row.set("clone_device_used_bytes", device_used()? as f64);
            wait_clone_launch(
                log,
                log_len(log),
                realtime_ns(),
                "a clone launch after the device memory sample",
                timeout,
            )?;
            clock.check(source_start)?;
            let lines = log.lock().map_err(|_| "probe log lock poisoned")?;
            check_clocks("the clone", &lines)?;
        }
        RestoreTarget::Live => {}
        RestoreTarget::Stop(row) => {
            row.set("restore_message_to_ready_ms", ready.message_to_ready_ms);
            row.set("helper_resume_ms", ready.helper_ms);
            set_backing_counters(row, ready.backing);
            set_tree_scores(row, dest, disk_read_bytes);
        }
    }
    Ok((first_op, verified, disk_read_bytes))
}

pub(super) fn set_restore_tree_scores(row: &mut RunRow, dest: u32, disk_read_bytes: Option<f64>) {
    if let Some(b) = tree_peak_rss_bytes(dest) {
        row.set("restore_peak_rss_bytes", b);
    }
    if let Some(b) = tree_pss_bytes(dest) {
        row.set("restore_pss_bytes", b);
    }
    if let Some(b) = disk_read_bytes {
        row.set("restore_disk_read_bytes", b);
    }
    if let Some(n) = tree_sum(dest, "io", "syscr:") {
        row.set("restore_read_calls", n);
    }
    if let Some(b) = tree_sum(dest, "io", "rchar:") {
        row.set("restore_read_call_bytes", b);
    }
}

pub(super) fn set_restore_scores(row: &mut RunRow, stop: &Restored, live: &Restored) {
    row.set("restore_to_ready_ms", stop.ready_ms);
    if let Some(b) = live.disk_read_bytes {
        row.set("live_restore_disk_read_bytes", b);
    }
    set_first_full_check(row, "restore_full_check_ms", &stop.lines);
    row.set(
        "restore_to_first_op_ms",
        ms_between(stop.request, stop.first_op),
    );
    row.set(
        "restore_to_verified_ms",
        ms_between(stop.request, stop.verified),
    );
    row.set("live_restore_to_ready_ms", live.ready_ms);
    row.set(
        "live_restore_to_verified_ms",
        ms_between(live.request, live.verified),
    );
}

pub(super) fn fault_verdict(
    fault: RestoreFault,
    job_id: JobId,
    reply: &Result<(u64, RuntimeControlMessage), String>,
    elapsed: Option<Duration>,
    limit: Option<Duration>,
) -> Result<(), String> {
    let (id, message) = reply.as_ref().map_err(Clone::clone)?;
    let Some(elapsed) = elapsed else {
        return Err(format!(
            "StartFromManifest answered before the fault was injected: id {id}, {message:?}"
        ));
    };
    match message {
        RuntimeControlMessage::Error { .. } if *id == RESTORE_START_ID => {}
        RuntimeControlMessage::Exited(record)
            if fault == RestoreFault::Terminate && record.job_id == job_id => {}
        _ => {
            return Err(format!(
                "unexpected StartFromManifest answer after {fault:?}: id {id}, {message:?}"
            ));
        }
    }
    if let Some(limit) = limit
        && elapsed > limit
    {
        return Err(format!(
            "answered {} ms after the fault, limit {} ms",
            elapsed.as_nanos() as f64 / 1e6,
            limit.as_millis()
        ));
    }
    Ok(())
}

pub(super) fn fault_restore_warden(
    ctx: &WardenCtx<'_>,
    tmp: &Path,
    job_id: JobId,
    manifest: BlobId,
    fault: RestoreFault,
    row: &mut RunRow,
) -> Result<(), String> {
    row.lacks(
        &["restore_to_ready_ms", "restore_to_verified_ms"],
        "the normal restores are skipped in fault mode",
    );
    let before = device_used_bytes(ctx.gpu_uuid, Duration::from_secs(10))?;
    row.set("fault_device_used_before_bytes", before as f64);
    let (mut broker, mut session) = spawn_warden(ctx, tmp, 2)?;
    let dest = session.pid();
    let broker_pid = broker.inner_mut().id();
    let mut writer = session.control_writer()?;
    let sent = Instant::now();
    send_restore(&mut session, 2, job_id, manifest, SpawnMode::Resume)?;
    let after = ctx.config.restore_fault_after;
    let mut tree = FaultTree::new();
    let (reply, replied, (injection, recorded, read_bytes)) = thread::scope(|scope| {
        let injector = scope.spawn(|| {
            thread::sleep(after);
            let recorded = record_tree(dest, &mut tree);
            let read_bytes = tree_sum(dest, "io", "read_bytes:");
            let recorded = recorded.and_then(|()| check_running(dest, &tree));
            let injected = Instant::now();
            let injection = match fault {
                RestoreFault::StallBroker => signal(broker_pid, "-STOP"),
                RestoreFault::Terminate => ControlWardenSession::send_on(
                    &mut writer,
                    &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
                    2,
                ),
            };
            (injection.map(|()| injected), recorded, read_bytes)
        });
        let reply = session.recv_frame();
        let replied = Instant::now();
        (
            reply,
            replied,
            injector.join().expect("restore fault injector panicked"),
        )
    });
    eprintln!("gpu-parity {fault:?} StartFromManifest reply: {reply:?}");
    let answer = match injection {
        Ok(injected) => {
            row.set("fault_after_ms", (injected - sent).as_secs_f64() * 1000.0);
            let elapsed = replied.checked_duration_since(injected);
            if reply.is_ok()
                && let Some(elapsed) = elapsed
            {
                row.set("fault_to_reply_ms", elapsed.as_secs_f64() * 1000.0);
            }
            if let Some(bytes) = read_bytes {
                row.set("fault_read_bytes", bytes);
            }
            fault_verdict(
                fault,
                job_id,
                &reply,
                elapsed,
                ctx.config.restore_fault_reply_within,
            )
        }
        Err(ref e) => Err(e.clone()),
    };
    if fault == RestoreFault::StallBroker {
        let _ = session.send(
            &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
            3,
        );
    }
    let exit = session.wait_for_exit().and_then(|status| {
        if let Ok(injected) = injection {
            row.set(
                "fault_to_exit_ms",
                injected.elapsed().as_secs_f64() * 1000.0,
            );
        }
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "warden exited with {status}: {}",
                session.stderr_summary()
            ))
        }
    });
    let survivors = check_survivors(tree);
    let reaped = broker
        .kill_and_wait_for(REAP_TIMEOUT)
        .map_err(|e| format!("broker {e}"));
    let memory = check_device_memory(row, ctx.gpu_uuid, before);
    if let Some(ms) = session.helper_failed_ms() {
        row.set("fault_helper_failed_ms", ms);
    }
    set_backing_counters(row, &session.resume_read_line(Duration::from_millis(500)));
    let errors: Vec<_> = [answer, exit, recorded, survivors, reaped, memory]
        .into_iter()
        .filter_map(Result::err)
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

pub(super) fn run_warden(
    ctx: &WardenCtx<'_>,
    mib: u64,
    run: usize,
    row: &mut RunRow,
) -> Result<(), String> {
    let tmp = new_temp_dir("rvisor-gpu-parity")?;
    let blob_dir = &ctx.image.blob_dir;
    let store = LocalDirStore::open(blob_dir).map_err(|e| format!("open blob dir: {e}"))?;
    let job_id = JobId::new(22, 100 + run as u64);
    let (spec_blob, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: parse_blob_id_hex(&ctx.image.image_id)?,
            argv: vec!["/bench/ckpt".into(), "serve".into(), mib.to_string()],
            env: vec![
                "PATH=/bench:/usr/local/bin:/usr/bin:/bin".to_owned(),
                "CKPT_PTX=/bench/ckpt_kernel.ptx".to_owned(),
            ],
            tty: false,
            options: Default::default(),
        })
        .map_err(|e| format!("put cold boot spec: {e}"))?;

    let (clock, source_start, (mut broker1, mut s1)) =
        start_watched(ctx.config.clone_live, || spawn_warden(ctx, tmp.path(), 1))?;
    s1.send(
        &RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: LEASE_MS,
        }),
        1,
    )?;
    match s1.recv()? {
        RuntimeControlMessage::Ready => {}
        other => {
            return Err(format!(
                "StartColdBoot expected Ready, got {other:?} (stderr: {})",
                s1.stderr_summary()
            ));
        }
    }
    let log1 = s1.stdout_log();
    let device_bytes = wait_serving(&log1)?;
    row.set("device_bytes", device_bytes as f64);

    let from_line = log_len(&log1);
    let (live_committed, live) = snapshot(&mut s1, &store, ctx, SnapshotMode::Fork, 2)?;
    wait_served_after(&log1, from_line, live.durable)?;
    set_live_scores(row, &log_snapshot(&log1), &live)?;

    let drop_caches = || {
        if ctx.config.drop_cache {
            drop_caches_since(&[(blob_dir, ctx.image_files)], false)
        } else {
            Ok(0.0)
        }
    };
    if let Some(clock) = &clock {
        let (used, total) = device_used_and_total_bytes(ctx.gpu_uuid)?;
        if clone_fits(row, used, device_bytes, total) {
            drop_caches()?;
            restore_warden(
                ctx,
                tmp.path(),
                5,
                JobId::new(22, 200 + run as u64),
                live_committed.manifest,
                last_seq_before(&log_snapshot(&log1), live.request)?,
                RestoreTarget::Clone {
                    row,
                    source: &log1,
                    clock,
                    source_start,
                },
            )
            .map_err(|e| format!("live snapshot clone: {e}"))?;
        } else {
            clock
                .check(source_start)
                .map_err(|e| format!("live snapshot clone: {e}"))?;
        }
    }

    let (stop_committed, stop) = snapshot(&mut s1, &store, ctx, SnapshotMode::Stop, 3)?;
    set_stop_scores(row, &stop);
    if let Some(b) = stop.peak_rss {
        row.set("source_peak_rss_bytes", b);
    }
    if let Some(b) = stop.pss {
        row.set("source_pss_bytes", b);
    }
    // The warden ends by itself 5 s after the reply, so a large fsync leaves nobody to terminate.
    let _ = s1.send(
        &RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 }),
        4,
    );
    let exit = s1.wait_exited()?;
    if exit.reason != ExitReason::Moved {
        return Err(format!(
            "source after a stop snapshot expected Moved, got {:?}",
            exit.reason
        ));
    }
    s1.finish()?;
    broker1.kill_and_wait();
    let mut lines = log_snapshot(&log1);

    row.set("cache_dropped_bytes", drop_caches()?);
    if let Some(fault) = ctx.config.restore_fault {
        return fault_restore_warden(ctx, tmp.path(), job_id, stop_committed.manifest, fault, row);
    }
    let from_stop = restore_warden(
        ctx,
        tmp.path(),
        2,
        job_id,
        stop_committed.manifest,
        last_seq(&lines)?,
        RestoreTarget::Stop(row),
    )?;
    drop_caches()?;
    let from_live = restore_warden(
        ctx,
        tmp.path(),
        3,
        job_id,
        live_committed.manifest,
        last_seq_before(&lines, live.request)?,
        RestoreTarget::Live,
    )?;
    set_restore_scores(row, &from_stop, &from_live);
    set_first_full_check(row, "source_full_check_ms", &lines);
    lines.extend(from_stop.lines);
    lines.extend(from_live.lines);
    set_clock_offsets(row, &lines);
    if let Some(clock) = &clock {
        clock
            .check(source_start)
            .map_err(|e| format!("live snapshot clone: {e}"))?;
    }
    Ok(())
}

/// The files under `dir`, written out with `sync FILE...` (an `fsync` each) and with privilege
/// when another user wrote them, their total length, and the milliseconds the listing took.
pub(super) fn sync_dir(dir: &Path, use_sudo: bool) -> Result<(Vec<PathBuf>, u64, f64), String> {
    let t0 = Instant::now();
    let mut files = Vec::new();
    let mut bytes = 0u64;
    let mut dirs = vec![dir.to_path_buf()];
    let mut i = 0;
    while i < dirs.len() {
        let d = dirs[i].clone();
        for entry in fs::read_dir(&d).map_err(|e| format!("read {}: {e}", d.display()))? {
            let entry = entry.map_err(|e| format!("read {}: {e}", d.display()))?;
            let meta = entry
                .metadata()
                .map_err(|e| format!("stat {}: {e}", entry.path().display()))?;
            if meta.is_dir() {
                dirs.push(entry.path());
            } else if meta.is_file() {
                bytes += meta.len();
                files.push(entry.path());
            }
        }
        i += 1;
    }
    let listing_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mut cmd = privileged_cmd(use_sudo, "sync");
    cmd.arg("--").args(&files).args(&dirs);
    timed(cmd, "sync")?;
    Ok((files, bytes, listing_ms))
}

pub(super) fn wait_exit(
    child: &mut ChildGuard,
    timeout: Duration,
    what: &str,
) -> Result<bool, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match child.inner_mut().try_wait() {
            Ok(Some(status)) => {
                child.mark_reaped();
                return Ok(status.success());
            }
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(2)),
            Ok(None) => {
                return Err(format!("{what} did not exit within {}s", timeout.as_secs()));
            }
            Err(e) => return Err(format!("{what}: {e}")),
        }
    }
}
