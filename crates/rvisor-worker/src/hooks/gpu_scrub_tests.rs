#![forbid(unsafe_code)]

use super::*;
use rvisor_warden_gpu::scrub::DirtyReason;
use std::fs;
use std::sync::atomic::AtomicU64;

pub(super) const BOUND: Duration = Duration::from_secs(4);
pub(super) const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

pub(super) fn write_script(path: &Path, body: &str) {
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

pub(super) struct Fixture(pub(super) PathBuf);

impl Fixture {
    pub(super) fn new() -> Self {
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

    pub(super) fn open(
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

    pub(super) fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.0.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub(super) fn pid(&self) -> u32 {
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

pub(super) fn until(label: &str, mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < BOUND, "waiting for {label}");
        thread::sleep(Duration::from_millis(5));
    }
}

pub(super) fn card(minor: u8) -> GpuSlotKey {
    GpuSlotKey::whole_gpu(minor.into(), GpuUuid::from_bytes([minor; 16]))
}

pub(super) fn failure(adapter: &PersistedGpuScrubAdapter, slot: &GpuSlotKey) -> Option<String> {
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
