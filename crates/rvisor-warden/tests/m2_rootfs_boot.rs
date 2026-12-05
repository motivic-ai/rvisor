#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! M2 sandbox VFS through the warden: `--rootfs <dir>` boots a musl-static probe
//! from an in-memory root populated from a host directory, an `ExtentFs` root over
//! a test-local `ExtentImageSource`, the standard mounts, console stdio, and
//! `--platform` in both CLI modes.

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_fs::{
    DT_DIR, DT_LNK, DT_REG, EXTENT_ROOT_INO, ExtentImageSource, ImageBlobId, ImageDirEntry,
    ImageExtentDesc, ImageInodeInfo, S_IFDIR, S_IFLNK, S_IFREG,
};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{
    Attempt, ExitReason, FrameHeader, HostArch, JobId, JobTier, PlacementEpoch,
    RuntimeControlMessage, RuntimeSnapshot, RuntimeStartColdBoot, RuntimeTerminate, SnapshotMode,
    SnapshotParts,
};
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::image::{ResolvedColdBoot, resolve_rootfs_elf};
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};
use rvisor_warden_guestfs::GuestFsConfig;
use rvisor_warden_snapshot::CaptureOptions;

const GUEST_TIMEOUT: Duration = Duration::from_secs(60);

struct TempDir(tempfile::TempDir);

impl TempDir {
    fn new(prefix: &str) -> Self {
        Self(
            tempfile::Builder::new()
                .prefix(&format!("{prefix}-"))
                .tempdir()
                .expect("create temp dir"),
        )
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.0.path().join("ro"), fs::Permissions::from_mode(0o755));
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn wait_timeout(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut().expect("child running");
        loop {
            if let Some(status) = child.try_wait().expect("try_wait") {
                self.0 = None;
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "child timed out after {timeout:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn child(&mut self) -> &mut Child {
        self.0.as_mut().expect("child running")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn target_triple() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "aarch64-unknown-linux-musl"
    } else {
        "x86_64-unknown-linux-musl"
    }
}

/// Compile `tests/guests/rootfs_probe.rs` once per test process.
fn probe_elf() -> &'static [u8] {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    ELF.get_or_init(|| {
        let tmp = TempDir::new("rvisor-rootfs-probe-build");
        let out = tmp.path().join("rootfs_probe");
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/guests/rootfs_probe.rs");
        let child = Command::new("rustc")
            .args(["--edition=2024", "--target", target_triple()])
            .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
            .args(["-C", "relocation-model=static", "-O", "-o"])
            .arg(&out)
            .arg(&src)
            .stdin(Stdio::null())
            .spawn()
            .expect("spawn rustc for the rootfs probe guest");
        let status = ChildGuard(Some(child)).wait_timeout(Duration::from_secs(120));
        assert!(
            status.success(),
            "rustc failed building the probe: {status}"
        );
        fs::read(&out).expect("read compiled probe")
    })
}

/// Host directory with `/etc/hello.txt`, `/hello-link -> etc/hello.txt`,
/// `/bin/probe` and a read-only `/ro` directory.
fn make_rootfs(dir: &Path) {
    fs::create_dir_all(dir.join("etc")).unwrap();
    fs::create_dir_all(dir.join("bin")).unwrap();
    fs::create_dir_all(dir.join("ro")).unwrap();
    fs::write(dir.join("etc/hello.txt"), b"hello-rootfs\n").unwrap();
    symlink("etc/hello.txt", dir.join("hello-link")).unwrap();
    fs::write(dir.join("bin/probe"), probe_elf()).unwrap();
    fs::set_permissions(dir.join("bin/probe"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.join("ro/file"), b"ro\n").unwrap();
    fs::set_permissions(dir.join("ro/file"), fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(dir.join("ro"), fs::Permissions::from_mode(0o555)).unwrap();
}

fn assert_probe_output(out: &str, root: &str, job: &str) {
    for line in [
        format!("root={root}"),
        format!("link={root}"),
        "cpus=0".to_owned(),
        "memmax=max".to_owned(),
        format!("job={job}"),
        "tmp=tmp-ok".to_owned(),
        "done".to_owned(),
    ] {
        assert!(
            out.lines().any(|l| l == line),
            "missing `{line}` in guest stdout:\n{out}"
        );
    }
    let stat = out
        .lines()
        .find_map(|l| l.strip_prefix("stat="))
        .unwrap_or_else(|| panic!("missing /proc/self/stat line in:\n{out}"));
    let mut fields = stat.split_whitespace();
    assert!(
        fields.next().is_some_and(|pid| pid.parse::<u32>().is_ok()),
        "{stat}"
    );
    assert!(
        fields.next().is_some_and(|comm| comm.starts_with('(')),
        "{stat}"
    );
}

fn warden(args: &[&str]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
    cmd.args(args).env_remove("RVISOR_PLATFORM");
    cmd
}

fn run_warden(mut cmd: Command, stdin: &[u8]) -> (ExitStatus, String, String) {
    let child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rvisor-warden");
    let mut guard = ChildGuard(Some(child));
    let mut input = guard.child().stdin.take().unwrap();
    let mut stdout = guard.child().stdout.take().unwrap();
    let mut stderr = guard.child().stderr.take().unwrap();
    let out = thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let err = thread::spawn(move || {
        let mut s = String::new();
        let _ = stderr.read_to_string(&mut s);
        s
    });
    let _ = input.write_all(stdin);
    drop(input);
    let status = guard.wait_timeout(GUEST_TIMEOUT);
    (status, out.join().unwrap(), err.join().unwrap())
}

/// In-process sandboxes share the process-wide console sink.
struct Console {
    buf: Arc<Mutex<Vec<u8>>>,
    _lock: MutexGuard<'static, ()>,
}

impl Console {
    fn capture() -> Self {
        static LOCK: Mutex<()> = Mutex::new(());
        let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&buf);
        set_console_sink(Some(Arc::new(move |b| {
            sink.lock().unwrap().extend_from_slice(b)
        })));
        Self { buf, _lock: lock }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.buf.lock().unwrap()).into_owned()
    }
}

impl Drop for Console {
    fn drop(&mut self) {
        set_console_sink(None);
    }
}

fn run_in_process(root: RootSource, args: &[&str], job: JobId) -> String {
    let console = Console::capture();
    let guest_args: Vec<_> = args.iter().map(Into::into).collect();
    let boot = resolve_rootfs_elf(Path::new("/bin/probe"), &guest_args);
    let fs = SandboxFsConfig {
        guest: GuestFsConfig::new(job, "tmpl", "region", JobTier::OnDemand),
        ..SandboxFsConfig::with_root(root)
    };
    let mut sandbox =
        RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs).expect("launch");
    let done = sandbox
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("guest finished");
    let out = console.text();
    assert_eq!(
        done.result.ok(),
        Some(TaskExit::GroupExited(0)),
        "stdout:\n{out}"
    );
    assert_eq!(done.live_frames_after_teardown, 0);
    out
}

#[test]
fn rootfs_cli_boot_reads_root_tmp_proc_sys_cgroup_run_rvisor_and_stdio() {
    let tmp = TempDir::new("rvisor-m2-rootfs-cli");
    make_rootfs(tmp.path());
    let root = tmp.path().to_str().unwrap();
    let (status, out, err) = run_warden(
        warden(&["--rootfs", root, "--run", "/bin/probe", "--", "stdin"]),
        b"piped-stdin\n",
    );
    assert!(
        status.success(),
        "warden {status}\nstdout:\n{out}\nstderr:\n{err}"
    );
    assert_probe_output(&out, "hello-rootfs", "job-0000000000000000");
    assert!(out.lines().any(|l| l == "stdin=piped-stdin"), "{out}");
    assert!(
        err.contains("stderr-ok"),
        "guest fd 2 must reach warden stderr: {err:?}"
    );
    assert!(!out.contains("stderr-ok"));
}

#[test]
fn rootfs_in_process_boot_exits_zero_with_zero_live_frames() {
    let tmp = TempDir::new("rvisor-m2-rootfs-inproc");
    make_rootfs(tmp.path());
    let out = run_in_process(
        RootSource::HostDir(tmp.path().to_path_buf()),
        &[],
        JobId::new(7, 42),
    );
    assert_probe_output(&out, "hello-rootfs", "job-003g00000000001a");
}

#[test]
fn rootfs_missing_executable_fails_cleanly() {
    let tmp = TempDir::new("rvisor-m2-rootfs-missing");
    make_rootfs(tmp.path());
    let (status, out, err) = run_warden(
        warden(&[
            "--rootfs",
            tmp.path().to_str().unwrap(),
            "--run",
            "/bin/absent",
        ]),
        b"",
    );
    assert_eq!(status.code(), Some(125), "stdout:\n{out}\nstderr:\n{err}");
    assert!(err.contains("/bin/absent"), "{err}");
}

/// Minimal `ExtentImageSource`: what storage's `RvimExtentImageSource` implements.
#[derive(Default)]
struct TestImage {
    inodes: HashMap<u64, (ImageInodeInfo, Vec<ImageDirEntry>, Vec<u8>)>,
}

impl TestImage {
    fn add(&mut self, parent: u64, name: &[u8], mode: u32, data: &[u8]) -> u64 {
        let id = self.inodes.len() as u64 + 1;
        let info = ImageInodeInfo {
            id,
            mode,
            uid: 0,
            gid: 0,
            size: data.len() as u64,
            mtime_ns: 0,
            nlink: if mode & S_IFDIR != 0 { 2 } else { 1 },
            rdev: 0,
        };
        self.inodes.insert(id, (info, Vec::new(), data.to_vec()));
        if id != EXTENT_ROOT_INO {
            let d_type = match mode & 0o170000 {
                S_IFDIR => DT_DIR,
                S_IFLNK => DT_LNK,
                _ => DT_REG,
            };
            self.inodes.get_mut(&parent).unwrap().1.push(ImageDirEntry {
                name: name.to_vec(),
                inode_id: id,
                d_type,
            });
        }
        id
    }

    fn get(&self, id: u64) -> Result<&(ImageInodeInfo, Vec<ImageDirEntry>, Vec<u8>), Errno> {
        self.inodes.get(&id).ok_or(Errno::ENOENT)
    }
}

impl ExtentImageSource for TestImage {
    fn lookup_child(&self, parent_id: u64, name: &[u8]) -> Result<Option<u64>, Errno> {
        Ok(self
            .get(parent_id)?
            .1
            .iter()
            .find(|e| e.name == name)
            .map(|e| e.inode_id))
    }

    fn readdir(&self, dir_id: u64) -> Result<Vec<ImageDirEntry>, Errno> {
        Ok(self.get(dir_id)?.1.clone())
    }

    fn inode_info(&self, id: u64) -> Result<Option<ImageInodeInfo>, Errno> {
        Ok(self.inodes.get(&id).map(|i| i.0))
    }

    fn read_symlink(&self, id: u64) -> Result<Vec<u8>, Errno> {
        Ok(self.get(id)?.2.clone())
    }

    fn file_extents(&self, id: u64) -> Result<Vec<ImageExtentDesc>, Errno> {
        let size = self.get(id)?.0.size;
        Ok((size > 0)
            .then_some(ImageExtentDesc {
                file_offset: 0,
                len: size,
                blob_id: ImageBlobId::from_u64(id),
                blob_offset: 0,
            })
            .into_iter()
            .collect())
    }

    fn read_blob_range(
        &self,
        blob_id: ImageBlobId,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<usize, Errno> {
        let id = u64::from_le_bytes(blob_id.0[..8].try_into().unwrap());
        let data = &self.get(id)?.2;
        let start = (offset as usize).min(data.len());
        let n = dst.len().min(data.len() - start);
        dst[..n].copy_from_slice(&data[start..start + n]);
        Ok(n)
    }
}

#[test]
fn extentfs_image_root_boots_probe_and_copies_up_writes() {
    let mut img = TestImage::default();
    let root = img.add(0, b"", S_IFDIR | 0o755, b"");
    let etc = img.add(root, b"etc", S_IFDIR | 0o755, b"");
    let bin = img.add(root, b"bin", S_IFDIR | 0o755, b"");
    img.add(etc, b"hello.txt", S_IFREG | 0o644, b"hello-image\n");
    img.add(root, b"hello-link", S_IFLNK | 0o777, b"etc/hello.txt");
    img.add(bin, b"probe", S_IFREG | 0o755, probe_elf());
    let image = Arc::new(img);

    let out = run_in_process(
        RootSource::Image(Arc::clone(&image) as Arc<dyn ExtentImageSource>),
        &["overlay", "net"],
        JobId::new(3, 9),
    );
    assert_probe_output(&out, "hello-image", "job-001g000000000009");
    assert!(out.lines().any(|l| l == "overlay=overlay-ok"), "{out}");
    assert!(
        out.lines().any(|l| l == "net=lo"),
        "/proc/net/dev over an image root: {out}"
    );
}

#[test]
fn direct_run_platform_flag_selects_backend_and_rejects_unknown() {
    let tmp = TempDir::new("rvisor-m2-platform-run");
    let elf = tmp.path().join("probe");
    fs::write(&elf, probe_elf()).unwrap();
    fs::set_permissions(&elf, fs::Permissions::from_mode(0o755)).unwrap();
    let elf = elf.to_str().unwrap();

    for p in ["auto", "ptrace", "systrap"] {
        let mut cmd = warden(&["--platform", p, "--run", elf, "--", "noroot"]);
        cmd.env("RVISOR_PLATFORM", "bogus");
        let (status, out, err) = run_warden(cmd, b"");
        assert!(status.success(), "--platform {p}: {status}\n{out}\n{err}");
        assert!(out.lines().any(|l| l == "done"), "--platform {p}: {out}");
    }

    let (status, _, err) = run_warden(warden(&["--platform=bogus", "--run", elf]), b"");
    assert_eq!(status.code(), Some(2));
    assert!(err.contains("--platform"), "{err}");
}

fn read_frame(stream: &mut UnixStream) -> RuntimeControlMessage {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr).expect("read frame header");
    let len = FrameHeader::decode(&hdr)
        .expect("decode header")
        .payload_len as usize;
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + len, 0);
    stream
        .read_exact(&mut full[FrameHeader::WIRE_LEN..])
        .expect("read frame payload");
    RuntimeControlMessage::decode_frame(&full)
        .expect("decode frame")
        .1
}

/// A warden in control-socket mode running the probe as a cold-booted job.
struct ControlWarden {
    guard: ChildGuard,
    conn: UnixStream,
    stdout: mpsc::Receiver<String>,
    stderr: thread::JoinHandle<String>,
    _tmp: TempDir,
}

impl ControlWarden {
    fn start(prefix: &str, probe_args: &[&str], job_id: JobId) -> Self {
        let tmp = TempDir::new(prefix);
        let sock = tmp.path().join("w.sock");
        let blobs = tmp.path().join("blobs");
        let store = LocalDirStore::open(&blobs).unwrap();
        let (image, _) = store.put_data(probe_elf()).unwrap();
        let mut argv = vec!["/bin/probe".to_owned()];
        argv.extend(probe_args.iter().map(|a| (*a).to_owned()));
        let (spec_blob, _) = store
            .put_cold_boot_spec(&ColdBootSpec {
                image,
                argv,
                env: vec![],
                tty: false,
                options: Default::default(),
            })
            .unwrap();

        let mut cmd = warden(&["--platform", "ptrace"]);
        cmd.arg("--control-socket")
            .arg(&sock)
            .arg("--blob-dir")
            .arg(&blobs)
            .arg("--exit-journal")
            .arg(tmp.path().join("exit.journal"))
            .env("RVISOR_PLATFORM", "bogus")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut guard = ChildGuard(Some(cmd.spawn().expect("spawn warden")));
        let stdout = stdout_lines(guard.child().stdout.take().unwrap());
        let mut stderr = guard.child().stderr.take().unwrap();
        let stderr = thread::spawn(move || {
            let mut s = String::new();
            let _ = stderr.read_to_string(&mut s);
            s
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut conn = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(e) => {
                    assert!(Instant::now() < deadline, "control socket never bound: {e}");
                    thread::sleep(Duration::from_millis(20));
                }
            }
        };
        conn.set_read_timeout(Some(GUEST_TIMEOUT)).unwrap();
        let start = RuntimeControlMessage::StartColdBoot(RuntimeStartColdBoot {
            job_id,
            worker_id: 1,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            spec_blob,
            lease_deadline_ms: 60_000,
        });
        conn.write_all(&start.encode_frame(1).unwrap()).unwrap();
        assert_eq!(read_frame(&mut conn), RuntimeControlMessage::Ready);
        Self {
            guard,
            conn,
            stdout,
            stderr,
            _tmp: tmp,
        }
    }

    /// Wait for `Exited` and the warden's own exit; returns the exit reason and
    /// code, the remaining guest stdout lines and the warden's stderr.
    fn finish(mut self) -> ((ExitReason, i32), Vec<String>, String) {
        let exit = loop {
            if let RuntimeControlMessage::Exited(rec) = read_frame(&mut self.conn) {
                break (rec.reason, rec.exit_code);
            }
        };
        drop(self.conn);
        assert!(self.guard.wait_timeout(Duration::from_secs(10)).success());
        (
            exit,
            self.stdout.iter().collect(),
            self.stderr.join().unwrap(),
        )
    }
}

fn stdout_lines(stdout: ChildStdout) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    rx
}

fn wait_for_line(lines: &mpsc::Receiver<String>, want: &str) {
    loop {
        let line = lines
            .recv_timeout(GUEST_TIMEOUT)
            .unwrap_or_else(|e| panic!("guest never printed `{want}`: {e}"));
        if line == want {
            return;
        }
    }
}

#[test]
fn control_socket_platform_flag_boots_job_with_run_rvisor_identity() {
    let (status, _, err) = run_warden(
        warden(&[
            "--platform=bogus",
            "--control-socket",
            "/x",
            "--blob-dir",
            "/y",
            "--exit-journal",
            "/z",
        ]),
        b"",
    );
    assert_eq!(status.code(), Some(2), "{err}");

    let job = ControlWarden::start("rvisor-m2-platform-ctl", &["noroot"], JobId::new(5, 9));
    let (exit, out, err) = job.finish();
    assert_eq!(exit, (ExitReason::Exited, 0));
    assert!(
        out.iter().any(|l| l == "job=job-002g000000000009"),
        "{out:?}"
    );
    assert!(out.iter().any(|l| l == "done"), "{out:?}");
    // A supervised warden's stderr is the worker's own: guest fd 2 stays on the console.
    assert!(out.iter().any(|l| l == "stderr-ok"), "{out:?}");
    assert!(!err.contains("stderr-ok"), "{err}");
}

#[test]
fn control_socket_snapshot_is_refused_after_the_guest_changes_tmp() {
    let mut job = ControlWarden::start(
        "rvisor-m2-ctl-snapshot-refusal",
        &["noroot", "hold"],
        JobId::new(5, 10),
    );
    wait_for_line(&job.stdout, "held");
    let snapshot = RuntimeControlMessage::Snapshot(RuntimeSnapshot {
        epoch: PlacementEpoch(1),
        mode: SnapshotMode::Fork,
        parts: SnapshotParts::FS_AND_MEMORY,
    });
    job.conn
        .write_all(&snapshot.encode_frame(2).unwrap())
        .unwrap();
    // Step 4C: live snapshots now capture modified TmpFs via `RVFS0001`.
    match read_frame(&mut job.conn) {
        RuntimeControlMessage::SnapshotCommitted(_) => {}
        other => panic!("Step 4C captures tmpfs via RVFS0001, got {other:?}"),
    }
    let kill = RuntimeControlMessage::Terminate(RuntimeTerminate { grace_ms: 0 });
    job.conn.write_all(&kill.encode_frame(3).unwrap()).unwrap();
    assert_eq!(job.finish().0.0, ExitReason::Killed);
}

#[test]
fn stdin_read_blocks_until_sigterm_interrupts_it() {
    let tmp = TempDir::new("rvisor-m2-stdin-sigterm");
    make_rootfs(tmp.path());
    let mut cmd = warden(&[
        "--rootfs",
        tmp.path().to_str().unwrap(),
        "--run",
        "/bin/probe",
        "--",
        "stdin",
    ]);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut guard = ChildGuard(Some(cmd.spawn().expect("spawn warden")));
    let _stdin_held_open = guard.child().stdin.take().unwrap();
    let lines = stdout_lines(guard.child().stdout.take().unwrap());
    wait_for_line(&lines, "tmp=tmp-ok");
    thread::sleep(Duration::from_millis(200));
    assert!(
        guard.child().try_wait().unwrap().is_none(),
        "guest must block on stdin"
    );
    let pid = guard.child().id().to_string();
    assert!(
        Command::new("kill")
            .args(["-TERM", &pid])
            .status()
            .unwrap()
            .success()
    );
    let status = guard.wait_timeout(Duration::from_secs(10));
    assert_eq!(
        status.code(),
        Some(128 + 15),
        "SIGTERM must interrupt the blocked read"
    );
}

/// Boot the probe in-process (from `root`, or from an empty root when `None`),
/// wait until it holds, and return what a live snapshot answers.
fn snapshot_held_probe(root: Option<&Path>, args: &[&str]) -> Result<(), String> {
    let tmp = TempDir::new("rvisor-m2-snapshot-guard");
    let console = Console::capture();
    let guest_args: Vec<_> = args.iter().map(Into::into).collect();
    let mut boot = resolve_rootfs_elf(Path::new("/bin/probe"), &guest_args);
    let root = match root {
        Some(dir) => RootSource::HostDir(dir.to_path_buf()),
        None => {
            boot = ResolvedColdBoot {
                elf_bytes: probe_elf().to_vec(),
                ..boot
            };
            RootSource::Empty
        }
    };
    let fs = SandboxFsConfig::with_root(root);
    let mut sandbox =
        RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs).expect("launch");
    let deadline = Instant::now() + GUEST_TIMEOUT;
    while !console.text().lines().any(|l| l == "held") {
        assert!(
            Instant::now() < deadline,
            "probe never reached hold: {}",
            console.text()
        );
        thread::sleep(Duration::from_millis(10));
    }
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let options = CaptureOptions::durable_full(JobId::new(1, 1), native_arch());
    // The worker's Snapshot goes through this handle, not `RunningSandbox::snapshot_live`.
    let detached = sandbox
        .live_snapshotter()
        .snapshot_live(&store, options.clone());
    let direct = sandbox.snapshot_live(&store, options);
    assert_eq!(detached.is_ok(), direct.is_ok());
    sandbox.send_sigkill().unwrap();
    let done = sandbox
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("killed");
    assert_eq!(done.live_frames_after_teardown, 0);
    detached.map(drop).map_err(|e| e.to_string())
}

#[test]
fn live_snapshot_of_an_untouched_empty_root_sandbox_is_taken() {
    snapshot_held_probe(None, &["idle"]).expect("nothing to lose, so no refusal");
}

#[test]
fn live_snapshot_is_refused_after_the_guest_changes_tmp() {
    // Step 4C: modified TmpFs is now captured via `RVFS0001`.
    snapshot_held_probe(None, &["noroot", "hold"])
        .expect("Step 4C captures modified tmpfs via RVFS0001");
}

#[test]
fn live_snapshot_is_refused_while_an_unlinked_tmpfs_file_is_mapped() {
    let err = snapshot_held_probe(None, &["mapgone", "idle"]).unwrap_err();
    assert!(err.contains("guest mapped a tmpfs file"), "{err}");
}

#[test]
fn live_snapshot_is_refused_after_dup_over_a_console_fd() {
    // Step 4C: modified open FDs (including redirected console FDs) are now
    // captured via `RVFS0001` + `console_fds_v1`.
    snapshot_held_probe(None, &["redirect", "idle"])
        .expect("Step 4C captures dup'd FDs via RVFS0001");
}

#[test]
fn live_snapshot_is_refused_after_chdir() {
    // Step 4C: changed `cwd` is now captured via `RVFS0001`.
    snapshot_held_probe(None, &["chdir", "idle"]).expect("Step 4C captures chdir via RVFS0001");
}

#[test]
fn live_snapshot_is_refused_for_a_populated_root() {
    // Step 4C: `HostDir` populates a `TmpFs` root, and the ELF loader pages
    // `/bin/probe` out of `TmpFs`; mmap-paged `TmpFs` remains fail-closed.
    let tmp = TempDir::new("rvisor-m2-snapshot-root");
    make_rootfs(tmp.path());
    let err = snapshot_held_probe(Some(tmp.path()), &["idle"]).unwrap_err();
    assert!(err.contains("guest mapped a tmpfs file"), "{err}");
}

fn native_arch() -> HostArch {
    if cfg!(target_arch = "aarch64") {
        HostArch::Arm64
    } else {
        HostArch::X86_64
    }
}
