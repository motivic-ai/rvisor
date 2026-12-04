use crate::drain::ChildGuard;
use crate::drain::escape_json;
use std::env;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use super::guest_image::map_host_argv_to_guest;
use super::runner::{ColumnAccum, RunscContext, RvisorContext, RvisorRoot, verify_workload_output};
use super::verify::extract_ckpt_cycle_fail_line;
use super::*;

pub(super) struct CmdOutcome {
    status: ExitStatus,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

pub(super) fn format_cmd_failure(
    workload: Option<GpuWorkload>,
    outcome: &CmdOutcome,
    use_sudo: bool,
) -> String {
    if use_sudo && let Some(code @ (124 | 137)) = outcome.status.code() {
        return format!("timed out after {WORKLOAD_TIMEOUT:?} (exit {code})");
    }
    if workload == Some(GpuWorkload::CkptCycle)
        && let Some(fail_line) = extract_ckpt_cycle_fail_line(&outcome.stdout)
    {
        return fail_line.to_owned();
    }
    let why = if outcome.stderr.trim().is_empty() {
        outcome.stdout.trim()
    } else {
        outcome.stderr.trim()
    };
    format!("exited with {}: {why}", outcome.status)
}

pub(super) fn emit_ckpt_cycle_log(
    column: &str,
    round: usize,
    warmup: usize,
    iters: usize,
    res: &Result<CmdOutcome, String>,
) {
    let phase = if round < warmup {
        format!("warmup {}/{}", round + 1, warmup)
    } else {
        format!("iter {}/{}", round - warmup + 1, iters)
    };
    match res {
        Ok(o) => {
            if round < warmup && o.status.success() {
                return;
            }
            eprintln!(
                "--- ckpt_cycle [{column}] {phase} status={} wall_ms={:.2} ---",
                o.status,
                o.elapsed.as_secs_f64() * 1000.0
            );
            for line in o.stdout.lines() {
                if !line.trim().is_empty() {
                    eprintln!("  {line}");
                }
            }
            if !o.stderr.trim().is_empty() {
                eprintln!("  stderr:");
                for line in o.stderr.lines() {
                    if !line.trim().is_empty() {
                        eprintln!("    {line}");
                    }
                }
            }
        }
        Err(e) => {
            eprintln!("--- ckpt_cycle [{column}] {phase} error: {e} ---");
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn record_column_run(
    workload: GpuWorkload,
    column: &str,
    round: usize,
    config: &GpuBenchConfig,
    measured: bool,
    res: Result<CmdOutcome, String>,
    expected_guest_uuid: Option<&str>,
    forbidden_host_uuid: Option<&str>,
    expect_single_gpu: bool,
    use_sudo: bool,
    acc: &mut ColumnAccum,
) {
    if workload == GpuWorkload::CkptCycle {
        emit_ckpt_cycle_log(column, round, config.warmup, config.iters, &res);
    }
    if !measured {
        return;
    }
    let res = res.and_then(|outcome| {
        if outcome.status.success() {
            Ok(outcome)
        } else {
            Err(format_cmd_failure(Some(workload), &outcome, use_sudo))
        }
    });
    match res {
        Ok(outcome) => {
            let combined = format!("{}\n{}", outcome.stdout, outcome.stderr);
            let ioctl = parse_device_ioctl_ms(&combined);
            let (verdict, iso) = verify_workload_output(
                workload,
                &outcome.stdout,
                expected_guest_uuid,
                forbidden_host_uuid,
                expect_single_gpu,
            );
            acc.record(
                Some(outcome.elapsed.as_secs_f64() * 1000.0),
                ioctl,
                verdict,
                iso,
            );
        }
        Err(err) => {
            let iso = (matches!(workload, GpuWorkload::NvidiaSmi)
                && (forbidden_host_uuid.is_some() || expected_guest_uuid.is_some()))
            .then_some(false);
            acc.record(None, None, Err(err), iso);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ScoreboardColumn {
    Native,
    Runsc,
    Rvisor,
}

pub(super) fn rotated_columns(columns: &[ScoreboardColumn], round: usize) -> Vec<ScoreboardColumn> {
    if columns.is_empty() {
        return Vec::new();
    }
    let start = round % columns.len();
    let mut out = Vec::with_capacity(columns.len());
    out.extend_from_slice(&columns[start..]);
    out.extend_from_slice(&columns[..start]);
    out
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_workload_row(
    workload: GpuWorkload,
    config: &GpuBenchConfig,
    gpu0: &DiscoveredGpu,
    tmp_dir: &Path,
    host_argv_res: Result<Vec<String>, String>,
    assembled: Option<&AssembledGuestImage>,
    runsc_ctx: &Result<RunscContext, String>,
    rvisor_ctx: &Result<RvisorContext, String>,
    stop: &AtomicBool,
    wrapper_samples: &mut Vec<f64>,
    wrapper_measured: &mut bool,
) -> Result<WorkloadRow, String> {
    let argv = match host_argv_res {
        Ok(a) => a,
        Err(reason) => {
            return Ok(WorkloadRow {
                workload,
                native: ColumnStatus::empty(reason.clone()),
                runsc: ColumnStatus::empty(
                    runsc_ctx
                        .as_ref()
                        .err()
                        .cloned()
                        .unwrap_or_else(|| reason.clone()),
                ),
                rvisor: ColumnStatus::empty(reason),
            });
        }
    };

    let guest_argv = map_host_argv_to_guest(workload, &argv);
    let (runsc_rootfs, runsc_argv, runsc_env): (&Path, &[String], &[(&str, &str)]) =
        match (assembled, guest_argv.as_deref()) {
            (Some(img), Some(gargv)) => (img.rootfs.as_path(), gargv, &[]),
            _ => (Path::new("/"), argv.as_slice(), STANDARD_GUEST_ENV),
        };
    let rvisor_skip_reason: Option<String> = match rvisor_ctx {
        Ok(vctx) if vctx.uses_assembled_image() && guest_argv.is_none() => Some(format!(
            "{} requires --image/--blob-dir or --rootfs",
            workload.as_str()
        )),
        _ => None,
    };
    let rvisor_argv: &[String] = match (rvisor_ctx, guest_argv.as_deref()) {
        (Ok(vctx), Some(gargv)) if vctx.uses_assembled_image() => gargv,
        _ => argv.as_slice(),
    };

    let measure_wrapper_here = !*wrapper_measured && runsc_ctx.as_ref().is_ok_and(|c| c.use_sudo);

    let mut native_acc = ColumnAccum::default();
    let mut runsc_acc = ColumnAccum::default();
    let mut rvisor_acc = ColumnAccum::default();

    let mut active_columns = vec![ScoreboardColumn::Native];
    if runsc_ctx.is_ok() {
        active_columns.push(ScoreboardColumn::Runsc);
    }
    if rvisor_skip_reason.is_none() && rvisor_ctx.is_ok() {
        active_columns.push(ScoreboardColumn::Rvisor);
    }

    let total_rounds = config.warmup + config.iters;
    for round in 0..total_rounds {
        if stop.load(Ordering::Acquire) {
            return Err("interrupted by signal".to_owned());
        }
        let measured = round >= config.warmup;

        for col in rotated_columns(&active_columns, round) {
            if stop.load(Ordering::Acquire) {
                return Err("interrupted by signal".to_owned());
            }
            match col {
                ScoreboardColumn::Native => {
                    let mut cmd = Command::new(&argv[0]);
                    cmd.args(&argv[1..]).env("CUDA_CACHE_DISABLE", "1");
                    let res = run_cmd_capture_raw(cmd, WORKLOAD_TIMEOUT, stop, false, || {});
                    if stop.load(Ordering::Acquire) {
                        return Err("interrupted by signal".to_owned());
                    }
                    record_column_run(
                        workload,
                        "native",
                        round,
                        config,
                        measured,
                        res,
                        None,
                        None,
                        false,
                        false,
                        &mut native_acc,
                    );
                }
                ScoreboardColumn::Runsc => {
                    let Ok(rctx) = runsc_ctx else {
                        continue;
                    };
                    let res = run_one_runsc(
                        rctx,
                        runsc_rootfs,
                        runsc_argv,
                        runsc_env,
                        tmp_dir,
                        workload.as_str(),
                        round,
                        stop,
                    );
                    if stop.load(Ordering::Acquire) {
                        return Err("interrupted by signal".to_owned());
                    }
                    record_column_run(
                        workload,
                        "runsc",
                        round,
                        config,
                        measured,
                        res,
                        None,
                        None,
                        false,
                        rctx.use_sudo,
                        &mut runsc_acc,
                    );

                    if measure_wrapper_here {
                        let wres = run_one_runsc_wrapper(rctx, stop);
                        if stop.load(Ordering::Acquire) {
                            return Err("interrupted by signal".to_owned());
                        }
                        if measured && let Ok(dur) = wres {
                            wrapper_samples.push(dur.as_secs_f64() * 1000.0);
                        }
                    }
                }
                ScoreboardColumn::Rvisor => {
                    let Ok(vctx) = rvisor_ctx else {
                        continue;
                    };
                    let res = run_one_rvisor(
                        vctx,
                        config,
                        rvisor_argv,
                        tmp_dir,
                        workload.as_str(),
                        round,
                        stop,
                    );
                    if stop.load(Ordering::Acquire) {
                        return Err("interrupted by signal".to_owned());
                    }
                    let forbidden_host = (config.guest_uuid.is_some()
                        && !gpu0.host_uuid.trim().is_empty())
                    .then_some(gpu0.host_uuid.as_str());
                    record_column_run(
                        workload,
                        "rvisor",
                        round,
                        config,
                        measured,
                        res,
                        config.guest_uuid.as_deref(),
                        forbidden_host,
                        true,
                        false,
                        &mut rvisor_acc,
                    );
                }
            }
        }
    }

    if measure_wrapper_here {
        *wrapper_measured = true;
    }

    Ok(WorkloadRow {
        workload,
        native: native_acc.finish(),
        runsc: match runsc_ctx {
            Ok(_) => runsc_acc.finish(),
            Err(reason) => ColumnStatus::empty(reason.clone()),
        },
        rvisor: if let Some(reason) = rvisor_skip_reason {
            ColumnStatus::empty(reason)
        } else {
            match rvisor_ctx {
                Ok(_) => rvisor_acc.finish(),
                Err(reason) => ColumnStatus::empty(reason.clone()),
            }
        },
    })
}

pub(super) fn run_one_runsc_wrapper(
    ctx: &RunscContext,
    stop: &AtomicBool,
) -> Result<Duration, String> {
    let timeout_bin = ctx
        .timeout_bin
        .as_ref()
        .ok_or_else(|| "timeout binary missing".to_owned())?;
    let mut cmd = privileged_cmd(true, timeout_bin);
    cmd.args(["-k", "5", &WORKLOAD_TIMEOUT.as_secs().to_string(), "true"]);
    let (_, _, dur) = run_cmd_capture_both(
        cmd,
        WORKLOAD_TIMEOUT + Duration::from_secs(10),
        stop,
        true,
        || {},
    )?;
    Ok(dur)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_one_runsc(
    ctx: &RunscContext,
    rootfs: &Path,
    argv: &[String],
    env: &[(&str, &str)],
    tmp_dir: &Path,
    workload_tag: &str,
    round: usize,
    stop: &AtomicBool,
) -> Result<CmdOutcome, String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let bundle = tmp_dir.join(format!("bundle-{workload_tag}-{round}-{seq}"));
    write_gpu_oci_bundle(&bundle, rootfs, argv, env, &ctx.devices)?;
    let cid = format!("rvisor-gpu-{}-{seq}", std::process::id());
    let mut guard =
        RunscContainerGuard::new(ctx.bin.clone(), ctx.root.clone(), cid.clone(), ctx.use_sudo);

    let (mut cmd, outer_timeout) = if ctx.use_sudo {
        let timeout_bin = ctx
            .timeout_bin
            .as_ref()
            .ok_or_else(|| "runsc with sudo requires `timeout` in PATH".to_owned())?;
        let mut c = privileged_cmd(true, timeout_bin);
        c.args(["-k", "5", &WORKLOAD_TIMEOUT.as_secs().to_string()])
            .arg(&ctx.bin);
        (c, WORKLOAD_TIMEOUT + Duration::from_secs(10))
    } else {
        (privileged_cmd(false, &ctx.bin), WORKLOAD_TIMEOUT)
    };
    cmd.arg(runsc_root_arg(&ctx.root))
        .arg(format!("--platform={}", ctx.platform))
        .args(["--network=none", "--ignore-cgroups", "--nvproxy"]);
    if ctx.allow_unsupported {
        cmd.arg("--nvproxy-allow-unsupported-driver");
    }
    cmd.args(["run", "--bundle"]).arg(&bundle).arg(&cid);

    let res = run_cmd_capture_raw(cmd, outer_timeout, stop, ctx.use_sudo, || {
        guard.delete_container();
    });
    guard.cleanup();
    res
}

pub(crate) fn write_gpu_oci_bundle(
    bundle: &Path,
    rootfs: &Path,
    argv: &[String],
    env: &[(&str, &str)],
    devices: &[OciCharDevice],
) -> Result<(), String> {
    let args_json: Vec<String> = argv
        .iter()
        .map(|a| format!("\"{}\"", escape_json(a)))
        .collect();
    let env_json: Vec<String> = env
        .iter()
        .map(|(k, v)| format!("\"{}={}\"", escape_json(k), escape_json(v)))
        .collect();
    let devices_json: Vec<String> = devices
        .iter()
        .map(|d| {
            format!(
                "{{\"path\":\"{}\",\"type\":\"c\",\"major\":{},\"minor\":{},\"fileMode\":438,\"uid\":0,\"gid\":0,\"access\":\"rwm\"}}",
                escape_json(&d.path),
                d.major,
                d.minor
            )
        })
        .collect();
    let tmp_mount = if rootfs == Path::new("/") {
        ""
    } else {
        "{\"destination\":\"/tmp\",\"type\":\"tmpfs\",\"source\":\"tmpfs\"},"
    };
    let config = format!(
        "{{\"ociVersion\":\"1.0.0\",\"process\":{{\"user\":{{\"uid\":0,\"gid\":0}},\"args\":[{}],\"env\":[{}],\"cwd\":\"/\"}},\"root\":{{\"path\":\"{}\",\"readonly\":true}},\"hostname\":\"gpu-scoreboard\",\"mounts\":[{{\"destination\":\"/proc\",\"type\":\"proc\",\"source\":\"proc\"}},{{\"destination\":\"/dev\",\"type\":\"tmpfs\",\"source\":\"tmpfs\"}},{tmp_mount}{{\"destination\":\"/sys\",\"type\":\"sysfs\",\"source\":\"sysfs\",\"options\":[\"nosuid\",\"noexec\",\"nodev\",\"ro\"]}}],\"linux\":{{\"namespaces\":[{{\"type\":\"pid\"}},{{\"type\":\"ipc\"}},{{\"type\":\"uts\"}},{{\"type\":\"mount\"}}],\"devices\":[{}]}}}}
",
        args_json.join(","),
        env_json.join(","),
        escape_json(&rootfs.display().to_string()),
        devices_json.join(",")
    );
    fs::create_dir_all(bundle).map_err(|e| format!("failed to create GPU OCI bundle dir: {e}"))?;
    set_dir_mode_0755(bundle)?;
    fs::write(bundle.join("config.json"), config)
        .map_err(|e| format!("failed to write GPU OCI bundle: {e}"))
}

pub(super) fn run_one_rvisor(
    ctx: &RvisorContext,
    config: &GpuBenchConfig,
    argv: &[String],
    tmp_dir: &Path,
    workload_tag: &str,
    round: usize,
    stop: &AtomicBool,
) -> Result<CmdOutcome, String> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let sock = tmp_dir.join(format!("broker-{workload_tag}-{round}-{seq}.sock"));

    let mut broker_cmd = Command::new(&ctx.broker_bin);
    broker_cmd
        .arg("--socket")
        .arg(&sock)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let start = Instant::now();
    let broker_child = broker_cmd
        .spawn()
        .map_err(|e| format!("spawn rvisor-warden-gpuio failed: {e}"))?;
    let mut broker_guard = ChildGuard::new(broker_child);

    let deadline = start + BROKER_READY_TIMEOUT;
    while !sock.exists() {
        if stop.load(Ordering::Acquire) {
            broker_guard.kill_and_wait();
            return Err("interrupted by signal".to_owned());
        }
        if let Ok(Some(status)) = broker_guard.inner_mut().try_wait() {
            broker_guard.mark_reaped();
            return Err(format!(
                "rvisor-warden-gpuio exited before binding socket: {status}"
            ));
        }
        if Instant::now() >= deadline {
            broker_guard.kill_and_wait();
            return Err(format!(
                "timed out waiting for broker socket {}",
                sock.display()
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    let mut warden = Command::new(&ctx.warden_bin);
    warden
        .arg(format!("--platform={}", ctx.platform))
        .arg("--gpu-broker")
        .arg(&sock)
        .arg("--nvidia-driver")
        .arg(&ctx.driver)
        .arg("--nvidia-gpu")
        .arg(&ctx.gpu_spec);
    if let Some(ref layer) = config.driver_layer {
        warden.arg("--nvidia-driver-layer").arg(layer);
    }
    match &ctx.root {
        RvisorRoot::Image { id, blob_dir, .. } => {
            warden
                .arg("--image")
                .arg(id)
                .arg("--blob-dir")
                .arg(blob_dir)
                .arg("--")
                .args(argv);
        }
        RvisorRoot::Rootfs(rootfs) => {
            warden.env_clear();
            for &(k, v) in STANDARD_GUEST_ENV {
                warden.env(k, v);
            }
            warden
                .arg("--rootfs")
                .arg(rootfs)
                .arg("--run")
                .arg(&argv[0])
                .arg("--")
                .args(&argv[1..]);
        }
    }

    let res = run_cmd_capture_raw(warden, WORKLOAD_TIMEOUT, stop, false, || {});
    let total_elapsed = start.elapsed();
    broker_guard.kill_and_wait();
    res.map(|mut o| {
        o.elapsed = total_elapsed;
        o
    })
}

pub(super) fn run_cmd_capture_both<F>(
    cmd: Command,
    timeout: Duration,
    stop: &AtomicBool,
    use_sudo: bool,
    on_abort: F,
) -> Result<(String, String, Duration), String>
where
    F: FnMut(),
{
    let outcome = run_cmd_capture_raw(cmd, timeout, stop, use_sudo, on_abort)?;
    if !outcome.status.success() {
        return Err(format_cmd_failure(None, &outcome, use_sudo));
    }
    Ok((outcome.stdout, outcome.stderr, outcome.elapsed))
}

pub(super) fn run_cmd_capture_raw<F>(
    mut cmd: Command,
    timeout: Duration,
    stop: &AtomicBool,
    use_sudo: bool,
    mut on_abort: F,
) -> Result<CmdOutcome, String>
where
    F: FnMut(),
{
    use std::io::Read;
    if stop.load(Ordering::Acquire) {
        return Err("interrupted by signal".to_owned());
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let start = Instant::now();
    let child = cmd.spawn().map_err(|e| format!("spawn failed: {e}"))?;
    let mut guard = ChildGuard::new(child);
    let mut stdout_pipe = guard.inner_mut().stdout.take();
    let mut stderr_pipe = guard.inner_mut().stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = start + timeout;
    let status = loop {
        match guard.inner_mut().try_wait() {
            Ok(Some(status)) => {
                guard.mark_reaped();
                break status;
            }
            Ok(None) => {
                let interrupted = stop.load(Ordering::Acquire);
                let timed_out = Instant::now() >= deadline;
                if interrupted || timed_out {
                    on_abort();
                    let reaped = if !use_sudo {
                        guard.kill_and_wait();
                        true
                    } else {
                        let _ = guard.inner_mut().kill();
                        let reap_deadline = Instant::now() + ABORT_REAP_GRACE;
                        loop {
                            match guard.inner_mut().try_wait() {
                                Ok(Some(_)) => {
                                    guard.mark_reaped();
                                    break true;
                                }
                                Ok(None) if Instant::now() < reap_deadline => {
                                    std::thread::sleep(Duration::from_millis(5));
                                }
                                _ => {
                                    guard.mark_reaped();
                                    eprintln!(
                                        "rvisor-bench gpu: privileged child did not exit within {ABORT_REAP_GRACE:?} after abort; detaching"
                                    );
                                    break false;
                                }
                            }
                        }
                    };
                    if reaped {
                        let _ = out_handle.join();
                        let _ = err_handle.join();
                    }
                    return Err(if interrupted {
                        "interrupted by signal".to_owned()
                    } else {
                        format!("timed out after {timeout:?}")
                    });
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => {
                on_abort();
                if !use_sudo {
                    guard.kill_and_wait();
                } else {
                    guard.mark_reaped();
                }
                return Err(format!("try_wait failed: {e}"));
            }
        }
    };
    let elapsed = start.elapsed();
    let stdout = String::from_utf8_lossy(&out_handle.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_handle.join().unwrap_or_default()).into_owned();
    Ok(CmdOutcome {
        status,
        stdout,
        stderr,
        elapsed,
    })
}

// ---------------------------------------------------------------------------
// Zero-dependency JSON serialization & parsing helpers
// ---------------------------------------------------------------------------
