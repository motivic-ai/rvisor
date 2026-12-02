#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]

//! Black-box and launch tests for `--export-root <file>` / `SandboxFsConfig::export_root_at_exit`.

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, ColdBootOptions, ColdBootSpec,
    IndexEnvelope, LocalDirStore,
};
use rvisor_image::{ImageConfig, ImageReader, IngestOptions, InodeKind, ingest_dir};
use rvisor_kernel_sys::TaskExit;
use rvisor_protocol::{
    Attempt, ExitReason, FrameHeader, HostArch, JobId, PlacementEpoch, WardenControlMessage,
    WardenStartColdBoot,
};
use rvisor_warden::DIRECT_WARDEN_FAILURE_EXIT_CODE;
use rvisor_warden::cli::parse_blob_id_hex;
use rvisor_warden::error::WardenError;
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::guestfs_bridge::format_blob_id_hex;
use rvisor_warden::image::{resolve_direct_elf, resolve_image_boot};
use rvisor_warden::rootfs::LayeredBlobStore;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox};
use rvisor_warden_control::{ExitJournal, WardenJobDir};
use rvisor_warden_snapshot::{CaptureOptions, RVIM_FS_KIND, SnapshotParts};

const GUEST_TIMEOUT: Duration = Duration::from_secs(60);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-root-export-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-warden");
        Self(Some(child))
    }

    fn wait_output(mut self, timeout: Duration) -> Output {
        let deadline = Instant::now() + timeout;
        let child = self.0.as_mut().expect("child present");
        while child.try_wait().expect("try_wait").is_none() {
            assert!(Instant::now() < deadline, "rvisor-warden timed out");
            thread::sleep(Duration::from_millis(20));
        }
        self.0
            .take()
            .expect("child present")
            .wait_with_output()
            .expect("wait_with_output")
    }

    fn take_stdout(&mut self) -> std::process::ChildStdout {
        self.0
            .as_mut()
            .expect("child present")
            .stdout
            .take()
            .expect("stdout piped")
    }

    fn sigkill_and_wait(mut self) -> ExitStatus {
        let mut child = self.0.take().expect("child present");
        child.kill().expect("SIGKILL rvisor-warden");
        child.wait().expect("reap killed rvisor-warden")
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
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

fn build_fixture(out_dir: &Path, name: &str) -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = out_dir.join(name);
    let status = Command::new("rustc")
        .current_dir(&root)
        .args([
            "--edition=2024",
            "--target",
            target_triple(),
            "-C",
            "linker=rust-lld",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-O",
            "-o",
        ])
        .arg(&out)
        .arg(format!("fixtures/{name}.rs"))
        .status()
        .expect("invoke rustc for fixture");
    assert!(status.success(), "rustc {name} fixture: {status}");
    out
}

fn build_base_image(tmp: &TempDir) -> (Arc<dyn BlobStore>, BlobId, PathBuf) {
    build_base_image_with_config(tmp, ImageConfig::default())
}

fn build_base_image_with_config(
    tmp: &TempDir,
    config: ImageConfig,
) -> (Arc<dyn BlobStore>, BlobId, PathBuf) {
    build_base_image_with(tmp, config, true)
}

fn build_base_image_with(
    tmp: &TempDir,
    config: ImageConfig,
    with_tmp: bool,
) -> (Arc<dyn BlobStore>, BlobId, PathBuf) {
    let elf_path = build_fixture(&tmp.0, "root_export");
    let elf = fs::read(&elf_path).expect("read compiled fixture");

    let root = tmp.0.join("rootfs");
    for dir in ["bin", "etc", "data", "work"] {
        fs::create_dir_all(root.join(dir)).expect("create rootfs dir");
    }
    if with_tmp {
        fs::create_dir(root.join("tmp")).expect("create tmp");
        fs::set_permissions(root.join("tmp"), fs::Permissions::from_mode(0o1777))
            .expect("chmod tmp");
        fs::write(root.join("tmp/base.txt"), b"from the base\n").expect("write tmp/base.txt");
    }
    let probe_path = root.join("bin/probe");
    fs::write(&probe_path, &elf).expect("write probe");
    fs::set_permissions(&probe_path, fs::Permissions::from_mode(0o755)).expect("chmod probe");
    let rel_probe = root.join("work/relprobe");
    fs::write(&rel_probe, &elf).expect("write relprobe");
    fs::set_permissions(&rel_probe, fs::Permissions::from_mode(0o755)).expect("chmod relprobe");
    fs::write(root.join("etc/patchme"), b"hello original tail\n").expect("write patchme");
    fs::write(root.join("etc/doomed"), b"remove me\n").expect("write doomed");
    fs::write(root.join("data/mapped"), vec![0x11u8; 8192]).expect("write mapped");

    let blob_dir = tmp.0.join("blobs");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&blob_dir).expect("open blob store"));
    let ingested =
        ingest_dir(store.as_ref(), &root, config, &IngestOptions::default()).expect("ingest image");
    (store, ingested.image_id, blob_dir)
}

fn read_exported_id(path: &Path) -> BlobId {
    let text = fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read export file {}: {e}", path.display()));
    assert!(
        text.ends_with('\n'),
        "export file must end with newline: {text:?}"
    );
    let line = &text[..text.len() - 1];
    assert!(
        !line.contains('\n'),
        "export file must be a single line: {text:?}"
    );
    parse_blob_id_hex(line).unwrap_or_else(|| panic!("invalid BlobId hex in export file: {line:?}"))
}

fn verify_exported_mutations(store: &dyn BlobStore, exported_id: &BlobId) {
    let reader = ImageReader::load(store, exported_id).expect("load exported image");

    let created_ino = reader
        .resolve_path("/out/sub/created.txt")
        .expect("resolve created")
        .expect("/out/sub/created.txt must exist");
    assert_eq!(
        reader.read_file(store, created_ino).expect("read created"),
        b"created by guest\n"
    );

    let patch_ino = reader
        .resolve_path("/etc/patchme")
        .expect("resolve patchme")
        .expect("/etc/patchme must exist");
    assert_eq!(
        reader.read_file(store, patch_ino).expect("read patchme"),
        b"hello PATCHEDl tail\n"
    );

    assert_eq!(
        reader.resolve_path("/etc/doomed").expect("resolve doomed"),
        None,
        "/etc/doomed must be removed"
    );

    let link_ino = reader
        .resolve_path("/out/link")
        .expect("resolve link")
        .expect("/out/link must exist");
    assert_eq!(
        reader.getattr(link_ino).expect("getattr link").kind,
        InodeKind::Symlink
    );
    assert_eq!(
        reader.readlink(link_ino).expect("readlink"),
        b"sub/created.txt"
    );

    let mapped_ino = reader
        .resolve_path("/data/mapped")
        .expect("resolve mapped")
        .expect("/data/mapped must exist");
    let mapped_bytes = reader.read_file(store, mapped_ino).expect("read mapped");
    let mut expected_mapped = vec![0x11u8; 8192];
    expected_mapped[128..128 + b"MAP_SHARED_DIRTY".len()].copy_from_slice(b"MAP_SHARED_DIRTY");
    expected_mapped[4096 + 16..4096 + 16 + b"PAGE2_DIRTY".len()].copy_from_slice(b"PAGE2_DIRTY");
    assert_eq!(
        mapped_bytes, expected_mapped,
        "MAP_SHARED dirty pages without msync must be captured in export"
    );
}

#[test]
fn root_export_direct_image_captures_mutations_and_reboots() {
    let tmp = TempDir::new("mutate");
    let (store, base_id, blob_dir) = build_base_image(&tmp);
    let export_file = tmp.0.join("exported.id");

    let out = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(format_blob_id_hex(&base_id))
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&export_file)
            .args(["--", "/bin/probe", "mutate"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert!(
        out.status.success(),
        "status={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    let exported_id = read_exported_id(&export_file);
    assert_ne!(exported_id, base_id);
    verify_exported_mutations(store.as_ref(), &exported_id);

    // Boot a second warden directly on the exported id and verify the created file.
    let exported_hex = fs::read_to_string(&export_file)
        .expect("re-read export file")
        .trim_end_matches('\n')
        .to_owned();
    let out2 = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(&exported_hex)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .args([
                "--",
                "/bin/probe",
                "verify",
                "/out/sub/created.txt",
                "created by guest\n",
            ]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert!(
        out2.status.success(),
        "second warden status={} stderr={}",
        out2.status,
        String::from_utf8_lossy(&out2.stderr)
    );
}

#[test]
fn root_export_direct_image_nonzero_exit_writes_no_file() {
    let tmp = TempDir::new("nonzero");
    let (_store, base_id, blob_dir) = build_base_image(&tmp);
    let export_file = tmp.0.join("exported.id");

    let out = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(format_blob_id_hex(&base_id))
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&export_file)
            .args(["--", "/bin/probe", "fail"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !export_file.exists(),
        "no export file may be written on non-zero exit"
    );
}

#[test]
fn root_export_direct_image_stale_file_removed_on_nonzero_exit() {
    let tmp = TempDir::new("stale");
    let (_store, base_id, blob_dir) = build_base_image(&tmp);
    let export_file = tmp.0.join("exported.id");
    fs::write(&export_file, "stale-previous-export\n").expect("seed stale file");

    let out = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(format_blob_id_hex(&base_id))
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&export_file)
            .args(["--", "/bin/probe", "fail"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !export_file.exists(),
        "stale export file must be removed at startup before guest runs"
    );
}

#[test]
fn root_export_direct_image_untouched_root_exports_base_image_id() {
    let tmp = TempDir::new("untouched");
    let (_store, base_id, blob_dir) = build_base_image(&tmp);
    let export_file = tmp.0.join("exported.id");

    let out = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(format_blob_id_hex(&base_id))
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&export_file)
            .args(["--", "/bin/probe", "noop"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert!(
        out.status.success(),
        "status={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );

    let exported_id = read_exported_id(&export_file);
    assert_eq!(exported_id, base_id);
}

fn run_probe(image: &BlobId, blob_dir: &Path, export: Option<&Path>, probe: &[&str]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-warden"));
    cmd.arg("--image")
        .arg(format_blob_id_hex(image))
        .arg("--blob-dir")
        .arg(blob_dir);
    if let Some(path) = export {
        cmd.arg("--export-root").arg(path);
    }
    cmd.args(["--", "/bin/probe"]).args(probe);
    ChildGuard::spawn(&mut cmd).wait_output(GUEST_TIMEOUT)
}

#[test]
fn root_export_keeps_tmp_on_the_root() {
    let tmp = TempDir::new("tmp-on-root");
    let (store, base_id, blob_dir) = build_base_image(&tmp);
    let export_file = tmp.0.join("exported.id");
    let stderr = |out: &Output| String::from_utf8_lossy(&out.stderr).into_owned();

    let out = run_probe(
        &base_id,
        &blob_dir,
        Some(&export_file),
        &["verify", "/tmp/base.txt", "from the base\n"],
    );
    assert!(out.status.success(), "base /tmp hidden: {}", stderr(&out));

    let out = run_probe(
        &base_id,
        &blob_dir,
        Some(&export_file),
        &["write", "/tmp/step1.txt", "one\n"],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let step1_id = read_exported_id(&export_file);
    let reader = ImageReader::load(store.as_ref(), &step1_id).expect("load exported image");
    for (path, want) in [
        ("/tmp/step1.txt", &b"one\n"[..]),
        ("/tmp/base.txt", b"from the base\n"),
    ] {
        let ino = reader
            .resolve_path(path)
            .expect("resolve")
            .unwrap_or_else(|| panic!("{path} missing from the export"));
        assert_eq!(reader.read_file(store.as_ref(), ino).expect("read"), want);
    }
    let tmp_ino = reader.resolve_path("/tmp").expect("resolve").expect("/tmp");
    assert_eq!(
        reader.getattr(tmp_ino).expect("getattr").mode & 0o7777,
        0o1777
    );

    let out = run_probe(
        &step1_id,
        &blob_dir,
        Some(&export_file),
        &["verify", "/tmp/step1.txt", "one\n"],
    );
    assert!(out.status.success(), "next step: {}", stderr(&out));
    assert_eq!(read_exported_id(&export_file), step1_id);

    let out = run_probe(
        &step1_id,
        &blob_dir,
        None,
        &["verify", "/tmp/step1.txt", "one\n"],
    );
    assert_eq!(
        out.status.code(),
        Some(2),
        "without --export-root /tmp is a fresh tmpfs: {}",
        stderr(&out)
    );
}

#[test]
fn root_export_does_not_create_tmp() {
    let tmp = TempDir::new("no-tmp");
    let (store, base_id, blob_dir) = build_base_image_with(&tmp, ImageConfig::default(), false);
    let export_file = tmp.0.join("exported.id");
    let exported = |probe: &[&str]| {
        let out = run_probe(&base_id, &blob_dir, Some(&export_file), probe);
        assert!(
            out.status.success(),
            "{probe:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        ImageReader::load(store.as_ref(), &read_exported_id(&export_file)).expect("load export")
    };

    let reader = exported(&["write", "/out.txt", "x"]);
    assert!(reader.resolve_path("/out.txt").expect("resolve").is_some());
    assert_eq!(
        reader.resolve_path("/tmp").expect("resolve"),
        None,
        "the warden must not add /tmp to an exported root"
    );

    let reader = exported(&["mkdir", "/tmp"]);
    let ino = reader
        .resolve_path("/tmp")
        .expect("resolve")
        .expect("a /tmp the guest made is exported");
    assert_eq!(
        reader.getattr(ino).expect("getattr").kind,
        InodeKind::Directory
    );
}

#[test]
fn snapshot_of_an_exporting_sandbox_keeps_a_guest_made_tmp() {
    let tmp = TempDir::new("snapshot-tmp");
    let (store, base_id, _blob_dir) = build_base_image_with(&tmp, ImageConfig::default(), false);
    let boot = resolve_image_boot(
        &store,
        &base_id,
        vec!["/bin/probe".into(), "mkdir-wait".into(), "/tmp".into()],
        &[],
    )
    .expect("resolve image boot");
    let fs = SandboxFsConfig {
        export_root_at_exit: true,
        ..SandboxFsConfig::default()
    };
    let mut sandbox =
        RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs).expect("launch sandbox");

    let arch = if cfg!(target_arch = "aarch64") {
        HostArch::Arm64
    } else {
        HostArch::X86_64
    };
    let deadline = Instant::now() + GUEST_TIMEOUT;
    loop {
        let mut opts = CaptureOptions::durable_full(JobId::new(0, 1), arch);
        opts.parts = SnapshotParts::FS_AND_MEMORY;
        let snap = sandbox
            .live_snapshotter()
            .snapshot_live(&store, opts)
            .expect("live snapshot");
        let root = snap
            .manifest
            .fs_roots
            .iter()
            .find(|r| r.fs_kind == RVIM_FS_KIND)
            .expect("image root in the manifest");
        let reader = ImageReader::load(store.as_ref(), &root.root_blob).expect("load root");
        if reader.resolve_path("/tmp").expect("resolve").is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the guest's /tmp never appeared in a snapshot's root"
        );
        thread::sleep(Duration::from_millis(50));
    }

    sandbox.send_sigkill().expect("kill guest");
    sandbox
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("sandbox timed out");
    sandbox.finish_after_completion();
}

fn connect_with_retry(sock: &Path, timeout: Duration) -> UnixStream {
    let deadline = Instant::now() + timeout;
    loop {
        match UnixStream::connect(sock) {
            Ok(s) => {
                s.set_read_timeout(Some(GUEST_TIMEOUT)).unwrap();
                s.set_write_timeout(Some(Duration::from_secs(5))).unwrap();
                return s;
            }
            Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("connect {} timed out: {e}", sock.display()),
        }
    }
}

fn read_warden_frame(stream: &mut UnixStream) -> WardenControlMessage {
    let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr_buf).expect("read frame header");
    let hdr = FrameHeader::decode(&hdr_buf).expect("decode frame header");
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
    full.extend_from_slice(&hdr_buf);
    let mut payload = vec![0u8; hdr.payload_len as usize];
    stream.read_exact(&mut payload).expect("read frame payload");
    full.extend_from_slice(&payload);
    let (_, msg) = WardenControlMessage::decode_frame(&full).expect("decode warden frame");
    msg
}

#[test]
fn root_export_control_socket_writes_before_exit_journal_and_exited() {
    let tmp = TempDir::new("control");
    let (store, base_id, blob_dir) = build_base_image(&tmp);
    let job_dir_path = tmp.0.join("job");
    fs::create_dir_all(&job_dir_path).expect("create job dir");
    let layout = WardenJobDir::new(&job_dir_path);
    let export_file = layout.root_export_path();
    fs::write(&export_file, "stale\n").expect("seed stale file");

    let spec = ColdBootSpec {
        image: base_id,
        argv: vec!["./relprobe".into(), "mutate".into()],
        env: vec![],
        tty: false,
        options: ColdBootOptions {
            cwd: Some("/work".into()),
            export_root: true,
            ..Default::default()
        },
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).expect("put cold boot spec");

    let guard = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--job-dir")
            .arg(&job_dir_path)
            .arg("--blob-dir")
            .arg(&blob_dir),
    );

    let mut conn = connect_with_retry(&layout.control_socket_path(), Duration::from_secs(10));
    assert!(
        !export_file.exists(),
        "stale export file should be removed at warden startup"
    );

    let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
        job_id: JobId::new(1, 7),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob: spec_id,
        lease_deadline_ms: 30_000,
    });
    let frame = start.encode_frame(1).expect("encode StartColdBoot");
    conn.write_all(&frame).expect("send StartColdBoot");

    match read_warden_frame(&mut conn) {
        WardenControlMessage::Ready => {}
        other => panic!("expected Ready, got {other:?}"),
    }

    let exited = match read_warden_frame(&mut conn) {
        WardenControlMessage::Exited(rec) => rec,
        other => panic!("expected Exited, got {other:?}"),
    };
    assert_eq!(exited.reason, ExitReason::Exited);
    assert_eq!(exited.exit_code, 0);

    // Immediately upon observing Exited, both exit journal and export file must be present.
    let journal = ExitJournal::read_file(layout.exit_journal_path()).expect("read exit journal");
    assert_eq!(journal, exited);
    assert!(
        export_file.exists(),
        "export file must exist when Exited and exit journal are observed"
    );

    let exported_id = read_exported_id(&export_file);
    assert_ne!(exported_id, base_id);
    verify_exported_mutations(store.as_ref(), &exported_id);

    drop(conn);
    let out = guard.wait_output(GUEST_TIMEOUT);
    assert!(
        out.status.success(),
        "warden status={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn root_export_launch_rejects_non_rvim_root() {
    let tmp = TempDir::new("reject-non-rvim");
    let elf_path = build_fixture(&tmp.0, "root_export");
    let boot = resolve_direct_elf(&elf_path, &["noop".into()]).expect("resolve direct elf");
    let fs = SandboxFsConfig {
        root: RootSource::Empty,
        export_root_at_exit: true,
        ..SandboxFsConfig::default()
    };
    let err = RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs)
        .err()
        .expect("launch with non-RVIM root must fail when export_root_at_exit is set");
    assert!(
        matches!(err, WardenError::Cli(_)),
        "expected WardenError::Cli, got {err:?}"
    );
}

#[test]
fn root_export_direct_image_env_sets_new_and_overrides_image_vars() {
    let tmp = TempDir::new("env");
    let cfg = ImageConfig {
        env: vec![
            "BASE_ONLY=from-image".into(),
            "OVERRIDE=old".into(),
            "DUP=img".into(),
        ],
        ..ImageConfig::default()
    };
    let (_store, base_id, blob_dir) = build_base_image_with_config(&tmp, cfg);

    let out = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(format_blob_id_hex(&base_id))
            .arg("--blob-dir")
            .arg(&blob_dir)
            .args([
                "--env",
                "NEW_VAR=fresh-value",
                "--env=OVERRIDE=from-flag",
                "--env",
                "DUP=first",
                "--env=DUP=second",
                "--",
                "/bin/probe",
                "check-env",
                "BASE_ONLY=from-image",
                "OVERRIDE=from-flag",
                "NEW_VAR=fresh-value",
                "DUP=second",
            ]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert!(
        out.status.success(),
        "status={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn root_export_direct_image_cwd_sets_getcwd_resolves_relative_argv0_and_rejects_missing() {
    let tmp = TempDir::new("cwd");
    let cfg = ImageConfig {
        working_dir: "/etc".into(),
        ..ImageConfig::default()
    };
    let (_store, base_id, blob_dir) = build_base_image_with_config(&tmp, cfg);
    let base_hex = format_blob_id_hex(&base_id);

    // 1. --cwd overrides image working_dir for getcwd.
    let out = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(&base_hex)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .args(["--cwd", "/work", "--", "/bin/probe", "check-cwd", "/work"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert!(
        out.status.success(),
        "status={} stdout={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "/work");

    // 2. Relative argv[0] resolves against --cwd (relprobe lives only in /work).
    let out_rel = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(&base_hex)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .args(["--cwd=/work", "--", "./relprobe", "check-cwd", "/work"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert!(
        out_rel.status.success(),
        "rel status={} stdout={} stderr={}",
        out_rel.status,
        String::from_utf8_lossy(&out_rel.stdout),
        String::from_utf8_lossy(&out_rel.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_rel.stdout).trim(), "/work");

    // 3. Missing directory fails launch with warden-failure status (125) and runs no guest.
    let out_missing = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(&base_hex)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .args([
                "--cwd",
                "/does-not-exist",
                "--",
                "/bin/probe",
                "check-cwd",
                "/does-not-exist",
            ]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert_eq!(
        out_missing.status.code(),
        Some(DIRECT_WARDEN_FAILURE_EXIT_CODE),
        "stderr={}",
        String::from_utf8_lossy(&out_missing.stderr)
    );
    assert!(
        out_missing.stdout.is_empty(),
        "guest must not have run: stdout={}",
        String::from_utf8_lossy(&out_missing.stdout)
    );
    let stderr = String::from_utf8_lossy(&out_missing.stderr);
    assert!(stderr.contains("/does-not-exist"), "stderr={stderr}");
}

fn list_blob_ids(store: &dyn BlobStore) -> BTreeSet<BlobId> {
    store
        .list(None)
        .expect("list blobs")
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

fn collect_relative_files(root: &Path) -> BTreeSet<PathBuf> {
    let mut out = BTreeSet::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(rel) = path.strip_prefix(root) {
                out.insert(rel.to_path_buf());
            }
        }
    }
    out
}

#[test]
fn root_export_blob_dir_isolates_writes_avoids_promotion_and_chains_steps() {
    let tmp = TempDir::new("export-blob-dir");
    let (base_store, base_id, base_dir) = build_base_image(&tmp);
    let base_ids_before = list_blob_ids(base_store.as_ref());
    let base_files_before = collect_relative_files(&base_dir);

    let export_dir = tmp.0.join("export-blobs");
    let export_file_1 = tmp.0.join("step1.id");
    let export_file_2 = tmp.0.join("step2.id");

    // Step 1: mutate base image, exporting only to export_dir.
    let out1 = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(format_blob_id_hex(&base_id))
            .arg("--blob-dir")
            .arg(&base_dir)
            .arg("--export-blob-dir")
            .arg(&export_dir)
            .arg("--export-root")
            .arg(&export_file_1)
            .args(["--", "/bin/probe", "mutate"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert!(
        out1.status.success(),
        "step1 status={} stderr={}",
        out1.status,
        String::from_utf8_lossy(&out1.stderr)
    );

    let step1_id = read_exported_id(&export_file_1);
    assert_ne!(step1_id, base_id);

    // Base store must have zero new blobs and zero new files.
    assert_eq!(list_blob_ids(base_store.as_ref()), base_ids_before);
    assert_eq!(collect_relative_files(&base_dir), base_files_before);

    // Export store must hold step1's index + new data, and must NOT have promoted base blobs.
    let export_store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&export_dir).expect("open export store"));
    let step1_export_ids = list_blob_ids(export_store.as_ref());
    assert!(step1_export_ids.contains(&step1_id));
    assert!(
        step1_export_ids
            .iter()
            .any(|id| id.tag.class() == BlobClass::Data),
        "export dir must hold newly written data blobs"
    );
    assert!(
        step1_export_ids.is_disjoint(&base_ids_before),
        "base blobs must not be promoted into export dir on read"
    );

    // Step 2: boot step1_id with the same --blob-dir + --export-blob-dir and export on top.
    let out2 = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(format_blob_id_hex(&step1_id))
            .arg("--blob-dir")
            .arg(&base_dir)
            .arg("--export-blob-dir")
            .arg(&export_dir)
            .arg("--export-root")
            .arg(&export_file_2)
            .args(["--", "/bin/probe", "mutate2"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert!(
        out2.status.success(),
        "step2 status={} stderr={}",
        out2.status,
        String::from_utf8_lossy(&out2.stderr)
    );

    let step2_id = read_exported_id(&export_file_2);
    assert_ne!(step2_id, step1_id);
    assert_eq!(list_blob_ids(base_store.as_ref()), base_ids_before);
    assert_eq!(collect_relative_files(&base_dir), base_files_before);

    let step2_export_ids = list_blob_ids(export_store.as_ref());
    assert!(step2_export_ids.contains(&step2_id));
    assert!(
        step2_export_ids.is_disjoint(&base_ids_before),
        "step 2 must not promote base blobs into export dir"
    );

    // Read step 2's image through a layered store over export_dir + base_dir.
    let layered = LayeredBlobStore::new(export_store, base_store);
    verify_exported_mutations(&layered, &step2_id);
    let reader = ImageReader::load(&layered, &step2_id).expect("load step2 image");
    let step2_ino = reader
        .resolve_path("/out/step2.txt")
        .expect("resolve step2.txt")
        .expect("/out/step2.txt must exist");
    assert_eq!(
        reader.read_file(&layered, step2_ino).expect("read step2"),
        b"step2 on top of step1\n"
    );
}

#[test]
fn root_export_direct_exit_status_codes() {
    let tmp = TempDir::new("exit-codes");
    let (_store, base_id, blob_dir) = build_base_image(&tmp);
    let base_hex = format_blob_id_hex(&base_id);
    let export_file = tmp.0.join("exported.id");

    // 1. Guest exit 7 -> exit code 7.
    let out_exit7 = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(&base_hex)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&export_file)
            .args(["--", "/bin/probe", "exit", "7"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert_eq!(
        out_exit7.status.code(),
        Some(7),
        "stderr={}",
        String::from_utf8_lossy(&out_exit7.stderr)
    );
    assert!(!export_file.exists());

    // 2. Guest killed by SIGTERM (15) -> 128 + 15 = 143.
    let out_sig = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(&base_hex)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&export_file)
            .args(["--", "/bin/probe", "signal", "15"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert_eq!(
        out_sig.status.code(),
        Some(128 + 15),
        "stderr={}",
        String::from_utf8_lossy(&out_sig.stderr)
    );
    assert!(!export_file.exists());

    // 3. Warden failure: a missing directory for --export-root is refused before the guest runs -> 125.
    let bad_export = tmp.0.join("no-such-parent").join("exported.id");
    let out_fail_export = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(&base_hex)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&bad_export)
            .args(["--", "/bin/probe", "exit", "7"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert_eq!(
        out_fail_export.status.code(),
        Some(DIRECT_WARDEN_FAILURE_EXIT_CODE),
        "stderr={}",
        String::from_utf8_lossy(&out_fail_export.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out_fail_export.stderr).contains("does not exist"),
        "stderr={}",
        String::from_utf8_lossy(&out_fail_export.stderr)
    );
    assert!(!bad_export.exists());

    // 4. Warden failure: unknown image id -> 125.
    let missing_hex = format!("01{}", "00".repeat(32));
    let out_missing_img = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(&missing_hex)
            .arg("--blob-dir")
            .arg(&blob_dir),
    )
    .wait_output(GUEST_TIMEOUT);
    assert_eq!(
        out_missing_img.status.code(),
        Some(DIRECT_WARDEN_FAILURE_EXIT_CODE),
        "stderr={}",
        String::from_utf8_lossy(&out_missing_img.stderr)
    );
}

struct OrderCheckingStore {
    inner: Arc<dyn BlobStore>,
    puts: Mutex<Vec<(BlobId, BlobClass)>>,
    missing_refs_at_index_put: Mutex<Vec<(BlobId, BlobId)>>,
}

impl OrderCheckingStore {
    fn new(inner: Arc<dyn BlobStore>) -> Self {
        Self {
            inner,
            puts: Mutex::new(Vec::new()),
            missing_refs_at_index_put: Mutex::new(Vec::new()),
        }
    }
}

impl BlobStore for OrderCheckingStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        if id.tag.class() == BlobClass::Index {
            let env = IndexEnvelope::decode(data)?;
            let mut missing = self.missing_refs_at_index_put.lock().unwrap();
            for ref_id in &env.refs {
                if self.inner.head(ref_id)?.is_none() {
                    missing.push((*id, *ref_id));
                }
            }
        }
        let meta = self.inner.put(id, data)?;
        self.puts.lock().unwrap().push((*id, id.tag.class()));
        Ok(meta)
    }

    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }

    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }

    fn get_range_into(&self, id: &BlobId, offset: u64, dst: &mut [u8]) -> Result<(), BlobError> {
        self.inner.get_range_into(id, offset, dst)
    }

    fn ranges_are_local(&self) -> bool {
        self.inner.ranges_are_local()
    }

    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

#[test]
fn root_export_puts_all_referenced_blobs_before_index() {
    let tmp = TempDir::new("put-order");
    let (base_store, base_id, _base_dir) = build_base_image(&tmp);
    let export_store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.0.join("export-blobs")).expect("open export store"));
    let layered: Arc<dyn BlobStore> = Arc::new(LayeredBlobStore::new(export_store, base_store));
    let checker = Arc::new(OrderCheckingStore::new(layered));
    let checker_dyn: Arc<dyn BlobStore> = checker.clone();

    let boot = resolve_image_boot(
        &checker_dyn,
        &base_id,
        vec!["/bin/probe".into(), "mutate".into()],
        &[],
    )
    .expect("resolve image boot");
    let fs = SandboxFsConfig {
        export_root_at_exit: true,
        ..SandboxFsConfig::default()
    };
    let mut sandbox =
        RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, fs).expect("launch sandbox");
    let completion = sandbox
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("sandbox timed out");
    sandbox.finish_after_completion();

    assert!(
        matches!(
            completion.result,
            Ok(TaskExit::Exited(0) | TaskExit::GroupExited(0))
        ),
        "unexpected guest result: {:?}",
        completion.result
    );
    let exported_id = completion
        .root_export
        .expect("root_export present")
        .expect("root_export succeeded");

    let missing = checker.missing_refs_at_index_put.lock().unwrap();
    assert!(
        missing.is_empty(),
        "index was put before referenced blobs were present: {missing:?}"
    );
    let puts = checker.puts.lock().unwrap();
    assert!(
        puts.iter().any(|&(_, class)| class == BlobClass::Data),
        "expected at least one data blob put before index"
    );
    assert_eq!(
        puts.last(),
        Some(&(exported_id, BlobClass::Index)),
        "index blob must be put last: {puts:?}"
    );
    verify_exported_mutations(checker_dyn.as_ref(), &exported_id);
}

#[test]
fn root_export_sigkill_mid_run_leaves_no_export_and_next_run_succeeds() {
    let tmp = TempDir::new("sigkill");
    let (base_store, base_id, base_dir) = build_base_image(&tmp);
    let base_ids_before = list_blob_ids(base_store.as_ref());
    let export_dir = tmp.0.join("export-blobs");
    let export_file = tmp.0.join("exported.id");
    fs::write(&export_file, "stale-before-kill\n").expect("seed stale file");

    let mut guard = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(format_blob_id_hex(&base_id))
            .arg("--blob-dir")
            .arg(&base_dir)
            .arg("--export-blob-dir")
            .arg(&export_dir)
            .arg("--export-root")
            .arg(&export_file)
            .args(["--", "/bin/probe", "wait"]),
    );

    // Wait until the guest prints `ready` (proving it is running and has mutated `/`).
    let stdout = guard.take_stdout();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader_thread = thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap_or(0) > 0 {
            if line.trim() == "ready" {
                let _ = tx.send(());
                break;
            }
            line.clear();
        }
    });
    rx.recv_timeout(GUEST_TIMEOUT)
        .expect("timed out waiting for guest `ready` before SIGKILL");

    let killed_status = guard.sigkill_and_wait();
    let _ = reader_thread.join();
    assert!(!killed_status.success());
    assert!(
        !export_file.exists(),
        "killed warden must leave no export file"
    );
    // Ensure no leftover temporary export file in the target directory.
    for entry in fs::read_dir(&tmp.0).expect("read temp dir").flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        assert!(
            !name.starts_with(".exported.id."),
            "unexpected leftover temp file: {name}"
        );
    }

    // A following run on the same paths succeeds and exports a valid image.
    let out2 = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--image")
            .arg(format_blob_id_hex(&base_id))
            .arg("--blob-dir")
            .arg(&base_dir)
            .arg("--export-blob-dir")
            .arg(&export_dir)
            .arg("--export-root")
            .arg(&export_file)
            .args(["--", "/bin/probe", "mutate"]),
    )
    .wait_output(GUEST_TIMEOUT);
    assert!(
        out2.status.success(),
        "second run status={} stderr={}",
        out2.status,
        String::from_utf8_lossy(&out2.stderr)
    );
    let exported_id = read_exported_id(&export_file);
    assert_ne!(exported_id, base_id);
    assert_eq!(list_blob_ids(base_store.as_ref()), base_ids_before);

    let export_store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&export_dir).expect("open export store"));
    let layered = LayeredBlobStore::new(export_store, base_store);
    verify_exported_mutations(&layered, &exported_id);
}

#[test]
fn root_export_control_socket_export_blob_dir_isolates_writes() {
    let tmp = TempDir::new("control-export-blob-dir");
    let (base_store, base_id, base_dir) = build_base_image(&tmp);
    let job_dir_path = tmp.0.join("job");
    fs::create_dir_all(&job_dir_path).expect("create job dir");
    let layout = WardenJobDir::new(&job_dir_path);
    let export_dir = tmp.0.join("export-blobs");
    let export_file = job_dir_path.join("exported-root.id");

    let spec = ColdBootSpec {
        image: base_id,
        argv: vec!["/bin/probe".into(), "mutate".into()],
        env: vec![],
        tty: false,
        options: ColdBootOptions {
            export_root: true,
            ..Default::default()
        },
    };
    let (spec_id, _) = base_store
        .put_cold_boot_spec(&spec)
        .expect("put cold boot spec");
    let base_ids_before = list_blob_ids(base_store.as_ref());

    let guard = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--job-dir")
            .arg(&job_dir_path)
            .arg("--blob-dir")
            .arg(&base_dir)
            .arg("--export-root")
            .arg(&export_file)
            .arg("--export-blob-dir")
            .arg(&export_dir),
    );

    let mut conn = connect_with_retry(&layout.control_socket_path(), Duration::from_secs(10));
    let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
        job_id: JobId::new(1, 9),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob: spec_id,
        lease_deadline_ms: 30_000,
    });
    conn.write_all(&start.encode_frame(1).expect("encode StartColdBoot"))
        .expect("send StartColdBoot");

    match read_warden_frame(&mut conn) {
        WardenControlMessage::Ready => {}
        other => panic!("expected Ready, got {other:?}"),
    }
    let exited = match read_warden_frame(&mut conn) {
        WardenControlMessage::Exited(rec) => rec,
        other => panic!("expected Exited, got {other:?}"),
    };
    assert_eq!(exited.reason, ExitReason::Exited);
    assert_eq!(exited.exit_code, 0);

    let exported_id = read_exported_id(&export_file);
    assert_ne!(exported_id, base_id);
    assert_eq!(list_blob_ids(base_store.as_ref()), base_ids_before);

    let export_store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&export_dir).expect("open export store"));
    let export_ids = list_blob_ids(export_store.as_ref());
    assert!(export_ids.contains(&exported_id));
    assert!(export_ids.is_disjoint(&base_ids_before));

    let layered = LayeredBlobStore::new(export_store, base_store);
    verify_exported_mutations(&layered, &exported_id);

    drop(conn);
    let out = guard.wait_output(GUEST_TIMEOUT);
    assert!(
        out.status.success(),
        "warden status={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn start_cold_boot(conn: &mut UnixStream, spec_blob: BlobId) {
    let start = WardenControlMessage::StartColdBoot(WardenStartColdBoot {
        job_id: JobId::new(1, 9),
        worker_id: 1,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        spec_blob,
        lease_deadline_ms: 30_000,
    });
    conn.write_all(&start.encode_frame(1).expect("encode StartColdBoot"))
        .expect("send StartColdBoot");
}

#[test]
fn root_export_control_socket_follows_the_spec() {
    let tmp = TempDir::new("control-spec");
    let (store, base_id, blob_dir) = build_base_image(&tmp);
    let spec = |export_root: bool| {
        let spec = ColdBootSpec {
            image: base_id,
            argv: vec!["/bin/probe".into(), "mutate".into()],
            env: vec![],
            tty: false,
            options: ColdBootOptions {
                export_root,
                ..Default::default()
            },
        };
        store.put_cold_boot_spec(&spec).expect("put spec").0
    };

    // A spec that does not ask for an export leaves no file, whatever the warden was given.
    let job_dir_path = tmp.0.join("job");
    let layout = WardenJobDir::new(&job_dir_path);
    let guard = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--job-dir")
            .arg(&job_dir_path)
            .arg("--blob-dir")
            .arg(&blob_dir),
    );
    let mut conn = connect_with_retry(&layout.control_socket_path(), Duration::from_secs(10));
    start_cold_boot(&mut conn, spec(false));
    assert!(matches!(
        read_warden_frame(&mut conn),
        WardenControlMessage::Ready
    ));
    match read_warden_frame(&mut conn) {
        WardenControlMessage::Exited(rec) => assert_eq!(rec.exit_code, 0),
        other => panic!("expected Exited, got {other:?}"),
    }
    assert!(!layout.root_export_path().exists());
    drop(conn);
    assert!(guard.wait_output(GUEST_TIMEOUT).status.success());

    // A spec that asks for one is refused by a warden that has nowhere to write it.
    let sock = tmp.0.join("bare.sock");
    let _guard = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--control-socket")
            .arg(&sock)
            .arg("--exit-journal")
            .arg(tmp.0.join("bare.journal"))
            .arg("--blob-dir")
            .arg(&blob_dir),
    );
    let mut conn = connect_with_retry(&sock, Duration::from_secs(10));
    start_cold_boot(&mut conn, spec(true));
    match read_warden_frame(&mut conn) {
        WardenControlMessage::Error { message, .. } => {
            assert!(message.contains("--job-dir"), "{message}")
        }
        other => panic!("expected Error, got {other:?}"),
    }

    // Explicit `--export-root <file>` with `export_root: false` writes no file and gives the
    // guest a fresh `tmpfs` at `/tmp` (hiding the base image's `/tmp/base.txt`).
    let explicit_file = tmp.0.join("explicit.id");
    fs::write(&explicit_file, "stale\n").expect("seed stale explicit file");
    let explicit_sock = tmp.0.join("explicit.sock");
    let explicit_journal = tmp.0.join("explicit.journal");
    let check_tmp_spec = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: base_id,
            argv: vec![
                "/bin/probe".into(),
                "verify".into(),
                "/tmp/base.txt".into(),
                "from the base\n".into(),
            ],
            env: vec![],
            tty: false,
            options: ColdBootOptions::default(),
        })
        .expect("put check-tmp spec")
        .0;
    let guard = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--control-socket")
            .arg(&explicit_sock)
            .arg("--exit-journal")
            .arg(&explicit_journal)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&explicit_file),
    );
    let mut conn = connect_with_retry(&explicit_sock, Duration::from_secs(10));
    assert!(
        !explicit_file.exists(),
        "stale explicit export file should be removed at startup"
    );
    start_cold_boot(&mut conn, check_tmp_spec);
    assert!(matches!(
        read_warden_frame(&mut conn),
        WardenControlMessage::Ready
    ));
    match read_warden_frame(&mut conn) {
        WardenControlMessage::Exited(rec) => assert_eq!(
            rec.exit_code, 2,
            "base /tmp/base.txt must be hidden by fresh tmpfs when export_root is false"
        ),
        other => panic!("expected Exited, got {other:?}"),
    }
    assert!(!explicit_file.exists());
    drop(conn);
    assert!(guard.wait_output(GUEST_TIMEOUT).status.success());

    // Explicit `--export-root <file>` with `export_root: false` and exit 0 also writes no file.
    let explicit_sock2 = tmp.0.join("explicit2.sock");
    let explicit_journal2 = tmp.0.join("explicit2.journal");
    let guard = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--control-socket")
            .arg(&explicit_sock2)
            .arg("--exit-journal")
            .arg(&explicit_journal2)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&explicit_file),
    );
    let mut conn = connect_with_retry(&explicit_sock2, Duration::from_secs(10));
    start_cold_boot(&mut conn, spec(false));
    assert!(matches!(
        read_warden_frame(&mut conn),
        WardenControlMessage::Ready
    ));
    match read_warden_frame(&mut conn) {
        WardenControlMessage::Exited(rec) => assert_eq!(rec.exit_code, 0),
        other => panic!("expected Exited, got {other:?}"),
    }
    assert!(!explicit_file.exists());
    drop(conn);
    assert!(guard.wait_output(GUEST_TIMEOUT).status.success());

    // Explicit `--export-root` whose parent directory does not exist fails at startup without
    // creating the missing directory (matching direct `--image` mode).
    let missing_parent = tmp.0.join("missing-export-parent");
    let bad_export = missing_parent.join("out.id");
    let bad_out = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--control-socket")
            .arg(tmp.0.join("bad-parent.sock"))
            .arg("--exit-journal")
            .arg(tmp.0.join("bad-parent.journal"))
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&bad_export),
    )
    .wait_output(GUEST_TIMEOUT);
    assert!(
        !bad_out.status.success(),
        "explicit --export-root with missing parent must fail"
    );
    assert!(
        String::from_utf8_lossy(&bad_out.stderr).contains("does not exist"),
        "stderr={}",
        String::from_utf8_lossy(&bad_out.stderr)
    );
    assert!(!missing_parent.exists());
}

#[test]
fn control_socket_applies_spec_cwd_and_refuses_missing_cwd() {
    let tmp = TempDir::new("control-cwd");
    let (store, base_id, blob_dir) = build_base_image(&tmp);

    let bad_cwd_spec = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: base_id,
            argv: vec![
                "/bin/probe".into(),
                "check-cwd".into(),
                "/no-such-dir".into(),
            ],
            env: vec![],
            tty: false,
            options: ColdBootOptions {
                cwd: Some("/no-such-dir".into()),
                ..Default::default()
            },
        })
        .expect("put bad cwd spec")
        .0;
    let good_cwd_spec = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: base_id,
            argv: vec!["./relprobe".into(), "check-cwd".into(), "/work".into()],
            env: vec![],
            tty: false,
            options: ColdBootOptions {
                cwd: Some("/work".into()),
                ..Default::default()
            },
        })
        .expect("put good cwd spec")
        .0;

    let job_dir_path = tmp.0.join("job");
    let layout = WardenJobDir::new(&job_dir_path);
    let guard = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--job-dir")
            .arg(&job_dir_path)
            .arg("--blob-dir")
            .arg(&blob_dir),
    );
    let mut conn = connect_with_retry(&layout.control_socket_path(), Duration::from_secs(10));

    // A spec whose `cwd` does not exist is refused at start and leaves the warden Idle.
    start_cold_boot(&mut conn, bad_cwd_spec);
    match read_warden_frame(&mut conn) {
        WardenControlMessage::Error { message, .. } => {
            assert!(message.contains("cwd"), "error should name the cwd: {message}");
        }
        other => panic!("expected Error for missing cwd, got {other:?}"),
    }

    // Reusing the same Idle warden with a valid `cwd` runs the guest with `getcwd == "/work"`.
    start_cold_boot(&mut conn, good_cwd_spec);
    assert!(matches!(
        read_warden_frame(&mut conn),
        WardenControlMessage::Ready
    ));
    match read_warden_frame(&mut conn) {
        WardenControlMessage::Exited(rec) => {
            assert_eq!(rec.reason, ExitReason::Exited);
            assert_eq!(rec.exit_code, 0, "guest check-cwd /work failed");
        }
        other => panic!("expected Exited, got {other:?}"),
    }
    drop(conn);
    assert!(guard.wait_output(GUEST_TIMEOUT).status.success());
}
