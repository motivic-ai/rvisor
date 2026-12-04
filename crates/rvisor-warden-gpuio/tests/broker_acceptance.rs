//! Multi-process acceptance test suite for `rvisor-warden-gpuio`.
//!
//! Covers:
//! - Real `rvisor-warden-gpuio` child process lifecycle and readiness signaling
//! - Real Linux `OpenDevice`, `CloseFd`, `FIONREAD` / invalid `ENOTTY` ioctls, path allowlist
//! - Single protocol version (`PROTOCOL_VERSION`), rejecting any other version on both sides
//! - `SCM_RIGHTS` `ImportFd` / `ExportFd` and `MapTransient` / `UnmapTransient`
//! - Strict > 1 MiB ioctl parameter cap and arena bounds rejection
//! - Saturated blocking-ioctl worker pool never stalling control ops or `AttachStandby`
//! - Edge-triggered poll latching across live upgrade (standby cannot steal before commit)
//! - `PollNotifier` readiness pipes: only the `Active` warden is woken, promotion wakes the
//!   new one, and a connection's pipe hits EOF when it ends
//! - Full two-phase live warden upgrade (`AttachStandby` -> `CommitActive` -> `Detach`)
//! - Crash teardown (with no standby -> broker closes FDs & exits 0; with standby -> survives)
//! - Struct-embedded descriptor/pointer patches applied only to a broker-private block copy
//!
//! Test isolation: every test creates a unique temp directory keyed by PID + atomic counter,
//! allocates a unique fixed arena base VA slot, and tracks every child process in an RAII guard.

#![cfg(target_os = "linux")]

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use rvisor_warden_gpuio::{
    AttachRole, BrokerClient, BrokerConfig, BrokerError, BrokerServer, DEFAULT_ARENA_BASE,
    DEFAULT_MAX_IOCTL_PARAM_LEN, IoctlExecutor, PROTOCOL_VERSION, WardenRole,
};

static DIR_COUNTER: AtomicU64 = AtomicU64::new(1);
static ARENA_SLOT_COUNTER: AtomicU64 = AtomicU64::new(1);

#[allow(clippy::unnecessary_cast)]
const IOCTL_FIONREAD: u64 = libc::FIONREAD as u64;
#[allow(clippy::unnecessary_cast)]
const IOCTL_TIOCGWINSZ: u64 = libc::TIOCGWINSZ as u64;

/// Returns a unique, page-aligned fixed arena base VA per test so parallel tests inside the
/// same `cargo test` runner never collide on `MAP_FIXED_NOREPLACE`.
fn next_test_arena_base() -> u64 {
    let slot = ARENA_SLOT_COUNTER.fetch_add(1, Ordering::Relaxed);
    0x0000_3400_0000_0000 + slot * 0x1000_0000 // 256 MiB stride
}

/// Unique temporary directory removed automatically on drop.
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("rvisor-gpuio-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).expect("create unique test tempdir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// RAII guard for a spawned `rvisor-warden-gpuio` child process.
/// Ensures no child process is leaked if an assertion panics.
struct BrokerChild {
    child: Option<Child>,
    socket_path: PathBuf,
    ready_line: String,
}

impl BrokerChild {
    fn spawn(
        dir: &TempDir,
        arena_base: u64,
        arena_size: usize,
        workers: usize,
        extra_args: &[&str],
    ) -> Self {
        let socket_path = dir.join("broker.sock");
        let bin = env!("CARGO_BIN_EXE_rvisor-warden-gpuio");

        let mut cmd = Command::new(bin);
        cmd.args([
            "--socket",
            socket_path.to_str().unwrap(),
            "--arena-base",
            &format!("{arena_base:#x}"),
            "--arena-size",
            &arena_size.to_string(),
            "--workers",
            &workers.to_string(),
            "--allow-prefix",
            "/dev",
            "--allow-prefix",
            dir.path().to_str().unwrap(),
        ]);
        cmd.args(extra_args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        let mut child = cmd.spawn().expect("spawn rvisor-warden-gpuio binary");
        let stdout = child.stdout.take().expect("piped stdout");
        let mut broker = Self {
            child: Some(child),
            socket_path,
            ready_line: String::new(),
        };
        BufReader::new(stdout)
            .read_line(&mut broker.ready_line)
            .expect("read broker readiness line");
        assert!(
            broker.ready_line.starts_with("READY "),
            "expected READY line from broker, got: `{}`",
            broker.ready_line
        );
        broker
    }

    /// The broker's connection threads: one for each connection whose handler has not returned.
    fn conn_threads(&self) -> usize {
        let pid = self.child.as_ref().expect("child still tracked").id();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if let Some(count) = scan_conn_threads(pid) {
                return count;
            }
            assert!(
                Instant::now() < deadline,
                "the broker's threads kept changing"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    fn is_running(&mut self) -> bool {
        let child = self.child.as_mut().expect("child still tracked");
        child.try_wait().expect("try_wait").is_none()
    }

    fn wait_exit_within(&mut self, timeout: Duration) -> ExitStatus {
        let child = self.child.as_mut().expect("child still tracked");
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                self.child = None;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "broker child did not exit within {timeout:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for BrokerChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// `None` when a thread's name could not be read because the thread was gone: the listing is
/// then not a count of anything.
fn scan_conn_threads(pid: u32) -> Option<usize> {
    let mut count = 0;
    for task in fs::read_dir(format!("/proc/{pid}/task")).expect("list broker threads") {
        let comm = task.expect("broker thread entry").path().join("comm");
        match fs::read_to_string(comm) {
            Ok(comm) => count += usize::from(comm.starts_with("gpuio-conn-")),
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ESRCH) =>
            {
                return None;
            }
            Err(e) => panic!("read broker thread name: {e}"),
        }
    }
    Some(count)
}

fn create_pipe() -> (OwnedFd, OwnedFd) {
    let mut fds = [-1i32; 2];
    // SAFETY: `fds` is a valid 2-element stack array.
    let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    assert_eq!(rc, 0, "pipe2 failed");
    // SAFETY: `pipe2` returned two newly opened descriptors.
    unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
}

fn create_eventfd() -> OwnedFd {
    // SAFETY: `eventfd` takes no pointer arguments.
    let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
    assert!(fd >= 0, "eventfd failed");
    // SAFETY: `fd >= 0` is newly created.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

fn create_memfd(size: usize) -> OwnedFd {
    let name = CString::new("test-memfd").unwrap();
    // SAFETY: Valid NUL-terminated name.
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    assert!(fd >= 0, "memfd_create failed");
    // SAFETY: `fd >= 0` is newly created.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: Valid open memfd.
    assert_eq!(
        unsafe { libc::ftruncate(owned.as_raw_fd(), size as libc::off_t) },
        0
    );
    owned
}

fn write_all_fd(fd: RawFd, data: &[u8]) {
    let mut off = 0;
    while off < data.len() {
        // SAFETY: Valid open FD and readable slice.
        let n = unsafe { libc::write(fd, data[off..].as_ptr().cast(), data.len() - off) };
        assert!(n > 0, "write_all_fd failed");
        off += n as usize;
    }
}

fn mkfifo(path: &Path) {
    let cpath = CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: Valid NUL-terminated path.
    let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed for {}", path.display());
}

#[test]
fn spawn_open_devices_real_ioctls_and_errno_propagation() {
    let dir = TempDir::new("basic");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(
        &dir,
        arena_base,
        4 * 1024 * 1024,
        4,
        &["--job-id", "job-001g000000000033"],
    );
    assert!(broker.ready_line.contains(&format!("{arena_base:#x}")));

    let client = BrokerClient::connect(broker.socket_path()).expect("connect active");
    assert_eq!(client.role(), WardenRole::Active);
    assert_eq!(client.epoch(), 1);
    assert_eq!(client.arena().base(), arena_base);
    assert_eq!(client.ping(0x1234_5678).unwrap(), 0x1234_5678);

    let state = client.get_state().unwrap();
    assert_eq!(state.protocol_version, PROTOCOL_VERSION);
    assert_eq!(state.job_id, JobId::new(3, 99));
    assert_eq!(state.epoch, 1);
    assert_eq!(state.worker_count, 4);
    assert_eq!(state.max_ioctl_param_len, DEFAULT_MAX_IOCTL_PARAM_LEN);
    assert!(state.has_active);
    assert!(!state.has_standby);

    // Listening socket permissions must be restricted to owner-only (0o600).
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(broker.socket_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "broker socket permissions must be 0o600");
    }

    // Open real char devices /dev/null and /dev/zero.
    let null_fd = client.open_device("/dev/null", libc::O_RDWR).unwrap();
    let zero_fd = client.open_device("/dev/zero", libc::O_RDONLY).unwrap();
    assert_ne!(null_fd, zero_fd);

    // Path allowlist enforcement: outside prefix, relative, traversal, symlink escape, ENOENT.
    assert!(matches!(
        client.open_device("/etc/passwd", libc::O_RDONLY),
        Err(BrokerError::PathNotAllowed(_))
    ));
    assert!(matches!(
        client.open_device("dev/null", libc::O_RDONLY),
        Err(BrokerError::PathNotAllowed(_))
    ));
    assert!(matches!(
        client.open_device("/dev/../etc/passwd", libc::O_RDONLY),
        Err(BrokerError::PathNotAllowed(_))
    ));
    let escape_link = dir.join("escape-link");
    symlink("/etc/passwd", &escape_link).unwrap();
    assert!(matches!(
        client.open_device(&escape_link, libc::O_RDONLY),
        Err(BrokerError::PathNotAllowed(_))
    ));
    let missing_err = client
        .open_device(dir.join("does-not-exist"), libc::O_RDONLY)
        .unwrap_err();
    assert_eq!(missing_err.raw_os_error(), Some(libc::ENOENT));

    // Real ioctl on a FIFO opened via OpenDevice: write 42 bytes and query FIONREAD via arena.
    let fifo_path = dir.join("test.fifo");
    mkfifo(&fifo_path);
    let fifo_bfd = client
        .open_device(&fifo_path, libc::O_RDONLY | libc::O_NONBLOCK)
        .unwrap();
    let mut fifo_writer = fs::OpenOptions::new()
        .write(true)
        .open(&fifo_path)
        .expect("open fifo writer");
    fifo_writer.write_all(&[0xABu8; 42]).unwrap();

    let lease = client.arena().alloc(4).unwrap();
    let res = client
        .ioctl_with_lease(fifo_bfd, IOCTL_FIONREAD, &lease)
        .expect("FIONREAD on FIFO via SHM ring");
    assert_eq!(res.ret, 0);
    assert_eq!(lease.read_i32(0).unwrap(), 42);

    // Same FIONREAD over explicit UDS fallback path.
    let uds_res = client
        .ioctl_via_uds(fifo_bfd, IOCTL_FIONREAD, lease.offset() as u64, 4)
        .expect("FIONREAD via UDS fallback");
    assert_eq!(uds_res.ret, 0);
    assert_eq!(lease.read_i32(0).unwrap(), 42);

    // Invalid ioctl on /dev/null must propagate raw host errno ENOTTY.
    let winsz_lease = client.arena().alloc(16).unwrap();
    let err = client
        .ioctl_with_lease(null_fd, IOCTL_TIOCGWINSZ, &winsz_lease)
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENOTTY));

    // CloseFd removes the descriptor; reusing it must return InvalidFd.
    client.close_fd(zero_fd).unwrap();
    assert_eq!(
        client.close_fd(zero_fd),
        Err(BrokerError::InvalidFd(zero_fd.0))
    );
    assert_eq!(
        client.ioctl_with_lease(zero_fd, IOCTL_FIONREAD, &lease),
        Err(BrokerError::InvalidFd(zero_fd.0))
    );

    drop(lease);
    drop(winsz_lease);
    client.detach().unwrap();

    let status = broker.wait_exit_within(Duration::from_secs(5));
    assert!(status.success(), "broker exited with {status}");
    assert!(
        !broker.socket_path().exists(),
        "socket path should be unlinked on clean exit"
    );
}

#[test]
fn server_and_client_reject_wrong_protocol_versions() {
    use rvisor_warden_gpuio::{AttachReply, BrokerErrorCode, Request, Response};
    use std::os::unix::net::{UnixListener, UnixStream};

    let dir = TempDir::new("versions");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, 2, &[]);

    for bad in [0, PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1] {
        let raw = UnixStream::connect(broker.socket_path()).unwrap();
        let (resp, fds) = raw_call(
            &raw,
            &Request::Attach {
                role: AttachRole::Active,
            },
            bad,
            1,
        );
        assert!(
            matches!(
                resp,
                Response::Error {
                    code: BrokerErrorCode::UnsupportedVersion,
                    errno,
                    ..
                } if errno == i32::from(bad)
            ),
            "bad version {bad}: {resp:?}"
        );
        assert!(fds.is_empty());
        assert!(broker.is_running());
    }

    let mut raw = UnixStream::connect(broker.socket_path()).unwrap();
    let (resp, _fds) = raw_call(
        &raw,
        &Request::Attach {
            role: AttachRole::Active,
        },
        PROTOCOL_VERSION,
        1,
    );
    assert!(matches!(resp, Response::Attach(_)));

    for bad in [0, PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1] {
        let mut bad_standby = UnixStream::connect(broker.socket_path()).unwrap();
        let (resp, fds) = raw_call(
            &bad_standby,
            &Request::Attach {
                role: AttachRole::Standby,
            },
            bad,
            1,
        );
        assert!(
            matches!(
                resp,
                Response::Error {
                    code: BrokerErrorCode::UnsupportedVersion,
                    errno,
                    ..
                } if errno == i32::from(bad)
            ),
            "bad standby version {bad}: {resp:?}"
        );
        assert!(fds.is_empty());
        let mut eof = [0u8; 1];
        bad_standby
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        assert_eq!(bad_standby.read(&mut eof).unwrap(), 0);
        assert!(broker.is_running());
    }

    let (state_resp, state_fds) = raw_call(&raw, &Request::GetState, PROTOCOL_VERSION, 2);
    assert!(state_fds.is_empty());
    assert!(matches!(
        state_resp,
        Response::State(s) if s.has_active && !s.has_standby
    ));

    let standby = BrokerClient::attach_standby(broker.socket_path()).unwrap();
    assert_eq!(
        standby.get_state().unwrap().protocol_version,
        PROTOCOL_VERSION
    );

    let bad_mid = PROTOCOL_VERSION - 1;
    let (resp, fds) = raw_call(&raw, &Request::Ping { nonce: 7 }, bad_mid, 3);
    assert!(
        matches!(
            resp,
            Response::Error {
                code: BrokerErrorCode::UnsupportedVersion,
                errno,
                ..
            } if errno == i32::from(bad_mid)
        ),
        "mid-session bad version {bad_mid}: {resp:?}"
    );
    assert!(fds.is_empty());
    let mut eof = [0u8; 1];
    raw.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    assert_eq!(raw.read(&mut eof).unwrap(), 0);
    drop(raw);
    standby.detach().unwrap();
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());

    for bad in [0, PROTOCOL_VERSION - 1, PROTOCOL_VERSION + 1] {
        let fake_sock = dir.join(&format!("fake-v{bad}.sock"));
        let listener = UnixListener::bind(&fake_sock).unwrap();
        let server = thread::spawn(move || {
            let (conn, _) = listener.accept().unwrap();
            let _ = raw_recv_frame_with_fds(conn.as_raw_fd());
            let reply = Response::Attach(AttachReply {
                epoch: 1,
                role: WardenRole::Active,
                arena_base: DEFAULT_ARENA_BASE,
                arena_size: 4096,
                max_ioctl_param_len: DEFAULT_MAX_IOCTL_PARAM_LEN,
                has_ring: false,
            });
            let (mut hdr, payload) = reply.encode(1, 0).unwrap();
            hdr.version = bad;
            write_all_fd(conn.as_raw_fd(), &hdr.encode());
            write_all_fd(conn.as_raw_fd(), &payload);
        });
        assert_eq!(
            BrokerClient::connect(&fake_sock).err(),
            Some(BrokerError::UnsupportedVersion {
                found: bad,
                expected: PROTOCOL_VERSION,
            })
        );
        server.join().unwrap();
    }
}

#[test]
fn scm_rights_import_export_and_transient_map_unmap() {
    let dir = TempDir::new("scm-map");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 4 * 1024 * 1024, 2, &[]);

    let client = BrokerClient::connect(broker.socket_path()).unwrap();

    // Create a memfd with known bytes, import via SCM_RIGHTS, then export back and verify.
    let memfd = create_memfd(8192);
    let payload = b"rvisor-gpuio-scm-rights-payload-0123456789";
    write_all_fd(memfd.as_raw_fd(), payload);

    let bfd = client.import_fd(memfd.as_fd()).expect("ImportFd memfd");
    let exported = client.export_fd(bfd).expect("ExportFd memfd");

    let mut exported_file = File::from(exported);
    let mut read_back = vec![0u8; payload.len()];
    // Seek to 0 since memfd shares the open file description offset.
    use std::io::{Seek, SeekFrom};
    exported_file.seek(SeekFrom::Start(0)).unwrap();
    exported_file.read_exact(&mut read_back).unwrap();
    assert_eq!(read_back.as_slice(), payload);

    // MapTransient / UnmapTransient.
    let map_info = client
        .map_transient(bfd, 0, 4096, (libc::PROT_READ | libc::PROT_WRITE) as u32)
        .expect("MapTransient");
    assert_ne!(map_info.broker_va, 0);
    assert_eq!(map_info.len, 4096);
    assert_eq!(client.get_state().unwrap().transient_mapping_count, 1);

    // PROT_EXEC and unaligned offsets must be rejected.
    assert!(matches!(
        client.map_transient(bfd, 0, 4096, (libc::PROT_READ | libc::PROT_EXEC) as u32),
        Err(BrokerError::InvalidArgument(_))
    ));
    assert!(matches!(
        client.map_transient(bfd, 123, 4096, libc::PROT_READ as u32),
        Err(BrokerError::InvalidArgument(_))
    ));

    client.unmap_transient(map_info.mapping_id).unwrap();
    assert_eq!(client.get_state().unwrap().transient_mapping_count, 0);
    assert_eq!(
        client.unmap_transient(map_info.mapping_id),
        Err(BrokerError::MappingNotFound(map_info.mapping_id.0))
    );

    // Verify nested broker-VA pointer layout inside the fixed-address arena.
    let mut lease = client.arena().alloc(256).unwrap();
    let nested_ptr = lease.broker_va_at(128).unwrap();
    assert_eq!(nested_ptr, arena_base + lease.offset() as u64 + 128);
    lease.write_u64(0, nested_ptr).unwrap();
    assert_eq!(lease.read_u64(0).unwrap(), nested_ptr);
    drop(lease);

    client.detach().unwrap();
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());
}

#[test]
fn rejects_ioctl_params_over_1_mib_and_out_of_bounds_arena_ranges() {
    let dir = TempDir::new("bounds");
    let arena_base = next_test_arena_base();
    let arena_size = 4 * 1024 * 1024;
    let mut broker = BrokerChild::spawn(&dir, arena_base, arena_size, 2, &[]);

    let client = BrokerClient::connect(broker.socket_path()).unwrap();
    let null_fd = client.open_device("/dev/null", libc::O_RDWR).unwrap();

    // > 1 MiB (including 1 GiB debug control size) must be refused on both SHM ring and UDS.
    let over_1mib = DEFAULT_MAX_IOCTL_PARAM_LEN + 1;
    let one_gib: u32 = 1024 * 1024 * 1024;
    assert!(matches!(
        client.ioctl(null_fd, IOCTL_TIOCGWINSZ, 0, over_1mib),
        Err(BrokerError::ParamTooLarge { .. })
    ));
    assert!(matches!(
        client.ioctl(null_fd, IOCTL_TIOCGWINSZ, 0, one_gib),
        Err(BrokerError::ParamTooLarge { .. })
    ));
    assert!(matches!(
        client.ioctl_via_uds(null_fd, IOCTL_TIOCGWINSZ, 0, one_gib),
        Err(BrokerError::ParamTooLarge { .. })
    ));

    // Out-of-bounds offset + len inside arena must be refused.
    assert!(matches!(
        client.ioctl(null_fd, IOCTL_TIOCGWINSZ, (arena_size - 32) as u64, 64),
        Err(BrokerError::ArenaOutOfBounds { .. })
    ));
    assert!(matches!(
        client.ioctl_via_uds(null_fd, IOCTL_TIOCGWINSZ, u64::MAX - 16, 64),
        Err(BrokerError::ArenaOutOfBounds { .. })
    ));

    // Exactly 1 MiB passes broker validation and reaches host ioctl (ENOTTY on /dev/null).
    let lease_1mib = client
        .arena()
        .alloc(DEFAULT_MAX_IOCTL_PARAM_LEN as usize)
        .unwrap();
    let err = client
        .ioctl_with_lease(null_fd, IOCTL_TIOCGWINSZ, &lease_1mib)
        .unwrap_err();
    assert_eq!(err.raw_os_error(), Some(libc::ENOTTY));
    drop(lease_1mib);

    client.detach().unwrap();
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());
}

/// Deterministic blocking ioctl executor for proving that saturating the bounded worker pool
/// never stalls control-plane operations (`Ping`, `GetState`, `AttachStandby`).
struct BlockingTestExecutor {
    entered: AtomicUsize,
    gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl IoctlExecutor for BlockingTestExecutor {
    unsafe fn execute(
        &self,
        _raw_fd: RawFd,
        request: u64,
        _arg: *mut libc::c_void,
        _arena_len: u32,
    ) -> rvisor_warden_gpuio::Result<i32> {
        self.entered.fetch_add(1, Ordering::SeqCst);
        let (lock, cv) = &*self.gate;
        let mut released = lock.lock().unwrap();
        while !*released {
            released = cv.wait(released).unwrap();
        }
        Ok(request as i32)
    }
}

#[test]
fn blocking_ioctls_on_saturated_worker_pool_do_not_stall_control_or_standby() {
    let dir = TempDir::new("blocking-pool");
    let sock = dir.join("broker.sock");
    let arena_base = next_test_arena_base();

    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let exec = Arc::new(BlockingTestExecutor {
        entered: AtomicUsize::new(0),
        gate: Arc::clone(&gate),
    });

    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = arena_base;
    cfg.arena_size = 2 * 1024 * 1024;
    cfg.workers = 2; // Bounded pool of exactly 2 workers.

    let server = BrokerServer::bind_with_executor(cfg, Arc::clone(&exec) as Arc<dyn IoctlExecutor>)
        .expect("bind test broker");
    let server_thread = thread::spawn(move || server.run().expect("broker run"));

    let active = Arc::new(BrokerClient::connect(&sock).unwrap());
    let null_fd = active.open_device("/dev/null", libc::O_RDONLY).unwrap();

    // Launch 3 concurrent blocking ioctls against the 2-worker pool (saturating both workers + 1 queued).
    let mut ioctl_threads = Vec::new();
    for req_code in [101u64, 102, 103] {
        let c = Arc::clone(&active);
        ioctl_threads.push(thread::spawn(move || {
            let lease = c.arena().alloc(64).unwrap();
            c.ioctl_with_lease(null_fd, req_code, &lease).unwrap().ret
        }));
    }

    // Wait until BOTH worker threads are confirmed blocked inside `execute()`.
    let deadline = Instant::now() + Duration::from_secs(5);
    while exec.entered.load(Ordering::SeqCst) < 2 {
        assert!(
            Instant::now() < deadline,
            "workers never entered blocking ioctl"
        );
        thread::sleep(Duration::from_millis(2));
    }

    // While ALL workers are blocked, control plane & AttachStandby must remain responsive.
    let t0 = Instant::now();
    assert_eq!(active.ping(42).unwrap(), 42);
    let st = active.get_state().unwrap();
    assert_eq!(st.worker_count, 2);

    let standby = BrokerClient::attach_standby(&sock).expect("AttachStandby while workers blocked");
    assert_eq!(standby.ping(77).unwrap(), 77);
    assert_eq!(standby.get_state().unwrap().your_role, WardenRole::Standby);
    let _exported = standby
        .export_fd(null_fd)
        .expect("Standby ExportFd while workers blocked");
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "control operations stalled behind blocking ioctls: {:?}",
        t0.elapsed()
    );

    // Release the blocking ioctl gate; all 3 ioctls must finish with exact return values.
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let mut rets: Vec<i32> = ioctl_threads
        .into_iter()
        .map(|h| h.join().unwrap())
        .collect();
    rets.sort_unstable();
    assert_eq!(rets, vec![101, 102, 103]);

    standby.detach().unwrap();
    Arc::try_unwrap(active).ok().unwrap().detach().unwrap();
    server_thread.join().unwrap();
}

#[test]
fn concurrent_real_ioctls_in_child_broker_with_parallel_control_ops() {
    let dir = TempDir::new("concurrent-real");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 4 * 1024 * 1024, 4, &[]);

    let client = Arc::new(BrokerClient::connect(broker.socket_path()).unwrap());
    let (rfd, wfd) = create_pipe();
    write_all_fd(wfd.as_raw_fd(), b"0123456789abcdef"); // 16 bytes
    let pipe_bfd = client.import_fd(rfd.as_fd()).unwrap();

    let barrier = Arc::new(Barrier::new(9));
    let mut handles = Vec::new();
    for _ in 0..8 {
        let c = Arc::clone(&client);
        let b = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            b.wait();
            for _ in 0..100 {
                let lease = c.arena().alloc(64).unwrap();
                let res = c
                    .ioctl_with_lease(pipe_bfd, IOCTL_FIONREAD, &lease)
                    .unwrap();
                assert_eq!(res.ret, 0);
                assert_eq!(lease.read_i32(0).unwrap(), 16);
            }
        }));
    }

    barrier.wait();
    for i in 0..50u64 {
        assert_eq!(client.ping(i).unwrap(), i);
    }
    for h in handles {
        h.join().unwrap();
    }

    drop(wfd);
    drop(rfd);
    Arc::try_unwrap(client).ok().unwrap().detach().unwrap();
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());
}

#[test]
fn edge_triggered_poll_latch_survives_upgrade_and_standby_cannot_steal() {
    let dir = TempDir::new("poll-latch");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 4 * 1024 * 1024, 4, &[]);

    let warden_a = BrokerClient::connect(broker.socket_path()).unwrap();
    let efd = create_eventfd();
    let efd_bfd = warden_a.import_fd(efd.as_fd()).unwrap();
    warden_a.arm_poll(efd_bfd, libc::POLLIN as u32).unwrap();

    // Attach Standby Warden B before readiness event fires.
    let warden_b = BrokerClient::attach_standby(broker.socket_path()).unwrap();

    // Trigger edge readiness during handover, wait for broker epoll thread to latch it,
    // then drain the underlying eventfd so only the broker's latch remembers the event.
    let one: u64 = 1;
    write_all_fd(efd.as_raw_fd(), &one.to_le_bytes());

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let snap = warden_b.get_state().unwrap();
        let entry = snap.fds.iter().find(|f| f.fd == efd_bfd).unwrap();
        if (entry.poll_latched_events & libc::POLLIN as u32) != 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "broker did not latch POLLIN event"
        );
        thread::sleep(Duration::from_millis(5));
    }

    // Drain eventfd directly; non-latched poll() would now report 0.
    let mut drained = 0u64;
    // SAFETY: `drained` is a valid 8-byte stack buffer matching `eventfd` read contract.
    let n = unsafe { libc::read(efd.as_raw_fd(), (&mut drained as *mut u64).cast(), 8) };
    assert_eq!(n, 8);
    assert_eq!(drained, 1);

    // Standby MUST NOT be able to steal the latched event or re-arm poll before CommitActive.
    assert_eq!(
        warden_b.take_poll_latch(efd_bfd),
        Err(BrokerError::StandbyRestricted)
    );
    assert_eq!(
        warden_b.arm_poll(efd_bfd, libc::POLLIN as u32),
        Err(BrokerError::StandbyRestricted)
    );

    // Promote Warden B to Active; old Warden A can no longer take the latch.
    let new_epoch = warden_b.commit_active().unwrap();
    assert_eq!(new_epoch, 2);
    assert_eq!(
        warden_a.take_poll_latch(efd_bfd),
        Err(BrokerError::NotActive)
    );
    warden_a.detach().unwrap();

    // New Active Warden B retrieves the intact latched event!
    let latch = warden_b.take_poll_latch(efd_bfd).unwrap();
    assert_ne!(latch.events & libc::POLLIN as u32, 0);
    assert!(latch.latch_count >= 1);

    // Subsequent TakePollLatch returns 0 once consumed.
    let empty = warden_b.take_poll_latch(efd_bfd).unwrap();
    assert_eq!(empty.events, 0);

    warden_b.detach().unwrap();
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());
}

/// Reads what is buffered on `pipe` once it is readable: `Some(0)` is EOF, `None` a timeout.
fn notified_within(pipe: &OwnedFd, timeout_ms: i32) -> Option<usize> {
    let mut pfd = libc::pollfd {
        fd: pipe.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is one valid `pollfd`.
    if unsafe { libc::poll(&mut pfd, 1, timeout_ms) } <= 0 {
        return None;
    }
    let mut buf = [0u8; 64];
    // SAFETY: `buf` is a valid writable buffer; the pipe is readable so this does not block.
    let n = unsafe { libc::read(pipe.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
    Some(usize::try_from(n).expect("read notifier pipe"))
}

fn raise_event(efd: &OwnedFd) {
    write_all_fd(efd.as_raw_fd(), &1u64.to_le_bytes());
}

fn drain_eventfd(efd: &OwnedFd) {
    let mut val = 0u64;
    // SAFETY: `val` is a valid 8-byte buffer; the eventfd is non-blocking.
    let _ = unsafe { libc::read(efd.as_raw_fd(), (&mut val as *mut u64).cast(), 8) };
}

#[test]
fn poll_notifier_wakes_only_active_warden_across_upgrade_and_eofs_on_detach() {
    let dir = TempDir::new("poll-notifier");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, 2, &[]);

    let warden_a = BrokerClient::connect(broker.socket_path()).unwrap();
    let pipe_a = warden_a.poll_notifier().unwrap();
    // Taking over notifications signals once, then stays quiet until a latch is set.
    assert!(notified_within(&pipe_a, 2000).is_some_and(|n| n > 0));
    assert_eq!(notified_within(&pipe_a, 50), None);

    let efd = create_eventfd();
    let bfd = warden_a.import_fd(efd.as_fd()).unwrap();
    warden_a.arm_poll(bfd, libc::POLLIN as u32).unwrap();
    raise_event(&efd);
    assert!(notified_within(&pipe_a, 2000).is_some_and(|n| n > 0));
    assert_ne!(
        warden_a.take_poll_latch(bfd).unwrap().events & libc::POLLIN as u32,
        0
    );
    drain_eventfd(&efd);
    assert_eq!(warden_a.take_poll_latch(bfd).unwrap().events, 0);

    let unpromoted = BrokerClient::attach_standby(broker.socket_path()).unwrap();
    let unpromoted_pipe = unpromoted.poll_notifier().unwrap();
    assert_eq!(notified_within(&unpromoted_pipe, 50), None);
    unpromoted.detach().unwrap();
    assert_eq!(
        notified_within(&unpromoted_pipe, 2000),
        Some(0),
        "EOF after unpromoted standby detach"
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while warden_a.get_state().unwrap().has_standby {
        assert!(
            Instant::now() < deadline,
            "standby did not clear after detach"
        );
        thread::sleep(Duration::from_millis(5));
    }

    // A standby is not woken; the active warden still is.
    let warden_b = BrokerClient::attach_standby(broker.socket_path()).unwrap();
    let pipe_b = warden_b.poll_notifier().unwrap();
    raise_event(&efd);
    assert!(notified_within(&pipe_a, 2000).is_some_and(|n| n > 0));
    assert_eq!(notified_within(&pipe_b, 50), None);
    drain_eventfd(&efd);

    // Promotion wakes the new active warden, which finds the latch set during handover.
    warden_b.commit_active().unwrap();
    assert!(notified_within(&pipe_b, 2000).is_some_and(|n| n > 0));
    assert_ne!(
        warden_b.take_poll_latch(bfd).unwrap().events & libc::POLLIN as u32,
        0
    );
    warden_a.detach().unwrap();
    assert_eq!(notified_within(&pipe_a, 2000), Some(0), "EOF after detach");

    raise_event(&efd);
    assert!(notified_within(&pipe_b, 2000).is_some_and(|n| n > 0));
    warden_b.detach().unwrap();
    assert_eq!(notified_within(&pipe_b, 2000), Some(0), "EOF after detach");
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());
}

/// Sends `req` on a raw connection with `hdr.version = version` and decodes the reply.
fn raw_call(
    stream: &std::os::unix::net::UnixStream,
    req: &rvisor_warden_gpuio::Request,
    version: u16,
    corr: u64,
) -> (rvisor_warden_gpuio::Response, Vec<OwnedFd>) {
    use rvisor_warden_gpuio::{FrameHeader, Response};
    let (mut hdr, payload) = req.encode(corr).unwrap();
    hdr.version = version;
    write_all_fd(stream.as_raw_fd(), &hdr.encode());
    write_all_fd(stream.as_raw_fd(), &payload);
    let (buf, fds) = raw_recv_frame_with_fds(stream.as_raw_fd());
    let rhdr = FrameHeader::decode(&buf[..FrameHeader::WIRE_LEN].try_into().unwrap()).unwrap();
    (
        Response::decode(&rhdr, &buf[FrameHeader::WIRE_LEN..]).unwrap(),
        fds,
    )
}

#[test]
fn poll_notifier_refused_when_taken_twice() {
    let dir = TempDir::new("poll-notifier-twice");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, 2, &[]);

    let client = BrokerClient::connect(broker.socket_path()).unwrap();
    let pipe = client.poll_notifier().unwrap();
    assert!(notified_within(&pipe, 2000).is_some_and(|n| n > 0));
    assert!(matches!(
        client.poll_notifier(),
        Err(BrokerError::InvalidArgument(_))
    ));
    assert_eq!(
        notified_within(&pipe, 50),
        None,
        "first pipe must not hit EOF"
    );

    client.detach().unwrap();
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());
}

#[test]
fn full_two_phase_live_warden_upgrade_enforces_standby_and_demoted_invariants() {
    let dir = TempDir::new("upgrade");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 4 * 1024 * 1024, 4, &[]);

    // Warden A attaches Active and establishes live state: device FD, imported pipe FD,
    // imported memfd with transient mapping, and live data inside the shared parameter arena.
    let warden_a = BrokerClient::connect(broker.socket_path()).unwrap();
    let dev_fd = warden_a.open_device("/dev/null", libc::O_RDWR).unwrap();

    let (pipe_r, pipe_w) = create_pipe();
    write_all_fd(pipe_w.as_raw_fd(), b"survives-upgrade-payload!"); // 25 bytes
    let pipe_bfd = warden_a.import_fd(pipe_r.as_fd()).unwrap();

    let memfd = create_memfd(4096);
    let mem_bfd = warden_a.import_fd(memfd.as_fd()).unwrap();
    let map_info = warden_a
        .map_transient(
            mem_bfd,
            0,
            4096,
            (libc::PROT_READ | libc::PROT_WRITE) as u32,
        )
        .unwrap();

    let arena_sentinel = b"warden-a-live-arena-contents-9876543210";
    {
        let mut lease = warden_a
            .arena()
            .alloc_at(8192, arena_sentinel.len())
            .unwrap();
        lease.write(0, arena_sentinel).unwrap();
    }

    // Duplicate Active attach must fail with AlreadyActive.
    assert_eq!(
        BrokerClient::connect(broker.socket_path()).err(),
        Some(BrokerError::AlreadyActive)
    );

    // Warden B attaches as Standby.
    let warden_b = BrokerClient::attach_standby(broker.socket_path()).unwrap();
    assert_eq!(warden_b.role(), WardenRole::Standby);
    assert_eq!(warden_b.epoch(), 1);

    // Second Standby must fail with StandbyAlreadyAttached.
    assert_eq!(
        BrokerClient::attach_standby(broker.socket_path()).err(),
        Some(BrokerError::StandbyAlreadyAttached)
    );

    // Standby read-only operations MUST succeed.
    assert_eq!(warden_b.ping(0xCAFE).unwrap(), 0xCAFE);
    let b_state = warden_b.get_state().unwrap();
    assert_eq!(b_state.your_role, WardenRole::Standby);
    assert_eq!(b_state.epoch, 1);
    assert!(b_state.has_active);
    assert!(b_state.has_standby);
    assert_eq!(b_state.fds.len(), 3);
    assert_eq!(b_state.transient_mapping_count, 1);
    let exported_pipe = warden_b.export_fd(pipe_bfd).expect("Standby ExportFd");
    drop(exported_pipe);

    // Standby MUST be rejected with StandbyRestricted on every mutating operation.
    assert_eq!(
        warden_b.open_device("/dev/zero", libc::O_RDONLY),
        Err(BrokerError::StandbyRestricted)
    );
    assert_eq!(
        warden_b.close_fd(dev_fd),
        Err(BrokerError::StandbyRestricted)
    );
    assert_eq!(
        warden_b.ioctl(pipe_bfd, IOCTL_FIONREAD, 0, 4),
        Err(BrokerError::StandbyRestricted)
    );
    assert_eq!(
        warden_b.ioctl_via_uds(pipe_bfd, IOCTL_FIONREAD, 0, 4),
        Err(BrokerError::StandbyRestricted)
    );
    assert_eq!(
        warden_b.import_fd(memfd.as_fd()),
        Err(BrokerError::StandbyRestricted)
    );
    assert_eq!(
        warden_b.map_transient(mem_bfd, 0, 4096, libc::PROT_READ as u32),
        Err(BrokerError::StandbyRestricted)
    );
    assert_eq!(
        warden_b.unmap_transient(map_info.mapping_id),
        Err(BrokerError::StandbyRestricted)
    );
    assert_eq!(
        warden_b.arm_poll(pipe_bfd, libc::POLLIN as u32),
        Err(BrokerError::StandbyRestricted)
    );
    assert_eq!(
        warden_b.take_poll_latch(pipe_bfd),
        Err(BrokerError::StandbyRestricted)
    );

    // Active Warden A calling CommitActive must fail with NotStandby.
    assert_eq!(warden_a.commit_active(), Err(BrokerError::NotStandby));

    // Phase 2: Standby B atomically commits to Active (epoch 1 -> 2).
    let epoch = warden_b.commit_active().expect("CommitActive");
    assert_eq!(epoch, 2);
    assert_eq!(warden_b.role(), WardenRole::Active);

    // Demoted Warden A MUST now be rejected on all mutations (both SHM ring and UDS!).
    assert_eq!(
        warden_a.ioctl(pipe_bfd, IOCTL_FIONREAD, 0, 4),
        Err(BrokerError::NotActive)
    );
    assert_eq!(
        warden_a.ioctl_via_uds(pipe_bfd, IOCTL_FIONREAD, 0, 4),
        Err(BrokerError::NotActive)
    );
    assert_eq!(
        warden_a.open_device("/dev/zero", libc::O_RDONLY),
        Err(BrokerError::NotActive)
    );
    assert_eq!(warden_a.close_fd(dev_fd), Err(BrokerError::NotActive));
    assert_eq!(
        warden_a.import_fd(memfd.as_fd()),
        Err(BrokerError::NotActive)
    );
    assert_eq!(
        warden_a.map_transient(mem_bfd, 0, 4096, libc::PROT_READ as u32),
        Err(BrokerError::NotActive)
    );
    assert_eq!(
        warden_a.unmap_transient(map_info.mapping_id),
        Err(BrokerError::NotActive)
    );
    assert_eq!(
        warden_a.arm_poll(pipe_bfd, libc::POLLIN as u32),
        Err(BrokerError::NotActive)
    );
    assert_eq!(
        warden_a.take_poll_latch(pipe_bfd),
        Err(BrokerError::NotActive)
    );
    assert_eq!(warden_a.get_state().unwrap().your_role, WardenRole::Demoted);

    // Warden A detaches cleanly; broker stays alive for Warden B.
    warden_a.detach().unwrap();
    assert!(broker.is_running());

    // Warden B sees intact arena contents and seamlessly uses the SAME BrokerFds & mappings!
    let mut verify_arena = vec![0u8; arena_sentinel.len()];
    {
        let lease = warden_b
            .arena()
            .alloc_at(8192, arena_sentinel.len())
            .unwrap();
        lease.read(0, &mut verify_arena).unwrap();
    }
    assert_eq!(verify_arena.as_slice(), arena_sentinel);

    let lease = warden_b.arena().alloc(4).unwrap();
    let res = warden_b
        .ioctl_with_lease(pipe_bfd, IOCTL_FIONREAD, &lease)
        .expect("Warden B FIONREAD on surviving pipe FD via new SHM ring");
    assert_eq!(res.ret, 0);
    assert_eq!(lease.read_i32(0).unwrap(), 25);
    drop(lease);

    warden_b.unmap_transient(map_info.mapping_id).unwrap();
    warden_b.close_fd(dev_fd).unwrap();

    // Warden B disconnects abruptly (drop without Detach) -> last-detach teardown exits 0.
    drop(warden_b);
    let status = broker.wait_exit_within(Duration::from_secs(5));
    assert!(
        status.success(),
        "broker should exit 0 after last warden drops: {status}"
    );
}

#[test]
fn crash_teardown_without_standby_closes_host_fds_and_exits_cleanly() {
    let dir = TempDir::new("crash-no-standby");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, 2, &[]);

    let (pipe_r, pipe_w) = create_pipe();
    let warden_a = BrokerClient::connect(broker.socket_path()).unwrap();
    let _broker_wfd = warden_a.import_fd(pipe_w.as_fd()).unwrap();
    // Drop our local write end so ONLY the broker child holds the pipe write end open.
    drop(pipe_w);

    // Simulate abrupt warden crash by dropping the client without calling Detach.
    drop(warden_a);

    // Broker must exit cleanly (code 0) and close all host FDs, causing EOF on `pipe_r`.
    let status = broker.wait_exit_within(Duration::from_secs(5));
    assert!(status.success(), "broker exited with {status}");

    let mut read_file = File::from(pipe_r);
    let mut buf = [0u8; 8];
    let n = read_file
        .read(&mut buf)
        .expect("read from pipe after broker exit");
    assert_eq!(n, 0, "expected EOF proving broker closed its host FD");
}

#[test]
fn crash_of_active_warden_with_standby_present_keeps_broker_alive_for_commit() {
    let dir = TempDir::new("crash-with-standby");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, 2, &[]);

    let (pipe_r, pipe_w) = create_pipe();
    write_all_fd(pipe_w.as_raw_fd(), b"hello-after-crash"); // 17 bytes

    let warden_a = BrokerClient::connect(broker.socket_path()).unwrap();
    let pipe_bfd = warden_a.import_fd(pipe_r.as_fd()).unwrap();
    let warden_b = BrokerClient::attach_standby(broker.socket_path()).unwrap();

    // Active Warden A crashes abruptly (drops socket without Detach).
    drop(warden_a);

    // Wait until broker observes Warden A's disconnect; broker MUST stay alive for Standby B.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let st = warden_b.get_state().unwrap();
        if !st.has_active {
            assert!(st.has_standby);
            assert_eq!(st.your_role, WardenRole::Standby);
            assert_eq!(st.fds.len(), 1);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "broker did not detect active crash"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(broker.is_running());

    // Standby B commits to Active and uses the surviving pipe FD.
    let epoch = warden_b.commit_active().unwrap();
    assert_eq!(epoch, 2);
    let lease = warden_b.arena().alloc(4).unwrap();
    let res = warden_b
        .ioctl_with_lease(pipe_bfd, IOCTL_FIONREAD, &lease)
        .unwrap();
    assert_eq!(res.ret, 0);
    assert_eq!(lease.read_i32(0).unwrap(), 17);
    drop(lease);

    // When Warden B disconnects, no Active or Standby remains -> broker exits cleanly 0.
    drop(warden_b);
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());
}

#[test]
fn abandon_by_a_demoted_warden_leaves_the_new_actives_descriptors() {
    let dir = TempDir::new("abandon-demoted");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, 2, &[]);

    let (pipe_r, pipe_w) = create_pipe();
    write_all_fd(pipe_w.as_raw_fd(), b"kept-by-green"); // 13 bytes

    let warden_a = BrokerClient::connect(broker.socket_path()).unwrap();
    let notifier_a = warden_a.poll_notifier().unwrap();
    assert!(notified_within(&notifier_a, 2000).is_some_and(|n| n > 0));
    let pipe_bfd = warden_a.import_fd(pipe_r.as_fd()).unwrap();
    let warden_b = BrokerClient::attach_standby(broker.socket_path()).unwrap();
    warden_b.commit_active().unwrap();
    assert_eq!(warden_a.get_state().unwrap().your_role, WardenRole::Demoted);
    assert_eq!(broker.conn_threads(), 2);

    warden_a.abandon();
    assert_eq!(warden_a.close_fd(pipe_bfd), Err(BrokerError::Closed));
    assert_eq!(
        notified_within(&notifier_a, 2000),
        Some(0),
        "EOF once the broker has seen the abandoned connection end"
    );
    // The handler drops its notifier before it detaches the connection, so wait for it to return.
    let deadline = Instant::now() + Duration::from_secs(2);
    while broker.conn_threads() != 1 {
        assert!(
            Instant::now() < deadline,
            "the abandoned connection's handler did not return"
        );
        thread::sleep(Duration::from_millis(5));
    }

    let st = warden_b.get_state().unwrap();
    assert!(st.has_active);
    assert_eq!(st.your_role, WardenRole::Active);
    assert_eq!(st.fds.len(), 1);
    assert!(broker.is_running());
    let lease = warden_b.arena().alloc(4).unwrap();
    let res = warden_b
        .ioctl_with_lease(pipe_bfd, IOCTL_FIONREAD, &lease)
        .unwrap();
    assert_eq!(res.ret, 0);
    assert_eq!(lease.read_i32(0).unwrap(), 13);
    drop(lease);

    // The last attached warden abandons: the broker tears down as for any other end.
    warden_b.abandon();
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());
}

#[test]
fn abandon_by_the_active_warden_keeps_descriptors_for_a_standby_to_commit() {
    let dir = TempDir::new("abandon-active");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, 2, &[]);

    let (pipe_r, pipe_w) = create_pipe();
    write_all_fd(pipe_w.as_raw_fd(), b"kept-for-commit"); // 15 bytes

    let warden_a = BrokerClient::connect(broker.socket_path()).unwrap();
    let pipe_bfd = warden_a.import_fd(pipe_r.as_fd()).unwrap();
    let warden_b = BrokerClient::attach_standby(broker.socket_path()).unwrap();

    warden_a.abandon();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let st = warden_b.get_state().unwrap();
        if !st.has_active {
            assert!(st.has_standby);
            assert_eq!(st.fds.len(), 1);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "broker did not see the abandoned active connection end"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(broker.is_running());

    assert_eq!(warden_b.commit_active().unwrap(), 2);
    let lease = warden_b.arena().alloc(4).unwrap();
    let res = warden_b
        .ioctl_with_lease(pipe_bfd, IOCTL_FIONREAD, &lease)
        .unwrap();
    assert_eq!(res.ret, 0);
    assert_eq!(lease.read_i32(0).unwrap(), 15);
    drop(lease);

    drop(warden_b);
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());
}

#[test]
fn standby_crash_before_commit_leaves_active_intact_and_allows_replacement_standby() {
    let dir = TempDir::new("standby-crash");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, 2, &[]);

    let warden_a = BrokerClient::connect(broker.socket_path()).unwrap();
    let standby_b = BrokerClient::attach_standby(broker.socket_path()).unwrap();
    assert!(warden_a.get_state().unwrap().has_standby);

    // Standby B crashes before CommitActive.
    drop(standby_b);

    let deadline = Instant::now() + Duration::from_secs(2);
    while warden_a.get_state().unwrap().has_standby {
        assert!(
            Instant::now() < deadline,
            "broker did not clear crashed standby"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(broker.is_running());
    assert_eq!(warden_a.ping(123).unwrap(), 123);

    // A fresh Standby C can now attach and commit cleanly.
    let standby_c = BrokerClient::attach_standby(broker.socket_path()).unwrap();
    assert_eq!(standby_c.commit_active().unwrap(), 2);
    warden_a.detach().unwrap();
    standby_c.detach().unwrap();
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());
}

/// RAII guard for arbitrary helper child processes spawned by acceptance tests.
struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn wait_success(&mut self) {
        let mut child = self.0.take().expect("child already reaped");
        let status = child.wait().expect("wait helper child");
        assert!(status.success(), "helper child failed: {status}");
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

/// Subprocess entry point invoked via `std::env::current_exe()` for true multi-process
/// tests (separate address spaces, `DEFAULT_ARENA_BASE`, and `SIGKILL` crash teardown)
/// without calling `fork()` inside a multi-threaded test runner.
#[test]
fn subproc_warden_helper() {
    let Ok(role) = std::env::var("RVISOR_GPUIO_HELPER_ROLE") else {
        return;
    };
    let sock = PathBuf::from(std::env::var("RVISOR_GPUIO_HELPER_SOCK").unwrap());
    let marker = PathBuf::from(std::env::var("RVISOR_GPUIO_HELPER_MARKER").unwrap());
    let gate = PathBuf::from(std::env::var("RVISOR_GPUIO_HELPER_GATE").unwrap());
    let done = std::env::var("RVISOR_GPUIO_HELPER_DONE")
        .ok()
        .map(PathBuf::from);

    match role.as_str() {
        "upgrade_a" => {
            let client_a = BrokerClient::connect(&sock).expect("proc A connect");
            assert_eq!(client_a.arena().base(), DEFAULT_ARENA_BASE);
            let dev_fd = client_a
                .open_device("/dev/null", libc::O_RDWR)
                .expect("proc A open /dev/null");
            {
                let mut lease = client_a
                    .arena()
                    .alloc_at(4096, 11)
                    .expect("proc A alloc_at");
                lease.write(0, b"from-proc-A").expect("proc A write arena");
            }
            fs::write(&marker, dev_fd.0.to_string()).unwrap();

            // Wait for proc B to finish CommitActive before verifying demotion and detaching.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !gate.exists() {
                assert!(
                    Instant::now() < deadline,
                    "proc A timed out waiting for gate"
                );
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(
                client_a.open_device("/dev/zero", libc::O_RDONLY),
                Err(BrokerError::NotActive)
            );
            client_a.detach().expect("proc A detach");
            if let Some(done_path) = done {
                fs::write(done_path, "detached").unwrap();
            }
        }
        "upgrade_b" => {
            let shared_fd_num: u32 = fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
            let shared_dev_fd = rvisor_warden_gpuio::BrokerFd(shared_fd_num);

            let client_b = BrokerClient::attach_standby(&sock).expect("proc B standby");
            assert_eq!(client_b.arena().base(), DEFAULT_ARENA_BASE);
            assert_eq!(
                client_b.close_fd(shared_dev_fd),
                Err(BrokerError::StandbyRestricted)
            );
            let epoch = client_b.commit_active().expect("proc B commit");
            assert_eq!(epoch, 2);
            fs::write(&gate, "committed").unwrap();

            // Wait for demoted proc A to verify NotActive and detach cleanly before proc B exits.
            if let Some(done_path) = done {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !done_path.exists() {
                    assert!(
                        Instant::now() < deadline,
                        "proc B timed out waiting for proc A detach"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
            }

            let mut arena_buf = [0u8; 11];
            {
                let lease = client_b
                    .arena()
                    .alloc_at(4096, 11)
                    .expect("proc B alloc_at");
                lease.read(0, &mut arena_buf).expect("proc B read arena");
            }
            assert_eq!(&arena_buf, b"from-proc-A");
            client_b
                .close_fd(shared_dev_fd)
                .expect("proc B close surviving FD");
            client_b.detach().expect("proc B detach");
        }
        "sigkill_victim" => {
            let client = BrokerClient::connect(&sock).expect("victim connect");
            let _dev = client
                .open_device("/dev/null", libc::O_RDWR)
                .expect("victim open /dev/null");
            fs::write(&marker, "attached").unwrap();
            // Sleep until parent sends SIGKILL.
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        "blocking_broker" => {
            let mut cfg = BrokerConfig::new(&sock);
            cfg.arena_base = std::env::var("RVISOR_GPUIO_HELPER_ARENA_BASE")
                .unwrap()
                .parse()
                .unwrap();
            cfg.arena_size = 2 * 1024 * 1024;
            cfg.workers = 3;
            let exec = Arc::new(MarkThenHangExecutor { marker });
            let server = BrokerServer::bind_with_executor(cfg, exec).expect("bind helper broker");
            fs::write(&gate, "bound").unwrap();
            server.run().expect("helper broker run");
        }
        other => panic!("unknown helper role: {other}"),
    }
}

/// Marks each request when a worker enters the ioctl, then never returns.
struct MarkThenHangExecutor {
    marker: PathBuf,
}

impl IoctlExecutor for MarkThenHangExecutor {
    unsafe fn execute(
        &self,
        _raw_fd: RawFd,
        request: u64,
        _arg: *mut libc::c_void,
        _arena_len: u32,
    ) -> rvisor_warden_gpuio::Result<i32> {
        fs::write(self.marker.with_extension(request.to_string()), "entered").unwrap();
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }
}

fn spawn_blocking_broker(dir: &TempDir) -> ChildGuard {
    let sock = dir.join("broker.sock");
    let entered = dir.join("ioctl_entered");
    let bound = dir.join("bound");

    let broker = ChildGuard::new(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "subproc_warden_helper", "--nocapture"])
            .env("RVISOR_GPUIO_HELPER_ROLE", "blocking_broker")
            .env("RVISOR_GPUIO_HELPER_SOCK", &sock)
            .env("RVISOR_GPUIO_HELPER_MARKER", &entered)
            .env("RVISOR_GPUIO_HELPER_GATE", &bound)
            .env(
                "RVISOR_GPUIO_HELPER_ARENA_BASE",
                next_test_arena_base().to_string(),
            )
            .spawn()
            .expect("spawn helper broker"),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !bound.exists() {
        assert!(Instant::now() < deadline, "helper broker never bound");
        thread::sleep(Duration::from_millis(5));
    }
    broker
}

#[test]
fn ring_ioctl_fails_when_broker_process_is_killed_mid_call() {
    let dir = TempDir::new("broker-killed-mid-ioctl");
    let mut broker = spawn_blocking_broker(&dir);
    let client = Arc::new(BrokerClient::connect(dir.join("broker.sock")).unwrap());
    let null_fd = client.open_device("/dev/null", libc::O_RDONLY).unwrap();

    let (tx, rx) = mpsc::channel();
    let c = Arc::clone(&client);
    thread::spawn(move || {
        let lease = c.arena().alloc(64).unwrap();
        let _ = tx.send(c.ioctl_with_lease(null_fd, 1, &lease));
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while !dir.join("ioctl_entered.1").exists() {
        assert!(Instant::now() < deadline, "ioctl never reached the broker");
        thread::sleep(Duration::from_millis(5));
    }

    broker.kill_and_wait();

    let res = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("ring ioctl still waiting 5 s after the broker was killed");
    assert_eq!(res, Err(BrokerError::Closed));

    let lease = client.arena().alloc(64).unwrap();
    assert_eq!(
        client.ioctl_with_lease(null_fd, 2, &lease),
        Err(BrokerError::Closed)
    );
}

#[test]
fn abandon_releases_control_and_ring_waiters_with_a_stopped_broker() {
    use rvisor_warden_gpuio::{IoctlPatch, MAX_IOCTL_PATCHES};

    let dir = TempDir::new("broker-abandon");
    let broker = spawn_blocking_broker(&dir);
    let client = Arc::new(BrokerClient::connect(dir.join("broker.sock")).unwrap());
    let fd = client.open_device("/dev/null", libc::O_RDONLY).unwrap();
    let mut waiters = Vec::new();
    for request in 1..=3 {
        let c = Arc::clone(&client);
        waiters.push(thread::spawn(move || {
            if request == 1 {
                c.ioctl(fd, request, 0, 0)
            } else {
                c.ioctl_via_uds(fd, request, 0, 0)
            }
        }));
    }
    let deadline = Instant::now() + Duration::from_secs(10);
    for request in 1..=3 {
        let entered = dir.join(&format!("ioctl_entered.{request}"));
        while !entered.exists() {
            assert!(Instant::now() < deadline, "ioctl {request} never entered");
            thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(waiters.iter().all(|w| !w.is_finished()));
    let pid = broker.0.as_ref().unwrap().id() as libc::pid_t;
    // SAFETY: the guard owns this unreaped child, so its PID cannot be reused.
    assert_eq!(unsafe { libc::kill(pid, libc::SIGSTOP) }, 0);
    let stat_path = format!("/proc/{pid}/stat");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stat = fs::read_to_string(&stat_path).expect("read helper broker state");
        let (_, fields) = stat.rsplit_once(')').expect("helper broker stat comm");
        if fields.split_ascii_whitespace().next() == Some("T") {
            break;
        }
        assert!(Instant::now() < deadline, "helper broker never stopped");
        thread::sleep(Duration::from_millis(5));
    }

    let (done, finished) = mpsc::channel();
    let abandon = thread::spawn(move || {
        client.abandon();
        assert!(matches!(client.arena().alloc(64), Err(BrokerError::Closed)));
        for waiter in waiters {
            assert_eq!(waiter.join().unwrap(), Err(BrokerError::Closed));
        }
        client.abandon();
        assert_eq!(client.close_fd(fd), Err(BrokerError::Closed));
        let patches = [IoctlPatch::NONE; MAX_IOCTL_PATCHES];
        assert_eq!(
            client.ioctl_patched(fd, 4, 0, 8, patches),
            Err(BrokerError::Closed)
        );
        assert_eq!(
            Arc::into_inner(client).unwrap().detach(),
            Err(BrokerError::Closed)
        );
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(Duration::from_secs(10))
        .expect("still waiting after abandon");
    abandon.join().unwrap();
}

#[test]
fn real_separate_warden_processes_map_default_arena_base_and_upgrade() {
    let dir = TempDir::new("default-base-multiprocess");
    let mut broker = BrokerChild::spawn(&dir, DEFAULT_ARENA_BASE, 2 * 1024 * 1024, 2, &[]);
    let exe = std::env::current_exe().unwrap();
    let marker = dir.join("fd_marker");
    let gate = dir.join("commit_gate");
    let done = dir.join("a_detached");

    let mut proc_a = ChildGuard::new(
        Command::new(&exe)
            .args(["--exact", "subproc_warden_helper", "--nocapture"])
            .env("RVISOR_GPUIO_HELPER_ROLE", "upgrade_a")
            .env("RVISOR_GPUIO_HELPER_SOCK", broker.socket_path())
            .env("RVISOR_GPUIO_HELPER_MARKER", &marker)
            .env("RVISOR_GPUIO_HELPER_GATE", &gate)
            .env("RVISOR_GPUIO_HELPER_DONE", &done)
            .spawn()
            .expect("spawn warden proc A"),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    while !marker.exists() {
        assert!(Instant::now() < deadline, "proc A did not write marker");
        thread::sleep(Duration::from_millis(5));
    }

    let mut proc_b = ChildGuard::new(
        Command::new(&exe)
            .args(["--exact", "subproc_warden_helper", "--nocapture"])
            .env("RVISOR_GPUIO_HELPER_ROLE", "upgrade_b")
            .env("RVISOR_GPUIO_HELPER_SOCK", broker.socket_path())
            .env("RVISOR_GPUIO_HELPER_MARKER", &marker)
            .env("RVISOR_GPUIO_HELPER_GATE", &gate)
            .env("RVISOR_GPUIO_HELPER_DONE", &done)
            .spawn()
            .expect("spawn warden proc B"),
    );

    proc_b.wait_success();
    proc_a.wait_success();
    assert!(broker.wait_exit_within(Duration::from_secs(5)).success());
}

#[test]
fn sigkill_of_sole_warden_process_triggers_clean_broker_exit() {
    let dir = TempDir::new("sigkill-teardown");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, 2, &[]);
    let exe = std::env::current_exe().unwrap();
    let marker = dir.join("victim_ready");
    let gate = dir.join("unused_gate");

    let mut victim = ChildGuard::new(
        Command::new(&exe)
            .args(["--exact", "subproc_warden_helper", "--nocapture"])
            .env("RVISOR_GPUIO_HELPER_ROLE", "sigkill_victim")
            .env("RVISOR_GPUIO_HELPER_SOCK", broker.socket_path())
            .env("RVISOR_GPUIO_HELPER_MARKER", &marker)
            .env("RVISOR_GPUIO_HELPER_GATE", &gate)
            .spawn()
            .expect("spawn victim warden"),
    );

    let deadline = Instant::now() + Duration::from_secs(10);
    while !marker.exists() {
        assert!(Instant::now() < deadline, "victim warden never attached");
        thread::sleep(Duration::from_millis(5));
    }

    // Send real SIGKILL to the warden OS process; broker must observe EOF and exit 0.
    victim.kill_and_wait();
    let status = broker.wait_exit_within(Duration::from_secs(5));
    assert!(
        status.success(),
        "broker exited with {status} after SIGKILL"
    );
}

#[test]
fn run_broker_library_entrypoint_signals_ready_fd_and_tears_down() {
    let dir = TempDir::new("run-broker-ready-fd");
    let sock = dir.join("broker.sock");
    let arena_base = next_test_arena_base();
    let (ready_r, ready_w) = create_pipe();

    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = arena_base;
    cfg.arena_size = 2 * 1024 * 1024;
    cfg.workers = 2;

    let broker_thread = thread::spawn(move || {
        rvisor_warden_gpuio::run_broker(cfg, Some(ready_w)).expect("run_broker")
    });

    // Reading `ready_r` to EOF succeeds only because `run_broker` writes READY and closes `ready_fd`.
    let mut ready_text = String::new();
    File::from(ready_r).read_to_string(&mut ready_text).unwrap();
    assert!(
        ready_text.starts_with("READY ") && ready_text.contains(&format!("{arena_base:#x}")),
        "unexpected ready_fd payload: `{ready_text}`"
    );

    let client = BrokerClient::connect(&sock).unwrap();
    assert_eq!(client.ping(999).unwrap(), 999);
    client.detach().unwrap();

    broker_thread.join().unwrap();
    assert!(!sock.exists());
}

/// Selective executor: `request == block_req` blocks on `gate`; all other requests complete
/// immediately while counting total executions.
struct SelectiveBlockingExecutor {
    block_req: u64,
    blocked_count: AtomicUsize,
    fast_count: AtomicUsize,
    gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
}

impl IoctlExecutor for SelectiveBlockingExecutor {
    unsafe fn execute(
        &self,
        _raw_fd: RawFd,
        request: u64,
        _arg: *mut libc::c_void,
        _arena_len: u32,
    ) -> rvisor_warden_gpuio::Result<i32> {
        if request == self.block_req {
            self.blocked_count.fetch_add(1, Ordering::SeqCst);
            let (lock, cv) = &*self.gate;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = cv.wait(released).unwrap();
            }
            Ok(request as i32)
        } else {
            self.fast_count.fetch_add(1, Ordering::SeqCst);
            Ok(request as i32)
        }
    }
}

#[test]
fn shm_ring_no_head_of_line_deadlock_with_160_fast_ioctls_behind_blocking_ioctl() {
    let dir = TempDir::new("ring-hol-regression");
    let sock = dir.join("broker.sock");
    let arena_base = next_test_arena_base();

    const SLOW_REQ: u64 = 0xDEAD;
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let exec = Arc::new(SelectiveBlockingExecutor {
        block_req: SLOW_REQ,
        blocked_count: AtomicUsize::new(0),
        fast_count: AtomicUsize::new(0),
        gate: Arc::clone(&gate),
    });

    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = arena_base;
    cfg.arena_size = 2 * 1024 * 1024;
    cfg.workers = 4;

    let server = BrokerServer::bind_with_executor(cfg, Arc::clone(&exec) as Arc<dyn IoctlExecutor>)
        .expect("bind broker");
    let server_thread = thread::spawn(move || server.run().expect("run broker"));

    let client = Arc::new(BrokerClient::connect(&sock).unwrap());
    let null_fd = client.open_device("/dev/null", libc::O_RDONLY).unwrap();

    // Hold 1 slow blocking ioctl in flight inside the SHM ring.
    let c_slow = Arc::clone(&client);
    let slow_handle = thread::spawn(move || {
        let lease = c_slow.arena().alloc(64).unwrap();
        c_slow
            .ioctl_with_lease(null_fd, SLOW_REQ, &lease)
            .unwrap()
            .ret
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while exec.blocked_count.load(Ordering::SeqCst) < 1 {
        assert!(Instant::now() < deadline, "slow ioctl never entered worker");
        thread::sleep(Duration::from_millis(2));
    }

    // Submit 160 fast ioctls (> 2.5x ring capacity of 64!) across 4 threads while slow ioctl stays blocked.
    let t0 = Instant::now();
    let mut fast_handles = Vec::new();
    for tid in 0..4u64 {
        let c = Arc::clone(&client);
        fast_handles.push(thread::spawn(move || {
            for i in 1..=40u64 {
                let req = tid * 100 + i;
                let lease = c.arena().alloc(64).unwrap();
                let res = c.ioctl_with_lease(null_fd, req, &lease).unwrap();
                assert_eq!(res.ret, req as i32);
            }
        }));
    }
    for h in fast_handles {
        h.join().unwrap();
    }
    assert!(
        t0.elapsed() < Duration::from_secs(3),
        "fast ioctls starved behind blocking ioctl: {:?}",
        t0.elapsed()
    );
    assert_eq!(exec.fast_count.load(Ordering::SeqCst), 160);

    // Release slow ioctl and verify clean completion.
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    assert_eq!(slow_handle.join().unwrap(), SLOW_REQ as i32);

    Arc::try_unwrap(client).ok().unwrap().detach().unwrap();
    server_thread.join().unwrap();
}

#[test]
fn sealed_memfds_reject_ftruncate_and_hostile_shm_revoked_clear_cannot_revive_ring() {
    use rvisor_warden_gpuio::{FrameHeader, IoctlJobRequest, IoctlRing, Request, Response};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicU32;

    let dir = TempDir::new("seal-and-hostile-revoked");
    let sock = dir.join("broker.sock");
    let arena_base = next_test_arena_base();

    let exec = Arc::new(SelectiveBlockingExecutor {
        block_req: u64::MAX,
        blocked_count: AtomicUsize::new(0),
        fast_count: AtomicUsize::new(0),
        gate: Arc::new((Mutex::new(true), std::sync::Condvar::new())),
    });

    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = arena_base;
    cfg.arena_size = 2 * 1024 * 1024;
    cfg.workers = 2;

    let server = BrokerServer::bind_with_executor(cfg, Arc::clone(&exec) as Arc<dyn IoctlExecutor>)
        .expect("bind broker");
    let server_thread = thread::spawn(move || server.run().expect("run broker"));

    // Attach Warden A via raw UDS so we retain direct access to both `arena_fd` and `ring_fd`.
    let raw_stream = UnixStream::connect(&sock).unwrap();
    let req = Request::Attach {
        role: AttachRole::Active,
    };
    let (hdr, payload) = req.encode(1).unwrap();
    write_all_fd(raw_stream.as_raw_fd(), &hdr.encode());
    write_all_fd(raw_stream.as_raw_fd(), &payload);

    // Receive AttachReply + [arena_fd, ring_fd] via raw recvmsg.
    let (resp_buf, mut fds) = raw_recv_frame_with_fds(raw_stream.as_raw_fd());
    let rhdr = FrameHeader::decode(&resp_buf[..FrameHeader::WIRE_LEN].try_into().unwrap()).unwrap();
    let resp = Response::decode(&rhdr, &resp_buf[FrameHeader::WIRE_LEN..]).unwrap();
    assert!(matches!(resp, Response::Attach(_)));
    assert_eq!(fds.len(), 2);
    let ring_fd = fds.remove(1);
    let arena_fd = fds.remove(0);

    // 1. Both arena_fd and ring_fd MUST be sealed against ftruncate (EPERM), blocking SIGBUS DoS.
    for (label, raw) in [
        ("arena_fd", arena_fd.as_raw_fd()),
        ("ring_fd", ring_fd.as_raw_fd()),
    ] {
        // SAFETY: Testing host memfd seal enforcement on valid open descriptor.
        let rc = unsafe { libc::ftruncate(raw, 0) };
        assert_eq!(rc, -1, "{label} ftruncate(0) unexpectedly succeeded");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EPERM),
            "{label} ftruncate(0) should fail with EPERM"
        );
    }

    // Open /dev/null via raw UDS on Warden A.
    let open_req = Request::OpenDevice {
        path: "/dev/null".into(),
        flags: libc::O_RDONLY as u32,
    };
    let (ohdr, opayload) = open_req.encode(2).unwrap();
    write_all_fd(raw_stream.as_raw_fd(), &ohdr.encode());
    write_all_fd(raw_stream.as_raw_fd(), &opayload);
    let (oresp_buf, _) = raw_recv_frame_with_fds(raw_stream.as_raw_fd());
    let orhdr =
        FrameHeader::decode(&oresp_buf[..FrameHeader::WIRE_LEN].try_into().unwrap()).unwrap();
    let null_fd = match Response::decode(&orhdr, &oresp_buf[FrameHeader::WIRE_LEN..]).unwrap() {
        Response::Fd(fd) => fd,
        other => panic!("unexpected open response: {other:?}"),
    };

    // Map `ring_fd` twice: once via IoctlRing, and a raw mmap pointer to simulate hostile SHM tamper.
    // SAFETY: `ring_fd` is a valid sealed memfd; mapping first page read/write for tamper test.
    let raw_ring_ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            4096,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            ring_fd.as_raw_fd(),
            0,
        )
    };
    assert_ne!(raw_ring_ptr, libc::MAP_FAILED);
    let old_ring = IoctlRing::from_fd(ring_fd).unwrap();

    // Baseline: 1 valid ioctl executes while Warden A is Active.
    let res = old_ring
        .submit_and_wait(IoctlJobRequest::plain(null_fd, 7, 0, 0))
        .unwrap();
    assert_eq!(res.ret, 7);
    assert_eq!(exec.fast_count.load(Ordering::SeqCst), 1);

    // Standby B attaches and calls CommitActive, revoking Warden A's ring.
    let warden_b = BrokerClient::attach_standby(&sock).unwrap();
    assert_eq!(warden_b.commit_active().unwrap(), 2);

    // Hostile demoted Warden A clears `hdr.revoked` (offset 8 in `IoctlRingHeader`) back to 0!
    // SAFETY: Offset 8 is the aligned `AtomicU32` `revoked` field in `IoctlRingHeader`.
    let shm_revoked = unsafe { &*(raw_ring_ptr.cast::<u8>().add(8) as *const AtomicU32) };
    assert_eq!(shm_revoked.load(Ordering::SeqCst), 1);
    shm_revoked.store(0, Ordering::SeqCst);

    // Submit a hostile request on the retired ring on a helper thread; broker's process-private
    // `local_revoked` MUST ensure the broker NEVER executes it!
    let old_ring = Arc::new(old_ring);
    let hostile_ring = Arc::clone(&old_ring);
    let _hostile_thread = thread::spawn(move || {
        let _ = hostile_ring.submit_and_wait(IoctlJobRequest::plain(null_fd, 666, 0, 0));
    });

    thread::sleep(Duration::from_millis(50));
    // Execution count MUST still be 1 (hostile submission was completely ignored by broker!).
    assert_eq!(exec.fast_count.load(Ordering::SeqCst), 1);

    // Warden B's new epoch-2 ring works normally (count becomes 2).
    assert_eq!(warden_b.ioctl(null_fd, 42, 0, 0).unwrap().ret, 42);
    assert_eq!(exec.fast_count.load(Ordering::SeqCst), 2);

    // Unblock hostile thread cleanly by restoring `hdr.revoked = 1` + waking futexes before drop.
    old_ring.revoke();
    // SAFETY: Unmapping the 4096-byte raw test mapping created above.
    unsafe {
        libc::munmap(raw_ring_ptr, 4096);
    }
    drop(raw_stream);
    drop(arena_fd);
    warden_b.detach().unwrap();
    server_thread.join().unwrap();
}

#[test]
fn an_ioctl_of_an_earlier_epoch_does_not_write_into_the_new_actives_lease() {
    use rvisor_warden_gpuio::FnExecutor;

    let dir = TempDir::new("epoch-lease");
    let sock = dir.join("broker.sock");
    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = next_test_arena_base();
    cfg.workers = 1;
    cfg.commit_drain_timeout = Duration::ZERO;
    let timeout = Duration::from_secs(10);
    let (entered, started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    let exec = FnExecutor(move |_: RawFd, _: u64, block: &mut [u8]| {
        entered.send(()).unwrap();
        gate.lock()
            .unwrap()
            .recv_timeout(timeout)
            .map_err(|_| libc::ETIMEDOUT)?;
        block.fill(0xa5);
        Ok(0)
    });
    let server = BrokerServer::bind_with_executor(cfg, Arc::new(exec)).unwrap();
    let server_thread = thread::spawn(move || server.run().unwrap());
    let old = BrokerClient::connect(&sock).unwrap();
    let fd = old.open_device("/dev/null", libc::O_RDONLY).unwrap();

    let new = BrokerClient::attach_standby(&sock).unwrap();
    let (first_commit, bytes) = thread::scope(|scope| {
        let running = scope.spawn(|| {
            let lease = old.arena().alloc(64).unwrap();
            assert_eq!(lease.offset(), 0);
            old.ioctl_with_lease(fd, 1, &lease).unwrap()
        });
        started.recv_timeout(timeout).unwrap();
        let finish_old = || {
            release.send(()).unwrap();
            assert_eq!(running.join().unwrap().ret, 0);
        };
        let stage_new = || {
            let mut lease = new.arena().alloc(64).unwrap();
            assert_eq!(lease.offset(), 0);
            lease.write(0, &[0x5a; 64]).unwrap();
            lease
        };
        let first_commit = new.commit_active();
        let lease = match first_commit {
            Ok(2) => {
                let lease = stage_new();
                finish_old();
                lease
            }
            Err(BrokerError::CommitDrainTimeout) => {
                finish_old();
                assert_eq!(new.commit_active().unwrap(), 2);
                stage_new()
            }
            other => panic!("unexpected commit result: {other:?}"),
        };
        let mut bytes = [0; 64];
        lease.read(0, &mut bytes).unwrap();
        (first_commit, bytes)
    });
    old.detach().unwrap();
    new.detach().unwrap();
    server_thread.join().unwrap();
    assert_eq!(bytes, [0x5a; 64]);
    assert_eq!(first_commit, Err(BrokerError::CommitDrainTimeout));
}

#[test]
fn an_idle_epoch_can_commit_with_a_zero_drain_timeout() {
    let dir = TempDir::new("idle-commit");
    let sock = dir.join("broker.sock");
    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = next_test_arena_base();
    cfg.commit_drain_timeout = Duration::ZERO;
    let server = BrokerServer::bind(cfg).unwrap();
    let server_thread = thread::spawn(move || server.run().unwrap());

    let old = BrokerClient::connect(&sock).unwrap();
    let new = BrokerClient::attach_standby(&sock).unwrap();
    assert_eq!(new.commit_active().unwrap(), 2);
    assert_eq!(old.get_state().unwrap().your_role, WardenRole::Demoted);
    old.detach().unwrap();
    new.detach().unwrap();
    server_thread.join().unwrap();
}

#[test]
fn stale_queued_uds_ioctls_are_rejected_with_not_active_on_commit_active() {
    let dir = TempDir::new("stale-uds-ioctl");
    let sock = dir.join("broker.sock");
    let arena_base = next_test_arena_base();

    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let exec = Arc::new(BlockingTestExecutor {
        entered: AtomicUsize::new(0),
        gate: Arc::clone(&gate),
    });

    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = arena_base;
    cfg.arena_size = 2 * 1024 * 1024;
    cfg.workers = 2;
    cfg.commit_drain_timeout = Duration::from_millis(25);

    let server = BrokerServer::bind_with_executor(cfg, Arc::clone(&exec) as Arc<dyn IoctlExecutor>)
        .expect("bind broker");
    let server_thread = thread::spawn(move || server.run().expect("run broker"));

    let warden_a = Arc::new(BrokerClient::connect(&sock).unwrap());
    let null_fd = warden_a.open_device("/dev/null", libc::O_RDONLY).unwrap();

    // Saturate both workers with 2 blocking UDS ioctls.
    let mut running = Vec::new();
    for req_code in [10u64, 11] {
        let c = Arc::clone(&warden_a);
        running.push(thread::spawn(move || {
            c.ioctl_via_uds(null_fd, req_code, 0, 0).unwrap().ret
        }));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while exec.entered.load(Ordering::SeqCst) < 2 {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(2));
    }

    // Queue a 3rd UDS ioctl from Warden A while both workers are blocked (sits in uds_queue with epoch=1).
    let c3 = Arc::clone(&warden_a);
    let queued_handle = thread::spawn(move || c3.ioctl_via_uds(null_fd, 12, 0, 0));
    thread::sleep(Duration::from_millis(20));

    let warden_b = BrokerClient::attach_standby(&sock).unwrap();
    assert_eq!(
        warden_b.commit_active(),
        Err(BrokerError::CommitDrainTimeout)
    );
    let state = warden_b.get_state().unwrap();
    assert!(!state.has_active);
    assert_eq!(state.your_role, WardenRole::Standby);
    assert_eq!(state.epoch, 1);
    assert_eq!(BrokerClient::connect(&sock).err(), Some(BrokerError::Busy));
    assert_eq!(queued_handle.join().unwrap(), Err(BrokerError::NotActive));

    // Release the two running ioctls before retrying the commit.
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let mut rets: Vec<i32> = running.into_iter().map(|h| h.join().unwrap()).collect();
    rets.sort_unstable();
    assert_eq!(rets, vec![10, 11]);
    assert_eq!(BrokerClient::connect(&sock).err(), Some(BrokerError::Busy));
    assert_eq!(warden_b.commit_active().unwrap(), 2);

    Arc::try_unwrap(warden_a).ok().unwrap().detach().unwrap();
    warden_b.detach().unwrap();
    server_thread.join().unwrap();
}

fn gated_executor() -> (Arc<dyn IoctlExecutor>, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, started) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let gate = Mutex::new(gate);
    let exec = rvisor_warden_gpuio::FnExecutor(move |_: RawFd, _: u64, _: &mut [u8]| {
        entered.send(()).unwrap();
        gate.lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .map_err(|_| libc::ETIMEDOUT)?;
        Ok(0)
    });
    (Arc::new(exec), started, release)
}

const REPLY_WAIT: Duration = Duration::from_secs(10);

fn raw_warden(sock: &Path, role: AttachRole) -> UnixStream {
    use rvisor_warden_gpuio::{Request, Response};

    let stream = UnixStream::connect(sock).unwrap();
    stream.set_read_timeout(Some(REPLY_WAIT)).unwrap();
    stream.set_write_timeout(Some(REPLY_WAIT)).unwrap();
    let (reply, _) = raw_call(&stream, &Request::Attach { role }, PROTOCOL_VERSION, 1);
    assert!(matches!(reply, Response::Attach(_)));
    stream
}

fn send_socket_ioctl(stream: &UnixStream, fd: rvisor_warden_gpuio::BrokerFd, id: u64) {
    use rvisor_warden_gpuio::{IoctlPatch, MAX_IOCTL_PATCHES, Request};

    let (header, payload) = Request::Ioctl {
        fd,
        request: id,
        arena_offset: 0,
        arena_len: 0,
        flags: 0,
        patches: [IoctlPatch::NONE; MAX_IOCTL_PATCHES],
    }
    .encode(id)
    .unwrap();
    write_all_fd(stream.as_raw_fd(), &header.encode());
    write_all_fd(stream.as_raw_fd(), &payload);
}

fn unread_ioctl_capacity() -> u64 {
    use rvisor_warden_gpuio::{IoctlResult, Response};

    let (mut writer, _reader) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    let (hdr, payload) = Response::Ioctl(IoctlResult { ret: 0 })
        .encode(0, 0)
        .unwrap();
    let frame = [hdr.encode().as_slice(), &payload].concat();
    // Both sockets use Linux's default send buffer and one send per ioctl reply.
    let deadline = Instant::now() + REPLY_WAIT;
    for count in 0.. {
        assert!(Instant::now() < deadline);
        match writer.write(&frame) {
            Ok(n) => assert_eq!(n, frame.len()),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return count,
            Err(e) => panic!("measuring ioctl reply capacity: {e}"),
        }
    }
    unreachable!()
}

fn read_ioctl_reply(stream: &mut UnixStream) -> u64 {
    use rvisor_warden_gpuio::{FrameHeader, IoctlResult, Response};

    let mut header = [0; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut header).unwrap();
    let header = FrameHeader::decode(&header).unwrap();
    let mut payload = vec![0; header.payload_len as usize];
    stream.read_exact(&mut payload).unwrap();
    assert_eq!(
        Response::decode(&header, &payload).unwrap(),
        Response::Ioctl(IoctlResult { ret: 0 })
    );
    header.correlation_id
}

struct UnreadIoctls {
    old: UnixStream,
    standby: UnixStream,
    fd: rvisor_warden_gpuio::BrokerFd,
    count: u64,
    started: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

fn with_unread_ioctls(send_timeout: Duration, check: impl FnOnce(&Path, UnreadIoctls)) {
    use rvisor_warden_gpuio::{Request, Response};

    let dir = TempDir::new("unread-ioctls");
    let sock = dir.join("broker.sock");
    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = next_test_arena_base();
    cfg.workers = 2;
    cfg.reply_send_timeout = send_timeout;
    let (exec, started, release) = gated_executor();
    let server = BrokerServer::bind_with_executor(cfg, exec).unwrap();
    let shutdown = server.shutdown_handle();
    thread::scope(|scope| {
        scope.spawn(move || server.run().unwrap());
        struct Stop(rvisor_warden_gpuio::BrokerShutdownHandle);
        impl Drop for Stop {
            fn drop(&mut self) {
                self.0.shutdown();
            }
        }
        let _stop = Stop(shutdown);
        let standby = raw_warden(&sock, AttachRole::Standby);
        let old = raw_warden(&sock, AttachRole::Active);
        let open = Request::OpenDevice {
            path: "/dev/null".into(),
            flags: libc::O_RDONLY as u32,
        };
        let (Response::Fd(fd), _) = raw_call(&old, &open, PROTOCOL_VERSION, 2) else {
            panic!("expected open descriptor");
        };
        let count = unread_ioctl_capacity() + 2;
        let deadline = Instant::now() + REPLY_WAIT;
        for i in 0..count {
            assert!(Instant::now() < deadline);
            send_socket_ioctl(&old, fd, i + 3);
            started.recv_timeout(REPLY_WAIT).unwrap();
            release.send(()).unwrap();
        }
        check(
            &sock,
            UnreadIoctls {
                old,
                standby,
                fd,
                count,
                started,
                release,
            },
        );
    });
}

#[test]
fn unread_ioctl_replies_do_not_starve_the_new_active() {
    use rvisor_warden_gpuio::{Request, Response};

    with_unread_ioctls(Duration::from_secs(1), |_, mut io| {
        let (reply, _) = raw_call(&io.standby, &Request::CommitActive, PROTOCOL_VERSION, 2);
        assert!(matches!(reply, Response::Commit(_)));
        send_socket_ioctl(&io.standby, io.fd, 3);
        send_socket_ioctl(&io.standby, io.fd, 4);
        assert_eq!(
            io.started.recv_timeout(REPLY_WAIT),
            Ok(()),
            "new active ioctl"
        );
        io.started.recv_timeout(REPLY_WAIT).expect("second worker");
        io.release.send(()).unwrap();
        io.release.send(()).unwrap();
        let mut replies = [
            read_ioctl_reply(&mut io.standby),
            read_ioctl_reply(&mut io.standby),
        ];
        replies.sort_unstable();
        assert_eq!(replies, [3, 4]);
    });
}

#[test]
fn an_active_with_a_timed_out_reply_frees_its_role() {
    use rvisor_warden_gpuio::{Request, Response};

    with_unread_ioctls(Duration::from_secs(1), |sock, mut io| {
        let deadline = Instant::now() + REPLY_WAIT;
        loop {
            let (Response::State(state), _) =
                raw_call(&io.standby, &Request::GetState, PROTOCOL_VERSION, 2)
            else {
                panic!("expected broker state");
            };
            if !state.has_active {
                break;
            }
            assert!(Instant::now() < deadline, "old active still attached");
            thread::sleep(Duration::from_millis(10));
        }
        let mut new = raw_warden(sock, AttachRole::Active);
        send_socket_ioctl(&new, io.fd, 2);
        io.started.recv_timeout(REPLY_WAIT).unwrap();
        io.release.send(()).unwrap();
        assert_eq!(read_ioctl_reply(&mut new), 2);
        for _ in 0..io.count - 2 {
            read_ioctl_reply(&mut io.old);
        }
        assert_eq!(io.old.read(&mut [0]).unwrap(), 0);
    });
}

#[test]
fn an_active_that_drains_its_full_socket_in_time_keeps_its_connection() {
    use rvisor_warden_gpuio::{Request, Response};

    with_unread_ioctls(Duration::from_secs(2), |_, mut io| {
        thread::sleep(Duration::from_millis(25));
        let mut replies: Vec<_> = (0..io.count)
            .map(|_| read_ioctl_reply(&mut io.old))
            .collect();
        replies.sort_unstable();
        assert!(replies.into_iter().eq(3..3 + io.count));
        let (reply, _) = raw_call(&io.old, &Request::GetState, PROTOCOL_VERSION, 3 + io.count);
        assert!(matches!(reply, Response::State(state) if state.your_role == WardenRole::Active));
    });
}

#[test]
fn a_full_old_socket_does_not_hold_up_commit() {
    use rvisor_warden_gpuio::{FrameHeader, Request};
    use std::io::ErrorKind;
    use std::os::unix::net::UnixStream;

    let dir = TempDir::new("stale-reply");
    let sock = dir.join("broker.sock");
    let timeout = Duration::from_secs(10);
    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = next_test_arena_base();
    cfg.workers = 2;
    cfg.commit_drain_timeout = Duration::from_secs(30);
    cfg.reply_send_timeout = Duration::from_secs(30);
    let (exec, started, release) = gated_executor();
    let server = BrokerServer::bind_with_executor(cfg, exec).unwrap();
    let server_thread = thread::spawn(move || server.run().unwrap());
    let standby = BrokerClient::attach_standby(&sock).unwrap();
    let mut old = UnixStream::connect(&sock).unwrap();
    let send = |req: Request, id| {
        let (hdr, payload) = req.encode(id).unwrap();
        write_all_fd(old.as_raw_fd(), &hdr.encode());
        write_all_fd(old.as_raw_fd(), &payload);
    };
    send(
        Request::Attach {
            role: AttachRole::Active,
        },
        1,
    );
    send(
        Request::OpenDevice {
            path: "/dev/null".into(),
            flags: libc::O_RDONLY as u32,
        },
        2,
    );
    let deadline = Instant::now() + timeout;
    let fd = loop {
        if let Some(info) = standby.get_state().unwrap().fds.first() {
            break info.fd;
        }
        assert!(Instant::now() < deadline);
        thread::yield_now();
    };
    send_socket_ioctl(&old, fd, 3);
    send_socket_ioctl(&old, fd, 4);
    started.recv_timeout(timeout).unwrap();
    started.recv_timeout(timeout).unwrap();
    send_socket_ioctl(&old, fd, 5);
    // The same handler must enqueue the third ioctl before it can close the fd.
    send(Request::CloseFd { fd }, 6);
    let deadline = Instant::now() + timeout;
    while !standby.get_state().unwrap().fds.is_empty() {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }

    old.set_nonblocking(true).unwrap();
    let (mut header, _) = Request::GetState.encode(7).unwrap();
    let mut offset = 0;
    let mut blocked = 0;
    let deadline = Instant::now() + timeout;
    while blocked < 50 {
        assert!(Instant::now() < deadline, "old socket never stayed full");
        match old.write(&header.encode()[offset..]) {
            Ok(0) => panic!("old socket closed"),
            Ok(n) => {
                blocked = 0;
                offset += n;
                if offset == FrameHeader::WIRE_LEN {
                    offset = 0;
                    header.correlation_id += 1;
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                blocked += 1;
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => panic!("writing to old socket: {e}"),
        }
    }

    let (done, result) = mpsc::channel();
    let committing = thread::spawn(move || {
        done.send(standby.commit_active()).unwrap();
        standby
    });
    let deadline = Instant::now() + timeout;
    loop {
        match BrokerClient::connect(&sock).err() {
            Some(BrokerError::Busy) => break,
            Some(BrokerError::AlreadyActive) => assert!(Instant::now() < deadline),
            other => panic!("unexpected attach result: {other:?}"),
        }
        thread::yield_now();
    }
    release.send(()).unwrap();
    release.send(()).unwrap();
    let committed = result.recv_timeout(timeout);
    drop(old);
    committing.join().unwrap().detach().unwrap();
    server_thread.join().unwrap();
    assert_eq!(committed.unwrap(), Ok(2));
}

#[test]
fn a_commit_waiting_at_shutdown_cannot_activate_its_standby() {
    let dir = TempDir::new("shutdown-commit");
    let sock = dir.join("broker.sock");
    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = next_test_arena_base();
    cfg.commit_drain_timeout = Duration::from_secs(30);
    let (exec, started, release) = gated_executor();
    let server = BrokerServer::bind_with_executor(cfg, exec).unwrap();
    let shutdown = server.shutdown_handle();
    let server_thread = thread::spawn(move || server.run().unwrap());
    let old = Arc::new(BrokerClient::connect(&sock).unwrap());
    let fd = old.open_device("/dev/null", libc::O_RDONLY).unwrap();
    let io = Arc::clone(&old);
    let running = thread::spawn(move || io.ioctl_via_uds(fd, 1, 0, 0));
    let timeout = Duration::from_secs(10);
    started.recv_timeout(timeout).unwrap();
    let standby = BrokerClient::attach_standby(&sock).unwrap();
    let pipe = standby.poll_notifier().unwrap();
    let committing = thread::spawn(move || standby.commit_active());
    let deadline = Instant::now() + timeout;
    while old.get_state().unwrap().your_role != WardenRole::Demoted {
        assert!(Instant::now() < deadline);
        thread::yield_now();
    }
    shutdown.shutdown();
    assert_eq!(committing.join().unwrap(), Err(BrokerError::Closed));
    assert_eq!(running.join().unwrap(), Err(BrokerError::Closed));
    release.send(()).unwrap();
    server_thread.join().unwrap();
    // Promotion signals the standby pipe even if its control reply cannot be sent.
    assert_eq!(notified_within(&pipe, 5000), Some(0));
}

#[test]
fn pre_attach_stalled_connection_does_not_hang_broker_teardown() {
    use std::os::unix::net::UnixStream;

    let dir = TempDir::new("pre-attach-teardown");
    let arena_base = next_test_arena_base();
    let mut broker = BrokerChild::spawn(&dir, arena_base, 2 * 1024 * 1024, 2, &[]);

    // Open a raw socket to the broker and stall forever without sending `Attach`.
    let _stalled = UnixStream::connect(broker.socket_path()).unwrap();

    // Active warden attaches and detaches; broker MUST tear down promptly without hanging
    // on `_stalled`.
    let active = BrokerClient::connect(broker.socket_path()).unwrap();
    assert_eq!(active.ping(5).unwrap(), 5);
    active.detach().unwrap();

    let status = broker.wait_exit_within(Duration::from_secs(3));
    assert!(status.success(), "broker failed to exit cleanly: {status}");
}

/// Minimal raw `recvmsg` helper for hostile-client wire tests.
fn raw_recv_frame_with_fds(sock_fd: RawFd) -> (Vec<u8>, Vec<OwnedFd>) {
    use rvisor_warden_gpuio::FrameHeader;

    #[repr(C)]
    union CmsgBuf {
        _align: libc::cmsghdr,
        buf: [u8; 128],
    }

    let mut out = Vec::new();
    let mut fds = Vec::new();
    let mut expected_total: Option<usize> = None;

    while expected_total.is_none_or(|t| out.len() < t) {
        let mut chunk = [0u8; 4096];
        let mut iov = libc::iovec {
            iov_base: chunk.as_mut_ptr().cast(),
            iov_len: chunk.len(),
        };
        let mut cbuf = CmsgBuf { buf: [0u8; 128] };
        // SAFETY: Zeroing plain C `msghdr`.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        // SAFETY: Aligned union buffer for control messages.
        msg.msg_control = unsafe { cbuf.buf.as_mut_ptr() }.cast();
        msg.msg_controllen = 128;

        // SAFETY: Valid buffers and open `sock_fd`.
        let n = unsafe { libc::recvmsg(sock_fd, &mut msg, libc::MSG_CMSG_CLOEXEC) };
        assert!(n > 0, "raw_recv_frame_with_fds failed or EOF");
        out.extend_from_slice(&chunk[..n as usize]);

        // SAFETY: Walking `cmsghdr` populated by `recvmsg`.
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let data_len = (*cmsg).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    let count = data_len / std::mem::size_of::<RawFd>();
                    let ptr = libc::CMSG_DATA(cmsg);
                    for i in 0..count {
                        let mut raw: RawFd = -1;
                        std::ptr::copy_nonoverlapping(
                            ptr.add(i * std::mem::size_of::<RawFd>()),
                            (&mut raw as *mut RawFd).cast::<u8>(),
                            std::mem::size_of::<RawFd>(),
                        );
                        if raw >= 0 {
                            fds.push(OwnedFd::from_raw_fd(raw));
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }

        if expected_total.is_none() && out.len() >= FrameHeader::WIRE_LEN {
            let hdr =
                FrameHeader::decode(&out[..FrameHeader::WIRE_LEN].try_into().unwrap()).unwrap();
            expected_total = Some(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
        }
    }
    (out, fds)
}

const REQ_FD_AT_8: u64 = 201;
const REQ_NESTED: u64 = 202;
const REQ_SLOW_FD: u64 = 203;

/// Executor that records what the "driver" sees through patched ioctls.
#[derive(Default)]
struct PatchProbeExecutor {
    calls: AtomicUsize,
    seen: Mutex<Vec<(i64, i64)>>,
    entered: std::sync::atomic::AtomicBool,
    gate: (Mutex<bool>, std::sync::Condvar),
}

impl IoctlExecutor for PatchProbeExecutor {
    unsafe fn execute(
        &self,
        _raw_fd: RawFd,
        request: u64,
        arg: *mut libc::c_void,
        _arena_len: u32,
    ) -> rvisor_warden_gpuio::Result<i32> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let p = arg.cast::<u8>();
        // SAFETY: every probe request stages at least 128 bytes (or 16 + a nested block).
        unsafe {
            match request {
                REQ_FD_AT_8 => {
                    let fd = p.add(8).cast::<i32>().read_unaligned();
                    self.seen.lock().unwrap().push((i64::from(fd), 0));
                    p.cast::<u32>().write_unaligned(0xC0FFEE);
                }
                REQ_NESTED => {
                    let nested = p.add(16).cast::<u64>().read_unaligned() as *mut u8;
                    let fd = nested.add(16).cast::<i32>().read_unaligned();
                    let rel = nested as i64 - p as i64;
                    self.seen.lock().unwrap().push((i64::from(fd), rel));
                    nested.cast::<u32>().write_unaligned(0xBEEF);
                }
                REQ_SLOW_FD => {
                    let before = p.add(8).cast::<i32>().read_unaligned();
                    self.entered.store(true, Ordering::SeqCst);
                    let (lock, cv) = &self.gate;
                    let mut open = lock.lock().unwrap();
                    while !*open {
                        open = cv.wait(open).unwrap();
                    }
                    let after = p.add(8).cast::<i32>().read_unaligned();
                    self.seen
                        .lock()
                        .unwrap()
                        .push((i64::from(before), i64::from(after)));
                }
                _ => {}
            }
        }
        Ok(0)
    }
}

#[test]
fn struct_embedded_fd_patches_reach_driver_only_through_private_copy() {
    use rvisor_warden_gpuio::{IoctlPatch, MAX_IOCTL_PATCHES};

    let dir = TempDir::new("fd-patches");
    let sock = dir.join("broker.sock");
    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = next_test_arena_base();
    cfg.arena_size = 2 * 1024 * 1024;
    cfg.workers = 2;
    let exec = Arc::new(PatchProbeExecutor::default());
    let server = BrokerServer::bind_with_executor(cfg, Arc::clone(&exec) as Arc<dyn IoctlExecutor>)
        .expect("bind broker");
    let server_thread = thread::spawn(move || server.run().expect("broker run"));

    let client = Arc::new(BrokerClient::connect(&sock).unwrap());
    let dev = client.open_device("/dev/null", libc::O_RDWR).unwrap();
    let ctl = client.open_device("/dev/zero", libc::O_RDWR).unwrap();
    let fd_at_8 = [IoctlPatch::fd(8, ctl).unwrap(), IoctlPatch::NONE];

    // Top-level fd over the ring and over UDS: the driver sees the broker fd, the
    // shared block keeps the warden's placeholder, and driver output is copied back.
    let mut lease = client.arena().alloc(128).unwrap();
    for via_uds in [false, true] {
        lease.write(0, &[0u8; 128]).unwrap();
        lease.write(8, &(-1i32).to_le_bytes()).unwrap();
        let (off, len) = (lease.offset() as u64, 128);
        let res = if via_uds {
            client.ioctl_patched_via_uds(dev, REQ_FD_AT_8, off, len, fd_at_8)
        } else {
            client.ioctl_patched(dev, REQ_FD_AT_8, off, len, fd_at_8)
        };
        assert_eq!(res.unwrap().ret, 0);
        assert_eq!(exec.seen.lock().unwrap().pop(), Some((i64::from(ctl.0), 0)));
        assert_eq!(lease.read_i32(8).unwrap(), -1);
        assert_eq!(lease.read_u32(0).unwrap(), 0xC0FFEE);
    }

    // Rejected before the driver: unknown fd, misaligned, out of block, overlapping.
    let calls = exec.calls.load(Ordering::SeqCst);
    let (off, len) = (lease.offset() as u64, 128u32);
    let bad: [[IoctlPatch; MAX_IOCTL_PATCHES]; 4] = [
        [
            IoctlPatch::fd(8, rvisor_warden_gpuio::BrokerFd(9999)).unwrap(),
            IoctlPatch::NONE,
        ],
        [IoctlPatch::fd(6, ctl).unwrap(), IoctlPatch::NONE],
        [IoctlPatch::fd(128, ctl).unwrap(), IoctlPatch::NONE],
        [
            IoctlPatch::fd(16, ctl).unwrap(),
            IoctlPatch::ptr(16).unwrap(),
        ],
    ];
    for patches in bad {
        assert!(
            client
                .ioctl_patched(dev, REQ_FD_AT_8, off, len, patches)
                .is_err()
        );
    }
    assert!(matches!(
        client.ioctl_patched(dev, REQ_FD_AT_8, off, len, bad[0]),
        Err(BrokerError::InvalidFd(9999))
    ));
    assert_eq!(exec.calls.load(Ordering::SeqCst), calls);

    // Nested struct: the pointer is relocated into the private copy, the fd inside the
    // nested struct is patched there, and both are restored in the shared block.
    let nested_va = lease.broker_va_at(64).unwrap();
    lease.write(0, &[0u8; 128]).unwrap();
    lease.write_u64(16, nested_va).unwrap();
    lease.write(80, &(-1i32).to_le_bytes()).unwrap();
    let nested = [
        IoctlPatch::ptr(16).unwrap(),
        IoctlPatch::fd(80, ctl).unwrap(),
    ];
    client
        .ioctl_patched(dev, REQ_NESTED, off, len, nested)
        .unwrap();
    assert_eq!(
        exec.seen.lock().unwrap().pop(),
        Some((i64::from(ctl.0), 64))
    );
    assert_eq!(lease.read_u64(16).unwrap(), nested_va);
    assert_eq!(lease.read_i32(80).unwrap(), -1);
    assert_eq!(lease.read_u32(64).unwrap(), 0xBEEF);

    // A pointer leaving the block is refused.
    lease.write_u64(16, nested_va + 4096).unwrap();
    assert!(matches!(
        client.ioctl_patched(dev, REQ_NESTED, off, len, nested),
        Err(BrokerError::InvalidArgument(_))
    ));

    // Rewriting the shared block mid-call cannot change what the driver sees.
    lease.write(8, &(-1i32).to_le_bytes()).unwrap();
    let c = Arc::clone(&client);
    let slow = thread::spawn(move || c.ioctl_patched(dev, REQ_SLOW_FD, off, len, fd_at_8));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !exec.entered.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "slow ioctl never entered");
        thread::sleep(Duration::from_millis(1));
    }
    lease.write(8, &12345i32.to_le_bytes()).unwrap();
    {
        let (lock, cv) = &exec.gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    assert_eq!(slow.join().unwrap().unwrap().ret, 0);
    let fd = i64::from(ctl.0);
    assert_eq!(exec.seen.lock().unwrap().pop(), Some((fd, fd)));
    drop(lease);
    Arc::try_unwrap(client).ok().unwrap().detach().unwrap();
    server_thread.join().unwrap();
}

#[test]
fn map_transient_scatter_maps_multiple_fds_contiguously_and_unmaps_cleanly() {
    use rvisor_warden_gpuio::{
        BrokerConfig, BrokerFd, BrokerServer, IoctlExecutor, TransientScatterRun,
    };

    const REQ_VERIFY_SCATTER: u64 = 0x9901;

    struct ScatterVerifier;
    impl IoctlExecutor for ScatterVerifier {
        unsafe fn execute(
            &self,
            _raw_fd: RawFd,
            request: u64,
            arg: *mut libc::c_void,
            _arena_len: u32,
        ) -> rvisor_warden_gpuio::Result<i32> {
            if request != REQ_VERIFY_SCATTER {
                return Err(BrokerError::Os {
                    detail: "scatter_verify: invalid request".into(),
                    errno: libc::EINVAL,
                });
            }
            let p = arg.cast::<u8>();
            // Arena block layout: [va: u64, page_size: u64]
            // SAFETY: caller stages a 64-byte arena lease holding `(va, page)` where `va`
            // is a 4-page contiguous `MapTransientScatter` mapping owned by the broker.
            let (va, page) = unsafe {
                let va = p.cast::<u64>().read_unaligned();
                let page = p.add(8).cast::<u64>().read_unaligned() as usize;
                (va as *mut u8, page)
            };
            // Verify contiguous read across 3 runs: [page of fd1@page, 2*page of fd2@0, page of fd1@0].
            // SAFETY: `[va, va + 4*page)` was mapped RW by `MapTransientScatter`.
            let slice = unsafe { std::slice::from_raw_parts_mut(va, page * 4) };
            if slice[0] != 0xA1
                || slice[page - 1] != 0xA1
                || slice[page] != 0xB2
                || slice[3 * page - 1] != 0xB2
                || slice[3 * page] != 0xC3
                || slice[4 * page - 1] != 0xC3
            {
                return Err(BrokerError::Os {
                    detail: "scatter_verify: byte mismatch".into(),
                    errno: libc::EIO,
                });
            }
            // Write distinct markers into each run through the contiguous scatter VA.
            slice[16] = 0x51;
            slice[page + 16] = 0x52;
            slice[3 * page + 16] = 0x53;
            Ok(0)
        }
    }

    let dir = TempDir::new("scatter-mmap");
    let sock = dir.path.join("broker.sock");
    // SAFETY: `sysconf(_SC_PAGESIZE)` is a read-only POSIX query.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = next_test_arena_base();
    cfg.arena_size = 2 * 1024 * 1024;
    cfg.workers = 2;
    cfg.allowed_prefixes = vec!["/dev/null".into()];
    let server = BrokerServer::bind_with_executor(cfg, Arc::new(ScatterVerifier)).unwrap();
    let server_thread = thread::spawn(move || server.run().unwrap());

    let client = BrokerClient::connect(&sock).unwrap();
    let dev = client.open_device("/dev/null", libc::O_RDWR).unwrap();

    // Two distinct backing files: f1 has 2 pages ([0xC3..., 0xA1...]), f2 has 2 pages ([0xB2..., 0xB2...]).
    let p1 = dir.path.join("extent1.bin");
    let p2 = dir.path.join("extent2.bin");
    let mut b1 = vec![0xC3u8; page];
    b1.extend(std::iter::repeat_n(0xA1u8, page));
    std::fs::write(&p1, &b1).unwrap();
    std::fs::write(&p2, vec![0xB2u8; 2 * page]).unwrap();

    let f1 = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&p1)
        .unwrap();
    let f2 = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&p2)
        .unwrap();
    let bfd1 = client.import_fd(f1.as_fd()).unwrap();
    let bfd2 = client.import_fd(f2.as_fd()).unwrap();

    let runs = [
        TransientScatterRun {
            fd: bfd1,
            offset: page as u64,
            len: page as u64,
        },
        TransientScatterRun {
            fd: bfd2,
            offset: 0,
            len: (2 * page) as u64,
        },
        TransientScatterRun {
            fd: bfd1,
            offset: 0,
            len: page as u64,
        },
    ];
    let info = client
        .map_transient_scatter(&runs, (libc::PROT_READ | libc::PROT_WRITE) as u32)
        .unwrap();
    assert_eq!(info.len, (4 * page) as u64);
    assert_eq!(client.get_state().unwrap().transient_mapping_count, 1);

    let mut lease = client.arena().alloc(64).unwrap();
    lease.write_u64(0, info.broker_va).unwrap();
    lease.write_u64(8, page as u64).unwrap();
    let res = client
        .ioctl_with_lease(dev, REQ_VERIFY_SCATTER, &lease)
        .unwrap();
    assert_eq!(res.ret, 0);

    // Mutations through the contiguous scatter mapping landed in the exact backing pages.
    let after1 = std::fs::read(&p1).unwrap();
    let after2 = std::fs::read(&p2).unwrap();
    assert_eq!(after1[page + 16], 0x51);
    assert_eq!(after2[16], 0x52);
    assert_eq!(after1[16], 0x53);

    // Error cases leave no leaked mappings: PROT_EXEC, unknown second fd, unaligned offset, empty.
    assert!(
        client
            .map_transient_scatter(&runs, (libc::PROT_READ | libc::PROT_EXEC) as u32)
            .is_err()
    );
    assert!(
        client
            .map_transient_scatter(
                &[
                    runs[0],
                    TransientScatterRun {
                        fd: BrokerFd(9999),
                        offset: 0,
                        len: page as u64,
                    },
                ],
                libc::PROT_READ as u32,
            )
            .is_err()
    );
    assert!(
        client
            .map_transient_scatter(
                &[TransientScatterRun {
                    fd: bfd1,
                    offset: 123,
                    len: page as u64,
                }],
                libc::PROT_READ as u32,
            )
            .is_err()
    );
    assert!(
        client
            .map_transient_scatter(&[], libc::PROT_READ as u32)
            .is_err()
    );
    assert_eq!(client.get_state().unwrap().transient_mapping_count, 1);

    client.unmap_transient(info.mapping_id).unwrap();
    assert_eq!(client.get_state().unwrap().transient_mapping_count, 0);

    drop(lease);
    client.detach().unwrap();
    server_thread.join().unwrap();
}

#[test]
fn open_device_refuses_mismatched_nvidia_char_devices_and_regular_files() {
    use std::os::unix::fs::symlink;

    let dir = TempDir::new("dev-identity");
    let dev_dir = dir.join("dev");
    let caps_dir = dev_dir.join("nvidia-caps");
    std::fs::create_dir_all(&caps_dir).unwrap();

    // Symlinks to real char device /dev/null (1, 3): canonicalize resolves inside `/dev`,
    // then fstat detects `(1, 3)` does not match any NVIDIA major/minor.
    let spoofed_card = dev_dir.join("nvidia0");
    let spoofed_ctl = dev_dir.join("nvidiactl");
    let spoofed_uvm = dev_dir.join("nvidia-uvm");
    let spoofed_cap = caps_dir.join("nvidia-cap12");
    symlink("/dev/null", &spoofed_card).unwrap();
    symlink("/dev/null", &spoofed_ctl).unwrap();
    symlink("/dev/null", &spoofed_uvm).unwrap();
    symlink("/dev/null", &spoofed_cap).unwrap();

    let reg_card = dev_dir.join("nvidia1");
    std::fs::write(&reg_card, b"").unwrap();

    let sock = dir.join("broker.sock");
    let mut cfg = BrokerConfig::new(&sock);
    cfg.arena_base = next_test_arena_base();
    cfg.arena_size = 256 * 1024;
    cfg.workers = 1;
    cfg.allowed_prefixes = vec![dev_dir.clone(), PathBuf::from("/dev/null")];
    cfg.require_char_devices = true;

    let server = BrokerServer::bind(cfg).unwrap();
    let server_thread = thread::spawn(move || server.run().unwrap());
    let client = BrokerClient::connect(&sock).unwrap();

    for spoofed in [&spoofed_card, &spoofed_ctl, &spoofed_uvm, &spoofed_cap] {
        let err = client
            .open_device(spoofed, libc::O_RDONLY)
            .expect_err("spoofed char device must be refused");
        assert!(
            matches!(err, BrokerError::PathNotAllowed(_)),
            "expected PathNotAllowed for {}, got {err:?}",
            spoofed.display()
        );
    }

    // Regular file masquerading as nvidia1 must be refused when require_char_devices is set.
    let err = client
        .open_device(&reg_card, libc::O_RDONLY)
        .expect_err("regular file nvidia1 must be refused");
    assert!(
        matches!(err, BrokerError::PathNotAllowed(_)),
        "expected PathNotAllowed for regular file, got {err:?}"
    );

    // Zero descriptors leaked into the broker's fd table.
    assert!(client.get_state().unwrap().fds.is_empty());

    // Direct /dev/null (a real char device, non-NVIDIA name) still opens cleanly.
    let null_fd = client.open_device("/dev/null", libc::O_RDONLY).unwrap();
    client.close_fd(null_fd).unwrap();

    client.detach().unwrap();
    server_thread.join().unwrap();
}
