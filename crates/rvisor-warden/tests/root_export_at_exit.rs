#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "aarch64", target_arch = "x86_64")
))]

//! Black-box and launch tests for `--export-root <file>` / `SandboxFsConfig::export_root_at_exit`.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{BlobId, BlobStore, ColdBootSpec, LocalDirStore};
use rvisor_image::{ImageConfig, ImageReader, IngestOptions, InodeKind, ingest_dir};
use rvisor_protocol::{
    Attempt, ExitReason, FrameHeader, JobId, PlacementEpoch, WardenControlMessage,
    WardenStartColdBoot,
};
use rvisor_warden::cli::parse_blob_id_hex;
use rvisor_warden::error::WardenError;
use rvisor_warden::fs_mount::{RootSource, SandboxFsConfig};
use rvisor_warden::guestfs_bridge::format_blob_id_hex;
use rvisor_warden::image::resolve_direct_elf;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox};
use rvisor_warden_control::{ExitJournal, WardenJobDir};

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
    let elf_path = build_fixture(&tmp.0, "root_export");
    let elf = fs::read(&elf_path).expect("read compiled fixture");

    let root = tmp.0.join("rootfs");
    for dir in ["bin", "etc", "data"] {
        fs::create_dir_all(root.join(dir)).expect("create rootfs dir");
    }
    let probe_path = root.join("bin/probe");
    fs::write(&probe_path, &elf).expect("write probe");
    fs::set_permissions(&probe_path, fs::Permissions::from_mode(0o755)).expect("chmod probe");
    fs::write(root.join("etc/patchme"), b"hello original tail\n").expect("write patchme");
    fs::write(root.join("etc/doomed"), b"remove me\n").expect("write doomed");
    fs::write(root.join("data/mapped"), vec![0x11u8; 8192]).expect("write mapped");

    let blob_dir = tmp.0.join("blobs");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(&blob_dir).expect("open blob store"));
    let ingested = ingest_dir(
        store.as_ref(),
        &root,
        ImageConfig::default(),
        &IngestOptions::default(),
    )
    .expect("ingest base image");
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
    let export_file = job_dir_path.join("exported-root.id");
    fs::write(&export_file, "stale\n").expect("seed stale file");

    let spec = ColdBootSpec {
        image: base_id,
        argv: vec!["/bin/probe".into(), "mutate".into()],
        env: vec![],
        tty: false,
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).expect("put cold boot spec");

    let guard = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-warden"))
            .arg("--job-dir")
            .arg(&job_dir_path)
            .arg("--blob-dir")
            .arg(&blob_dir)
            .arg("--export-root")
            .arg(&export_file),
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
