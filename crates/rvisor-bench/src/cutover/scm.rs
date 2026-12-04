use std::io::{Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_ring::{MAX_FDS_PER_MSG, recv_all_fds, send_all_fds};

use super::harness::{
    CTRL_ACK, CTRL_READY, ChildGuard, STATE_ENTRY_LEN, STATE_HEADER_LEN, WorkerStateEnvelope,
    inflight_pattern, new_temp_dir, post_ping_byte, post_pong_byte, pre_ping_byte, set_timeouts,
};
use super::report::SingleCutoverSample;

// ============================================================================
// Mechanism 1: Side-by-side spawn + AF_UNIX SCM_RIGHTS handover
// ============================================================================

/// Runs a single side-by-side `SCM_RIGHTS` cutover measurement with `num_fds` active sockets.
///
/// If `inflight_bytes > 0`, the mock warden writes `inflight_bytes` deterministic bytes into each
/// socket right before cutover so Green proves lossless byte-stream continuity across the handover.
pub fn run_single_scm_cutover(
    helper_bin: &Path,
    num_fds: usize,
    inflight_bytes: usize,
) -> Result<SingleCutoverSample, String> {
    let tmp = new_temp_dir("rvisor-cutover-scm")?;
    let sock_path = tmp.path().join("upgrade.sock");
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("failed to bind {}: {e}", sock_path.display()))?;

    let mut warden_socks = Vec::with_capacity(num_fds);
    let mut blue_socks = Vec::with_capacity(num_fds);
    for _ in 0..num_fds {
        let (w, b) = UnixStream::pair().map_err(|e| format!("socketpair failed: {e}"))?;
        set_timeouts(&w)?;
        set_timeouts(&b)?;
        warden_socks.push(w);
        blue_socks.push(b);
    }

    // Pre-cutover liveness check (unmeasured): Blue <-> Warden exchange 1 byte on all N sockets.
    for i in 0..num_fds {
        let b = pre_ping_byte(i);
        blue_socks[i]
            .write_all(&[b])
            .map_err(|e| format!("pre-cutover blue write[{i}]: {e}"))?;
        let mut r = [0u8; 1];
        warden_socks[i]
            .read_exact(&mut r)
            .map_err(|e| format!("pre-cutover warden read[{i}]: {e}"))?;
        if r[0] != b {
            return Err(format!("pre-cutover mismatch on fd {i}"));
        }
        warden_socks[i]
            .write_all(&[b ^ 0xFF])
            .map_err(|e| format!("pre-cutover warden echo[{i}]: {e}"))?;
        blue_socks[i]
            .read_exact(&mut r)
            .map_err(|e| format!("pre-cutover blue echo read[{i}]: {e}"))?;
        if r[0] != (b ^ 0xFF) {
            return Err(format!("pre-cutover echo mismatch on fd {i}"));
        }
    }

    // Optional in-flight byte-stream continuity payload queued on warden side while Blue is frozen.
    if inflight_bytes > 0 {
        for (i, w) in warden_socks.iter_mut().enumerate() {
            let pat = inflight_pattern(i, inflight_bytes);
            w.write_all(&pat)
                .map_err(|e| format!("inflight write[{i}]: {e}"))?;
        }
    }

    let envelope = WorkerStateEnvelope::build(1, num_fds);
    let state_bytes = envelope.encode().len();
    let scm_batches = num_fds.div_ceil(MAX_FDS_PER_MSG);

    // Spawn the warden-side responder thread BEFORE starting the cutover timer so thread startup
    // is never included in `total_cutover_ms` or `quiesce_pause_us`.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<()>();
    let result: Result<(Duration, Duration), String> = thread::scope(|scope| {
        let warden_handle = scope.spawn(move || -> Result<Instant, String> {
            let _ = ready_tx.send(());
            for (i, w) in warden_socks.iter_mut().enumerate() {
                let mut ping = [0u8; 1];
                w.read_exact(&mut ping)
                    .map_err(|e| format!("scm warden post-ping read[{i}]: {e}"))?;
                let expected = post_ping_byte(i);
                if ping[0] != expected {
                    return Err(format!(
                        "scm post-ping mismatch on fd {i}: got 0x{:02x}, expected 0x{:02x}",
                        ping[0], expected
                    ));
                }
            }
            let first_ping_all = Instant::now();
            for (i, w) in warden_socks.iter_mut().enumerate() {
                w.write_all(&[post_pong_byte(i)])
                    .map_err(|e| format!("scm warden pong write[{i}]: {e}"))?;
            }
            Ok(first_ping_all)
        });
        ready_rx
            .recv()
            .map_err(|e| format!("warden thread start sync failed: {e}"))?;

        // === Measured cutover begins ===
        let t_total_start = Instant::now();

        let mut cmd = Command::new(helper_bin);
        cmd.arg("_cutover-scm-green")
            .arg("--sock")
            .arg(&sock_path)
            .arg("--fds")
            .arg(num_fds.to_string())
            .arg("--inflight-bytes")
            .arg(inflight_bytes.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn _cutover-scm-green: {e}"))?;
        let mut child_guard = ChildGuard::new(child);

        let (mut ctrl_sock, _) = listener
            .accept()
            .map_err(|e| format!("scm accept failed: {e}"))?;
        set_timeouts(&ctrl_sock)?;

        // Wait for Green READY while Blue is still live (zero blackout during spawn/ELF load).
        let mut ready_byte = [0u8; 1];
        ctrl_sock
            .read_exact(&mut ready_byte)
            .map_err(|e| format!("scm read READY failed: {e}"))?;
        if ready_byte[0] != CTRL_READY {
            return Err(format!("unexpected READY byte: 0x{:02x}", ready_byte[0]));
        }

        // === Quiesce blackout window begins: Blue freezes writes & transfers state + FDs ===
        let t_quiesce_start = Instant::now();
        let encoded = envelope.encode();
        let borrowed_fds: Vec<BorrowedFd<'_>> = blue_socks.iter().map(AsFd::as_fd).collect();
        send_all_fds(&ctrl_sock, &encoded, &borrowed_fds)
            .map_err(|e| format!("scm send_all_fds failed: {e}"))?;

        // Wait for Green ACK (Blue stays alive with `blue_socks` open until ACK!).
        let mut ack_byte = [0u8; 1];
        ctrl_sock
            .read_exact(&mut ack_byte)
            .map_err(|e| format!("scm read ACK failed: {e}"))?;
        if ack_byte[0] != CTRL_ACK {
            return Err(format!("unexpected ACK byte: 0x{:02x}", ack_byte[0]));
        }
        let t_total_end = Instant::now();

        let t_first_ping_all = warden_handle
            .join()
            .map_err(|_| "warden responder thread panicked".to_owned())??;

        child_guard.wait_success("_cutover-scm-green")?;

        let total = t_total_end.saturating_duration_since(t_total_start);
        let quiesce = t_first_ping_all.saturating_duration_since(t_quiesce_start);
        Ok((total, quiesce))
    });

    let (total, quiesce) = result?;
    Ok(SingleCutoverSample {
        total_cutover_ms: total.as_secs_f64() * 1_000.0,
        quiesce_pause_us: quiesce.as_secs_f64() * 1_000_000.0,
        state_bytes,
        scm_batches,
        rollback_ready: true,
    })
}

/// Verifies instant lossless rollback in the `SCM_RIGHTS` path when Green crashes before `ACK`.
pub fn verify_scm_rollback_on_green_crash(helper_bin: &Path, num_fds: usize) -> Result<(), String> {
    let tmp = new_temp_dir("rvisor-cutover-rollback")?;
    let sock_path = tmp.path().join("upgrade.sock");
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("failed to bind {}: {e}", sock_path.display()))?;

    let mut warden_socks = Vec::with_capacity(num_fds);
    let mut blue_socks = Vec::with_capacity(num_fds);
    for _ in 0..num_fds {
        let (w, b) = UnixStream::pair().map_err(|e| format!("socketpair failed: {e}"))?;
        set_timeouts(&w)?;
        set_timeouts(&b)?;
        warden_socks.push(w);
        blue_socks.push(b);
    }

    let mut cmd = Command::new(helper_bin);
    cmd.arg("_cutover-scm-green")
        .arg("--sock")
        .arg(&sock_path)
        .arg("--fds")
        .arg(num_fds.to_string())
        .arg("--crash-before-ack")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn crashing green helper: {e}"))?;
    let mut child_guard = ChildGuard::new(child);

    let (mut ctrl_sock, _) = listener
        .accept()
        .map_err(|e| format!("rollback accept failed: {e}"))?;
    set_timeouts(&ctrl_sock)?;

    let mut ready_byte = [0u8; 1];
    ctrl_sock
        .read_exact(&mut ready_byte)
        .map_err(|e| format!("rollback read READY failed: {e}"))?;
    if ready_byte[0] != CTRL_READY {
        return Err("unexpected READY byte in rollback test".into());
    }

    let envelope = WorkerStateEnvelope::build(2, num_fds);
    let encoded = envelope.encode();
    let borrowed_fds: Vec<BorrowedFd<'_>> = blue_socks.iter().map(AsFd::as_fd).collect();
    send_all_fds(&ctrl_sock, &encoded, &borrowed_fds)
        .map_err(|e| format!("rollback send_all_fds failed: {e}"))?;

    // Green crashes before ACK -> Blue MUST observe EOF / error reading ACK.
    let mut ack_byte = [0u8; 1];
    if ctrl_sock.read_exact(&mut ack_byte).is_ok() {
        return Err("expected EOF when Green crashed before ACK, but got a byte".into());
    }
    let status = child_guard.wait_status("_cutover-scm-green (crash)")?;
    if status.success() {
        return Err("expected crashing Green helper to exit non-zero".into());
    }

    // Blue immediately rolls back and resumes live traffic on its still-open `blue_socks`!
    for i in 0..num_fds {
        let ping = 0x70 | ((i as u8) & 0x0F);
        blue_socks[i]
            .write_all(&[ping])
            .map_err(|e| format!("rollback blue resume write[{i}]: {e}"))?;
        let mut r = [0u8; 1];
        warden_socks[i]
            .read_exact(&mut r)
            .map_err(|e| format!("rollback warden read[{i}]: {e}"))?;
        if r[0] != ping {
            return Err(format!("rollback ping mismatch on fd {i}"));
        }
        warden_socks[i]
            .write_all(&[ping ^ 0xFF])
            .map_err(|e| format!("rollback warden echo[{i}]: {e}"))?;
        blue_socks[i]
            .read_exact(&mut r)
            .map_err(|e| format!("rollback blue echo read[{i}]: {e}"))?;
        if r[0] != (ping ^ 0xFF) {
            return Err(format!("rollback echo mismatch on fd {i}"));
        }
    }
    Ok(())
}

// ============================================================================
// Internal Helper Subcommand (`_cutover-scm-green`)
// ============================================================================

/// Internal helper `_cutover-scm-green`: connects to Blue, sends `READY`, receives state + `N` FDs
/// via `SCM_RIGHTS`, verifies state, exchanges live ping-pong on all `N` FDs, and sends `ACK`.
pub fn run_scm_green_helper(args: &[String]) -> Result<(), String> {
    let mut sock_path: Option<PathBuf> = None;
    let mut num_fds: usize = 0;
    let mut inflight_bytes: usize = 0;
    let mut crash_before_ack = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--sock" => {
                i += 1;
                sock_path = Some(PathBuf::from(args.get(i).ok_or("--sock requires a path")?));
            }
            "--fds" => {
                i += 1;
                num_fds = args
                    .get(i)
                    .ok_or("--fds requires a count")?
                    .parse()
                    .map_err(|e| format!("invalid --fds: {e}"))?;
            }
            "--inflight-bytes" => {
                i += 1;
                inflight_bytes = args
                    .get(i)
                    .ok_or("--inflight-bytes requires a count")?
                    .parse()
                    .map_err(|e| format!("invalid --inflight-bytes: {e}"))?;
            }
            "--crash-before-ack" => crash_before_ack = true,
            other => return Err(format!("unknown _cutover-scm-green arg: {other}")),
        }
        i += 1;
    }

    let sock_path = sock_path.ok_or("_cutover-scm-green requires --sock")?;
    let mut ctrl = UnixStream::connect(&sock_path)
        .map_err(|e| format!("green connect {} failed: {e}", sock_path.display()))?;
    set_timeouts(&ctrl)?;

    // Signal READY to Blue.
    ctrl.write_all(&[CTRL_READY])
        .map_err(|e| format!("green write READY failed: {e}"))?;

    // Receive serialized state envelope + all N FDs (chunked transparently by rvisor-ring).
    let max_payload = STATE_HEADER_LEN + num_fds * STATE_ENTRY_LEN + 1024;
    let (payload, fds) = recv_all_fds(&ctrl, max_payload, num_fds)
        .map_err(|e| format!("green recv_all_fds failed: {e}"))?;
    if fds.len() != num_fds {
        return Err(format!(
            "green received {} fds, expected {num_fds}",
            fds.len()
        ));
    }
    let envelope = WorkerStateEnvelope::decode(&payload)?;
    if envelope.entries.len() != num_fds {
        return Err(format!(
            "green envelope entries {} != expected {num_fds}",
            envelope.entries.len()
        ));
    }

    if crash_before_ack {
        // Simulate fatal startup failure before taking over traffic or ACKing Blue.
        std::process::exit(42);
    }

    let mut streams: Vec<UnixStream> = fds.into_iter().map(UnixStream::from).collect();
    for s in &streams {
        set_timeouts(s)?;
    }

    // Verify optional in-flight bytes queued before handover.
    if inflight_bytes > 0 {
        let mut buf = vec![0u8; inflight_bytes];
        for (idx, s) in streams.iter_mut().enumerate() {
            s.read_exact(&mut buf)
                .map_err(|e| format!("green scm inflight read[{idx}]: {e}"))?;
            let expected = inflight_pattern(idx, inflight_bytes);
            if buf != expected {
                return Err(format!(
                    "green scm inflight continuity mismatch on fd {idx}"
                ));
            }
        }
    }

    // Immediately send live post-cutover ping on all N FDs.
    for (idx, s) in streams.iter_mut().enumerate() {
        let ping = envelope.entries[idx].expected_ping;
        s.write_all(&[ping])
            .map_err(|e| format!("green scm ping write[{idx}]: {e}"))?;
    }

    // Verify pong on all N FDs.
    for (idx, s) in streams.iter_mut().enumerate() {
        let mut pong = [0u8; 1];
        s.read_exact(&mut pong)
            .map_err(|e| format!("green scm pong read[{idx}]: {e}"))?;
        let expected = envelope.entries[idx].expected_pong;
        if pong[0] != expected {
            return Err(format!(
                "green scm pong mismatch on fd {idx}: got 0x{:02x}, expected 0x{:02x}",
                pong[0], expected
            ));
        }
    }

    // Send ACK to Blue so Blue can retire.
    ctrl.write_all(&[CTRL_ACK])
        .map_err(|e| format!("green write ACK failed: {e}"))?;
    Ok(())
}
