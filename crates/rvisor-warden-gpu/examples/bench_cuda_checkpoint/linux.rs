use std::path::PathBuf;
use std::process;
use std::time::{Duration, Instant};

use rvisor_warden_gpu::cuda_checkpoint::{
    CuCheckpointState, CudaCheckpointCliDriver, DEFAULT_CUDA_CHECKPOINT_BIN,
    LibcudaCheckpointDriver,
};
use rvisor_warden_gpu::snapshot::{
    CheckpointStorageMode, CudaCheckpointDriver, CudaDriverError, DeviceMappingFault,
    DeviceRemapping, SandboxProcessControl, SnapshotError, TaskInfo,
};

#[derive(Clone, Debug, Eq, PartialEq)]
struct CliConfig {
    pid: Option<u32>,
    cycles: usize,
    timeout_ms: u32,
    cli_path: PathBuf,
    self_test: bool,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            pid: None,
            cycles: 3,
            timeout_ms: 5_000,
            cli_path: PathBuf::from(DEFAULT_CUDA_CHECKPOINT_BIN),
            self_test: false,
        }
    }
}

fn parse_args<I, S>(args: I) -> Result<CliConfig, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut cfg = CliConfig::default();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_ref() {
            "--pid" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--pid requires a positive integer".to_owned())?;
                let pid: u32 = val
                    .as_ref()
                    .parse()
                    .map_err(|e| format!("invalid --pid `{}`: {e}", val.as_ref()))?;
                if pid == 0 {
                    return Err("--pid must be > 0".to_owned());
                }
                cfg.pid = Some(pid);
            }
            "--cycles" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--cycles requires a positive integer".to_owned())?;
                let cycles: usize = val
                    .as_ref()
                    .parse()
                    .map_err(|e| format!("invalid --cycles `{}`: {e}", val.as_ref()))?;
                if cycles == 0 {
                    return Err("--cycles must be >= 1".to_owned());
                }
                cfg.cycles = cycles;
            }
            "--timeout-ms" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--timeout-ms requires an integer".to_owned())?;
                cfg.timeout_ms = val
                    .as_ref()
                    .parse()
                    .map_err(|e| format!("invalid --timeout-ms `{}`: {e}", val.as_ref()))?;
            }
            "--cli-path" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "--cli-path requires a path".to_owned())?;
                cfg.cli_path = PathBuf::from(val.as_ref());
            }
            "--self-test" => {
                cfg.self_test = true;
            }
            "--help" | "-h" => {
                return Err(
                    "usage: bench_cuda_checkpoint --pid <pid> [--cycles 3] [--timeout-ms 5000] [--cli-path /usr/local/bin/cuda-checkpoint] [--self-test]"
                        .to_owned(),
                );
            }
            other => {
                return Err(format!("unrecognized argument `{other}`"));
            }
        }
    }

    if !cfg.self_test && cfg.pid.is_none() {
        return Err("either --pid <pid> or --self-test must be provided".to_owned());
    }
    Ok(cfg)
}

#[derive(Default)]
struct NoopProcessControl;

impl SandboxProcessControl for NoopProcessControl {
    fn all_tasks(&self) -> Vec<TaskInfo> {
        Vec::new()
    }
    fn pause_process(&mut self, _tgid: u32) -> Result<(), SnapshotError> {
        Ok(())
    }
    fn resume_process(&mut self, _tgid: u32) -> Result<(), SnapshotError> {
        Ok(())
    }
    fn stop_the_world(&mut self) -> Result<(), SnapshotError> {
        Ok(())
    }
    fn resume_all(&mut self) -> Result<(), SnapshotError> {
        Ok(())
    }
    fn base_memory_limit_bytes(&self) -> u64 {
        0
    }
    fn memory_headroom_bytes(&self) -> u64 {
        0
    }
    fn memory_usage_bytes(&self) -> u64 {
        0
    }
    fn spill_window_bytes(&self) -> Option<u64> {
        None
    }
    fn set_spill_window(&mut self, _window_bytes: Option<u64>) {}
    fn spilled_bytes(&self) -> u64 {
        0
    }
    fn set_memory_headroom(&mut self, _headroom_bytes: u64) {}
    fn allocate_guest_anonymous_ram(&mut self, _bytes: u64) -> Result<(), SnapshotError> {
        Ok(())
    }
    fn free_guest_anonymous_ram(&mut self, _bytes: u64) {}
    fn park_faulted_task(&mut self, _tid: u32, _fault_addr: u64) {}
    fn unpark_all_tasks(&mut self) -> Vec<u32> {
        Vec::new()
    }
    fn parked_tasks(&self) -> Vec<u32> {
        Vec::new()
    }
    fn drain_device_mapping_faults(&mut self) -> Vec<DeviceMappingFault> {
        Vec::new()
    }
    fn report_device_mapping_fault(&mut self, _fault: DeviceMappingFault) {}
}

#[derive(Copy, Clone, Debug)]
struct CycleTiming {
    lock_ms: f64,
    checkpoint_ms: f64,
    restore_ms: f64,
    unlock_ms: f64,
    total_ms: f64,
}

fn run_one_cycle(
    driver: &mut dyn CudaCheckpointDriver,
    pid: u32,
    timeout: Duration,
) -> Result<CycleTiming, CudaDriverError> {
    let mut ctrl = NoopProcessControl;
    let identity = DeviceRemapping::default();

    let t0 = Instant::now();
    driver.lock_process(pid, timeout)?;
    let t1 = Instant::now();
    let artifact =
        driver.checkpoint_process(pid, CheckpointStorageMode::GuestRam, &mut ctrl, None)?;
    let t2 = Instant::now();
    driver.restore_process(pid, &artifact, &identity, &mut ctrl, None)?;
    let t3 = Instant::now();
    driver.unlock_process(pid)?;
    let t4 = Instant::now();

    Ok(CycleTiming {
        lock_ms: (t1 - t0).as_secs_f64() * 1_000.0,
        checkpoint_ms: (t2 - t1).as_secs_f64() * 1_000.0,
        restore_ms: (t3 - t2).as_secs_f64() * 1_000.0,
        unlock_ms: (t4 - t3).as_secs_f64() * 1_000.0,
        total_ms: (t4 - t0).as_secs_f64() * 1_000.0,
    })
}

fn summarize(mut values: Vec<f64>) -> (f64, f64, f64) {
    values.sort_by(|a, b| a.total_cmp(b));
    let min = values[0];
    let max = values[values.len() - 1];
    let mid = values.len() / 2;
    let median = if values.len().is_multiple_of(2) {
        (values[mid - 1] + values[mid]) / 2.0
    } else {
        values[mid]
    };
    (median, min, max)
}

fn print_summary(label: &str, samples: &[CycleTiming]) {
    let (lock_m, lock_lo, lock_hi) = summarize(samples.iter().map(|s| s.lock_ms).collect());
    let (ckpt_m, ckpt_lo, ckpt_hi) = summarize(samples.iter().map(|s| s.checkpoint_ms).collect());
    let (rest_m, rest_lo, rest_hi) = summarize(samples.iter().map(|s| s.restore_ms).collect());
    let (unlk_m, unlk_lo, unlk_hi) = summarize(samples.iter().map(|s| s.unlock_ms).collect());
    let (tot_m, tot_lo, tot_hi) = summarize(samples.iter().map(|s| s.total_ms).collect());

    println!(
        "{label:<16} lock={lock_m:6.2} [{lock_lo:.2}–{lock_hi:.2}] ms  ckpt={ckpt_m:6.2} [{ckpt_lo:.2}–{ckpt_hi:.2}] ms  restore={rest_m:6.2} [{rest_lo:.2}–{rest_hi:.2}] ms  unlock={unlk_m:6.2} [{unlk_lo:.2}–{unlk_hi:.2}] ms  total={tot_m:6.2} [{tot_lo:.2}–{tot_hi:.2}] ms"
    );
}

fn run_self_test() -> Result<(), String> {
    // 1. Argument parsing checks.
    let parsed = parse_args([
        "--pid",
        "1234",
        "--cycles",
        "5",
        "--timeout-ms",
        "2500",
        "--cli-path",
        "/opt/cuda-checkpoint",
    ])?;
    if parsed.pid != Some(1234)
        || parsed.cycles != 5
        || parsed.timeout_ms != 2500
        || parsed.cli_path != std::path::Path::new("/opt/cuda-checkpoint")
    {
        return Err(format!("unexpected parsed args: {parsed:?}"));
    }
    if parse_args(["--pid", "0"]).is_ok() {
        return Err("expected --pid 0 to fail".to_owned());
    }
    if parse_args(["--cycles", "0"]).is_ok() {
        return Err("expected --cycles 0 to fail".to_owned());
    }
    if parse_args(std::iter::empty::<&str>()).is_ok() {
        return Err("expected empty args without --self-test to fail".to_owned());
    }

    // 2. CLI driver missing-binary and CustomStorage error paths.
    let mut cli = CudaCheckpointCliDriver::new("/nonexistent/rvisor-cuda-checkpoint-bin");
    let mut ctrl = NoopProcessControl;
    match cli.checkpoint_process(1234, CheckpointStorageMode::CustomStorage, &mut ctrl, None) {
        Err(CudaDriverError::StorageError(_)) => {}
        other => return Err(format!("expected CLI CustomStorage error, got {other:?}")),
    }
    match cli.lock_process(1234, Duration::from_millis(100)) {
        Err(CudaDriverError::LockFailed { tgid: 1234, .. }) => {}
        other => {
            return Err(format!(
                "expected CLI missing-bin LockFailed, got {other:?}"
            ));
        }
    }
    match cli.get_state(1234) {
        Err(CudaDriverError::OperationFailed { tgid: 1234, .. }) => {}
        other => {
            return Err(format!(
                "expected CLI missing-bin get_state failure, got {other:?}"
            ));
        }
    }

    // 3. LibcudaCheckpointDriver open/error path without requiring a live GPU PID.
    match LibcudaCheckpointDriver::open() {
        Ok(mut lib) => {
            match lib.checkpoint_process(
                1234,
                CheckpointStorageMode::CustomStorage,
                &mut ctrl,
                None,
            ) {
                Err(CudaDriverError::StorageError(_)) => {}
                other => {
                    return Err(format!(
                        "expected Libcuda CustomStorage error, got {other:?}"
                    ));
                }
            }
            match lib.lock_process(0, Duration::from_millis(100)) {
                Err(CudaDriverError::LockFailed { tgid: 0, .. }) => {}
                other => return Err(format!("expected Libcuda pid=0 LockFailed, got {other:?}")),
            }
        }
        Err(err) => {
            // Cleanly unavailable on CPU-only / no-driver hosts.
            println!("self-test: LibcudaCheckpointDriver::open() reported: {err}");
        }
    }

    println!("bench_cuda_checkpoint --self-test: PASS");
    Ok(())
}

pub fn run() {
    let cfg = match parse_args(std::env::args().skip(1)) {
        Ok(c) => c,
        Err(msg) => {
            eprintln!("{msg}");
            process::exit(1);
        }
    };

    if cfg.self_test {
        if let Err(err) = run_self_test() {
            eprintln!("self-test failed: {err}");
            process::exit(1);
        }
        return;
    }

    let pid = cfg.pid.expect("validated pid");
    let timeout = Duration::from_millis(u64::from(cfg.timeout_ms));

    let mut lib_driver = match LibcudaCheckpointDriver::open() {
        Ok(d) => d,
        Err(err) => {
            eprintln!("failed to open libcuda.so.1: {err}");
            process::exit(1);
        }
    };
    let mut cli_driver = CudaCheckpointCliDriver::new(&cfg.cli_path);

    let lib_tid = match lib_driver.get_restore_thread_id(pid) {
        Ok(tid) => tid,
        Err(err) => {
            eprintln!("libcuda get_restore_thread_id({pid}) failed: {err}");
            process::exit(1);
        }
    };
    let cli_tid = match cli_driver.get_restore_thread_id(pid) {
        Ok(tid) => tid,
        Err(err) => {
            eprintln!("cli get_restore_thread_id({pid}) failed: {err}");
            process::exit(1);
        }
    };
    if lib_tid != cli_tid {
        eprintln!("restore TID mismatch: libcuda={lib_tid:?}, cli={cli_tid:?}");
        process::exit(1);
    }
    println!(
        "bench_cuda_checkpoint: pid={pid} cycles={} timeout_ms={} restore_tid={:?} cli={}",
        cfg.cycles,
        cfg.timeout_ms,
        lib_tid,
        cfg.cli_path.display()
    );

    let mut lib_samples = Vec::with_capacity(cfg.cycles);
    let mut cli_samples = Vec::with_capacity(cfg.cycles);

    for round in 0..cfg.cycles {
        // Alternate order each round to reduce thermal/warm-cache bias.
        let lib_first = round % 2 == 0;
        let order: [(&str, bool); 2] = if lib_first {
            [("libcuda", true), ("cli", false)]
        } else {
            [("cli", false), ("libcuda", true)]
        };

        for (label, is_lib) in order {
            let timing = if is_lib {
                run_one_cycle(&mut lib_driver, pid, timeout)
            } else {
                run_one_cycle(&mut cli_driver, pid, timeout)
            };
            let timing = match timing {
                Ok(t) => t,
                Err(err) => {
                    eprintln!("round {} ({label}) failed: {err}", round + 1);
                    process::exit(1);
                }
            };

            let state = if is_lib {
                lib_driver.get_state(pid)
            } else {
                cli_driver.get_state(pid)
            };
            match state {
                Ok(CuCheckpointState::Running) => {}
                Ok(other) => {
                    eprintln!(
                        "round {} ({label}) ended in unexpected state {other:?}",
                        round + 1
                    );
                    process::exit(1);
                }
                Err(err) => {
                    eprintln!("round {} ({label}) get_state failed: {err}", round + 1);
                    process::exit(1);
                }
            }

            println!(
                "round {:>2} {:<8} lock={:6.2} ms  ckpt={:6.2} ms  restore={:6.2} ms  unlock={:6.2} ms  total={:6.2} ms",
                round + 1,
                label,
                timing.lock_ms,
                timing.checkpoint_ms,
                timing.restore_ms,
                timing.unlock_ms,
                timing.total_ms
            );
            if is_lib {
                lib_samples.push(timing);
            } else {
                cli_samples.push(timing);
            }
        }
    }

    println!("\nSummary (median [min–max]):");
    print_summary("libcuda FFI", &lib_samples);
    print_summary("cuda-checkpoint", &cli_samples);
}
