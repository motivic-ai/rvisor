use std::fs;
use std::io::{self, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{AdmitDecision, JobId, LeaderTerm, LeaseTerm, SpawnBatch, WorkerMessage};
use rvisor_worker::{GpuBrokerConfig, GpuBrokerManager, WorkerConfig};

use crate::harness::{
    MockCgroupFactory, TempDir, accept_and_join, accept_and_join_until, make_spawn_item,
    non_root_uid_gid, recv_worker_msg, send_worker_msg, setup_synthetic_nvidia_sysfs, wait_until,
    write_executable_script, write_file,
};

/// A worker over the fake inventory under `root/sysfs` that scrubs with `command`.
fn scrub_worker_config(root: &Path, addr: &str, command: &Path, timeout_ms: &str) -> WorkerConfig {
    fs::create_dir_all(root.join("cg")).unwrap();
    let (uid, gid) = non_root_uid_gid();
    let mut broker = GpuBrokerConfig::new(
        root.join("cg"),
        root.join("brokers"),
        root.join("unused"),
        uid,
        gid,
    );
    broker.sysfs_root = root.join("sysfs");
    let rvisor_worker::CliAction::RunWorker(mut cfg) = rvisor_worker::parse_args(
        "rvisor-worker",
        [
            "--control-plane",
            addr,
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            root.join("blobs").to_str().unwrap(),
            "--journal-dir",
            root.join("journal").to_str().unwrap(),
            "--gpu-broker-cgroup-parent",
            root.join("cg").to_str().unwrap(),
            "--gpu-broker-uid",
            "1",
            "--gpu-broker-gid",
            "1",
            "--gpu-scrub-command",
            command.to_str().unwrap(),
            "--gpu-scrub-timeout-ms",
            timeout_ms,
        ],
    )
    .unwrap() else {
        panic!("worker config")
    };
    cfg.gpu_broker_manager = Some(Arc::new(GpuBrokerManager::new(broker)));
    cfg
}

fn run_scrub_worker(cfg: WorkerConfig) -> io::Result<()> {
    rvisor_worker::worker::run_with_worker_binary(cfg, env!("CARGO_BIN_EXE_rvisor-worker").into())
}

#[test]
fn gpu_scrub_runs_again_at_every_worker_start() {
    check_scrub_restart(
        "linux_scrub::gpu_scrub_runs_again_at_every_worker_start",
        true,
    );
}

#[test]
fn gpu_scrub_restart_without_command_refuses_old_mark() {
    check_scrub_restart(
        "linux_scrub::gpu_scrub_restart_without_command_refuses_old_mark",
        false,
    );
}

fn check_scrub_restart(test: &str, second_command: bool) {
    if run_in_isolated_process(test) {
        return;
    }
    let dir = TempDir::new("gpu-restart");
    let root = dir.path();
    let (card, _) = setup_synthetic_nvidia_sysfs(&root.join("sysfs"));
    fs::create_dir(root.join("blobs")).unwrap();
    let calls = root.join("calls");
    let command = write_executable_script(
        root,
        "scrub",
        &format!(
            "#!/bin/sh\necho \"$1\" >> \"{}\"\necho \"scrub: clean card=$1 stub\"\n",
            calls.display()
        ),
    );
    let scrubs = || {
        fs::read_to_string(&calls)
            .unwrap_or_default()
            .lines()
            .filter(|line| *line == card.uuid.to_string())
            .count()
    };
    // The first start must end with the card marked clean, or the second scrub shows nothing.
    let mark = root
        .join("journal/gpu-clean-marks")
        .join(card.stable_filename());
    for start in 1..=2 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let mut cfg = scrub_worker_config(root, &addr, &command, "10000");
        let enabled = start == 1 || second_command;
        if !enabled {
            cfg.gpu_scrub_command = None;
        }
        thread::scope(|scope| {
            let worker = scope.spawn(|| run_scrub_worker(cfg));
            let mut cp = accept_and_join(&listener);
            let scrubbed = if enabled {
                wait_until(Duration::from_secs(10), || {
                    scrubs() == start && mark.exists()
                })
            } else {
                assert_refused(&mut cp);
                scrubs() == 1 && !mark.exists()
            };
            drop(cp);
            worker.join().unwrap().unwrap();
            assert!(scrubbed, "start {start}: {} scrubs of the card", scrubs());
        });
    }
}

#[test]
fn gpu_scrub_dirty_worker_refuses_at_admission() {
    for body in ["exit 9", "exec sleep 60"] {
        let dir = TempDir::new("gpu-refusal");
        let root = dir.path();
        setup_synthetic_nvidia_sysfs(&root.join("sysfs"));
        fs::create_dir(root.join("blobs")).unwrap();
        let command = write_executable_script(
            root,
            "scrub",
            &format!(
                "#!/bin/sh\necho $$ > \"{}\"\n{body}\n",
                root.join("pid").display()
            ),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let cfg = scrub_worker_config(root, &addr, &command, "250");
        thread::scope(|scope| {
            let worker = scope.spawn(|| run_scrub_worker(cfg));
            let mut cp = accept_and_join(&listener);
            assert!(
                wait_until(Duration::from_secs(4), || {
                    fs::read_to_string(root.join("pid"))
                        .ok()
                        .and_then(|s| s.trim().parse::<u32>().ok())
                        .is_some_and(|pid| !Path::new(&format!("/proc/{pid}")).exists())
                }),
                "scrub child must have been reaped"
            );
            let item = make_spawn_item(JobId::new(1, 1), 1, 1);
            send_worker_msg(
                &mut cp,
                &WorkerMessage::SpawnBatch(SpawnBatch {
                    leader_term: LeaderTerm(1),
                    lease_term: LeaseTerm(1),
                    items: vec![item],
                }),
                10,
            );
            let (_, reply) = recv_worker_msg(&mut cp);
            assert!(
                matches!(reply, WorkerMessage::SpawnAdmitReply(r) if r.decision == AdmitDecision::Refused(rvisor_protocol::RefusalReason::NoCapacity)),
                "{reply:?}"
            );
            drop(cp);
            worker.join().unwrap().unwrap();
        });
    }
}

struct ChildGuard(std::process::Child);

impl ChildGuard {
    fn reap(&mut self) -> std::process::ExitStatus {
        self.reap_until(Instant::now() + Duration::from_secs(4))
    }

    fn reap_until(&mut self, deadline: Instant) -> std::process::ExitStatus {
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "child did not exit");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        self.reap();
    }
}

fn send_gpu_spawn(cp: &mut TcpStream) {
    send_worker_msg(
        cp,
        &WorkerMessage::SpawnBatch(SpawnBatch {
            leader_term: LeaderTerm(1),
            lease_term: LeaseTerm(1),
            items: vec![make_spawn_item(JobId::new(3, 2), 1, 1)],
        }),
        10,
    );
}

fn assert_refused(cp: &mut TcpStream) {
    send_gpu_spawn(cp);
    let (_, reply) = recv_worker_msg(cp);
    assert!(
        matches!(reply, WorkerMessage::SpawnAdmitReply(ref r) if r.decision == AdmitDecision::Refused(rvisor_protocol::RefusalReason::NoCapacity)),
        "{reply:?}"
    );
}

#[test]
fn gpu_scrub_disconnect_while_reading_the_driver_report() {
    use rustix::fs::{CWD, Mode, OFlags, mkfifoat, open};

    let deadline = Instant::now() + Duration::from_secs(60);
    let dir = TempDir::new("gpu-report");
    let root = dir.path();
    let sysfs = root.join("sysfs");
    setup_synthetic_nvidia_sysfs(&sysfs);
    fs::create_dir(root.join("blobs")).unwrap();
    let version = sysfs.join("proc/driver/nvidia/version");
    let contents = fs::read(&version).unwrap();
    fs::remove_file(&version).unwrap();
    let fifo = || mkfifoat(CWD, &version, Mode::RUSR | Mode::WUSR).unwrap();
    let writer = || {
        loop {
            match open(&version, OFlags::WRONLY | OFlags::NONBLOCK, Mode::empty()) {
                Ok(fd) => return fs::File::from(fd),
                Err(rustix::io::Errno::NXIO) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("waiting for inventory reader: {e}"),
            }
        }
    };

    fifo();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut worker = spawn_scrub_worker(root, &listener);
    // Replace the FIFO before letting the startup inventory probe finish so the scrub thread's
    // driver report blocks on the second FIFO across join, spawn refusal, renewal, and disconnect.
    let mut startup = writer();
    fs::remove_file(&version).unwrap();
    fifo();
    startup.write_all(&contents).unwrap();
    drop(startup);
    let mut cp = accept_and_join_until(&listener, deadline, 70_000);
    let report = writer();

    send_gpu_spawn(&mut cp);
    let (mut refused, mut renewed) = (false, false);
    while !refused || !renewed {
        cp.set_read_timeout(Some(deadline.saturating_duration_since(Instant::now())))
            .unwrap();
        match recv_worker_msg(&mut cp).1 {
            WorkerMessage::SpawnAdmitReply(r) => {
                assert_eq!(
                    r.decision,
                    AdmitDecision::Refused(rvisor_protocol::RefusalReason::NoCapacity)
                );
                refused = true;
            }
            WorkerMessage::LeaseRenewRequest(_) => renewed = true,
            WorkerMessage::TelemetryBatch(_) => {}
            other => panic!("unexpected worker frame {other:?}"),
        }
    }
    drop(cp);
    assert!(worker.reap_until(deadline).success());
    drop(report);
}

#[test]
fn gpu_scrub_pre_spawn_record_holds_after_parent_changes() {
    let dir = TempDir::new("gpu-pending");
    let root = dir.path();
    let (card, _) = setup_synthetic_nvidia_sysfs(&root.join("sysfs"));
    fs::create_dir(root.join("blobs")).unwrap();
    write_executable_script(root, "scrub", "#!/bin/sh\necho \"scrub: clean card=$1\"\n");
    let job = JobId::new(1, 17);
    let old = root.join("old/gpuio-1-17");
    fs::create_dir_all(&old).unwrap();
    let mut stand_in = ChildGuard(
        Command::new("sleep")
            .arg("120")
            .current_dir(&old)
            .spawn()
            .unwrap(),
    );
    fs::write(old.join("cgroup.procs"), stand_in.0.id().to_string()).unwrap();
    fs::write(old.join("cgroup.kill"), "").unwrap();
    let (uid, gid) = non_root_uid_gid();
    let mut cfg = GpuBrokerConfig::new(
        root.join("old"),
        root.join("brokers"),
        "/bin/false",
        uid,
        gid,
    );
    cfg.sysfs_root = root.join("sysfs");
    let manager = GpuBrokerManager::with_cgroup_factory(
        cfg,
        Arc::new(MockCgroupFactory {
            crash_before_spawn: true,
            ..Default::default()
        }),
    );
    let crash = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        manager.prepare_and_spawn(job, &[card])
    }));
    assert!(crash.is_err());
    let pending = manager.load_record(job).unwrap().expect("pre-spawn record");
    assert_eq!(pending.pid, None);
    assert_eq!(pending.cgroup_path, old);
    drop(manager);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut worker = spawn_scrub_worker(root, &listener);
    let mut cp = accept_and_join(&listener);
    assert_refused(&mut cp);
    drop(cp);
    assert!(worker.reap().success());
    assert_eq!(fs::read_to_string(old.join("cgroup.kill")).unwrap(), "1");
    assert!(stand_in.0.try_wait().unwrap().is_none());
    assert!(root.join("brokers/broker-1-17.state").is_file());
    assert!(
        !root
            .join("journal/gpu-clean-marks")
            .join(card.stable_filename())
            .exists()
    );
}

#[test]
fn gpu_scrub_failed_orphan_teardown_holds_two_restarts() {
    let dir = TempDir::new("gpu-orphan");
    let root = dir.path();
    setup_synthetic_nvidia_sysfs(&root.join("sysfs"));
    fs::create_dir(root.join("blobs")).unwrap();
    write_executable_script(
        root,
        "scrub",
        &format!("#!/bin/sh\ntouch '{}'\n", root.join("ran").display()),
    );
    let mut broker = ChildGuard(Command::new("sleep").arg("120").spawn().unwrap());
    let job = JobId::new(1, 17);
    let cgroup = root.join("cg/gpuio-1-17");
    fs::create_dir_all(&cgroup).unwrap();
    // On a normal filesystem this file prevents rmdir. The stand-in keeps its access.
    fs::write(cgroup.join("cgroup.kill"), "").unwrap();
    let record = root.join("brokers/broker-1-17.state");
    let socket = root.join("brokers/gpuio-1-17.sock");
    write_file(
        &record,
        &format!(
            "rvisor-gpu-broker-v1\njob_id={job}\npid={}\ncgroup_path={}\nsocket_path={}\n",
            broker.0.id(),
            cgroup.display(),
            socket.display()
        ),
    );
    for _ in 0..2 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut worker = spawn_scrub_worker(root, &listener);
        let mut cp = accept_and_join(&listener);
        assert_refused(&mut cp);
        drop(cp);
        assert!(worker.reap().success());
        assert_eq!(fs::read_to_string(cgroup.join("cgroup.kill")).unwrap(), "1");
        assert!(record.is_file(), "failed teardown lost its record");
        assert!(broker.0.try_wait().unwrap().is_none());
        assert!(!root.join("ran").exists());
    }
}

#[test]
fn gpu_scrub_unreadable_inventory_has_no_capacity_without_command() {
    let dir = TempDir::new("gpu-unknown");
    let root = dir.path();
    let sysfs = root.join("sysfs");
    let (slot, _) = setup_synthetic_nvidia_sysfs(&sysfs);
    fs::remove_dir_all(sysfs.join("proc/driver/nvidia/gpus/0000:02:00.0")).unwrap();
    let info = sysfs.join("proc/driver/nvidia/gpus/0000:01:00.0/information");
    let text = fs::read_to_string(&info)
        .unwrap()
        .replace(&slot.uuid.to_string(), "unreadable");
    fs::write(info, text).unwrap();
    fs::create_dir(root.join("blobs")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut cfg = scrub_worker_config(
        root,
        &listener.local_addr().unwrap().to_string(),
        Path::new("unused"),
        "10000",
    );
    cfg.gpu_scrub_command = None;
    thread::scope(|scope| {
        let worker = scope.spawn(|| run_scrub_worker(cfg).unwrap());
        let mut cp = accept_and_join(&listener);
        assert_refused(&mut cp);
        drop(cp);
        worker.join().unwrap();
    });
}

/// Run the worker in a child so the test can kill it through its own handle.
#[test]
fn gpu_scrub_worker_child() {
    let Some(root) = std::env::var_os("SCRUB_TEST_WORKER_ROOT") else {
        return;
    };
    let root = Path::new(&root);
    let cfg = scrub_worker_config(
        root,
        &std::env::var("SCRUB_TEST_ADDR").unwrap(),
        &root.join("scrub"),
        "60000",
    );
    run_scrub_worker(cfg).unwrap();
}

fn spawn_scrub_worker(root: &Path, listener: &TcpListener) -> ChildGuard {
    ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "linux_scrub::gpu_scrub_worker_child",
                "--nocapture",
            ])
            .env("SCRUB_TEST_WORKER_ROOT", root)
            .env(
                "SCRUB_TEST_ADDR",
                listener.local_addr().unwrap().to_string(),
            )
            .spawn()
            .unwrap(),
    )
}

fn run_in_isolated_process(test: &str) -> bool {
    if std::env::var_os("SCRUB_TEST_ISOLATED").is_none() {
        let mut helper = ChildGuard(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env("SCRUB_TEST_ISOLATED", "1")
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = helper.0.try_wait().unwrap() {
                assert!(status.success());
                return true;
            }
            assert!(Instant::now() < deadline, "isolated test did not exit");
            thread::sleep(Duration::from_millis(10));
        }
    }

    false
}

fn check_scrub_lifetime(test: &str, kill_worker: bool) {
    use rustix::process::{Pid, Signal, WaitOptions, kill_process, set_child_subreaper, waitpid};
    if run_in_isolated_process(test) {
        return;
    }

    set_child_subreaper(Some(Pid::INIT)).unwrap();
    struct Adopted(Pid);
    impl Drop for Adopted {
        fn drop(&mut self) {
            if let Ok(None) = waitpid(Some(self.0), WaitOptions::NOHANG) {
                let _ = kill_process(self.0, Signal::KILL);
                assert!(wait_until(Duration::from_secs(4), || waitpid(
                    Some(self.0),
                    WaitOptions::NOHANG
                )
                .unwrap()
                .is_some()));
            }
        }
    }

    let dir = TempDir::new("gpu-lifetime");
    let root = dir.path();
    let (card, _) = setup_synthetic_nvidia_sysfs(&root.join("sysfs"));
    fs::create_dir(root.join("blobs")).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let body = if kill_worker {
        "echo $$ > pid; exec sleep 60"
    } else {
        "exec 3>held; flock -x 3 || exit 1; sleep 60 & echo $! > pid; echo \"scrub: clean card=$1 stub\"; exit 0"
    };
    write_executable_script(
        root,
        "scrub",
        &format!("#!/bin/sh\ncd '{}' || exit 1\n{body}\n", root.display()),
    );
    let mut worker = spawn_scrub_worker(root, &listener);
    let cp = accept_and_join(&listener);
    let pid = || {
        fs::read_to_string(root.join("pid"))
            .ok()?
            .trim()
            .parse()
            .ok()
            .and_then(Pid::from_raw)
    };
    assert!(wait_until(Duration::from_secs(4), || pid().is_some()));
    let adopted = Adopted(pid().unwrap());
    if kill_worker {
        worker.0.kill().unwrap();
        worker.reap();
    } else {
        let mark = root
            .join("journal/gpu-clean-marks")
            .join(card.stable_filename());
        assert!(wait_until(Duration::from_secs(4), || mark.exists()));
        let held = fs::File::open(root.join("held")).unwrap();
        held.try_lock()
            .expect("slot marked clean with descendant holding file");
    }
    assert!(
        wait_until(Duration::from_secs(4), || waitpid(
            Some(adopted.0),
            WaitOptions::NOHANG
        )
        .is_ok_and(|status| status.is_some())),
        "scrub process survived"
    );
    drop(cp);
    if !kill_worker {
        assert!(worker.reap().success());
    }
}

#[test]
fn gpu_scrub_worker_death_kills_command() {
    check_scrub_lifetime("linux_scrub::gpu_scrub_worker_death_kills_command", true);
}

#[test]
fn gpu_scrub_clean_exit_kills_descendant_before_mark() {
    check_scrub_lifetime(
        "linux_scrub::gpu_scrub_clean_exit_kills_descendant_before_mark",
        false,
    );
}
