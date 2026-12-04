use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use rvisor_protocol::JobId;
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::scrub::{
    DirtyReason, GpuLeaseState, GpuSlotKey, MockGpuHealthChecker, MockGpuScrubber,
};
use rvisor_worker::{
    GpuBrokerCleaner, GpuBrokerConfig, GpuBrokerManager, GpuCleanupHook, GpuCleanupReason,
    PersistedGpuScrubAdapter,
};

use crate::harness::{
    BrokerCleanupGuard, MockCgroupFactory, MockCgroupOp, new_temp_dir, non_root_uid_gid,
    setup_mock_nvidia_sysfs, write_fake_broker_script,
};

#[test]
fn restart_orphan_reconciliation_cleans_orphans_and_preserves_reattached() {
    let tmp = new_temp_dir("rvisor-gpu-broker-orphan");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let (uid, gid) = non_root_uid_gid();

    let fake_broker = write_fake_broker_script(
        tmp.path(),
        "fake-orphan-broker.sh",
        "#!/bin/sh\necho READY\nexec sleep 30\n",
    );

    let state_dir = tmp.path().join("state");
    let cgroup_parent = tmp.path().join("cgroup");
    let mut cfg = GpuBrokerConfig::new(&cgroup_parent, &state_dir, &fake_broker, uid, gid);
    cfg.sysfs_root = sysfs;

    let factory1 = Arc::new(MockCgroupFactory::new());
    let mgr1 = Arc::new(GpuBrokerManager::with_cgroup_factory(cfg.clone(), factory1));
    let mut guard = BrokerCleanupGuard::new(Arc::clone(&mgr1));

    let keep_job = JobId::new(1, 100);
    let orphan_a = JobId::new(1, 101);
    let orphan_b = JobId::new(2, 200);
    guard.track(keep_job);
    guard.track(orphan_a);
    guard.track(orphan_b);

    let keep_handle = mgr1.prepare_and_spawn(keep_job, &[slot0]).unwrap();
    let orphan_a_handle = mgr1.prepare_and_spawn(orphan_a, &[slot0]).unwrap();
    let orphan_b_handle = mgr1.prepare_and_spawn(orphan_b, &[slot0]).unwrap();

    // Create dummy socket files to verify orphan reconciliation removes them.
    fs::write(&keep_handle.socket_path, b"sock").unwrap();
    fs::write(&orphan_a_handle.socket_path, b"sock").unwrap();
    fs::write(&orphan_b_handle.socket_path, b"sock").unwrap();

    // Simulate a worker restart with a fresh GpuBrokerManager on the same state_dir.
    let factory2 = Arc::new(MockCgroupFactory::new());
    let mgr2 = GpuBrokerManager::with_cgroup_factory(cfg, factory2.clone());

    let mut reattached = HashSet::new();
    reattached.insert(keep_job);

    assert_eq!(
        mgr2.reconcile_orphaned_brokers(&reattached).unwrap(),
        reattached
    );

    // Orphan records and sockets are gone; reattached job record and socket remain.
    assert!(mgr2.load_record(orphan_a).unwrap().is_none());
    assert!(mgr2.load_record(orphan_b).unwrap().is_none());
    assert!(!orphan_a_handle.socket_path.exists());
    assert!(!orphan_b_handle.socket_path.exists());

    assert!(mgr2.load_record(keep_job).unwrap().is_some());
    assert!(keep_handle.socket_path.exists());

    // Verify adopt -> kill -> remove occurred for both orphans and NOT for keep_job.
    let ops = factory2.ops();
    assert!(ops.contains(&MockCgroupOp::Adopt(orphan_a_handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Kill(orphan_a_handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Remove(orphan_a_handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Adopt(orphan_b_handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Kill(orphan_b_handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Remove(orphan_b_handle.cgroup_path.clone())));
    assert!(!ops.contains(&MockCgroupOp::Adopt(keep_handle.cgroup_path.clone())));
}

#[test]
fn persisted_gpu_scrub_adapter_survives_clean_restart_and_marks_unclean_crash_dirty() {
    let tmp = new_temp_dir("rvisor-gpu-scrub-persist");
    let mark_dir = tmp.path().join("clean-marks");
    let boot_id = "boot-uuid-1234";
    let slot0 = GpuSlotKey::whole_gpu(0, GpuUuid::from_bytes([0x11; 16]));
    let slot1 = GpuSlotKey::whole_gpu(1, GpuUuid::from_bytes([0x22; 16]));

    // 1. Fresh worker startup with no clean marks on disk -> both slots start Dirty.
    let adapter1 = PersistedGpuScrubAdapter::open(
        [slot0, slot1],
        boot_id,
        &mark_dir,
        Box::new(MockGpuScrubber::new()),
        Box::new(MockGpuHealthChecker::new()),
    )
    .expect("open persisted scrub adapter");

    assert_eq!(
        adapter1.slot_state(&slot0),
        Some(GpuLeaseState::Dirty {
            reason: DirtyReason::ColdStartNoCleanMark
        })
    );
    assert!(adapter1.assignable_slots().is_empty());

    // Cannot assign Dirty slot before scrubbing.
    let job1 = JobId::new(1, 1);
    assert!(adapter1.assign_slots(job1, &[slot0]).is_err());

    // 2. Scrub both slots -> both become Clean with clean marks persisted on disk.
    let scrubbed = adapter1.scrub_all_dirty();
    assert_eq!(scrubbed.len(), 2);
    assert!(adapter1.slot_state(&slot0).unwrap().is_clean());
    assert!(adapter1.slot_state(&slot1).unwrap().is_clean());

    // 3. Assign slot0 to job1 (durably removes slot0's clean mark BEFORE lease),
    //    leaving slot1 Clean on disk.
    adapter1
        .assign_slots(job1, &[slot0])
        .expect("assign clean slot0");
    assert!(matches!(
        adapter1.slot_state(&slot0),
        Some(GpuLeaseState::Assigned { job_id, .. }) if job_id == job1
    ));

    // 4. Simulate sudden worker crash/restart mid-workload on the SAME boot_id.
    drop(adapter1);
    let adapter2 = PersistedGpuScrubAdapter::open(
        [slot0, slot1],
        boot_id,
        &mark_dir,
        Box::new(MockGpuScrubber::new()),
        Box::new(MockGpuHealthChecker::new()),
    )
    .expect("reopen persisted scrub adapter");

    // slot0 had its clean mark removed before assignment -> MUST restart Dirty!
    assert_eq!(
        adapter2.slot_state(&slot0),
        Some(GpuLeaseState::Dirty {
            reason: DirtyReason::ColdStartNoCleanMark
        })
    );
    // slot1 was never assigned since scrub -> survives clean restart as Clean!
    assert!(adapter2.slot_state(&slot1).unwrap().is_clean());

    // Scrubbing slot0 brings it back to Clean so it can be re-leased.
    let after = adapter2.scrub_slot(&slot0).expect("scrub slot0");
    assert!(after.is_clean());
    adapter2
        .assign_slots(JobId::new(1, 2), &[slot0])
        .expect("re-lease scrubbed slot0");
}

#[test]
fn gpu_cleanup_hook_persisted_tears_down_confined_broker_and_marks_slot_dirty() {
    let tmp = new_temp_dir("rvisor-gpu-hook-e2e");
    let sysfs = tmp.path().join("sysfs");
    let (slot0, second) = setup_mock_nvidia_sysfs(&sysfs, false);
    let (uid, gid) = non_root_uid_gid();

    let fake_broker = write_fake_broker_script(
        tmp.path(),
        "fake-hook-broker.sh",
        "#!/bin/sh\necho READY\nexec sleep 30\n",
    );

    let factory = Arc::new(MockCgroupFactory::new());
    let mut cfg = GpuBrokerConfig::new(
        tmp.path().join("cgroup"),
        tmp.path().join("state"),
        &fake_broker,
        uid,
        gid,
    );
    cfg.sysfs_root = sysfs;

    let broker_mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(cfg, factory.clone()));
    let mut guard = BrokerCleanupGuard::new(Arc::clone(&broker_mgr));

    #[derive(Debug)]
    struct PauseAfterTeardown {
        manager: Arc<GpuBrokerManager>,
        done: mpsc::Sender<()>,
        resume: Mutex<mpsc::Receiver<()>>,
    }
    impl GpuBrokerCleaner for PauseAfterTeardown {
        fn cleanup_job_broker(&self, job: JobId) -> Result<bool, String> {
            let cleaned = self.manager.cleanup_job_broker(job)?;
            self.done.send(()).unwrap();
            self.resume
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
            Ok(cleaned)
        }
    }
    let (done, torn_down) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let (hook, scrub_adapter) = GpuCleanupHook::persisted(
        [slot0, second],
        "boot-hook-test",
        tmp.path().join("marks"),
        Box::new(MockGpuScrubber::new()),
        Box::new(MockGpuHealthChecker::new()),
        Some(Arc::new(PauseAfterTeardown {
            manager: broker_mgr.clone(),
            done,
            resume: Mutex::new(resume),
        })),
    )
    .expect("construct persisted GpuCleanupHook");

    // Scrub slot0 so it is Clean and assignable.
    scrub_adapter.scrub_slot(&slot0).unwrap();
    scrub_adapter.scrub_slot(&second).unwrap();

    let job = JobId::new(7, 77);
    guard.track(job);
    hook.on_job_assign(job, &[0]).unwrap();
    let handle = broker_mgr.prepare_and_spawn(job, &[slot0]).unwrap();
    hook.register_gpuio_broker(job, handle.socket_path.clone());

    // Job exit triggers both slot dirty transition AND confined broker cgroup teardown.
    let report = std::thread::scope(|scope| {
        let cleanup = scope.spawn(|| hook.on_job_cleanup(job, GpuCleanupReason::SandboxExited));
        torn_down.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(!handle.cgroup_path.exists());
        for err in [
            hook.acquire_clean_slots(job, 1, rvisor_protocol::GpuKind::ANY)
                .unwrap_err(),
            hook.on_job_assign(job, &[second.host_minor]).unwrap_err(),
            hook.adopt_leased_slots(job, &[second]).unwrap_err(),
        ] {
            assert!(
                err.contains("earlier GPU cleanup") && err.contains("has not finished"),
                "{err}"
            );
        }
        assert_eq!(scrub_adapter.assignable_slots(), [second]);
        release.send(()).unwrap();
        cleanup.join().unwrap()
    });
    assert_eq!(report.job_id, job);
    assert_eq!(report.slots_marked_dirty, 1);
    assert_eq!(report.brokers_detached, 1);
    assert!(scrub_adapter.slot_state(&slot0).unwrap().is_dirty());
    assert!(broker_mgr.load_record(job).unwrap().is_none());
    assert_eq!(scrub_adapter.assignable_slots(), [second]);
    assert_eq!(
        hook.acquire_clean_slots(job, 1, rvisor_protocol::GpuKind::ANY)
            .unwrap(),
        [second]
    );

    let ops = factory.ops();
    assert!(ops.contains(&MockCgroupOp::Adopt(handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Kill(handle.cgroup_path.clone())));
    assert!(ops.contains(&MockCgroupOp::Remove(handle.cgroup_path.clone())));
}

#[test]
fn gpu_scrub_recovery_accounts_for_cgroups_without_records_and_rejects_bad_records() {
    let tmp = new_temp_dir("gpu-recovery");
    let group = tmp.path().join("cg");
    let state = tmp.path().join("state");
    let cfg = GpuBrokerConfig::new(&group, &state, "/bin/false", 1, 1);
    let factory = Arc::new(MockCgroupFactory::new());
    let mgr = GpuBrokerManager::with_cgroup_factory(cfg, factory.clone());
    let live = JobId::new(1, 1);
    let kept = group.join("gpuio-1-1");
    let orphan = group.join("gpuio-2-3");
    let unrelated = group.join("unrelated");
    let jobs = HashSet::from([live, JobId::new(1, 9)]);
    assert!(mgr.reconcile_orphaned_brokers(&jobs).is_err());
    for path in [&kept, &orphan, &unrelated, &state] {
        fs::create_dir_all(path).unwrap();
    }
    assert_eq!(
        mgr.reconcile_orphaned_brokers(&jobs).unwrap(),
        HashSet::from([live])
    );
    assert!(kept.is_dir() && unrelated.is_dir());
    assert!(!orphan.exists());
    assert!(factory.ops().contains(&MockCgroupOp::Kill(orphan)));
    let record = state.join("broker-1-1.state");
    fs::write(&record, "invalid record").unwrap();
    assert_eq!(
        mgr.load_record(live).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(mgr.reconcile_orphaned_brokers(&jobs).is_err());
    fs::remove_file(&record).unwrap();
    fs::create_dir(&record).unwrap();
    assert!(mgr.reconcile_orphaned_brokers(&jobs).is_err());
    fs::remove_dir(record).unwrap();
    assert!(mgr.cleanup_job(live).unwrap());
    assert!(!kept.exists());
}

#[test]
fn gpu_scrub_record_read_failure_keeps_child_tracked() {
    let tmp = new_temp_dir("gpu-record-child");
    let sysfs = tmp.path().join("sysfs");
    let (slot, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let broker = write_fake_broker_script(
        tmp.path(),
        "broker",
        "#!/bin/sh\necho READY\nexec sleep 60\n",
    );
    let (uid, gid) = non_root_uid_gid();
    let state = tmp.path().join("state");
    let mut cfg = GpuBrokerConfig::new(tmp.path().join("cg"), &state, broker, uid, gid);
    cfg.sysfs_root = sysfs;
    let mgr = Arc::new(GpuBrokerManager::with_cgroup_factory(
        cfg,
        Arc::new(MockCgroupFactory::new()),
    ));
    let mut guard = BrokerCleanupGuard::new(mgr.clone());
    let job = JobId::new(1, 1);
    guard.track(job);
    let handle = mgr.prepare_and_spawn(job, &[slot]).unwrap();
    let record = state.join("broker-1-1.state");
    let backup = state.join("saved");
    fs::rename(&record, &backup).unwrap();
    fs::create_dir(&record).unwrap();
    let result = mgr.cleanup_job(job);
    fs::remove_dir(&record).unwrap();
    fs::rename(backup, &record).unwrap();
    assert!(result.is_err());
    assert!(mgr.cleanup_job(job).unwrap());
    assert!(!handle.cgroup_path.exists());
    #[cfg(target_os = "linux")]
    assert!(!Path::new(&format!("/proc/{}", handle.pid)).exists());
}

#[test]
fn gpu_scrub_ambiguous_cgroup_names_hold_recovery() {
    let tmp = new_temp_dir("gpu-group-names");
    let groups = tmp.path().join("groups");
    let broker = GpuBrokerManager::with_cgroup_factory(
        GpuBrokerConfig::new(&groups, tmp.path().join("records"), "/bin/false", 1, 1),
        Arc::new(MockCgroupFactory::new()),
    );
    let unrelated = groups.join("another-service");
    fs::create_dir_all(&unrelated).unwrap();
    for name in [b"gpuio-65536-1".as_slice(), b"gpuio-0-01", b"gpuio-0-\xff"] {
        let path = groups.join(OsStr::from_bytes(name));
        fs::create_dir(&path).unwrap();
        let err = broker
            .reconcile_orphaned_brokers(&HashSet::new())
            .unwrap_err();
        assert!(err.to_string().contains("invalid broker cgroup"), "{err}");
        fs::remove_dir(path).unwrap();
    }
    assert!(
        broker
            .reconcile_orphaned_brokers(&HashSet::new())
            .unwrap()
            .is_empty()
    );
    assert!(unrelated.is_dir());
}

#[cfg(target_os = "linux")]
#[test]
fn gpu_scrub_bad_record_does_not_prevent_orphan_teardown() {
    let tmp = new_temp_dir("gpu-mixed-orphans");
    let sysfs = tmp.path().join("sysfs");
    let (slot, _) = setup_mock_nvidia_sysfs(&sysfs, false);
    let script = write_fake_broker_script(
        tmp.path(),
        "broker",
        "#!/bin/sh\necho READY\nexec sleep 60\n",
    );
    let (uid, gid) = non_root_uid_gid();
    let state = tmp.path().join("state");
    let mut cfg = GpuBrokerConfig::new(tmp.path().join("groups"), &state, script, uid, gid);
    cfg.sysfs_root = sysfs;
    let broker = Arc::new(GpuBrokerManager::with_cgroup_factory(
        cfg,
        Arc::new(MockCgroupFactory::new()),
    ));
    let mut guard = BrokerCleanupGuard::new(broker.clone());
    let job = JobId::new(1, 2);
    guard.track(job);
    let handle = broker.prepare_and_spawn(job, &[slot]).unwrap();
    fs::write(state.join("broker-1-1.state"), "invalid").unwrap();
    assert!(broker.reconcile_orphaned_brokers(&HashSet::new()).is_err());
    assert!(!Path::new(&format!("/proc/{}", handle.pid)).exists());
    assert!(!handle.cgroup_path.exists());
    assert!(broker.load_record(job).unwrap().is_none());
}
