#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! End-to-end Linux integration tests for the zero-fork direct sandbox filesystem
//! API and live VFS mutation watch subsystem on [`RunningSandbox`].

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use rvisor_blob::{BlobStore, ColdBootOptions, ColdBootSpec, LocalDirStore};
use rvisor_image::{ImageConfig, IngestOptions, ingest_dir};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_sys::TaskExit;
use rvisor_warden::direct_fs::{
    DirectFsOptions, DirectMkdirOptions, DirectWatchOptions, DirectWriteOptions, FsWatchEventKind,
};
use rvisor_warden::fs_mount::SandboxFsConfig;
use rvisor_warden::image::resolve_cold_boot_from_store;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox};

const GUEST_TIMEOUT: Duration = Duration::from_secs(30);

struct TempDirGuard(tempfile::TempDir);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        Self(
            tempfile::Builder::new()
                .prefix(&format!("{prefix}-"))
                .tempdir()
                .expect("create tempdir"),
        )
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

const GUEST_SRC: &str = r#"
use std::fs;
use std::time::Duration;

fn wait_for_file(path: &str) -> String {
    for _ in 0..4000 {
        if let Ok(text) = fs::read_to_string(path) {
            return text;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for {path}");
}

fn main() {
    let mode = std::env::args().nth(1).expect("mode");
    match mode.as_str() {
        "direct-fs" => {
            // Signal readiness by creating a marker file in /tmp.
            fs::write("/tmp/guest_ready", "ready").expect("write guest_ready");
            // Wait for host direct-fs atomic write of /tmp/from_host.txt.
            let msg = wait_for_file("/tmp/from_host.txt");
            assert_eq!(msg, "hello-from-direct-fs-atomic");
            // Mutate filesystem from inside the guest so the host watcher observes it.
            fs::write("/tmp/from_guest.txt", "hello-from-guest").expect("write from_guest");
            fs::rename("/tmp/from_guest.txt", "/tmp/from_guest_renamed.txt")
                .expect("rename from_guest");
            // Wait for host to acknowledge via /tmp/host_done.
            let done = wait_for_file("/tmp/host_done");
            assert_eq!(done, "bye");
        }
        "nonroot-hold" => {
            fs::write("/tmp/nonroot_ready", "ok").expect("write nonroot_ready");
            let done = wait_for_file("/tmp/nonroot_done");
            assert_eq!(done, "done");
        }
        other => panic!("unknown mode: {other}"),
    }
}
"#;

fn build_guest_elf() -> &'static [u8] {
    static ELF: OnceLock<Vec<u8>> = OnceLock::new();
    ELF.get_or_init(|| {
        let dir = TempDirGuard::new("rvisor-direct-fs-guest");
        let src = dir.path().join("guest.rs");
        let out = dir.path().join("guest");
        fs::write(&src, GUEST_SRC).expect("write guest.rs");
        let target = if cfg!(target_arch = "x86_64") {
            "x86_64-unknown-linux-musl"
        } else {
            "aarch64-unknown-linux-musl"
        };
        let status = std::process::Command::new("rustc")
            .args([
                "--edition=2024",
                "--target",
                target,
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
            .arg(&src)
            .status()
            .expect("invoke rustc for direct_fs guest");
        assert!(
            status.success(),
            "building direct_fs guest failed: {status}"
        );
        fs::read(&out).expect("read compiled guest ELF")
    })
}

fn ingest_test_image(store: &dyn BlobStore) -> rvisor_blob::BlobId {
    let root = TempDirGuard::new("rvisor-direct-fs-rootfs");
    fs::create_dir_all(root.path().join("bin")).unwrap();
    fs::create_dir_all(root.path().join("tmp")).unwrap();
    fs::set_permissions(root.path().join("tmp"), fs::Permissions::from_mode(0o777)).unwrap();
    let guest_path = root.path().join("bin/guest");
    fs::write(&guest_path, build_guest_elf()).unwrap();
    fs::set_permissions(&guest_path, fs::Permissions::from_mode(0o755)).unwrap();

    let cfg = ImageConfig {
        entrypoint: vec!["/bin/guest".into()],
        cmd: vec![],
        env: vec!["PATH=/bin".into()],
        working_dir: "/".into(),
        user: String::new(),
    };
    ingest_dir(store, root.path(), cfg, &IngestOptions::default())
        .expect("ingest test rootfs")
        .image_id
}

fn wait_for_direct_file(
    dfs: &rvisor_warden::direct_fs::SandboxDirectFs,
    path: &str,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if dfs.stat(path, DirectFsOptions::default()).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out waiting for {path}");
}

#[test]
fn direct_fs_atomic_write_and_live_watch_with_running_guest() {
    let tmp = TempDirGuard::new("rvisor-direct-fs-live");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open LocalDirStore"));
    let image_id = ingest_test_image(store.as_ref());

    let spec = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/guest".into(), "direct-fs".into()],
        env: vec![],
        tty: false,
        options: ColdBootOptions::default(),
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();
    let (boot, _opts) = resolve_cold_boot_from_store(&store, &spec_id, false).unwrap();

    let mut sb =
        RunningSandbox::launch_with_fs(PlatformBackend::Auto, boot, SandboxFsConfig::default())
            .expect("launch sandbox");

    let dfs = sb.direct_fs();
    wait_for_direct_file(&dfs, "/tmp/guest_ready", GUEST_TIMEOUT);

    // Subscribe to live VFS mutations on /tmp before host and guest mutate it.
    let sub = dfs
        .watch(
            "/tmp",
            DirectWatchOptions {
                recursive: true,
                ..Default::default()
            },
        )
        .expect("subscribe watch on /tmp");

    // Zero-fork atomic write from host into live sandbox.
    dfs.write_all(
        "/tmp/from_host.txt",
        b"hello-from-direct-fs-atomic",
        DirectWriteOptions {
            atomic: true,
            mode: 0o644,
            create_parents: false,
            as_root: false,
        },
    )
    .expect("atomic write /tmp/from_host.txt");

    // Collect watch events until we see the guest's rename of /tmp/from_guest.txt.
    let deadline = Instant::now() + GUEST_TIMEOUT;
    let mut saw_host_rename = false;
    let mut saw_guest_create = false;
    let mut saw_guest_rename = false;
    while Instant::now() < deadline && !(saw_host_rename && saw_guest_create && saw_guest_rename) {
        let rem = deadline.saturating_duration_since(Instant::now());
        if let Ok(ev) = sub.recv_timeout(rem.min(Duration::from_millis(200))) {
            if ev.kind == FsWatchEventKind::Renamed && ev.path == "/tmp/from_host.txt" {
                saw_host_rename = true;
            }
            if ev.kind == FsWatchEventKind::Created && ev.path == "/tmp/from_guest.txt" {
                saw_guest_create = true;
            }
            if ev.kind == FsWatchEventKind::Renamed
                && ev.old_path.as_deref() == Some("/tmp/from_guest.txt")
                && ev.path == "/tmp/from_guest_renamed.txt"
            {
                saw_guest_rename = true;
            }
        }
    }
    assert!(
        saw_host_rename,
        "expected atomic write rename event for /tmp/from_host.txt"
    );
    assert!(
        saw_guest_create,
        "expected guest Created event for /tmp/from_guest.txt"
    );
    assert!(
        saw_guest_rename,
        "expected guest Renamed event for /tmp/from_guest_renamed.txt"
    );

    // Direct FS reads the guest-written file with zero fork.
    let guest_bytes = dfs
        .read_all(
            "/tmp/from_guest_renamed.txt",
            1024,
            DirectFsOptions::default(),
        )
        .expect("read guest-written file");
    assert_eq!(guest_bytes, b"hello-from-guest");

    // Signal guest to exit cleanly.
    dfs.write_all("/tmp/host_done", b"bye", DirectWriteOptions::default())
        .expect("write /tmp/host_done");

    let comp = sb
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("sandbox exited");
    let exit = comp.result.expect("run loop ok");
    assert!(
        matches!(exit, TaskExit::Exited(0) | TaskExit::GroupExited(0)),
        "expected exit 0, got {exit:?}"
    );

    // After sandbox exit, direct_fs returns ESRCH and watch closes cleanly.
    assert_eq!(
        dfs.stat("/tmp", DirectFsOptions::default()),
        Err(Errno::ESRCH)
    );
    while sub.try_recv().is_some() {}
    assert_eq!(sub.recv(), None);
}

#[test]
fn direct_fs_enforces_non_root_user_vs_as_root() {
    let tmp = TempDirGuard::new("rvisor-direct-fs-nonroot");
    let store: Arc<dyn BlobStore> =
        Arc::new(LocalDirStore::open(tmp.path().join("blobs")).expect("open LocalDirStore"));
    let image_id = ingest_test_image(store.as_ref());

    let spec = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/guest".into(), "nonroot-hold".into()],
        env: vec![],
        tty: false,
        options: ColdBootOptions {
            user: Some("1000:2000".into()),
            ..Default::default()
        },
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();
    let (boot, opts) = resolve_cold_boot_from_store(&store, &spec_id, false).unwrap();

    let mut sb = RunningSandbox::launch_with_fs(
        PlatformBackend::Auto,
        boot,
        SandboxFsConfig {
            user: opts.user,
            ..SandboxFsConfig::default()
        },
    )
    .expect("launch non-root sandbox");

    let dfs = sb.direct_fs();
    assert_eq!(
        (dfs.default_cred().fsuid, dfs.default_cred().fsgid),
        (1000, 2000)
    );
    assert!(!dfs.default_cred().cap_dac_override);

    wait_for_direct_file(&dfs, "/tmp/nonroot_ready", GUEST_TIMEOUT);

    // Create a root-only 0o700 directory using as_root=true.
    dfs.mkdir(
        "/tmp/root_secret",
        DirectMkdirOptions {
            mode: 0o700,
            parents: false,
            as_root: true,
        },
    )
    .expect("mkdir as_root");
    dfs.write_all(
        "/tmp/root_secret/key.txt",
        b"root-key",
        DirectWriteOptions {
            mode: 0o600,
            as_root: true,
            ..Default::default()
        },
    )
    .expect("write as_root");

    // Default (non-root 1000:2000) caller must be denied with EACCES.
    assert_eq!(
        dfs.read_all("/tmp/root_secret/key.txt", 64, DirectFsOptions::default()),
        Err(Errno::EACCES)
    );
    assert_eq!(
        dfs.ls("/tmp/root_secret", DirectFsOptions::default()),
        Err(Errno::EACCES)
    );

    // as_root=true succeeds.
    assert_eq!(
        dfs.read_all(
            "/tmp/root_secret/key.txt",
            64,
            DirectFsOptions { as_root: true }
        )
        .unwrap(),
        b"root-key"
    );

    // File created as default user inherits 1000:2000.
    dfs.write_all("/tmp/user_file.txt", b"u", DirectWriteOptions::default())
        .unwrap();
    let st = dfs
        .stat("/tmp/user_file.txt", DirectFsOptions::default())
        .unwrap();
    assert_eq!((st.uid, st.gid), (1000, 2000));

    // Signal guest to exit cleanly.
    dfs.write_all("/tmp/nonroot_done", b"done", DirectWriteOptions::default())
        .unwrap();
    let comp = sb
        .recv_completion_timeout(GUEST_TIMEOUT)
        .expect("non-root sandbox exited");
    let exit = comp.result.expect("run loop ok");
    assert!(
        matches!(exit, TaskExit::Exited(0) | TaskExit::GroupExited(0)),
        "expected exit 0, got {exit:?}"
    );
}
