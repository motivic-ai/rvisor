#![forbid(unsafe_code)]

use super::*;
use rvisor_warden_gpu::scrub::DirtyReason;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::AtomicU64;

const BOUND: Duration = Duration::from_secs(4);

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
        fs::write(
            fixture.0.join("body"),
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
echo clean
"#,
        )
        .unwrap();
        let wrapper = fixture.0.join("scrub");
        fs::write(
            &wrapper,
            "#!/bin/sh\nexec /bin/sh \"${0%/*}/body\" \"$@\"\n",
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        fixture
    }

    fn open(
        &self,
        slots: &[GpuSlotKey],
        boot: &str,
        timeout: Duration,
    ) -> (Arc<PersistedGpuScrubAdapter>, ScrubThread) {
        let stop = Arc::new(AtomicBool::new(false));
        let command = CommandGpuScrubber {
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
        let worker = adapter.start_scrubbing(stop, HashSet::new()).unwrap();
        (adapter, worker)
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
    fs::write(f.0.join("body"), "echo signal-detail >&2\nkill -TERM $$\n").unwrap();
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
            .is_some_and(|m| m.contains("No such file") && m.contains("unavailable"))
    });
    assert_eq!(a.clean_slot_count(), 0);
}
