#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

//! A guest's x87/SSE/AVX/AVX-512 state across signal handlers, and the signal frame
//! layout, are Linux's (issue 384). `fixtures/xsave_signals.rs` runs natively first, so
//! its expectations are the host kernel's, then under every backend this host has.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rvisor_kernel_sys::TaskExit;
use rvisor_warden::image::ResolvedColdBoot;
use rvisor_warden::runtime::{PlatformBackend, RunningSandbox, set_console_sink};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "rvisor-xsave-signals-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Reaped(Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn build_fixture(dir: &TempDir) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = dir.0.join("xsave-signals");
    let status = Command::new("rustc")
        .current_dir(&root)
        .args(["--edition=2024", "--target", "x86_64-unknown-linux-musl"])
        .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
        .args(["-C", "relocation-model=static", "-O", "-o"])
        .arg(&out)
        .arg(root.join("fixtures/xsave_signals.rs"))
        .status()
        .expect("rustc for fixtures/xsave_signals.rs");
    assert!(status.success(), "building xsave-signals failed: {status}");
    out
}

fn run_native(elf: &PathBuf) -> String {
    let mut child = Reaped(
        Command::new(elf)
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn xsave-signals natively"),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "native xsave-signals hung");
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut out = String::new();
    std::io::Read::read_to_string(child.0.stdout.as_mut().unwrap(), &mut out).unwrap();
    assert!(status.success(), "native run failed ({status}):\n{out}");
    out
}

fn console_capture() -> (Arc<Mutex<Vec<u8>>>, std::sync::MutexGuard<'static, ()>) {
    static LOCK: Mutex<()> = Mutex::new(());
    let lock = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let buf = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&buf);
    set_console_sink(Some(Arc::new(move |b: &[u8]| {
        sink.lock().unwrap().extend_from_slice(b)
    })));
    (buf, lock)
}

fn run_guest(backend: PlatformBackend, elf: &[u8]) -> String {
    let (buf, _lock) = console_capture();
    let boot = ResolvedColdBoot {
        elf_bytes: elf.to_vec(),
        argv: vec![b"/bin/xsave-signals".to_vec()],
        envp: Vec::new(),
        execfn: b"/bin/xsave-signals".to_vec(),
        rootfs: None,
        tty: false,
    };
    let mut sb = RunningSandbox::launch_on_backend(backend, boot).expect("launch xsave-signals");
    let done = sb.recv_completion_timeout(Duration::from_secs(120));
    set_console_sink(None);
    let out = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
    let done = done.unwrap_or_else(|| panic!("{backend:?}: no completion within 120 s:\n{out}"));
    assert_eq!(
        done.result,
        Ok(TaskExit::GroupExited(0)),
        "{backend:?}:\n{out}"
    );
    out
}

fn vector_line(out: &str) -> &str {
    out.lines()
        .find(|l| l.starts_with("vector: "))
        .unwrap_or_else(|| panic!("no `vector:` line in:\n{out}"))
}

#[test]
fn vector_state_and_signal_frame_survive_handlers_as_on_linux() {
    let dir = TempDir::new();
    let path = build_fixture(&dir);
    let native = run_native(&path);
    let native_vector = vector_line(&native);
    if !native_vector.starts_with("vector: avx512") {
        eprintln!(
            "NOTE: this host lacks AVX-512F/BW; zmm16-31 and opmask registers are NOT checked \
             ({native_vector})"
        );
    }
    let elf = std::fs::read(&path).unwrap();

    let mut backends = vec![PlatformBackend::SeccompTrap, PlatformBackend::Ptrace];
    let kvm = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok();
    if kvm {
        backends.push(PlatformBackend::Kvm);
    } else {
        eprintln!("NOTE: no usable /dev/kvm; KvmPlatform not checked");
    }
    for backend in backends {
        let out = run_guest(backend, &elf);
        assert!(out.contains("xsave-signals: PASS"), "{backend:?}:\n{out}");
        if backend != PlatformBackend::Kvm {
            assert_eq!(vector_line(&out), native_vector, "{backend:?}:\n{out}");
        } else {
            // KVM passes through AVX/AVX2/AVX-512 while stripping host-only components
            // such as PKRU, so vector width matches the host even if `xfeatures` omits PKRU.
            let guest_width = vector_line(&out).split_whitespace().nth(1);
            let native_width = native_vector.split_whitespace().nth(1);
            assert_eq!(
                guest_width,
                native_width,
                "{backend:?}: guest vector line `{}` vs native `{native_vector}`",
                vector_line(&out)
            );
        }
    }
}

fn build_named_fixture(dir: &TempDir, src_name: &str, bin_name: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let out = dir.0.join(bin_name);
    let status = Command::new("rustc")
        .current_dir(&root)
        .args(["--edition=2024", "--target", "x86_64-unknown-linux-musl"])
        .args(["-C", "linker=rust-lld", "-C", "target-feature=+crt-static"])
        .args(["-C", "relocation-model=static", "-O", "-o"])
        .arg(&out)
        .arg(root.join("fixtures").join(src_name))
        .status()
        .unwrap_or_else(|e| panic!("rustc for fixtures/{src_name}: {e}"));
    assert!(status.success(), "building {bin_name} failed: {status}");
    out
}

fn available_backends() -> Vec<PlatformBackend> {
    let mut backends = vec![PlatformBackend::SeccompTrap, PlatformBackend::Ptrace];
    let kvm = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .is_ok();
    if kvm {
        backends.push(PlatformBackend::Kvm);
    } else {
        eprintln!("NOTE: no usable /dev/kvm; KvmPlatform not checked");
    }
    backends
}

#[test]
fn vector_state_survives_fork_across_backends() {
    let dir = TempDir::new();
    let path = build_named_fixture(&dir, "xsave_fork_snapshot.rs", "xsave-fork-snapshot");
    let native_out = {
        let mut child = Reaped(
            Command::new(&path)
                .arg("fork")
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn xsave-fork-snapshot natively"),
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "native xsave-fork-snapshot hung");
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut out = String::new();
        std::io::Read::read_to_string(child.0.stdout.as_mut().unwrap(), &mut out).unwrap();
        assert!(
            status.success(),
            "native fork run failed ({status}):\n{out}"
        );
        out
    };
    assert!(native_out.contains("xsave-fork: PASS"), "{native_out}");
    let native_width = vector_line(&native_out).split_whitespace().nth(1);
    let elf = std::fs::read(&path).unwrap();

    for backend in available_backends() {
        let (buf, _lock) = console_capture();
        let boot = ResolvedColdBoot {
            elf_bytes: elf.clone(),
            argv: vec![b"/bin/xsave-fork-snapshot".to_vec(), b"fork".to_vec()],
            envp: Vec::new(),
            execfn: b"/bin/xsave-fork-snapshot".to_vec(),
            rootfs: None,
            tty: false,
        };
        let mut sb =
            RunningSandbox::launch_on_backend(backend, boot).expect("launch xsave-fork-snapshot");
        let done = sb.recv_completion_timeout(Duration::from_secs(60));
        set_console_sink(None);
        let out = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
        let done = done.unwrap_or_else(|| panic!("{backend:?}: fork timed out:\n{out}"));
        assert_eq!(
            done.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?} fork failed:\n{out}"
        );
        assert!(
            out.contains("xsave-fork: child PASS"),
            "{backend:?}:\n{out}"
        );
        assert!(out.contains("xsave-fork: PASS"), "{backend:?}:\n{out}");
        assert_eq!(
            vector_line(&out).split_whitespace().nth(1),
            native_width,
            "{backend:?}: vector width mismatch:\n{out}"
        );
    }
}

#[test]
fn vector_state_survives_live_snapshot_restore_across_backends() {
    use rvisor_blob::{BlobStore, LocalDirStore};
    use rvisor_protocol::{HostArch, JobId};
    use rvisor_warden_snapshot::{CaptureOptions, RestoreOptions};

    let dir = TempDir::new();
    let path = build_named_fixture(&dir, "xsave_fork_snapshot.rs", "xsave-fork-snapshot");
    let elf = std::fs::read(&path).unwrap();

    for (idx, backend) in available_backends().into_iter().enumerate() {
        let store: Arc<dyn BlobStore> = Arc::new(
            LocalDirStore::open(dir.0.join(format!("blobs-{idx}"))).expect("open LocalDirStore"),
        );
        let (buf, _lock) = console_capture();
        let boot = ResolvedColdBoot {
            elf_bytes: elf.clone(),
            argv: vec![b"/bin/xsave-fork-snapshot".to_vec(), b"snapshot".to_vec()],
            envp: Vec::new(),
            execfn: b"/bin/xsave-fork-snapshot".to_vec(),
            rootfs: None,
            tty: false,
        };
        let mut sb = RunningSandbox::launch_on_backend(backend, boot)
            .expect("launch xsave-fork-snapshot for snapshot");

        // Wait until guest has loaded live AVX/AVX-512 registers and printed READY\n.
        let ready_deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if String::from_utf8_lossy(&buf.lock().unwrap()).contains("READY\n") {
                break;
            }
            assert!(
                Instant::now() < ready_deadline,
                "{backend:?}: timed out waiting for READY:\n{}",
                String::from_utf8_lossy(&buf.lock().unwrap())
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // Brief pause so guest enters nanosleep right after READY\n.
        std::thread::sleep(Duration::from_millis(20));

        let snap = sb
            .snapshot_live(
                &store,
                CaptureOptions::durable_full(JobId::new(1382, idx as u64 + 1), HostArch::X86_64),
            )
            .unwrap_or_else(|e| panic!("{backend:?}: snapshot_live failed: {e:?}"));

        // Terminate original sandbox before restoring.
        let _ = sb.send_sigkill();
        let _ = sb.recv_completion_timeout(Duration::from_secs(10));
        drop(sb);

        // Clear console buffer so we observe only the restored sandbox's output.
        buf.lock().unwrap().clear();

        let (mut restored, _info) = RunningSandbox::restore_on_backend(
            backend,
            &store,
            &snap.manifest_id,
            RestoreOptions::resume(1),
        )
        .unwrap_or_else(|e| panic!("{backend:?}: restore_on_backend failed: {e:?}"));

        let done = restored.recv_completion_timeout(Duration::from_secs(60));
        set_console_sink(None);
        let out = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
        let done = done.unwrap_or_else(|| panic!("{backend:?}: restored guest timed out:\n{out}"));
        assert_eq!(
            done.result,
            Ok(TaskExit::GroupExited(0)),
            "{backend:?}: restored guest failed:\n{out}"
        );
        assert!(
            out.contains("xsave-snapshot: PASS"),
            "{backend:?}: missing PASS in restored output:\n{out}"
        );
    }
}
