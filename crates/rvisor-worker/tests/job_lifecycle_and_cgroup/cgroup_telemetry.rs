use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;

use rvisor_protocol::{Attempt, JobId, JobRuntime, PlacementEpoch};
use rvisor_worker::{
    CgroupPolicy, CgroupTelemetrySample, CgroupV2Hook, JobLifecycleHook, JobSpawnContext, PsiLine,
    PsiMetrics, parse_psi_pressure, read_cgroup_telemetry,
};

use crate::harness::TempDir;

#[test]
fn parse_psi_pressure_valid_and_malformed_inputs() {
    let memory_raw = "\
some avg10=0.50 avg60=1.25 avg300=12.34 total=12345
full avg10=0.05 avg60=100.00 avg300=0.00 total=67890
";
    let mem = parse_psi_pressure(memory_raw).expect("valid memory.pressure");
    assert_eq!(
        mem,
        PsiMetrics {
            some: PsiLine {
                avg10_bps: 50,
                avg60_bps: 125,
                avg300_bps: 1234,
                total_us: 12_345,
            },
            full: Some(PsiLine {
                avg10_bps: 5,
                avg60_bps: 10_000,
                avg300_bps: 0,
                total_us: 67_890,
            }),
        }
    );

    let cpu_raw = "some avg10=2.5 avg60=0 avg300=0.00 total=999\n";
    let cpu = parse_psi_pressure(cpu_raw).expect("valid some-only cpu.pressure");
    assert_eq!(
        cpu,
        PsiMetrics {
            some: PsiLine {
                avg10_bps: 250,
                avg60_bps: 0,
                avg300_bps: 0,
                total_us: 999,
            },
            full: None,
        }
    );

    for bad in [
        "",
        "   \n",
        "full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        "bogus avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        "some avg10=0.00 avg60=0.00 total=0\n",
        "some avg10=-1.00 avg60=0.00 avg300=0.00 total=0\n",
        "some avg10=1.234 avg60=0.00 avg300=0.00 total=0\n",
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=nan\n",
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=1 extra=2\n",
        "some avg10=0.00 avg60=0.00 avg300=0.00 total=1\nsome avg10=0.00 avg60=0.00 avg300=0.00 total=2\n",
    ] {
        let err = parse_psi_pressure(bad).expect_err(&format!("must reject `{bad:?}`"));
        assert_eq!(err.kind(), ErrorKind::InvalidData);
    }
}

#[test]
fn read_cgroup_telemetry_and_hook_sample_telemetry() {
    let tmp = TempDir::new("rvisor-cgroup-telemetry");
    let root = tmp.0.join("cg-root");
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("cgroup.controllers"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.subtree_control"), "cpu memory pids\n").unwrap();
    fs::write(root.join("cgroup.procs"), "").unwrap();

    let hook = CgroupV2Hook::open(
        &root,
        CgroupPolicy::default().with_nested_warden_guest(true),
    )
    .expect("open nested hook");
    let job_id = JobId::new(8, 88);
    let epoch = PlacementEpoch(3);
    assert!(hook.sample_telemetry(job_id, 1, epoch).is_none());

    hook.after_spawn(&JobSpawnContext {
        job_id,
        tenant_id: 7,
        attempt: Attempt(1),
        epoch,
        pid: 77777,
        uid: 1000,
        cpu_millis: 1000,
        memory_mib: 128,
        runtime: JobRuntime::Rvisor,
        is_prestarted_pool: false,
    })
    .expect("after_spawn");

    let guest_dir = hook
        .guest_cgroup_path(job_id, 1, epoch)
        .expect("guest cgroup path");
    fs::write(guest_dir.join("memory.current"), "41943040\n").unwrap();
    fs::write(guest_dir.join("memory.peak"), "67108864\n").unwrap();
    fs::write(
        guest_dir.join("cpu.stat"),
        "usage_usec 2500000\nuser_usec 2000000\nsystem_usec 500000\n",
    )
    .unwrap();
    fs::write(
        guest_dir.join("memory.pressure"),
        "some avg10=0.50 avg60=1.25 avg300=0.00 total=12345\n\
         full avg10=0.10 avg60=0.20 avg300=0.00 total=678\n",
    )
    .unwrap();
    fs::write(
        guest_dir.join("cpu.pressure"),
        "some avg10=3.45 avg60=1.00 avg300=0.25 total=98765\n",
    )
    .unwrap();

    let expected = CgroupTelemetrySample {
        current_memory_bytes: Some(41_943_040),
        lifetime_peak_bytes: Some(67_108_864),
        cpu_usage_usec: Some(2_500_000),
        memory_psi: Some(PsiMetrics {
            some: PsiLine {
                avg10_bps: 50,
                avg60_bps: 125,
                avg300_bps: 0,
                total_us: 12_345,
            },
            full: Some(PsiLine {
                avg10_bps: 10,
                avg60_bps: 20,
                avg300_bps: 0,
                total_us: 678,
            }),
        }),
        cpu_psi: Some(PsiMetrics {
            some: PsiLine {
                avg10_bps: 345,
                avg60_bps: 100,
                avg300_bps: 25,
                total_us: 98_765,
            },
            full: None,
        }),
    };

    // Path-based read_cgroup_telemetry reads lifetime_peak_bytes and never writes to memory.peak.
    let sample = hook
        .sample_telemetry(job_id, 1, epoch)
        .expect("tracked job")
        .expect("read telemetry");
    assert_eq!(sample, expected);
    assert_eq!(
        fs::read_to_string(guest_dir.join("memory.peak")).unwrap(),
        "67108864\n"
    );

    // Read-only memory.peak is readable via path-based telemetry.
    let ro_dir = tmp.0.join("ro-peak-cg");
    fs::create_dir_all(&ro_dir).unwrap();
    let ro_peak = ro_dir.join("memory.peak");
    fs::write(&ro_peak, "8388608\n").unwrap();
    let mut perms = fs::metadata(&ro_peak).unwrap().permissions();
    perms.set_mode(0o444);
    fs::set_permissions(&ro_peak, perms).unwrap();

    let ro_sample = read_cgroup_telemetry(&ro_dir).expect("read with read-only peak");
    assert_eq!(ro_sample.current_memory_bytes, None);
    assert_eq!(ro_sample.lifetime_peak_bytes, Some(8_388_608));
    assert_eq!(ro_sample.cpu_usage_usec, None);
    assert_eq!(ro_sample.memory_psi, None);
    assert_eq!(ro_sample.cpu_psi, None);

    // Restore permissions so TempDir Drop cleans up cleanly.
    let mut perms = fs::metadata(&ro_peak).unwrap().permissions();
    perms.set_mode(0o644);
    fs::set_permissions(&ro_peak, perms).unwrap();
}

/// Child helper for `live_linux_cgroup_v2_memory_peak_interval_reset_per_fd`.
#[test]
fn cgroup_memory_peak_alloc_helper() {
    if std::env::var_os("RVISOR_TEST_CGROUP_MEM_ALLOC").is_none() {
        return;
    }
    let mut go = [0u8; 1];
    if io::stdin().read_exact(&mut go).is_err() {
        return;
    }

    // Allocate, dirty every page, and free 100 MiB (glibc mmaps large Vecs and
    // unmaps them immediately on drop).
    let mut buf = vec![0u8; 100 * 1024 * 1024];
    for idx in (0..buf.len()).step_by(4096) {
        buf[idx] = 1;
    }
    std::hint::black_box(&buf);
    drop(buf);

    let mut out = io::stdout();
    let _ = out.write_all(b"RVISOR_ALLOC_DONE\n");
    let _ = out.flush();

    let mut done = [0u8; 1];
    let _ = io::stdin().read(&mut done);
}

#[test]
fn live_linux_cgroup_v2_memory_peak_interval_reset_per_fd() {
    #[cfg(not(target_os = "linux"))]
    {
        eprintln!("SKIP: live Linux cgroup v2 memory.peak interval test requires Linux");
        return;
    }

    #[cfg(target_os = "linux")]
    {
        use std::io::{BufRead, BufReader};
        use std::path::PathBuf;
        use std::process::{Command, Stdio};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        use rvisor_worker::{CgroupSeriesFds, detect_delegated_cgroup_root};

        let root_candidate = std::env::var_os("RVISOR_TEST_CGROUP_ROOT")
            .map(PathBuf::from)
            .or_else(detect_delegated_cgroup_root);

        let Some(delegated_root) = root_candidate else {
            eprintln!(
                "SKIP: no writable delegated cgroup v2 subtree available on this host \
                 (set RVISOR_TEST_CGROUP_ROOT or run inside a delegated scope to run live cgroup v2 test)"
            );
            return;
        };

        let policy = CgroupPolicy {
            kill_drain_timeout: Duration::from_secs(2),
            ..CgroupPolicy::default()
        };
        let hook = match CgroupV2Hook::open(&delegated_root, policy) {
            Ok(h) if h.controllers().memory => h,
            Ok(_) => {
                eprintln!(
                    "SKIP: delegated cgroup `{}` does not have `memory` enabled in subtree_control",
                    delegated_root.display()
                );
                return;
            }
            Err(err) => {
                eprintln!(
                    "SKIP: delegated cgroup `{}` is not usable: {err}",
                    delegated_root.display()
                );
                return;
            }
        };

        static LIVE_PEAK_SEQ: AtomicUsize = AtomicUsize::new(1);
        let seq = LIVE_PEAK_SEQ.fetch_add(1, Ordering::Relaxed) as u64;
        let job_id = JobId::new(12, seq);
        let epoch = PlacementEpoch(1);

        struct LiveGuard {
            child: Option<std::process::Child>,
            hook: Arc<CgroupV2Hook>,
            job_id: JobId,
            attempt: u32,
            epoch: PlacementEpoch,
        }
        impl Drop for LiveGuard {
            fn drop(&mut self) {
                if let Some(mut c) = self.child.take() {
                    let _ = c.kill();
                    let _ = c.wait();
                }
                self.hook
                    .on_exit_committed(self.job_id, self.attempt, self.epoch);
            }
        }

        let hook = Arc::new(hook);
        let exe = std::env::current_exe().expect("current_exe");
        let mut child = Command::new(&exe)
            .args([
                "--exact",
                "cgroup_telemetry::cgroup_memory_peak_alloc_helper",
                "--nocapture",
            ])
            .env("RVISOR_TEST_CGROUP_MEM_ALLOC", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn memory-peak alloc helper");
        let pid = child.id();
        let mut child_stdin = child.stdin.take().expect("child stdin");
        let child_stdout = child.stdout.take().expect("child stdout");
        let mut guard = LiveGuard {
            child: Some(child),
            hook: Arc::clone(&hook),
            job_id,
            attempt: 1,
            epoch,
        };

        hook.after_spawn(&JobSpawnContext {
            job_id,
            tenant_id: 1,
            attempt: Attempt(1),
            epoch,
            pid,
            uid: 0,
            cpu_millis: 1000,
            memory_mib: 512,
            runtime: JobRuntime::Rvisor,
            is_prestarted_pool: false,
        })
        .expect("move helper child into live cgroup v2");

        let job_dir = hook.job_dir_for(job_id, 1, epoch).expect("tracked job dir");
        let Some(fds) = CgroupSeriesFds::open(&job_dir) else {
            eprintln!(
                "SKIP: `{}` missing memory.current or cpu.stat (memory/cpu controllers unavailable)",
                job_dir.display()
            );
            return;
        };
        if !fds.has_exact_peak() {
            eprintln!(
                "SKIP: `{}/memory.peak` could not be opened read-write (kernel older than 6.12 or missing)",
                job_dir.display()
            );
            return;
        }

        // Tell child to allocate, touch, and free 100 MiB, then wait for completion.
        child_stdin.write_all(b"g").expect("signal child");
        child_stdin.flush().expect("flush child stdin");
        let mut reader = BufReader::new(child_stdout);
        let mut line = String::new();
        let mut saw_done = false;
        loop {
            line.clear();
            let n = reader.read_line(&mut line).expect("read child stdout");
            if n == 0 {
                break;
            }
            if line.trim() == "RVISOR_ALLOC_DONE" {
                saw_done = true;
                break;
            }
        }
        assert!(
            saw_done,
            "helper child exited without printing RVISOR_ALLOC_DONE"
        );

        // Sample 1: reads interval peak (> 90 MiB) and resets the per-FD watermark.
        let s1 = fds.sample(true);
        // Sample 2: reads reset watermark through the same FD (far below 90 MiB).
        let s2 = fds.sample(true);
        // Fresh open still reads the cgroup's lifetime peak (> 90 MiB).
        let fresh = read_cgroup_telemetry(&job_dir).expect("fresh read_cgroup_telemetry");

        let peak1 = s1.interval_peak_bytes.expect("sample1 interval peak");
        let peak2 = s2.interval_peak_bytes.expect("sample2 interval peak");
        let lifetime = fresh.lifetime_peak_bytes.expect("fresh lifetime peak");
        eprintln!(
            "live cgroup memory.peak interval test: sample1={} B ({:.1} MiB), \
             sample2={} B ({:.1} MiB), lifetime={} B ({:.1} MiB), cur2={:?}",
            peak1,
            peak1 as f64 / (1024.0 * 1024.0),
            peak2,
            peak2 as f64 / (1024.0 * 1024.0),
            lifetime,
            lifetime as f64 / (1024.0 * 1024.0),
            s2.current_memory_bytes,
        );

        assert!(
            peak1 > 90 * 1024 * 1024,
            "first interval peak must exceed 90 MiB after 100 MiB alloc+free, got {peak1}"
        );
        assert!(
            peak2 < 30 * 1024 * 1024,
            "second interval peak after per-FD reset must be far below 90 MiB, got {peak2}"
        );
        assert!(
            lifetime > 90 * 1024 * 1024,
            "fresh open must still report lifetime peak > 90 MiB, got {lifetime}"
        );

        drop(fds);
        drop(child_stdin);
        if let Some(mut c) = guard.child.take() {
            let _ = c.wait();
        }
        hook.on_exit_committed(job_id, 1, epoch);
        assert!(
            !job_dir.exists(),
            "live cgroup v2 directory `{}` must be removed after teardown",
            job_dir.display()
        );
    }
}
