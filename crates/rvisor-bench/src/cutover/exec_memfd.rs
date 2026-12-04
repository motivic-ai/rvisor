use std::env;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use rustix::io::{FdFlags, fcntl_setfd};
use rvisor_ring::{MemfdRegion, recv_all_fds, send_all_fds};

use super::harness::{
    CTRL_ACK, CTRL_GO, CTRL_PREPARED, ChildGuard, WorkerStateEnvelope, inflight_pattern,
    new_temp_dir, post_ping_byte, post_pong_byte, pre_ping_byte, set_timeouts,
};
use super::report::SingleCutoverSample;

// ============================================================================
// Mechanism 2: In-place execve + inherited FDs + memfd state envelope
// ============================================================================

/// Runs a single in-place `execve` + `memfd` cutover measurement with `num_fds` active sockets.
///
/// If `inflight_bytes > 0`, the mock warden queues `inflight_bytes` deterministic bytes into each
/// socket before triggering `execve` so Green proves lossless byte-stream continuity across `execve`.
pub fn run_single_exec_cutover(
    helper_bin: &Path,
    num_fds: usize,
    inflight_bytes: usize,
) -> Result<SingleCutoverSample, String> {
    let tmp = new_temp_dir("rvisor-cutover-exec")?;
    let sock_path = tmp.path().join("sync.sock");
    let listener = UnixListener::bind(&sock_path)
        .map_err(|e| format!("failed to bind {}: {e}", sock_path.display()))?;

    let mut warden_socks = Vec::with_capacity(num_fds);
    let mut worker_socks = Vec::with_capacity(num_fds);
    for _ in 0..num_fds {
        let (w, b) = UnixStream::pair().map_err(|e| format!("socketpair failed: {e}"))?;
        set_timeouts(&w)?;
        set_timeouts(&b)?;
        warden_socks.push(w);
        worker_socks.push(b);
    }

    // Spawn Blue helper (unmeasured setup).
    let mut cmd = Command::new(helper_bin);
    cmd.arg("_cutover-exec-blue")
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
        .map_err(|e| format!("failed to spawn _cutover-exec-blue: {e}"))?;
    let mut child_guard = ChildGuard::new(child);

    let (mut sync_sock, _) = listener
        .accept()
        .map_err(|e| format!("exec setup accept failed: {e}"))?;
    set_timeouts(&sync_sock)?;

    // Unmeasured setup: hand the N worker-side FDs to Blue so Blue holds the live sockets
    // independently of the harness (just like a running `rvisor-worker` before `execve`).
    {
        let borrowed: Vec<BorrowedFd<'_>> = worker_socks.iter().map(AsFd::as_fd).collect();
        send_all_fds(&sync_sock, b"SETUP", &borrowed)
            .map_err(|e| format!("exec setup send_all_fds failed: {e}"))?;
    }
    drop(worker_socks);

    // Pre-cutover liveness check (unmeasured): Blue <-> Warden exchange 1 byte on all N sockets.
    for (i, w) in warden_socks.iter_mut().enumerate() {
        let mut r = [0u8; 1];
        w.read_exact(&mut r)
            .map_err(|e| format!("exec pre-cutover warden read[{i}]: {e}"))?;
        let expected = pre_ping_byte(i);
        if r[0] != expected {
            return Err(format!("exec pre-cutover mismatch on fd {i}"));
        }
        w.write_all(&[expected ^ 0xFF])
            .map_err(|e| format!("exec pre-cutover warden echo[{i}]: {e}"))?;
    }

    // Wait for Blue PREPARED marker.
    let mut prep = [0u8; 1];
    sync_sock
        .read_exact(&mut prep)
        .map_err(|e| format!("exec read PREPARED failed: {e}"))?;
    if prep[0] != CTRL_PREPARED {
        return Err(format!("unexpected PREPARED byte: 0x{:02x}", prep[0]));
    }

    // Optional in-flight byte-stream continuity payload queued on warden side before execve.
    if inflight_bytes > 0 {
        for (i, w) in warden_socks.iter_mut().enumerate() {
            let pat = inflight_pattern(i, inflight_bytes);
            w.write_all(&pat)
                .map_err(|e| format!("exec inflight write[{i}]: {e}"))?;
        }
    }

    let state_bytes = WorkerStateEnvelope::build(1, num_fds).encode().len();

    // === Measured cutover & blackout window begin simultaneously ===
    // In-place `execve` replaces Blue before Green starts, so total cutover and blackout start
    // at the exact same instant.
    let t_start = Instant::now();
    sync_sock
        .write_all(&[CTRL_GO])
        .map_err(|e| format!("exec write GO failed: {e}"))?;

    // Wait for Green (post-execve) to send live post-cutover ping on all N FDs.
    for (i, w) in warden_socks.iter_mut().enumerate() {
        let mut ping = [0u8; 1];
        w.read_exact(&mut ping)
            .map_err(|e| format!("exec warden post-ping read[{i}]: {e}"))?;
        let expected = post_ping_byte(i);
        if ping[0] != expected {
            return Err(format!(
                "exec post-ping mismatch on fd {i}: got 0x{:02x}, expected 0x{:02x}",
                ping[0], expected
            ));
        }
    }
    let t_first_ping_all = Instant::now();

    // Reply with pong on all N FDs.
    for (i, w) in warden_socks.iter_mut().enumerate() {
        w.write_all(&[post_pong_byte(i)])
            .map_err(|e| format!("exec warden pong write[{i}]: {e}"))?;
    }

    // Wait for Green ACK on the inherited sync socket.
    let mut ack = [0u8; 1];
    sync_sock
        .read_exact(&mut ack)
        .map_err(|e| format!("exec read ACK failed: {e}"))?;
    if ack[0] != CTRL_ACK {
        return Err(format!("unexpected exec ACK byte: 0x{:02x}", ack[0]));
    }
    let t_total_end = Instant::now();

    child_guard.wait_success("_cutover-exec-green")?;

    let total = t_total_end.saturating_duration_since(t_start);
    let quiesce = t_first_ping_all.saturating_duration_since(t_start);
    Ok(SingleCutoverSample {
        total_cutover_ms: total.as_secs_f64() * 1_000.0,
        quiesce_pause_us: quiesce.as_secs_f64() * 1_000_000.0,
        state_bytes,
        scm_batches: 0,
        rollback_ready: false,
    })
}

// ============================================================================
// Internal Helper Subcommands (`_cutover-exec-blue`, `_cutover-exec-green`)
// ============================================================================

/// Internal helper `_cutover-exec-blue`: receives `N` worker sockets in unmeasured setup, verifies
/// pre-cutover liveness, then on `GO` serializes state into a `memfd`, clears `FD_CLOEXEC`, and
/// replaces itself in-place via `CommandExt::exec` into `_cutover-exec-green`.
pub fn run_exec_blue_helper(args: &[String]) -> Result<(), String> {
    let mut sock_path: Option<PathBuf> = None;
    let mut num_fds: usize = 0;
    let mut inflight_bytes: usize = 0;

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
            other => return Err(format!("unknown _cutover-exec-blue arg: {other}")),
        }
        i += 1;
    }

    let sock_path = sock_path.ok_or("_cutover-exec-blue requires --sock")?;
    let mut sync_sock = UnixStream::connect(&sock_path)
        .map_err(|e| format!("exec-blue connect {} failed: {e}", sock_path.display()))?;
    set_timeouts(&sync_sock)?;

    let (_setup_payload, fds) = recv_all_fds(&sync_sock, 64, num_fds)
        .map_err(|e| format!("exec-blue setup recv_all_fds failed: {e}"))?;
    if fds.len() != num_fds {
        return Err(format!(
            "exec-blue received {} fds, expected {num_fds}",
            fds.len()
        ));
    }
    let mut streams: Vec<UnixStream> = fds.into_iter().map(UnixStream::from).collect();
    for s in &streams {
        set_timeouts(s)?;
    }

    // Pre-cutover liveness check.
    for (idx, s) in streams.iter_mut().enumerate() {
        let ping = pre_ping_byte(idx);
        s.write_all(&[ping])
            .map_err(|e| format!("exec-blue pre-ping write[{idx}]: {e}"))?;
        let mut r = [0u8; 1];
        s.read_exact(&mut r)
            .map_err(|e| format!("exec-blue pre-pong read[{idx}]: {e}"))?;
        if r[0] != (ping ^ 0xFF) {
            return Err(format!("exec-blue pre-pong mismatch on fd {idx}"));
        }
    }

    // Tell harness we are prepared and wait for GO.
    sync_sock
        .write_all(&[CTRL_PREPARED])
        .map_err(|e| format!("exec-blue write PREPARED failed: {e}"))?;
    let mut go = [0u8; 1];
    sync_sock
        .read_exact(&mut go)
        .map_err(|e| format!("exec-blue read GO failed: {e}"))?;
    if go[0] != CTRL_GO {
        return Err(format!("exec-blue unexpected GO byte: 0x{:02x}", go[0]));
    }

    // === Inside measured blackout window ===
    // 1. Serialize identical state envelope into a Linux memfd.
    let envelope = WorkerStateEnvelope::build(1, num_fds);
    let encoded = envelope.encode();
    let memfd = MemfdRegion::create("rvisor-cutover-state", encoded.len())
        .map_err(|e| format!("exec-blue memfd create failed: {e}"))?;
    memfd
        .write_at(0, &encoded)
        .map_err(|e| format!("exec-blue memfd write_at failed: {e}"))?;

    // 2. Clear FD_CLOEXEC on memfd, sync_sock, and all N worker sockets so they survive execve.
    fcntl_setfd(&memfd, FdFlags::empty())
        .map_err(|e| format!("exec-blue clear CLOEXEC on memfd failed: {e}"))?;
    fcntl_setfd(&sync_sock, FdFlags::empty())
        .map_err(|e| format!("exec-blue clear CLOEXEC on sync_sock failed: {e}"))?;
    let mut fd_list = String::with_capacity(num_fds * 4);
    for (idx, s) in streams.iter().enumerate() {
        fcntl_setfd(s, FdFlags::empty())
            .map_err(|e| format!("exec-blue clear CLOEXEC on fd[{idx}] failed: {e}"))?;
        if idx > 0 {
            fd_list.push(',');
        }
        let _ = write!(fd_list, "{}", s.as_raw_fd());
    }

    // 3. Replace ourselves in-place with `_cutover-exec-green` via safe `CommandExt::exec`.
    let self_exe = env::current_exe().map_err(|e| format!("exec-blue current_exe failed: {e}"))?;
    let mut cmd = Command::new(self_exe);
    cmd.arg("_cutover-exec-green")
        .arg("--memfd")
        .arg(memfd.as_fd().as_raw_fd().to_string())
        .arg("--memfd-len")
        .arg(encoded.len().to_string())
        .arg("--sync-fd")
        .arg(sync_sock.as_raw_fd().to_string())
        .arg("--fd-list")
        .arg(fd_list)
        .arg("--inflight-bytes")
        .arg(inflight_bytes.to_string());

    let err = cmd.exec();
    Err(format!("CommandExt::exec failed: {err}"))
}

/// Internal helper `_cutover-exec-green`: adopts the inherited `memfd`, `sync_fd`, and `N` worker
/// sockets after `execve`, parses and verifies the state envelope, exchanges live ping-pong on all
/// `N` sockets, and sends `ACK`.
pub fn run_exec_green_helper(args: &[String]) -> Result<(), String> {
    let mut memfd_raw: Option<RawFd> = None;
    let mut memfd_len: usize = 0;
    let mut sync_raw: Option<RawFd> = None;
    let mut fd_list_raw: Option<String> = None;
    let mut inflight_bytes: usize = 0;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--memfd" => {
                i += 1;
                memfd_raw = Some(
                    args.get(i)
                        .ok_or("--memfd requires an fd")?
                        .parse()
                        .map_err(|e| format!("invalid --memfd: {e}"))?,
                );
            }
            "--memfd-len" => {
                i += 1;
                memfd_len = args
                    .get(i)
                    .ok_or("--memfd-len requires a length")?
                    .parse()
                    .map_err(|e| format!("invalid --memfd-len: {e}"))?;
            }
            "--sync-fd" => {
                i += 1;
                sync_raw = Some(
                    args.get(i)
                        .ok_or("--sync-fd requires an fd")?
                        .parse()
                        .map_err(|e| format!("invalid --sync-fd: {e}"))?,
                );
            }
            "--fd-list" => {
                i += 1;
                fd_list_raw = Some(args.get(i).ok_or("--fd-list requires a list")?.clone());
            }
            "--inflight-bytes" => {
                i += 1;
                inflight_bytes = args
                    .get(i)
                    .ok_or("--inflight-bytes requires a count")?
                    .parse()
                    .map_err(|e| format!("invalid --inflight-bytes: {e}"))?;
            }
            other => return Err(format!("unknown _cutover-exec-green arg: {other}")),
        }
        i += 1;
    }

    let memfd_raw = memfd_raw.ok_or("_cutover-exec-green requires --memfd")?;
    let sync_raw = sync_raw.ok_or("_cutover-exec-green requires --sync-fd")?;
    let fd_list_raw = fd_list_raw.ok_or("_cutover-exec-green requires --fd-list")?;

    let mut raw_fds = Vec::new();
    for tok in fd_list_raw.split(',') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        let fd: RawFd = tok
            .parse()
            .map_err(|e| format!("invalid fd in --fd-list `{tok}`: {e}"))?;
        raw_fds.push(fd);
    }

    // Adopt inherited FDs safely (zero unsafe!) using Linux `pidfd_open(self) + pidfd_getfd`.
    let (memfd_owned, sync_owned, worker_owned) =
        adopt_inherited_fds(memfd_raw, sync_raw, &raw_fds)?;

    let memfd = MemfdRegion::from_fd(memfd_owned)
        .map_err(|e| format!("exec-green MemfdRegion::from_fd failed: {e}"))?;
    let payload = memfd
        .read_at_private(0, memfd_len)
        .map_err(|e| format!("exec-green memfd read_at_private failed: {e}"))?;
    drop(memfd);

    let envelope = WorkerStateEnvelope::decode(&payload)?;
    if envelope.entries.len() != worker_owned.len() {
        return Err(format!(
            "exec-green envelope entries {} != inherited fds {}",
            envelope.entries.len(),
            worker_owned.len()
        ));
    }

    let mut sync_sock = UnixStream::from(sync_owned);
    set_timeouts(&sync_sock)?;
    let mut streams: Vec<UnixStream> = worker_owned.into_iter().map(UnixStream::from).collect();
    for s in &streams {
        set_timeouts(s)?;
    }

    // Verify optional in-flight bytes queued before execve.
    if inflight_bytes > 0 {
        let mut buf = vec![0u8; inflight_bytes];
        for (idx, s) in streams.iter_mut().enumerate() {
            s.read_exact(&mut buf)
                .map_err(|e| format!("exec-green inflight read[{idx}]: {e}"))?;
            let expected = inflight_pattern(idx, inflight_bytes);
            if buf != expected {
                return Err(format!(
                    "exec-green inflight continuity mismatch on fd {idx}"
                ));
            }
        }
    }

    // Immediately send live post-cutover ping on all N inherited FDs.
    for (idx, s) in streams.iter_mut().enumerate() {
        let ping = envelope.entries[idx].expected_ping;
        s.write_all(&[ping])
            .map_err(|e| format!("exec-green ping write[{idx}]: {e}"))?;
    }

    // Verify pong on all N FDs.
    for (idx, s) in streams.iter_mut().enumerate() {
        let mut pong = [0u8; 1];
        s.read_exact(&mut pong)
            .map_err(|e| format!("exec-green pong read[{idx}]: {e}"))?;
        let expected = envelope.entries[idx].expected_pong;
        if pong[0] != expected {
            return Err(format!(
                "exec-green pong mismatch on fd {idx}: got 0x{:02x}, expected 0x{:02x}",
                pong[0], expected
            ));
        }
    }

    // Send ACK on inherited sync socket.
    sync_sock
        .write_all(&[CTRL_ACK])
        .map_err(|e| format!("exec-green write ACK failed: {e}"))?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn adopt_inherited_fds(
    memfd_raw: RawFd,
    sync_raw: RawFd,
    worker_raws: &[RawFd],
) -> Result<(OwnedFd, OwnedFd, Vec<OwnedFd>), String> {
    use rustix::process::{PidfdFlags, PidfdGetfdFlags, getpid, pidfd_getfd, pidfd_open};

    let self_pidfd = pidfd_open(getpid(), PidfdFlags::empty())
        .map_err(|e| format!("pidfd_open(self) failed: {e}"))?;
    let memfd = pidfd_getfd(&self_pidfd, memfd_raw, PidfdGetfdFlags::empty())
        .map_err(|e| format!("pidfd_getfd(memfd={memfd_raw}) failed: {e}"))?;
    let sync = pidfd_getfd(&self_pidfd, sync_raw, PidfdGetfdFlags::empty())
        .map_err(|e| format!("pidfd_getfd(sync={sync_raw}) failed: {e}"))?;
    let mut workers = Vec::with_capacity(worker_raws.len());
    for &raw in worker_raws {
        let owned = pidfd_getfd(&self_pidfd, raw, PidfdGetfdFlags::empty())
            .map_err(|e| format!("pidfd_getfd(worker={raw}) failed: {e}"))?;
        workers.push(owned);
    }
    Ok((memfd, sync, workers))
}

#[cfg(not(target_os = "linux"))]
fn adopt_inherited_fds(
    _memfd_raw: RawFd,
    _sync_raw: RawFd,
    _worker_raws: &[RawFd],
) -> Result<(OwnedFd, OwnedFd, Vec<OwnedFd>), String> {
    Err("execve inherited-FD adoption without unsafe requires Linux pidfd_getfd".into())
}
