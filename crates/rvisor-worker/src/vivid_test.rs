use std::fs;
use std::sync::atomic::{AtomicU32, Ordering};

use super::*;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-vivid-probe-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn script(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.join(name);
        write_script(&path, body);
        path
    }

    /// A directory holding both disk tools, and a monitor whose probe runs `body`.
    fn host(&self, body: &str) -> (VividConfig, Vec<PathBuf>) {
        for tool in DISK_TOOLS {
            self.script(tool, "exit 0");
        }
        let monitor_bin = self.script(
            "monitor",
            &format!("[ \"$*\" = --probe ] || exit 64\n{body}"),
        );
        let config = VividConfig {
            monitor_bin,
            monitor_args: Vec::new(),
            cache_dir: None,
            initrd: None,
            upper_mib: 1024,
        };
        (config, vec![self.0.join("absent"), self.0.clone()])
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn test_lower(cache: &Path) -> impl Fn() -> RootLower + '_ {
    let store = rvisor_blob::MemoryStore::new();
    let image = rvisor_image::ingest_single_binary(
        &store,
        "/app",
        b"app",
        Default::default(),
        &Default::default(),
    )
    .unwrap()
    .image_id;
    move || ensure_root_lower(&store, &image, cache).unwrap()
}

#[test]
fn vivid_link_rejects_a_replaced_cache_name() {
    let tmp = TempDir::new();
    let cache = tmp.0.join("cache");
    let ensure = test_lower(&cache);
    let dest = tmp.0.join("lower.erofs");
    for symlink in [false, true] {
        let lower = ensure();
        let path = lower.path.clone();
        let original = tmp.0.join("original");
        fs::rename(&path, &original).unwrap();
        if symlink {
            std::os::unix::fs::symlink(&original, &path).unwrap();
        } else {
            fs::write(&path, b"replacement").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        }
        assert!(link_root_lower(lower, &dest).is_err());
        assert_eq!(
            dest.symlink_metadata().unwrap_err().kind(),
            ErrorKind::NotFound
        );
        assert_eq!(original.metadata().unwrap().mode() & 0o7777, 0o444);
        if !symlink {
            assert_eq!(path.metadata().unwrap().mode() & 0o7777, 0o640);
        }
        fs::remove_file(&path).unwrap();
    }
}

#[test]
fn vivid_link_retries_a_missing_cache_name_once() {
    let tmp = TempDir::new();
    let cache = tmp.0.join("cache");
    let ensure = test_lower(&cache);
    let dest = tmp.0.join("lower.erofs");
    for always_missing in [false, true] {
        let mut calls = 0;
        let result = link_job_lower(&dest, || {
            calls += 1;
            assert!(calls <= 2);
            let lower = ensure();
            if calls == 1 || always_missing {
                fs::remove_file(&lower.path).unwrap();
            } else {
                assert!(lower.built);
            }
            Ok(lower)
        });
        assert_eq!(calls, 2);
        if always_missing {
            assert!(result.is_err());
            assert!(!dest.exists());
        } else {
            result.unwrap();
            assert_eq!(
                dest.metadata().unwrap().ino(),
                ensure().file.metadata().unwrap().ino()
            );
            fs::remove_file(&dest).unwrap();
        }
    }
    fs::write(&dest, b"taken").unwrap();
    let mut calls = 0;
    let taken = link_job_lower(&dest, || {
        calls += 1;
        Ok(ensure())
    });
    let why = taken.unwrap_err();
    for word in ["hard link", cache.to_str().unwrap(), dest.to_str().unwrap()] {
        assert!(why.contains(word), "{why}");
    }
    assert_eq!(calls, 1);
    assert_eq!(fs::read(&dest).unwrap(), b"taken");
}

#[test]
fn a_host_whose_monitor_reports_kvm_runs_vivid_jobs() {
    let tmp = TempDir::new();
    let (config, dirs) = tmp.host("echo 'kvm=1 userfaultfd=0 later=1'; echo 'kvm=0'");
    assert_eq!(
        probe(&config, true, &dirs),
        Ok(VividCaps {
            partial_restore: false,
            overlay: false,
            agent: false,
            machine_view_digest: [0; 32],
            cpu_tags: Vec::new(),
        })
    );

    let view_hex = "ab".repeat(32);
    let (config, dirs) = tmp.host(&format!(
        "echo 'userfaultfd=1 kvm=1 overlay=1 agent=1 view={view_hex} cpu_tags=x86_64-v2,x86_64-v3'"
    ));
    assert_eq!(
        probe(&config, true, &dirs),
        Ok(VividCaps {
            partial_restore: true,
            overlay: true,
            agent: true,
            machine_view_digest: [0xAB; 32],
            cpu_tags: vec!["x86_64-v2".into(), "x86_64-v3".into()],
        })
    );
}

#[test]
fn vivid_probe_rejects_malformed_view_and_cpu_tags() {
    let tmp = TempDir::new();
    for (body, expected) in [
        ("echo 'kvm=1 view=00'", "64 hex"),
        (
            &format!("echo 'kvm=1 view={}z'", "a".repeat(63)),
            "malformed hex",
        ),
        ("echo 'kvm=1 cpu_tags=BadUpper'", "cpu_tags"),
        ("echo 'kvm=1 cpu_tags=x86_64-v3,x86_64-v3'", "cpu_tags"),
        ("echo 'kvm=1 cpu_tags=x86_64-v3,'", "cpu_tags"),
        (
            &format!(
                "echo 'kvm=1 cpu_tags={}'",
                (0..=rvisor_protocol::MAX_VIVID_CPU_TAGS)
                    .map(|i| format!("tag-{i}"))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            "cpu_tags",
        ),
    ] {
        let (config, dirs) = tmp.host(body);
        let err = probe(&config, true, &dirs).expect_err("must reject malformed probe word");
        assert!(err.contains(expected), "{body}: {err}");
    }

    // Empty `cpu_tags=` is accepted as no tags.
    let (config, dirs) = tmp.host("echo 'kvm=1 userfaultfd=1 cpu_tags='");
    let caps = probe(&config, true, &dirs).unwrap();
    assert!(caps.cpu_tags.is_empty());
}

#[test]
fn a_host_that_cannot_run_the_monitor_says_why() {
    let tmp = TempDir::new();
    let (config, dirs) = tmp.host("echo 'kvm=1 userfaultfd=1'");
    let why = |r: Result<VividCaps, String>| r.expect_err("must not advertise");

    assert!(why(probe(&config, false, &dirs)).contains("/dev/kvm"));
    assert!(why(probe(&config, true, &[])).contains("mke2fs"));
    fs::remove_file(tmp.0.join("debugfs")).unwrap();
    assert!(why(probe(&config, true, &dirs)).contains("debugfs"));

    for (body, expected) in [
        ("echo 'kvm=1'; exit 3", "ended with"),
        ("echo 'kvm=0 userfaultfd=1'", "kvm=1"),
        ("echo 'nokvm=1 kvm=10 kvm'", "kvm=1"),
        ("exit 0", "empty probe line"),
    ] {
        let (config, dirs) = tmp.host(body);
        let said = why(probe(&config, true, &dirs));
        assert!(said.contains(expected), "{body}: {said}");
    }

    let (mut config, dirs) = tmp.host("echo 'kvm=1'");
    let hangs = tmp.script("hangs", "exec sleep 30");
    let said = run_probe(&hangs, Duration::from_millis(100)).unwrap_err();
    assert!(said.contains("did not finish"), "{said}");
    config.monitor_bin = tmp.0.join("absent");
    assert!(why(probe(&config, true, &dirs)).contains("did not start"));
}

#[cfg(target_os = "linux")]
#[test]
fn a_vivid_probe_obeys_the_deadline_with_inherited_stdout() {
    use rustix::process::{Pid, WaitOptions, set_child_subreaper, wait};
    const HELPER: &str = "RVISOR_VIVID_INHERITED_STDOUT_TEST";
    if std::env::var_os(HELPER).is_none() {
        let name = thread::current().name().unwrap().to_owned();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--nocapture"])
            .env(HELPER, "1")
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }
    // Adopt the probe's orphaned writers in this isolated test process.
    set_child_subreaper(Some(Pid::INIT)).unwrap();
    struct ReapWriters;
    impl Drop for ReapWriters {
        fn drop(&mut self) {
            while matches!(
                wait(WaitOptions::empty()),
                Ok(_) | Err(rustix::io::Errno::INTR)
            ) {}
        }
    }
    let _reap = ReapWriters;
    let tmp = TempDir::new();
    let timeout = Duration::from_millis(200);
    let script = tmp.script("silent", "sleep 1 &");
    let start = Instant::now();
    let err = run_probe(&script, timeout).unwrap_err();
    assert!(err.contains("empty probe line"), "{err}");
    assert!(start.elapsed() < Duration::from_millis(750));

    let script = tmp.script("ready", "echo kvm=1; sleep 1 &");
    assert_eq!(run_probe(&script, timeout).unwrap(), "kvm=1");

    // Once the probe has returned, nothing of the worker's reads its output: a process
    // it left behind finds the other end closed.
    let told = tmp.0.join("told");
    let late = format!(
        "(trap '' PIPE; sleep 0.3; if echo late 2>/dev/null; then r=read; else r=closed; fi
echo $r > '{0}.tmp'; mv '{0}.tmp' '{0}') &
echo kvm=1",
        told.display()
    );
    let script = tmp.script("late", &late);
    assert_eq!(run_probe(&script, timeout).unwrap(), "kvm=1");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !told.exists() {
        assert!(Instant::now() < deadline, "the late writer did not report");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fs::read_to_string(&told).unwrap().trim(), "closed");
}

#[test]
fn a_vivid_probe_drains_large_and_non_utf8_trailing_output() {
    let tmp = TempDir::new();
    // More than a socket buffer holds, so the probe exits only if the tail is read.
    for tail in [
        "dd if=/dev/zero bs=1048576 count=64 2>/dev/null",
        r"printf '\377'",
    ] {
        let (config, dirs) = tmp.host(&format!("echo kvm=1; {tail}"));
        assert!(probe(&config, true, &dirs).is_ok());
    }
}

#[test]
fn a_vivid_probe_bounds_the_first_line() {
    let tmp = TempDir::new();
    let padded = format!("kvm=1{}", " ".repeat(4091));
    let script = tmp.script("monitor", &format!("echo '{padded}'"));
    assert_eq!(run_probe(&script, PROBE_TIMEOUT).unwrap(), padded);
    let script = tmp.script("monitor", &format!("echo '{padded}x'"));
    assert!(
        run_probe(&script, PROBE_TIMEOUT)
            .unwrap_err()
            .contains("4096")
    );
}

#[test]
fn vivid_disk_tools_must_be_executable() {
    let tmp = TempDir::new();
    let (config, dirs) = tmp.host("echo kvm=1");
    let debugfs = tmp.0.join("debugfs");
    fs::set_permissions(&debugfs, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(probe(&config, true, &dirs).unwrap_err().contains("debugfs"));

    // An execute bit for another class is not one for the owner. Root runs it anyway,
    // so the expectation is whether this process can.
    #[cfg(target_os = "linux")]
    {
        fs::set_permissions(&debugfs, fs::Permissions::from_mode(0o601)).unwrap();
        let runs = Command::new(&debugfs).status().is_ok();
        assert_eq!(probe(&config, true, &dirs).is_ok(), runs);
    }
}

#[test]
fn a_worker_advertises_what_the_probe_found_and_keeps_the_monitor_only_then() {
    let tmp = TempDir::new();
    let mut host = crate::probe::probe_host(&crate::probe::ProbeOptions {
        reclaimable: false,
        reclaim_notice_ms: 0,
        warden_bin: tmp.0.join("no-warden"),
    });
    assert!(!host.vivid && !host.vivid_partial_restore);
    assert!(advertise(None, &mut host, &[]).is_none());

    host.has_kvm = false;
    let (config, dirs) = tmp.host("echo 'kvm=1 userfaultfd=1'");
    assert!(advertise(Some(config.clone()), &mut host, &dirs).is_none());
    assert!(!host.vivid && !host.vivid_partial_restore);

    host.has_kvm = true;
    let view_hex = "cd".repeat(32);
    let (config, dirs) = tmp.host(&format!(
        "echo 'kvm=1 userfaultfd=1 view={view_hex} cpu_tags=gen1,gen2'"
    ));
    let monitor = advertise(Some(config.clone()), &mut host, &dirs).unwrap();
    assert_eq!(monitor.bin, config.monitor_bin);
    assert_eq!(monitor.machine_view_digest(), [0xCD; 32]);
    assert_eq!(monitor.cpu_tags(), &["gen1".to_owned(), "gen2".to_owned()]);
    assert!(monitor.supports_cpu_tag("gen1"));
    assert!(!monitor.supports_cpu_tag("gen3"));
    assert_eq!(monitor.default_cpu_tag(), Some("gen2"));
    assert!(host.vivid && host.vivid_partial_restore);
    assert_eq!(host.vivid_machine_view_digest, [0xCD; 32]);
    assert_eq!(host.vivid_cpu_tags, vec!["gen1", "gen2"]);

    let (config, dirs) = tmp.host("echo 'kvm=1'");
    let mut host = HostProbe {
        vivid: false,
        vivid_partial_restore: false,
        ..host
    };
    assert!(advertise(Some(config), &mut host, &dirs).is_none());
    assert!(host.vivid && !host.vivid_partial_restore);
}

#[test]
fn the_monitor_gets_its_own_command_line() {
    let config = VividConfig {
        monitor_bin: "/opt/monitor".into(),
        cache_dir: None,
        initrd: None,
        upper_mib: 1024,
        monitor_args: vec!["--kernel=/boot/k".into(), "--vcpus".into(), "2".into()],
    };
    let args = monitor_args(
        &Monitor::new(config.clone(), VividCaps::PLAIN),
        Path::new("/run/j.d"),
        Path::new("/run/j.sock"),
        Path::new("/run/j.exit"),
        Path::new("/var/blobs"),
        Some("x86_64-v3"),
        None,
    );
    assert_eq!(
        args,
        [
            "--job-dir",
            "/run/j.d",
            "--control-socket",
            "/run/j.sock",
            "--exit-journal",
            "/run/j.exit",
            "--blob-dir",
            "/var/blobs",
            "--cpu-tag",
            "x86_64-v3",
            "--kernel=/boot/k",
            "--vcpus",
            "2",
        ]
    );

    // Explicit `--blob-dir` in operator args suppresses worker-generated `--blob-dir`.
    // Per-job `cpu_tag` overrides operator `--cpu-tag`; when `cpu_tag` is `None`, operator
    // `--cpu-tag` is preserved and reported via `explicit_cpu_tag_arg()` / `default_cpu_tag()`.
    let mut explicit = config;
    explicit.monitor_args.extend([
        "--blob-dir=/custom/blobs".into(),
        "--cpu-tag=custom-v1".into(),
    ]);
    let mon = Monitor::new(
        explicit,
        VividCaps {
            cpu_tags: vec!["x86_64-v3".into()],
            ..VividCaps::PLAIN
        },
    );
    assert!(mon.has_explicit_blob_dir_arg());
    assert!(mon.has_explicit_cpu_tag_arg());
    assert_eq!(mon.explicit_cpu_tag_arg(), Some("custom-v1"));
    assert_eq!(mon.default_cpu_tag(), Some("custom-v1"));
    let args_override = monitor_args(
        &mon,
        Path::new("/run/j.d"),
        Path::new("/run/j.sock"),
        Path::new("/run/j.exit"),
        Path::new("/var/blobs"),
        Some("x86_64-v3"),
        None,
    );
    assert_eq!(
        args_override,
        [
            "--job-dir",
            "/run/j.d",
            "--control-socket",
            "/run/j.sock",
            "--exit-journal",
            "/run/j.exit",
            "--cpu-tag",
            "x86_64-v3",
            "--kernel=/boot/k",
            "--vcpus",
            "2",
            "--blob-dir=/custom/blobs",
        ]
    );
    let args_default = monitor_args(
        &mon,
        Path::new("/run/j.d"),
        Path::new("/run/j.sock"),
        Path::new("/run/j.exit"),
        Path::new("/var/blobs"),
        None,
        None,
    );
    assert_eq!(
        args_default,
        [
            "--job-dir",
            "/run/j.d",
            "--control-socket",
            "/run/j.sock",
            "--exit-journal",
            "/run/j.exit",
            "--kernel=/boot/k",
            "--vcpus",
            "2",
            "--blob-dir=/custom/blobs",
            "--cpu-tag=custom-v1",
        ]
    );
}
