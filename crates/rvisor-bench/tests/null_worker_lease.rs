#![forbid(unsafe_code)]

//! Live integration test verifying that `rvisor-bench null-worker` automatically
//! renews its worker lease with a real `rvisor-infra-scheduler` across multiple
//! renewal intervals and stays active (not fenced) past the initial lease window.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::{
    DrainRequest, FrameHeader, LeaseTerm, MAX_FRAME_PAYLOAD_LEN, WorkerId, WorkerMessage,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-bench-lease-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Child);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn child process");
        Self(child)
    }

    fn is_alive(&mut self) -> bool {
        self.0.try_wait().expect("try_wait child").is_none()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn scheduler_bin() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let bench_bin = PathBuf::from(env!("CARGO_BIN_EXE_rvisor-bench"));
        let dir = bench_bin.parent().expect("profile dir").to_path_buf();
        let sched = dir.join(format!(
            "rvisor-infra-scheduler{}",
            std::env::consts::EXE_SUFFIX
        ));
        if sched.is_file() {
            return sched;
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut cmd = Command::new(env!("CARGO"));
        cmd.current_dir(root)
            .args(["build", "--bin", "rvisor-infra-scheduler"]);
        if dir.file_name().is_some_and(|n| n == "release") {
            cmd.arg("--release");
        }
        let status = cmd.status().expect("run cargo build for scheduler");
        assert!(
            status.success(),
            "building rvisor-infra-scheduler failed: {status}"
        );
        assert!(
            sched.is_file(),
            "expected rvisor-infra-scheduler at {}",
            sched.display()
        );
        sched
    })
    .clone()
}

fn wait_for_addr_file(path: &Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(raw) = fs::read_to_string(path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "scheduler addr file {} not ready within {timeout:?}",
        path.display()
    );
}

fn read_raw_frame(
    stream: &mut TcpStream,
) -> std::io::Result<Option<(Vec<u8>, FrameHeader, WorkerMessage)>> {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    let mut read = 0usize;
    while read < hdr_buf.len() {
        match stream.read(&mut hdr_buf[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(None);
                }
                return Err(std::io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "truncated frame header",
                ));
            }
            Ok(n) => read += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e)
                if read == 0
                    && matches!(
                        e.kind(),
                        ErrorKind::UnexpectedEof
                            | ErrorKind::ConnectionReset
                            | ErrorKind::ConnectionAborted
                            | ErrorKind::BrokenPipe
                    ) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e),
        }
    }

    let hdr = FrameHeader::decode(&hdr_buf)
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    let payload_len = hdr.payload_len as usize;
    assert!(
        payload_len <= MAX_FRAME_PAYLOAD_LEN as usize,
        "oversized frame payload {payload_len}"
    );
    let mut raw = Vec::with_capacity(FrameHeader::WIRE_LEN + payload_len);
    raw.extend_from_slice(&hdr_buf);
    raw.resize(FrameHeader::WIRE_LEN + payload_len, 0);
    stream.read_exact(&mut raw[FrameHeader::WIRE_LEN..])?;
    let msg =
        WorkerMessage::decode_payload(hdr.version, hdr.msg_type, &raw[FrameHeader::WIRE_LEN..])
            .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e.to_string()))?;
    Ok(Some((raw, hdr, msg)))
}

#[derive(Default)]
struct ProxyStats {
    worker_listen_addr: Option<String>,
    worker_id: Option<WorkerId>,
    lease_term: Option<LeaseTerm>,
    renew_requests: u64,
    draining_renew_requests: u64,
    renew_accepted: u64,
    renew_rejected: u64,
}

#[test]
fn null_worker_renews_lease_against_live_scheduler_without_fencing() {
    let dir = TempDir::new("live-sched");
    let addr_file = dir.path().join("scheduler.addr");
    let state_dir = dir.path().join("scheduler-state");

    let mut sched = ChildGuard::spawn(
        Command::new(scheduler_bin())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--addr-file")
            .arg(&addr_file)
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--lease-duration-ms")
            .arg("1500")
            .arg("--fence-margin-ms")
            .arg("300"),
    );

    let sched_addr = wait_for_addr_file(&addr_file, Duration::from_secs(10));

    // Transparent framed TCP proxy so we can observe LeaseRenewRequest / LeaseRenewResponse
    // traffic and learn the null-worker's ephemeral `--listen` address without TOCTOU.
    let proxy_listener = TcpListener::bind("127.0.0.1:0").expect("bind proxy");
    let proxy_addr = proxy_listener.local_addr().expect("proxy local_addr");
    let stats = Arc::new(Mutex::new(ProxyStats::default()));
    let stop = Arc::new(AtomicBool::new(false));

    let proxy_stats = Arc::clone(&stats);
    let proxy_stop = Arc::clone(&stop);
    let sched_addr_clone = sched_addr.clone();
    let proxy_handle = thread::spawn(move || {
        proxy_listener
            .set_nonblocking(true)
            .expect("proxy nonblocking");
        let accept_deadline = Instant::now() + Duration::from_secs(10);
        let mut client = loop {
            match proxy_listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < accept_deadline => {
                    if proxy_stop.load(Ordering::Acquire) {
                        return;
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("proxy accept failed: {e}"),
            }
        };
        client.set_nonblocking(false).expect("client blocking");
        let _ = client.set_nodelay(true);
        let _ = client.set_read_timeout(Some(Duration::from_millis(200)));

        let mut upstream = TcpStream::connect(&sched_addr_clone).expect("connect scheduler");
        let _ = upstream.set_nodelay(true);
        let _ = upstream.set_read_timeout(Some(Duration::from_millis(200)));

        let mut client_w = client.try_clone().expect("clone client");
        let mut upstream_r = upstream.try_clone().expect("clone upstream");

        let s_up = Arc::clone(&proxy_stats);
        let stop_up = Arc::clone(&proxy_stop);
        let up_to_down = thread::spawn(move || {
            while !stop_up.load(Ordering::Acquire) {
                match read_raw_frame(&mut upstream_r) {
                    Ok(Some((raw, _hdr, msg))) => {
                        {
                            let mut st = s_up.lock().unwrap();
                            match msg {
                                WorkerMessage::JoinResponse(ref r) => {
                                    st.worker_id = Some(r.worker_id);
                                    st.lease_term = Some(r.lease_term);
                                }
                                WorkerMessage::LeaseRenewResponse(ref r) => {
                                    if r.accepted {
                                        st.renew_accepted += 1;
                                    } else {
                                        st.renew_rejected += 1;
                                    }
                                }
                                _ => {}
                            }
                        }
                        if client_w.write_all(&raw).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                        continue;
                    }
                    Err(_) => break,
                }
            }
            let _ = client_w.shutdown(Shutdown::Both);
        });

        while !proxy_stop.load(Ordering::Acquire) {
            match read_raw_frame(&mut client) {
                Ok(Some((raw, _hdr, msg))) => {
                    {
                        let mut st = proxy_stats.lock().unwrap();
                        match msg {
                            WorkerMessage::JoinRequest(ref r) => {
                                st.worker_listen_addr = Some(r.listen_addr.clone());
                            }
                            WorkerMessage::LeaseRenewRequest(ref r) => {
                                st.renew_requests += 1;
                                if r.draining {
                                    st.draining_renew_requests += 1;
                                }
                            }
                            _ => {}
                        }
                    }
                    if upstream.write_all(&raw).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    continue;
                }
                Err(_) => break,
            }
        }
        let _ = upstream.shutdown(Shutdown::Both);
        let _ = up_to_down.join();
    });

    let mut nw = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-bench"))
            .arg("null-worker")
            .arg("--control-plane")
            .arg(proxy_addr.to_string())
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--identity")
            .arg("null-worker-lease-it"),
    );

    // Wait for join to complete.
    let join_deadline = Instant::now() + Duration::from_secs(5);
    let (worker_listen_addr, worker_id, lease_term) = loop {
        {
            let st = stats.lock().unwrap();
            if let (Some(addr), Some(wid), Some(lt)) =
                (&st.worker_listen_addr, st.worker_id, st.lease_term)
            {
                break (addr.clone(), wid, lt);
            }
        }
        assert!(
            Instant::now() < join_deadline,
            "null-worker did not complete join within 5s"
        );
        thread::sleep(Duration::from_millis(10));
    };

    // Wait >2.5s across multiple 600ms renewal intervals (well past the 1200ms fenced
    // window and 1500ms full scheduler lease duration).
    thread::sleep(Duration::from_millis(2_700));

    assert!(
        sched.is_alive(),
        "rvisor-infra-scheduler exited unexpectedly"
    );
    assert!(
        nw.is_alive(),
        "rvisor-bench null-worker exited unexpectedly"
    );

    {
        let st = stats.lock().unwrap();
        assert!(
            st.renew_requests >= 3,
            "expected at least 3 LeaseRenewRequests over 2.7s, got {}",
            st.renew_requests
        );
        assert!(
            st.renew_accepted >= 3,
            "expected at least 3 accepted LeaseRenewResponses from scheduler, got {}",
            st.renew_accepted
        );
        assert_eq!(
            st.renew_rejected, 0,
            "expected 0 rejected LeaseRenewResponses, got {}",
            st.renew_rejected
        );
    }

    // Prove null-worker is still active and NOT self-fenced by sending a direct DrainRequest
    // on its `--listen` socket; a self-fenced worker would reply `accepted: false`.
    let mut direct = TcpStream::connect(&worker_listen_addr).expect("connect null-worker --listen");
    direct
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("set read timeout");
    direct
        .set_write_timeout(Some(Duration::from_secs(3)))
        .expect("set write timeout");
    let drain_req = WorkerMessage::DrainRequest(DrainRequest {
        lease_term,
        deadline_ms: 5_000,
    });
    let encoded = drain_req.encode_frame(77).expect("encode DrainRequest");
    direct.write_all(&encoded).expect("write DrainRequest");
    let (_, hdr, msg) = read_raw_frame(&mut direct)
        .expect("read DrainResponse")
        .expect("DrainResponse frame");
    assert_eq!(hdr.correlation_id, 77);
    assert!(
        matches!(
            msg,
            WorkerMessage::DrainResponse(r) if r.worker_id == worker_id && r.accepted
        ),
        "expected accepted DrainResponse from active (non-fenced) null-worker, got {msg:?}"
    );
    drop(direct);

    // Wait for one subsequent renewal and verify it propagates `draining: true` to the scheduler.
    let drain_renew_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if stats.lock().unwrap().draining_renew_requests >= 1 {
            break;
        }
        assert!(
            Instant::now() < drain_renew_deadline,
            "expected null-worker to emit a draining LeaseRenewRequest after DrainRequest"
        );
        thread::sleep(Duration::from_millis(20));
    }

    stop.store(true, Ordering::Release);
    drop(nw);
    drop(sched);
    let _ = proxy_handle.join();
}
