#![forbid(unsafe_code)]

//! End-to-end integration tests for host-to-guest nested cgroup v2 wiring in
//! `rvisor-warden` (`SandboxFsConfig::guest_cgroup_dir` -> `/sys/fs/cgroup` +
//! `HostCgroupBridge::refresh`).

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_frames::ExtentPool;
use rvisor_kernel_fs::{FdTable, OpenFlags, PollEvents, StandaloneFileContentHost};
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};
use rvisor_kernel_task::TaskTables;
use rvisor_warden::error::WardenError;
use rvisor_warden::fs_mount::{SandboxFs, SandboxFsConfig};
use rvisor_warden::runtime::ensure_host_initialized;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-warden-cgroup-e2e-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create isolated temp dir");
        Self(path)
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

fn write_host_file(dir: &Path, name: &str, contents: &str) {
    fs::write(dir.join(name), contents).expect("write host cgroup file");
}

fn read_guest_file(fs: &SandboxFs, thread: &RegisteredThread, path: &[u8]) -> String {
    let fds = FdTable::new(8);
    let fd = fs
        .vfs()
        .open(thread, fs.fs_ctx(), &fds, path, OpenFlags::RDONLY, 0)
        .expect("open guest cgroup file");
    let mut out = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        let n = fs
            .vfs()
            .read(thread, &fds, fd, &mut chunk)
            .expect("read guest cgroup file");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&chunk[..n]);
    }
    let _ = fs.vfs().close(thread, &fds, fd);
    String::from_utf8(out).expect("guest cgroup file is UTF-8")
}

#[test]
fn guest_cgroupfs_mirrors_host_cgroup_dir_and_live_refresh() {
    let _ = ensure_host_initialized();

    let host_dir = TempDir::new("mirror");
    write_host_file(host_dir.path(), "memory.max", "536870912\n");
    write_host_file(host_dir.path(), "memory.current", "67108864\n");
    write_host_file(host_dir.path(), "cpu.max", "150000 100000\n");
    write_host_file(host_dir.path(), "pids.max", "512\n");
    write_host_file(
        host_dir.path(),
        "memory.pressure",
        "some avg10=2.50 avg60=1.25 avg300=0.50 total=10000\n\
         full avg10=0.10 avg60=0.05 avg300=0.00 total=2000\n",
    );
    write_host_file(
        host_dir.path(),
        "memory.events",
        "low 0\nhigh 3\nmax 1\noom 0\noom_kill 0\noom_group_kill 0\n",
    );

    let quiescence = QuiescenceDomain::new();
    let pool = Arc::new(ExtentPool::with_min_slab_pages(64));
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("task tables"));
    let thread = quiescence.register();
    let content_host = StandaloneFileContentHost::new(pool);

    let config = SandboxFsConfig {
        guest_cgroup_dir: Some(host_dir.path().to_path_buf()),
        ..SandboxFsConfig::default()
    };
    let sandbox_fs = SandboxFs::build(&thread, &tasks, content_host, config)
        .expect("build SandboxFs with host guest_cgroup_dir");

    assert!(sandbox_fs.cgroup_controller().is_some());
    let bridge = Arc::clone(
        sandbox_fs
            .host_cgroup_bridge()
            .expect("host_cgroup_bridge attached"),
    );

    // Verify initial guest VFS reads match host files byte-for-byte.
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/memory.max"),
        "536870912\n"
    );
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/memory.current"),
        "67108864\n"
    );
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/cpu.max"),
        "150000 100000\n"
    );
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/pids.max"),
        "512\n"
    );
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/memory.pressure"),
        "some avg10=2.50 avg60=1.25 avg300=0.50 total=10000\n\
         full avg10=0.10 avg60=0.05 avg300=0.00 total=2000\n"
    );
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/memory.events"),
        "low 0\nhigh 3\nmax 1\noom 0\noom_kill 0\noom_group_kill 0\n"
    );

    // Open `/sys/fs/cgroup/memory.events` before updating host files; initially no POLLPRI.
    let watch_fds = FdTable::new(8);
    let events_fd = sandbox_fs
        .vfs()
        .open(
            &thread,
            sandbox_fs.fs_ctx(),
            &watch_fds,
            b"/sys/fs/cgroup/memory.events",
            OpenFlags::RDONLY,
            0,
        )
        .expect("open memory.events watcher");
    let before_events = sandbox_fs
        .vfs()
        .poll_readiness(&thread, &watch_fds, events_fd)
        .expect("poll_readiness before refresh");
    assert!(
        !before_events.contains(PollEvents::PRI),
        "no POLLPRI expected before host event advances: {before_events:?}"
    );

    // Mutate host cgroup files and refresh through the bridge.
    write_host_file(host_dir.path(), "memory.max", "1073741824\n");
    write_host_file(host_dir.path(), "memory.current", "268435456\n");
    write_host_file(host_dir.path(), "cpu.max", "max 100000\n");
    write_host_file(host_dir.path(), "pids.max", "1024\n");
    write_host_file(
        host_dir.path(),
        "memory.pressure",
        "some avg10=15.00 avg60=7.50 avg300=2.25 total=550000\n\
         full avg10=4.00 avg60=1.50 avg300=0.40 total=88000\n",
    );
    write_host_file(
        host_dir.path(),
        "memory.events",
        "low 0\nhigh 10\nmax 4\noom 1\noom_kill 1\noom_group_kill 0\n",
    );

    bridge.refresh().expect("refresh host cgroup bridge");

    // Watcher fd now observes POLLPRI.
    let after_events = sandbox_fs
        .vfs()
        .poll_readiness(&thread, &watch_fds, events_fd)
        .expect("poll_readiness after refresh");
    assert!(
        after_events.contains(PollEvents::PRI),
        "expected POLLPRI after host event advance: {after_events:?}"
    );
    let _ = sandbox_fs.vfs().close(&thread, &watch_fds, events_fd);

    // Subsequent guest VFS reads observe every updated host value.
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/memory.max"),
        "1073741824\n"
    );
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/memory.current"),
        "268435456\n"
    );
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/cpu.max"),
        "max 100000\n"
    );
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/pids.max"),
        "1024\n"
    );
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/memory.pressure"),
        "some avg10=15.00 avg60=7.50 avg300=2.25 total=550000\n\
         full avg10=4.00 avg60=1.50 avg300=0.40 total=88000\n"
    );
    assert_eq!(
        read_guest_file(&sandbox_fs, &thread, b"/sys/fs/cgroup/memory.events"),
        "low 0\nhigh 10\nmax 4\noom 1\noom_kill 1\noom_group_kill 0\n"
    );

    sandbox_fs.teardown(&thread);
}

#[test]
fn explicit_missing_guest_cgroup_dir_fails_closed() {
    let _ = ensure_host_initialized();

    let parent = TempDir::new("missing");
    let missing_dir = parent.path().join("does-not-exist");

    let quiescence = QuiescenceDomain::new();
    let pool = Arc::new(ExtentPool::with_min_slab_pages(64));
    let tasks = Arc::new(TaskTables::new(Arc::clone(&quiescence)).expect("task tables"));
    let thread = quiescence.register();
    let content_host = StandaloneFileContentHost::new(pool);

    let config = SandboxFsConfig {
        guest_cgroup_dir: Some(missing_dir),
        ..SandboxFsConfig::default()
    };
    let err = match SandboxFs::build(&thread, &tasks, content_host, config) {
        Ok(_) => panic!("explicit missing guest_cgroup_dir must fail closed"),
        Err(err) => err,
    };
    assert!(
        matches!(err, WardenError::Cgroup(_)),
        "unexpected error: {err}"
    );
}
