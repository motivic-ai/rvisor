#![forbid(unsafe_code)]

use super::*;
use rvisor_warden_gpu::scrub::DirtyReason;
use std::collections::VecDeque;
use std::fs;

use std::sync::atomic::AtomicU64;

const BOUND: Duration = Duration::from_secs(4);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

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
        let worker = adapter
            .start_scrubbing(stop, move || eligible.clone())
            .unwrap();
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
            uid: None,
            gid: None,
            temp_root: self.0.join("scrub-tmp"),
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

#[derive(Clone, Default)]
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

impl Log {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

fn refusal(slot: GpuSlotKey) -> String {
    format!(
        "rvisor-worker: GPU slot {slot:?}: the driver's report does not give it; it is not scrubbed\n"
    )
}

type Reply = mpsc::Sender<Vec<GpuSlotKey>>;

struct Reports(mpsc::Receiver<(thread::ThreadId, Reply)>);

impl Reports {
    fn start(
        a: &Arc<PersistedGpuScrubAdapter>,
        stop: Arc<AtomicBool>,
        log: Log,
    ) -> (ScrubThread, Self) {
        let (read, reads) = mpsc::channel();
        let caller = thread::current().id();
        let worker = a
            .start_scrubbing_with_log(
                stop,
                move || {
                    let (reply, answer) = mpsc::channel();
                    let id = thread::current().id();
                    if read.send((id, reply)).is_err() || id == caller {
                        return Vec::new();
                    }
                    answer.recv().unwrap_or_default()
                },
                log,
            )
            .unwrap();
        (worker, Self(reads))
    }

    fn next(&self) -> Reply {
        let (id, reply) = self
            .0
            .recv_timeout(BOUND)
            .expect("waiting for a report read");
        assert_ne!(id, thread::current().id());
        reply
    }
}

fn wake(worker: &ScrubThread) {
    until("scrub wake", || {
        match worker.wake.try_send(ScrubWake::Scan) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => false,
            Err(mpsc::TrySendError::Disconnected(_)) => panic!("scrub thread exited"),
        }
    });
}

#[test]
fn a_slot_the_driver_report_does_not_give_is_never_scrubbed() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let (a, stop) = f.adapter(&slots, "boot", COMMAND_TIMEOUT);
    let log = Log::default();
    let (_worker, reports) = Reports::start(&a, stop, log.clone());
    let reply = reports.next();
    assert!(f.calls().is_empty());
    assert_eq!(a.clean_slot_count(&|_| true), 0);
    reply.send(vec![slots[1]]).unwrap();
    until("the given slot clean", || {
        a.clean_slot_count(&|_| true) == 1
    });
    for _ in 0..3 {
        a.inner.lock().unwrap().wake();
        reports.next().send(vec![slots[1]]).unwrap();
    }
    assert_eq!(f.calls(), [slots[1].uuid.to_string()]);
    assert!(a.slot_state(&slots[0]).unwrap().is_dirty());
    assert!(
        a.acquire_clean_slots(JobId::new(1, 2), 2, &|_| true)
            .is_err()
    );
    assert_eq!(log.text(), refusal(slots[0]));
}

#[test]
fn a_slot_a_later_report_refuses_is_not_scrubbed_again() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let (a, stop) = f.adapter(&slots, "boot", COMMAND_TIMEOUT);
    let report = Arc::new(Mutex::new(slots.to_vec()));
    let current = report.clone();
    let log = Log::default();
    let _worker = a
        .start_scrubbing_with_log(stop, move || current.lock().unwrap().clone(), log.clone())
        .unwrap();
    until("both clean", || a.assignable_slots() == slots);
    let job = JobId::new(1, 1);
    let expected = slots.map(|s| s.uuid.to_string());
    for n in 1..=2 {
        assert_eq!(
            a.acquire_clean_slots(job, 1, &|_| true).unwrap(),
            [slots[0]]
        );
        *report.lock().unwrap() = vec![slots[1]];
        a.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
        until("refusal logged", || {
            log.text() == refusal(slots[0]).repeat(n)
        });
        assert!(a.slot_state(&slots[0]).unwrap().is_dirty());
        assert_eq!(f.calls().len(), n + 1);
        assert_eq!(&f.calls()[..2], &expected);
        *report.lock().unwrap() = slots.to_vec();
        a.inner.lock().unwrap().wake();
        until("released slot clean", || a.assignable_slots() == slots);
        assert_eq!(f.calls()[n + 1], expected[0]);
    }
}

#[test]
fn dropping_the_scrub_thread_does_not_wait_for_a_report() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let (a, stop) = f.adapter(&slots, "boot", COMMAND_TIMEOUT);
    let (worker, reports) = Reports::start(&a, stop, Log::default());
    thread::scope(|scope| {
        let reply = reports.next();
        let (done, dropped) = mpsc::channel();
        scope.spawn(move || {
            drop(worker);
            done.send(()).ok();
        });
        dropped
            .recv_timeout(BOUND)
            .expect("drop waited for the report");
        reply.send(slots.to_vec()).unwrap();
    });
    assert!(matches!(
        reports.0.recv_timeout(BOUND),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert!(f.calls().is_empty());
    assert_eq!(a.dirty_slots(), slots);
    assert!(a.assignable_slots().is_empty());
}

#[test]
fn a_report_returned_with_stop_set_starts_no_scrub() {
    let f = Fixture::new();
    let slot = card(1);
    let (a, stop) = f.adapter(&[slot], "boot", COMMAND_TIMEOUT);
    let before = a.slot_state(&slot);
    let (worker, reports) = Reports::start(&a, stop.clone(), Log::default());
    let reply = reports.next();
    // Drop sets this flag before sending its wake. The answer can arrive in between.
    stop.store(true, Ordering::Release);
    reply.send(vec![slot]).unwrap();
    until("scrub thread exit", || {
        worker.thread.as_ref().unwrap().is_finished()
    });
    assert_eq!(a.slot_state(&slot), before);
    assert!(f.calls().is_empty());
}

#[test]
fn a_slot_dirtied_during_a_report_is_tried_with_a_report_of_its_own() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let (a, stop) = f.adapter(&slots, "boot", COMMAND_TIMEOUT);
    let job = JobId::new(1, 1);
    a.scrub_slot(&slots[1]).unwrap();
    a.assign_slots(job, &slots[1..]).unwrap();
    let (_worker, reports) = Reports::start(&a, stop, Log::default());
    let first = reports.next();
    assert_eq!(a.dirty_slots(), [slots[0]]);
    a.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
    assert_eq!(a.dirty_slots(), slots);
    first.send(slots.to_vec()).unwrap();
    let second = reports.next();
    assert_eq!(a.dirty_slots(), slots);
    assert_eq!(f.calls(), [slots[1].uuid.to_string()]);
    second.send(slots.to_vec()).unwrap();
    until("both slots clean on the second grant", || {
        a.assignable_slots() == slots
    });
    assert_eq!(
        f.calls(),
        [slots[1], slots[0], slots[1]].map(|s| s.uuid.to_string())
    );
}

#[test]
fn a_slot_adopted_and_released_during_a_report_waits_for_a_report_of_its_own() {
    let f = Fixture::new();
    let slot = card(1);
    let (a, stop) = f.adapter(&[slot], "boot", COMMAND_TIMEOUT);
    let (_worker, reports) = Reports::start(&a, stop, Log::default());
    let first = reports.next();
    let job = JobId::new(1, 1);
    a.adopt_leased_slots(job, &[slot]).unwrap();
    a.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
    first.send(vec![slot]).unwrap();
    let second = reports.next();
    assert!(f.calls().is_empty());
    assert_eq!(a.dirty_slots(), [slot]);
    second.send(vec![slot]).unwrap();
    until("released slot clean", || a.assignable_slots() == [slot]);
    assert_eq!(f.calls(), [slot.uuid.to_string()]);
}

#[test]
fn a_wake_during_a_report_for_a_listed_slot_brings_a_new_report() {
    let f = Fixture::new();
    let slot = card(1);
    let (a, stop) = f.adapter(&[slot], "boot", COMMAND_TIMEOUT);
    let log = Log::default();
    let (_worker, reports) = Reports::start(&a, stop, log.clone());
    let first = reports.next();
    let job = JobId::new(1, 1);
    a.adopt_leased_slots(job, &[slot]).unwrap();
    a.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
    first.send(vec![]).unwrap();
    let second = reports.next();
    assert_eq!(log.text(), refusal(slot));
    assert!(f.calls().is_empty());
    second.send(vec![slot]).unwrap();
    until("released slot clean", || a.assignable_slots() == [slot]);
}

#[test]
fn a_slot_still_adopted_at_its_turn_is_not_failed() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let (a, stop) = f.adapter(&slots, "boot", COMMAND_TIMEOUT);
    let log = Log::default();
    let (_worker, reports) = Reports::start(&a, stop, log.clone());
    let first = reports.next();
    let job = JobId::new(1, 1);
    a.adopt_leased_slots(job, &slots[..1]).unwrap();
    first.send(slots.to_vec()).unwrap();
    let neighbor = reports.next();
    assert!(f.calls().is_empty());
    assert!(log.text().is_empty());
    neighbor.send(slots.to_vec()).unwrap();
    until("only the neighbor clean", || {
        a.assignable_slots() == slots[1..]
    });
    assert_eq!(f.calls(), [slots[1].uuid.to_string()]);
    a.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
    reports.next().send(slots.to_vec()).unwrap();
    until("adopted slot clean after release", || {
        a.assignable_slots() == slots
    });
    assert!(log.text().is_empty());
}

#[test]
fn a_refusal_alone_reads_no_further_report() {
    let f = Fixture::new();
    let slot = card(1);
    let (a, stop) = f.adapter(&[slot], "boot", COMMAND_TIMEOUT);
    let log = Log::default();
    let (worker, reports) = Reports::start(&a, stop, log.clone());
    reports.next().send(vec![]).unwrap();
    until("refusal logged", || log.text() == refusal(slot));
    // Two sends through a capacity-one channel prove the scanner reached a receive.
    wake(&worker);
    wake(&worker);
    let job = JobId::new(1, 1);
    a.adopt_leased_slots(job, &[slot]).unwrap();
    a.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
    reports.next().send(vec![slot]).unwrap();
    until("second report cleans the slot", || {
        assert!(reports.0.try_recv().is_err(), "unexpected third report");
        a.clean_slot_count(&|_| true) == 1
    });
    drop(worker);
    assert!(matches!(
        reports.0.recv_timeout(BOUND),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert_eq!(f.calls(), [slot.uuid.to_string()]);
}

#[test]
fn dirty_list_and_change_count_describe_the_same_adoption() {
    let f = Fixture::new();
    let slot = card(1);
    let (a, _) = f.adapter(&[slot], "boot", COMMAND_TIMEOUT);
    let job = JobId::new(1, 1);
    thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..10_000 {
                a.adopt_leased_slots(job, &[slot]).unwrap();
                a.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
            }
        });
        for _ in 0..10_000 {
            let (changes, dirty) = a.dirty_slots_since(None);
            assert_eq!(dirty.is_empty(), changes % 2 == 1, "change {changes}");
        }
    });
}

#[test]
fn a_slot_scrubbed_directly_during_a_report_is_not_failed() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let (a, stop) = f.adapter(&slots, "boot", COMMAND_TIMEOUT);
    let log = Log::default();
    let (_worker, reports) = Reports::start(&a, stop, log.clone());
    let first = reports.next();
    a.scrub_slot(&slots[0]).unwrap();
    first.send(slots.to_vec()).unwrap();
    until("the neighbor clean", || a.assignable_slots() == slots);
    assert!(log.text().is_empty());
    let job = JobId::new(1, 1);
    a.assign_slots(job, &slots[..1]).unwrap();
    a.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
    reports.next().send(slots.to_vec()).unwrap();
    until("released slot clean", || a.assignable_slots() == slots);
    assert_eq!(
        f.calls(),
        [slots[0], slots[1], slots[0]].map(|s| s.uuid.to_string())
    );
    assert!(log.text().is_empty());
}

#[test]
fn recovery_that_makes_the_adapter_available_brings_a_report() {
    let f = Fixture::new();
    let slot = card(1);
    let (a, stop) = f.adapter(&[slot], "boot", COMMAND_TIMEOUT);
    a.recover(Ok(HashSet::from([JobId::new(1, 1)])));
    let (worker, reports) = Reports::start(&a, stop, Log::default());
    // Two sends through a capacity-one channel prove the scanner listed while held.
    wake(&worker);
    wake(&worker);
    assert!(reports.0.try_recv().is_err());
    a.recover(Ok(HashSet::new()));
    reports.next().send(vec![slot]).unwrap();
    until("slot clean", || a.assignable_slots() == [slot]);
}

#[test]
fn a_wake_with_nothing_dirty_reads_no_report() {
    let f = Fixture::new();
    let slot = card(1);
    let (a, stop) = f.adapter(&[slot], "boot", COMMAND_TIMEOUT);
    a.scrub_slot(&slot).unwrap();
    let reads = Arc::new(AtomicU64::new(0));
    let count = reads.clone();
    let worker = a
        .start_scrubbing(stop, move || {
            count.fetch_add(1, Ordering::Relaxed);
            vec![slot]
        })
        .unwrap();
    for _ in 0..3 {
        wake(&worker);
    }
    assert_eq!(reads.load(Ordering::Relaxed), 0);
    let job = JobId::new(1, 1);
    a.assign_slots(job, &[slot]).unwrap();
    a.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
    until("released slot clean", || a.clean_slot_count(&|_| true) == 1);
    drop(worker);
    assert_eq!(reads.load(Ordering::Relaxed), 1);
}

#[test]
fn dirty_start_scrubs_each_uuid_once() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    fs::write(f.0.join("block"), "").unwrap();
    let (a, _worker) = f.open(&slots, "boot", BOUND);
    f.pid();
    assert!(
        a.acquire_clean_slots(JobId::new(1, 1), 1, &|_| true)
            .is_err(),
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
        assert!(
            a.acquire_clean_slots(JobId::new(1, 1), 1, &|_| true)
                .is_err()
        );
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
    until("the other card is clean", || {
        a.clean_slot_count(&|_| true) == 1
    });
    fs::remove_file(f.0.join(format!("fail-{}", card(1).uuid))).unwrap();

    // A cleanup makes the thread scan again: the released card is scrubbed, the failed one is not.
    let job = JobId::new(1, 1);
    assert_eq!(a.acquire_clean_slots(job, 1, &|_| true).unwrap(), [card(2)]);
    assert_eq!(
        a.on_job_cleanup(job, GpuCleanupReason::SandboxExited)
            .slots_marked_dirty,
        1
    );
    until("released card clean again", || {
        a.clean_slot_count(&|_| true) == 1
    });
    assert_eq!(failure(&a, &card(1)), Some(reason));
    let uuids = [card(1), card(2), card(2)].map(|s| s.uuid.to_string());
    assert_eq!(f.calls(), uuids);

    drop(worker);
    drop(a);
    let (a, _worker) = f.open(&slots, "boot", BOUND);
    until("the next start scrubs the failed card", || {
        a.clean_slot_count(&|_| true) == 2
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
    assert!(
        a.acquire_clean_slots(JobId::new(1, 1), 1, &|_| true)
            .is_err()
    );
}

#[test]
fn cleanup_rescrubs_before_reassignment() {
    let f = Fixture::new();
    let (a, _worker) = f.open(&[card(1)], "boot", BOUND);
    until("initial clean mark", || a.clean_slot_count(&|_| true) == 1);
    let job = JobId::new(1, 1);
    assert_eq!(a.acquire_clean_slots(job, 1, &|_| true).unwrap(), [card(1)]);
    fs::write(f.0.join("block"), "").unwrap();
    assert_eq!(
        a.on_job_cleanup(job, GpuCleanupReason::SandboxExited)
            .slots_marked_dirty,
        1
    );
    assert!(
        a.acquire_clean_slots(JobId::new(1, 2), 1, &|_| true)
            .is_err(),
        "leased immediately after cleanup"
    );
    until("post-cleanup command entered", || f.calls().len() == 2);
    assert_eq!(a.slot_state(&card(1)), Some(GpuLeaseState::Scrubbing));
    fs::remove_file(f.0.join("block")).unwrap();
    until("released slot clean", || a.clean_slot_count(&|_| true) == 1);
}

#[test]
fn clean_card_can_be_leased_while_another_scrubs() {
    let f = Fixture::new();
    let (a, worker) = f.open(&[card(1)], "boot", BOUND);
    until("initial clean mark", || a.clean_slot_count(&|_| true) == 1);
    drop(worker);
    fs::remove_file(f.0.join("pid")).unwrap();
    fs::write(f.0.join("block"), "").unwrap();
    let (a, _worker) = f.open(&[card(1), card(2)], "boot", Duration::from_secs(30));
    f.pid();
    let (tx, rx) = mpsc::channel();
    thread::scope(|scope| {
        scope.spawn(|| {
            let _ = tx.send(a.acquire_clean_slots(JobId::new(1, 1), 1, &|_| true));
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
    until("first clean mark", || a.clean_slot_count(&|_| true) == 1);
    drop(worker);
    drop(a);
    let (a, worker) = f.open(&[card(1), card(2)], "boot", BOUND);
    until("new card clean", || a.clean_slot_count(&|_| true) == 2);
    assert_eq!(
        f.calls(),
        [card(1).uuid.to_string(), card(2).uuid.to_string()]
    );
    drop(worker);
    drop(a);
    fs::write(f.0.join("block"), "").unwrap();
    let (a, _worker) = f.open(&[card(1)], "new-boot", BOUND);
    until("new boot scrub", || f.calls().len() == 3);
    assert_eq!(a.clean_slot_count(&|_| true), 0);
    fs::remove_file(f.0.join("block")).unwrap();
    until("new boot clean mark", || a.clean_slot_count(&|_| true) == 1);
}

#[test]
fn mig_slice_stays_dirty_without_running_command() {
    let f = Fixture::new();
    let mig = GpuSlotKey::mig_slice(1, card(1).uuid, 1, 2);
    let (a, _worker) = f.open(&[mig], "boot", BOUND);
    until("MIG diagnostic", || {
        failure(&a, &mig).is_some_and(|m| m.contains("cannot scrub a MIG slice"))
    });
    assert_eq!(a.clean_slot_count(&|_| true), 0);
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
    assert_eq!(a.clean_slot_count(&|_| true), 0);
    drop(worker);
    fs::remove_file(f.0.join("scrub")).unwrap();
    let (a, _worker) = f.open(&[card(1)], "boot", BOUND);
    until("spawn error", || {
        failure(&a, &card(1))
            .is_some_and(|m| m.contains("No such file") && m.contains("exit status: 1"))
    });
    assert_eq!(a.clean_slot_count(&|_| true), 0);
}

#[test]
fn release_store_error_wakes_scrub_after_store_recovers() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let (a, _thread) = f.open(&slots, "boot", BOUND);
    until("both marks", || a.clean_slot_count(&|_| true) == 2);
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
        a.clean_slot_count(&|_| true) == 2
    });
    assert_eq!(report.slots_marked_dirty, 1);
    assert_eq!(
        a.acquire_clean_slots(job, 1, &|_| true).unwrap(),
        slots[..1]
    );
}

#[test]
fn acquisition_rollback_wakes_scrub() {
    let f = Fixture::new();
    let slots = [card(1), card(2)];
    let (a, _thread) = f.open(&slots, "boot", BOUND);
    until("both marks", || a.clean_slot_count(&|_| true) == 2);
    let mark = f.0.join("marks").join(slots[1].stable_filename());
    fs::remove_file(&mark).unwrap();
    fs::create_dir(&mark).unwrap();
    assert!(
        a.acquire_clean_slots(JobId::new(1, 1), 2, &|_| true)
            .is_err()
    );
    until("rolled back card rescrubbed", || {
        f.calls().len() == 3 && a.clean_slot_count(&|_| true) == 2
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
    assert_eq!(a.clean_slot_count(&|_| true), 0);
    assert!(a.acquire_clean_slots(job, 1, &|_| true).is_err());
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
    assert_eq!(a.clean_slot_count(&|_| true), 0);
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
        hook.acquire_clean_slots(job, 1, rvisor_protocol::GpuKind::ANY)
            .unwrap_err(),
        hook.on_job_assign(job, &[0]).unwrap_err(),
        hook.adopt_leased_slots(job, &[card(1)]).unwrap_err(),
    ] {
        assert!(
            err.contains("earlier GPU cleanup") && err.contains("has not finished"),
            "{err}"
        );
    }
    assert!(
        hook.acquire_clean_slots(JobId::new(1, 2), 2, rvisor_protocol::GpuKind::ANY)
            .is_ok()
    );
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
        .acquire_clean_slots(JobId::new(1, 1), 1, &|_| true)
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
    let changes = adapter.dirty_slots_since(None).0;
    assert!(adapter.reclaim_faulted_for_rescrub(&slot).is_err());
    rx.recv_timeout(BOUND).expect("missing reclaim wake");
    assert_ne!(adapter.dirty_slots_since(None).0, changes);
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
        assert!(
            adapter
                .acquire_clean_slots(JobId::new(1, 1), 1, &|_| true)
                .is_err()
        );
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

#[cfg(target_os = "linux")]
#[test]
fn timed_out_scrub_removes_its_tmpdir() {
    let f = Fixture::new();
    let recorded_tmpdir = f.0.join("recorded-tmpdir");
    write_script(
        &f.0.join("body"),
        &format!(
            "printf '%s' \"$TMPDIR\" > \"{}\"\n\
             printf 'leftover' > \"$TMPDIR/artifact.tmp\"\n\
             mkdir -p \"$TMPDIR/nested\" && printf 'x' > \"$TMPDIR/nested/file\"\n\
             exec sleep 60\n",
            recorded_tmpdir.display()
        ),
    );
    let slot = card(1);
    let (adapter, _scanner) = f.open(&[slot], "boot", Duration::from_millis(150));
    until("timed out scrub recorded", || {
        failure(&adapter, &slot)
            .as_deref()
            .is_some_and(|m| m.contains("timed out"))
    });
    let used_tmpdir = PathBuf::from(fs::read_to_string(&recorded_tmpdir).unwrap());
    assert!(
        used_tmpdir.starts_with(f.0.join("scrub-tmp")),
        "TMPDIR {} must live under worker temp_root",
        used_tmpdir.display()
    );
    assert!(
        !used_tmpdir.exists(),
        "timed-out scrub TMPDIR {} must be removed even after SIGKILL",
        used_tmpdir.display()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn command_scrubber_runs_with_configured_uid_gid_and_tmpdir() {
    let f = Fixture::new();
    let uid = current_process_uid();
    let gid = rustix::process::getgid().as_raw();
    let observed = f.0.join("observed");
    write_script(
        &f.0.join("body"),
        &format!(
            "printf '%s %s %s' \"$(id -u)\" \"$(id -g)\" \"$TMPDIR\" > \"{}\"\n\
             printf 'ok' > \"$TMPDIR/probe\"\n\
             echo \"scrub: clean card=$1 covered_mib=1\"\n",
            observed.display()
        ),
    );
    let stop = Arc::new(AtomicBool::new(false));
    let mut scrubber = CommandGpuScrubber {
        worker_binary: std::env::current_exe()
            .unwrap()
            .ancestors()
            .map(|dir| dir.join("rvisor-worker"))
            .find(|exe| exe.is_file())
            .expect("built worker bundle"),
        command: f.0.join("scrub"),
        timeout: COMMAND_TIMEOUT,
        stop,
        uid: Some(uid),
        gid: Some(gid),
        temp_root: f.0.join("scrub-tmp"),
    };
    let slot = card(2);
    scrubber
        .scrub(&slot)
        .expect("scrub with configured uid/gid");
    let raw = fs::read_to_string(&observed).unwrap();
    let mut parts = raw.split_whitespace();
    assert_eq!(parts.next().unwrap().parse::<u32>().unwrap(), uid);
    assert_eq!(parts.next().unwrap().parse::<u32>().unwrap(), gid);
    let tmpdir = PathBuf::from(parts.next().unwrap());
    assert!(tmpdir.starts_with(f.0.join("scrub-tmp")));
    assert!(
        !tmpdir.exists(),
        "per-scrub TMPDIR {} must be removed after clean exit",
        tmpdir.display()
    );
}
