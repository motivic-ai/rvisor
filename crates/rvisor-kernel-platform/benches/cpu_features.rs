//! What the arm64 `AT_HWCAP` bits a guest is shown are worth: `benches/guests/cpu_features_guest.c`
//! (static glibc) natively and under `rvisor-warden --run`, five times each, alternating.
//!
//! `cargo build --release -p rvisor-warden && cargo bench -p rvisor-kernel-platform --bench cpu_features`
//! (`RVISOR_WARDEN_BIN` overrides the warden path; `RVISOR_PLATFORM` picks its backend).

#[cfg(not(all(target_os = "linux", target_arch = "aarch64")))]
fn main() {
    eprintln!("cpu_features benchmark requires Linux aarch64");
}

#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
fn main() {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    fn run(cmd: &mut Command) -> String {
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn");
        let deadline = Instant::now() + Duration::from_secs(300);
        while child.try_wait().expect("try_wait").is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("timed out: {cmd:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let out = child.wait_with_output().expect("wait");
        assert!(out.status.success(), "{cmd:?}: {}", out.status);
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let warden = std::env::var_os("RVISOR_WARDEN_BIN").map_or_else(
        || {
            let target =
                std::env::var_os("CARGO_TARGET_DIR").map_or(root.join("target"), PathBuf::from);
            target.join("release/rvisor-warden")
        },
        PathBuf::from,
    );
    assert!(
        warden.exists(),
        "{} missing: cargo build --release -p rvisor-warden",
        warden.display()
    );

    let dir = std::env::temp_dir().join(format!("rvisor-cpu-features-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let guest = dir.join("cpu_features_guest");
    let src = root.join("crates/rvisor-kernel-platform/benches/guests/cpu_features_guest.c");
    run(Command::new("cc")
        .args(["-O2", "-static", "-o"])
        .arg(&guest)
        .arg(&src));

    println!("warden: {}", warden.display());
    for i in 1..=5 {
        println!(
            "=== run {i}: native ===\n{}",
            run(&mut Command::new(&guest))
        );
        let out = run(Command::new(&warden).arg("--run").arg(&guest));
        println!("=== run {i}: rvisor-warden ===\n{out}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
