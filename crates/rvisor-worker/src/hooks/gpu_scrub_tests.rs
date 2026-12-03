#![forbid(unsafe_code)]

use super::*;
use rvisor_warden_gpu::scrub::DirtyReason;
use std::collections::VecDeque;
use std::fs;

use std::sync::atomic::AtomicU64;

const BOUND: Duration = Duration::from_secs(4);

fn write_script(path: &Path, body: &str) {
    assert!(
        Command::new("sh")
            .args(["-c", r#"printf %s "$1" > "$0" && chmod 755 "$0""#])
            .arg(path)
            .arg(body)
            .status()
            .unwrap()
            .success()
    );
}

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "scrub-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        let fixture = Self(dir);
        write_script(
            &fixture.0.join("body"),
            r#"
cd "${0%/*}" || exit 1
test "$#" = 1 && ! read -r unused || exit 2
echo "$1" >> calls
echo "$$" > pid
if test -e hang; then
    echo waiting >&2
    exec sleep 60
fi
if test -e block; then
    echo waiting >&2
    while test -e block; do sleep 0.01; done
fi
if test -e fail || test -e "fail-$1"; then
    printf '%010000d\n' 0
    printf 'bad\377 card\n\n' >&2
    exit 17
fi
test -e silent && exit 0
test -e other && set -- GPU-00000000-0000-0000-0000-0000000000ff
echo "scrub: clean card=$1${suffix-} covered_mib=1"
"#,
        );
        write_script(
            &fixture.0.join("scrub"),
            "#!/bin/sh\nexec /bin/sh \"${0%/*}/body\" \"$@\"\n",
        );
        fixture
    }

    fn open(
        &self,
        slots: &[GpuSlotKey],
        boot: &str,
        timeout: Duration,
    ) -> (Arc<PersistedGpuScrubAdapter>, ScrubThread) {
        let (adapter, stop) = self.adapter(slots, boot, timeout);
        let eligible = slots.to_vec();
        let worker = adapter.start_scrubbing(stop, move || eligible).unwrap();
        (adapter, worker)
    }

    fn adapter(
        &self,
        slots: &[GpuSlotKey],
        boot: &str,
        timeout: Duration,
    ) -> (Arc<PersistedGpuScrubAdapter>, Arc<AtomicBool>) {
        let stop = Arc::new(AtomicBool::new(false));
        let command = CommandGpuScrubber {
            worker_binary: std::env::current_exe()
                .unwrap()
                .ancestors()
                .map(|dir| dir.join("rvisor-worker"))
                .find(|exe| exe.is_file())
                .expect("built worker bundle"),
            command: self.0.join("scrub"),
            timeout,
            stop: stop.clone(),
        };
        let adapter = Arc::new(
            PersistedGpuScrubAdapter::open(
                slots.iter().copied(),
                boot,
                self.0.join("marks"),
                Box::new(command.clone()),
                Box::new(command),
            )
            .unwrap(),
        );
        (adapter, stop)
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.0.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn pid(&self) -> u32 {
        let path = self.0.join("pid");
        until("stub PID", || {
            fs::read_to_string(&path).is_ok_and(|s| s.trim().parse::<u32>().is_ok())
        });
        fs::read_to_string(path).unwrap().trim().parse().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn until(label: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < BOUND, "waiting for {label}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn card(minor: u8) -> GpuSlotKey {
    GpuSlotKey::whole_gpu(minor.into(), GpuUuid::from_bytes([minor; 16]))
}

fn failure(adapter: &PersistedGpuScrubAdapter, slot: &GpuSlotKey) -> Option<String> {
    match adapter.slot_state(slot)? {
        GpuLeaseState::Dirty {
            reason: DirtyReason::ScrubTransientFailure(message),
        } => Some(message),
        _ => None,
    }
}

#[test]
fn a_slot_the_driver_report_does_not_give_is_never_scrubbed() {
    struct Log(Arc<Mutex<Vec<u8>>>);
    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let (a, stop) = f.adapter(&slots, "boot", BOUND);
    let log = Arc::new(Mutex::new(Vec::new()));
    // The report is read on the scrub thread, and nothing is scrubbed before it returns.
    let (read, reading) = mpsc::channel();
    let (ran, ran_on) = mpsc::channel();
    let eligible = move || {
        ran.send(thread::current().id()).unwrap();
        let _ = reading.recv_timeout(BOUND);
        vec![slots[1]]
    };
    let worker = a
        .start_scrubbing_with_log(stop, eligible, Log(log.clone()))
        .unwrap();
    assert_ne!(ran_on.recv_timeout(BOUND).unwrap(), thread::current().id());
    assert!(f.calls().is_empty());
    assert_eq!(a.clean_slot_count(), 0);
    read.send(()).unwrap();
    until("the given slot clean", || a.clean_slot_count() == 1);
    // A later pass does not try the other slot or name it again: the third wake is taken
    // only once the pass the first one started has ended.
    for _ in 0..3 {
        worker.wake.send(()).unwrap();
    }
    assert_eq!(f.calls(), [slots[1].uuid.to_string()]);
    assert!(a.slot_state(&slots[0]).unwrap().is_dirty());
    assert!(a.acquire_clean_slots(JobId::new(1, 2), 2).is_err());
    assert_eq!(
        String::from_utf8(log.lock().unwrap().clone()).unwrap(),
        format!(
            "rvisor-worker: GPU slot {:?}: the driver's report at start does not give it; it serves no job until the worker is restarted\n",
            slots[0]
        )
    );
}

#[test]
fn dirty_start_scrubs_each_uuid_once() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    fs::write(f.0.join("block"), "").unwrap();
    let (a, _worker) = f.open(&slots, "boot", BOUND);
    f.pid();
    assert!(
        a.acquire_clean_slots(JobId::new(1, 1), 1).is_err(),
        "leased a slot during scrub"
    );
    assert_eq!(a.slot_state(&slots[0]), Some(GpuLeaseState::Scrubbing));
    assert!(a.slot_state(&slots[1]).unwrap().is_dirty());
    fs::remove_file(f.0.join("block")).unwrap();
    until("both clean", || a.assignable_slots() == slots);
    assert_eq!(f.calls(), slots.map(|s| s.uuid.to_string()));
}

#[test]
fn exit_zero_without_the_cards_clean_line_stays_dirty() {
    for (control, value) in [("silent", ""), ("other", ""), ("suffix", "0")] {
        let f = Fixture::new();
        if control == "suffix" {
            write_script(
                &f.0.join("scrub"),
                "#!/bin/sh\nsuffix=0 exec /bin/sh \"${0%/*}/body\" \"$@\"\n",
            );
        } else {
            fs::write(f.0.join(control), value).unwrap();
        }
        let (a, _worker) = f.open(&[card(1)], "boot", BOUND);
        until("exit 0 without the line leaves a failure", || {
            failure(&a, &card(1)).is_some()
        });
        let reason = failure(&a, &card(1)).unwrap();
        assert!(
            reason.contains("without its clean line") && reason.contains("exit status: 0"),
            "{control}: {reason}"
        );
        assert_eq!(f.calls(), [card(1).uuid.to_string()], "{control}");
        assert!(a.acquire_clean_slots(JobId::new(1, 1), 1).is_err());
    }
}

#[test]
fn failed_exit_stays_dirty_until_the_next_start() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    fs::write(f.0.join(format!("fail-{}", card(1).uuid)), "").unwrap();
    let (a, worker) = f.open(&slots, "boot", BOUND);
    until("exit 17 leaves a transient failure", || {
        failure(&a, &card(1)).is_some()
    });
    let reason = failure(&a, &card(1)).unwrap();
    assert!(
        reason.contains("17") && reason.ends_with("bad� card"),
        "{reason}"
    );
    until("the other card is clean", || a.clean_slot_count() == 1);
    fs::remove_file(f.0.join(format!("fail-{}", card(1).uuid))).unwrap();

    // A cleanup makes the thread scan again: the released card is scrubbed, the failed one is not.
    let job = JobId::new(1, 1);
    assert_eq!(a.acquire_clean_slots(job, 1).unwrap(), [card(2)]);
    assert_eq!(
        a.on_job_cleanup(job, GpuCleanupReason::SandboxExited)
            .slots_marked_dirty,
        1
    );
    until("released card clean again", || a.clean_slot_count() == 1);
    assert_eq!(failure(&a, &card(1)), Some(reason));
    let uuids = [card(1), card(2), card(2)].map(|s| s.uuid.to_string());
    assert_eq!(f.calls(), uuids);

    drop(worker);
    drop(a);
    let (a, _worker) = f.open(&slots, "boot", BOUND);
    until("the next start scrubs the failed card", || {
        a.clean_slot_count() == 2
    });
    assert_eq!(f.calls().len(), 4);
}

#[cfg(target_os = "linux")]
#[test]
fn timeout_reaps_child_and_leaves_dirty() {
    let f = Fixture::new();
    fs::write(f.0.join("hang"), "").unwrap();
    let (a, _worker) = f.open(&[card(1)], "boot", Duration::from_millis(200));
    let pid = f.pid();
    until("timeout leaves a dirty slot", || {
        failure(&a, &card(1)).is_some_and(|m| m.contains("timed out") && m.ends_with("waiting"))
    });
    assert!(
        !PathBuf::from(format!("/proc/{pid}")).exists(),
        "timed-out child still exists"
    );
    assert!(a.acquire_clean_slots(JobId::new(1, 1), 1).is_err());
}

#[test]
fn cleanup_rescrubs_before_reassignment() {
    let f = Fixture::new();
    let (a, _worker) = f.open(&[card(1)], "boot", BOUND);
    until("initial clean mark", || a.clean_slot_count() == 1);
    let job = JobId::new(1, 1);
    assert_eq!(a.acquire_clean_slots(job, 1).unwrap(), [card(1)]);
    fs::write(f.0.join("block"), "").unwrap();
    assert_eq!(
        a.on_job_cleanup(job, GpuCleanupReason::SandboxExited)
            .slots_marked_dirty,
        1
    );
    assert!(
        a.acquire_clean_slots(JobId::new(1, 2), 1).is_err(),
        "leased immediately after cleanup"
    );
    until("post-cleanup command entered", || f.calls().len() == 2);
    assert_eq!(a.slot_state(&card(1)), Some(GpuLeaseState::Scrubbing));
    fs::remove_file(f.0.join("block")).unwrap();
    until("released slot clean", || a.clean_slot_count() == 1);
}

#[test]
fn clean_card_can_be_leased_while_another_scrubs() {
    let f = Fixture::new();
    let (a, worker) = f.open(&[card(1)], "boot", BOUND);
    until("initial clean mark", || a.clean_slot_count() == 1);
    drop(worker);
    fs::remove_file(f.0.join("pid")).unwrap();
    fs::write(f.0.join("block"), "").unwrap();
    let (a, _worker) = f.open(&[card(1), card(2)], "boot", Duration::from_secs(30));
    f.pid();
    let (tx, rx) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            let _ = tx.send(a.acquire_clean_slots(JobId::new(1, 1), 1));
        });
        let result = rx.recv_timeout(BOUND);
        fs::remove_file(f.0.join("block")).unwrap();
        assert_eq!(result.expect("lease blocked on scrub").unwrap(), [card(1)]);
    });
}

#[test]
fn clean_mark_survives_only_same_boot() {
    let f = Fixture::new();
    let (a, worker) = f.open(&[card(1)], "boot", BOUND);
    until("first clean mark", || a.clean_slot_count() == 1);
    drop(worker);
    drop(a);
    let (a, worker) = f.open(&[card(1), card(2)], "boot", BOUND);
    until("new card clean", || a.clean_slot_count() == 2);
    assert_eq!(
        f.calls(),
        [card(1).uuid.to_string(), card(2).uuid.to_string()]
    );
    drop(worker);
    drop(a);
    fs::write(f.0.join("block"), "").unwrap();
    let (a, _worker) = f.open(&[card(1)], "new-boot", BOUND);
    until("new boot scrub", || f.calls().len() == 3);
    assert_eq!(a.clean_slot_count(), 0);
    fs::remove_file(f.0.join("block")).unwrap();
    until("new boot clean mark", || a.clean_slot_count() == 1);
}

#[test]
fn mig_slice_stays_dirty_without_running_command() {
    let f = Fixture::new();
    let mig = GpuSlotKey::mig_slice(1, card(1).uuid, 1, 2);
    let (a, _worker) = f.open(&[mig], "boot", BOUND);
    until("MIG diagnostic", || {
        failure(&a, &mig).is_some_and(|m| m.contains("cannot scrub a MIG slice"))
    });
    assert_eq!(a.clean_slot_count(), 0);
    assert!(f.calls().is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn shutdown_reaps_inflight_scrub_and_leaves_dirty() {
    let f = Fixture::new();
    fs::write(f.0.join("hang"), "").unwrap();
    let (a, worker) = f.open(&[card(1)], "boot", Duration::from_secs(30));
    let pid = f.pid();
    drop(worker);
    assert!(failure(&a, &card(1)).unwrap().contains("shutting down"));
    assert!(!PathBuf::from(format!("/proc/{pid}")).exists());
}

#[test]
fn signal_and_spawn_errors_keep_slot_dirty() {
    let f = Fixture::new();
    write_script(&f.0.join("body"), "echo signal-detail >&2\nkill -TERM $$\n");
    let (a, worker) = f.open(&[card(1)], "boot", BOUND);
    until("death by signal", || {
        failure(&a, &card(1)).is_some_and(|m| m.contains("signal") && m.ends_with("signal-detail"))
    });
    assert_eq!(a.clean_slot_count(), 0);
    drop(worker);
    fs::remove_file(f.0.join("scrub")).unwrap();
    let (a, _worker) = f.open(&[card(1)], "boot", BOUND);
    until("spawn error", || {
        failure(&a, &card(1))
            .is_some_and(|m| m.contains("No such file") && m.contains("exit status: 1"))
    });
    assert_eq!(a.clean_slot_count(), 0);
}

#[test]
fn release_store_error_wakes_scrub_after_store_recovers() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let (a, _thread) = f.open(&slots, "boot", BOUND);
    until("both marks", || a.clean_slot_count() == 2);
    let job = JobId::new(1, 1);
    let other = JobId::new(1, 2);
    a.assign_slots(job, &slots[..1]).unwrap();
    a.assign_slots(other, &slots[1..]).unwrap();
    fs::write(f.0.join("block"), "").unwrap();
    a.on_job_cleanup(other, GpuCleanupReason::SandboxExited);
    until("other card is scrubbing", || f.calls().len() == 3);
    let mark = f.0.join("marks").join(slots[0].stable_filename());
    fs::create_dir(&mark).unwrap();
    let report = a.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
    fs::remove_dir(mark).unwrap();
    fs::remove_file(f.0.join("block")).unwrap();
    until("released card scrubbed after store recovered", || {
        a.clean_slot_count() == 2
    });
    assert_eq!(report.slots_marked_dirty, 1);
    assert_eq!(a.acquire_clean_slots(job, 1).unwrap(), slots[..1]);
}

#[test]
fn acquisition_rollback_wakes_scrub() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let (a, _thread) = f.open(&slots, "boot", BOUND);
    until("both marks", || a.clean_slot_count() == 2);
    let mark = f.0.join("marks").join(slots[1].stable_filename());
    fs::remove_file(&mark).unwrap();
    fs::create_dir(&mark).unwrap();
    assert!(a.acquire_clean_slots(JobId::new(1, 1), 2).is_err());
    until("rolled back card rescrubbed", || {
        f.calls().len() == 3 && a.clean_slot_count() == 2
    });
    assert_eq!(f.calls().last().unwrap(), &slots[0].uuid.to_string());
}

#[test]
fn recovery_holds_direct_scrub_until_verified_cleanup() {
    use rvisor_warden_gpu::scrub::{MockGpuHealthChecker, MockGpuScrubber};
    let f = Fixture::new();
    let slot = card(1);
    let a = Arc::new(
        PersistedGpuScrubAdapter::open(
            [slot],
            "boot",
            f.0.join("marks"),
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .unwrap(),
    );
    let job = JobId::new(1, 1);
    a.recover(Ok(HashSet::from([job])));
    assert!(a.dirty_slots().is_empty());
    assert!(a.scrub_slot(&slot).is_err());
    #[derive(Debug)]
    struct Cleaner(Mutex<VecDeque<Result<bool, String>>>);
    impl GpuBrokerCleaner for Cleaner {
        fn cleanup_job_broker(&self, _: JobId) -> Result<bool, String> {
            self.0.lock().unwrap().pop_front().unwrap()
        }
    }
    let hook = GpuCleanupHook::with_persisted_adapter(
        a.clone(),
        Some(Arc::new(Cleaner(Mutex::new(VecDeque::from([
            Err("kill failed".into()),
            Ok(false),
            Ok(true),
            Err("remove failed".into()),
            Ok(false),
            Ok(true),
        ]))))),
    );
    for _ in 0..2 {
        hook.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
        assert!(a.scrub_slot(&slot).is_err());
    }
    hook.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
    assert!(a.scrub_slot(&slot).unwrap().is_clean());
    a.assign_slots(job, &[slot]).unwrap();
    for expected in [0, 0, 1] {
        let report = hook.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
        assert_eq!(report.slots_marked_dirty, expected);
        if expected == 0 {
            assert!(
                matches!(a.slot_state(&slot), Some(GpuLeaseState::Assigned { job_id, .. }) if job_id == job)
            );
        }
    }
    assert!(a.scrub_slot(&slot).unwrap().is_clean());
    a.recover(Err(io::Error::other("record scan failed")));
    assert_eq!(a.clean_slot_count(), 0);
    assert!(a.acquire_clean_slots(job, 1).is_err());
    hook.adapter
        .on_job_cleanup(job, GpuCleanupReason::SandboxExited);
    assert!(a.assign_slots(job, &[slot]).is_err());
}

#[test]
fn mark_directory_error_holds_even_after_directory_is_repaired() {
    use rvisor_warden_gpu::scrub::{MockGpuHealthChecker, MockGpuScrubber};
    let f = Fixture::new();
    let dir = f.0.join("marks");
    let slots = [card(1), card(2)];
    let open = || {
        PersistedGpuScrubAdapter::open_for_worker(
            slots.to_vec(),
            dir.clone(),
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
    };
    let a = open();
    assert!(a.scrub_slot(&slots[0]).unwrap().is_clean());
    let bad = dir.join("unremovable.clean");
    fs::create_dir(&bad).unwrap();
    let a = open();
    fs::remove_dir(&bad).unwrap();
    for slot in slots {
        assert!(a.slot_state(&slot).unwrap().is_dirty());
        assert!(a.scrub_slot(&slot).is_err());
    }
    assert!(a.dirty_slots().is_empty());
    assert_eq!(a.clean_slot_count(), 0);
}

#[test]
fn gpu_scrub_failed_cleanup_refuses_same_id_without_slots() {
    #[derive(Debug)]
    struct Failed;
    impl GpuBrokerCleaner for Failed {
        fn cleanup_job_broker(&self, _: JobId) -> Result<bool, String> {
            Err("kill failed".into())
        }
    }
    let hook = GpuCleanupHook::default_for_gpu_count(2).with_broker_cleaner(Arc::new(Failed));
    let job = JobId::new(1, 1);
    hook.on_job_cleanup(job, GpuCleanupReason::StartupFailed);
    for err in [
        hook.acquire_clean_slots(job, 1).unwrap_err(),
        hook.on_job_assign(job, &[0]).unwrap_err(),
        hook.adopt_leased_slots(job, &[card(1)]).unwrap_err(),
    ] {
        assert!(
            err.contains("earlier GPU cleanup") && err.contains("has not finished"),
            "{err}"
        );
    }
    assert!(hook.acquire_clean_slots(JobId::new(1, 2), 2).is_ok());
}

#[test]
fn gpu_scrub_error_log_panic_holds_clean_card() {
    use rvisor_warden_gpu::scrub::{MockGpuHealthChecker, MockGpuScrubber};
    struct PanicWriter;
    impl Write for PanicWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            panic!("scrub error log write")
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let marks = f.0.join("marks");
    let adapter = Arc::new(
        PersistedGpuScrubAdapter::open(
            slots,
            "boot",
            &marks,
            Box::new(MockGpuScrubber::new()),
            Box::new(MockGpuHealthChecker::new()),
        )
        .unwrap(),
    );
    adapter.scrub_slot(&slots[0]).unwrap();
    fs::create_dir(marks.join(slots[1].stable_filename())).unwrap();
    let mut scanner = adapter
        .start_scrubbing_with_log(
            Arc::new(AtomicBool::new(false)),
            move || slots.to_vec(),
            PanicWriter,
        )
        .unwrap();
    let thread = scanner.thread.take().unwrap();
    until("scanner exit", || thread.is_finished());
    thread.join().expect("scan panic escaped catch_unwind");
    assert!(adapter.slot_state(&slots[0]).unwrap().is_clean());
    let err = adapter
        .acquire_clean_slots(JobId::new(1, 1), 1)
        .unwrap_err();
    assert!(err.contains("scrub thread stopped unexpectedly"), "{err}");
}

#[test]
fn gpu_scrub_fault_reclaim_wakes_after_unlink_error() {
    use rvisor_warden_gpu::scrub::{MockGpuHealthChecker, MockGpuScrubber};
    let slot = card(1);
    let f = Fixture::new();
    let marks = f.0.join("marks");
    let mut scrubber = MockGpuScrubber::new();
    scrubber
        .fail_slots
        .insert(slot, ScrubError::HardwareFault("fault".into()));
    let adapter = PersistedGpuScrubAdapter::open(
        [slot],
        "boot",
        &marks,
        Box::new(scrubber),
        Box::new(MockGpuHealthChecker::new()),
    )
    .unwrap();
    assert!(adapter.scrub_slot(&slot).unwrap().is_faulted());
    fs::create_dir(marks.join(slot.stable_filename())).unwrap();
    let (wake, rx) = mpsc::sync_channel(1);
    adapter.inner.lock().unwrap().scrub_wake = Some(wake);
    assert!(adapter.reclaim_faulted_for_rescrub(&slot).is_err());
    rx.recv_timeout(BOUND).expect("missing reclaim wake");
    assert!(adapter.slot_state(&slot).unwrap().is_dirty());
}

#[test]
fn gpu_scrub_malformed_original_verdict_stays_dirty() {
    for body in [
        r#"printf '  scrub: clean card=%s\n' "$1""#,
        r#"printf 'scrub: clean card=%s\t\n' "$1""#,
        r#"printf 'scrub: clean card=%s\r\n' "$1""#,
        r#"printf 'dirty%5000s' ''; printf 'scrub: clean card=%s\n' "$1""#,
        r#"printf 'scrub: clean card=%s\ndirty%5000s' "$1" ''"#,
    ] {
        let f = Fixture::new();
        write_script(&f.0.join("body"), body);
        let slot = card(1);
        let (adapter, _scanner) = f.open(&[slot], "boot", BOUND);
        until("exit zero recorded", || failure(&adapter, &slot).is_some());
        let err = failure(&adapter, &slot).unwrap();
        assert!(
            err.contains("without its clean line") && err.contains("exit status: 0"),
            "{body}: {err}"
        );
        assert!(adapter.acquire_clean_slots(JobId::new(1, 1), 1).is_err());
    }
}

#[test]
fn gpu_scrub_split_verdict_survives_pipe_reads() {
    let uuid = card(1).uuid;
    let (mut reader, mut writer) = UnixStream::pair().unwrap();
    reader.set_read_timeout(Some(BOUND)).unwrap();
    let mut line = LastOutputLine::new(uuid);
    for part in ["scrub: clean ca".to_string(), format!("rd={uuid}")] {
        writer.write_all(part.as_bytes()).unwrap();
        let mut bytes = vec![0; part.len()];
        reader.read_exact(&mut bytes).unwrap();
        line.append(&bytes);
    }
    line.end_line();
    assert!(line.last_clean);
    line.append(b" \t\r\x0b\x0c\n");
    assert!(line.last_clean);
}
