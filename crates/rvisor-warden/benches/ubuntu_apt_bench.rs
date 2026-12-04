#![forbid(unsafe_code)]

//! 3-column (`native Linux | gVisor runsc | rvisor`) M6 Demo 1 Ubuntu `apt-get` benchmarks.
//!
//! Run with:
//! `cargo bench -p rvisor-warden --bench ubuntu_apt_bench`
//! (pass `-- hermetic` or `-- real_internet` to run a single workload).

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[path = "../tests/support/m6_demo1_ubuntu_apt.rs"]
mod support;

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod bench {
    use std::fs;
    use std::io::ErrorKind;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use rvisor_protocol::{BlobId, ExitReason, JobId, ReadyOutcome, SpawnMode, SpawnSource};
    use rvisor_worker::{EgressUplinkMode, NetConfig};
    use rvisor_worker_switch::IpCidr;

    use super::support::{
        GUEST_PATH, LocalRepoServer, TempDir, Worker, build_apt_repo,
        generate_self_signed_tls_config, host_non_loopback_ipv4, ingest_ubuntu_spec, ubuntu_root,
    };

    fn bench_trials() -> usize {
        std::env::var("RVISOR_M6_BENCH_TRIALS")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|&n| n >= 1)
            .unwrap_or(3)
    }

    fn copy_rootfs(src: &Path, dst: &Path) {
        let status = Command::new("cp")
            .arg("-a")
            .arg(src)
            .arg(dst)
            .status()
            .expect("spawn cp -a");
        assert!(
            status.success(),
            "cp -a {} {} failed",
            src.display(),
            dst.display()
        );
        // Copy host /etc/resolv.conf for native Linux and runsc --network=host.
        let _ = fs::copy("/etc/resolv.conf", dst.join("etc/resolv.conf"));
    }

    fn try_runsc_version_string(test_name: &str) -> Option<String> {
        let out = match Command::new("runsc").arg("--version").output() {
            Ok(out) => out,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                eprintln!("SKIP {test_name}: runsc not found in PATH");
                return None;
            }
            Err(err) => panic!("spawn runsc --version: {err}"),
        };
        assert!(
            out.status.success(),
            "runsc --version failed ({:?}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        Some(
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .unwrap_or("unknown")
                .trim()
                .to_string(),
        )
    }

    fn run_native_ubuntu_script(rootfs_template: &Path, script: &str) -> Duration {
        let tmp = TempDir::new("rvisor-m6-native");
        let rootfs = tmp.0.join("rootfs");
        copy_rootfs(rootfs_template, &rootfs);

        let script_file = rootfs.join("tmp/bench_script.sh");
        fs::create_dir_all(rootfs.join("tmp")).expect("create rootfs /tmp");
        fs::write(&script_file, script).expect("write bench_script.sh");

        let wrapper = r#"
set -e
ROOT="$1"
for dev in null zero full random urandom tty; do
  touch "$ROOT/dev/$dev"
  mount --bind "/dev/$dev" "$ROOT/dev/$dev"
done
mount --bind /proc "$ROOT/proc"
exec chroot "$ROOT" /bin/bash /tmp/bench_script.sh
"#;

        let t0 = Instant::now();
        let out = Command::new("unshare")
            .args(["-Urmpf", "--mount-proc", "/bin/sh", "-c", wrapper, "_"])
            .arg(&rootfs)
            .env_clear()
            .env(
                "PATH",
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            )
            .env("HOME", "/root")
            .env("DEBIAN_FRONTEND", "noninteractive")
            .output()
            .expect("spawn unshare");
        let elapsed = t0.elapsed();
        if std::env::var_os("RVISOR_M6_DEMO1_GUEST_STDOUT").is_some() {
            eprint!("{}", String::from_utf8_lossy(&out.stdout));
            eprint!("{}", String::from_utf8_lossy(&out.stderr));
        }
        assert!(
            out.status.success(),
            "native Linux unshare chroot failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        elapsed
    }

    fn run_runsc_ubuntu_script(rootfs_template: &Path, script: &str, tag: &str) -> Duration {
        let tmp = TempDir::new("rvisor-m6-runsc");
        let rootfs = tmp.0.join("rootfs");
        let bundle = tmp.0.join("bundle");
        let runsc_root = tmp.0.join("runsc-root");
        fs::create_dir_all(&bundle).expect("create bundle dir");
        fs::create_dir_all(&runsc_root).expect("create runsc-root dir");
        copy_rootfs(rootfs_template, &rootfs);

        let script_file = rootfs.join("etc/rvisor_bench_script.sh");
        fs::write(&script_file, script).expect("write runsc bench script");

        let config_json = format!(
            r#"{{
  "ociVersion": "1.0.0",
  "process": {{
    "terminal": false,
    "user": {{ "uid": 0, "gid": 0 }},
    "args": ["/bin/bash", "/etc/rvisor_bench_script.sh"],
    "env": [
      "{GUEST_PATH}",
      "HOME=/root",
      "DEBIAN_FRONTEND=noninteractive"
    ],
    "cwd": "/"
  }},
  "root": {{ "path": "{}", "readonly": false }},
  "mounts": [
    {{ "destination": "/proc", "type": "proc", "source": "proc" }},
    {{ "destination": "/dev", "type": "tmpfs", "source": "tmpfs" }},
    {{ "destination": "/tmp", "type": "tmpfs", "source": "tmpfs" }}
  ],
  "linux": {{
    "namespaces": [
      {{ "type": "pid" }},
      {{ "type": "ipc" }},
      {{ "type": "uts" }},
      {{ "type": "mount" }}
    ]
  }}
}}"#,
            rootfs.display()
        );
        fs::write(bundle.join("config.json"), config_json).expect("write config.json");

        let cid = format!("rvisor-m6-{tag}-{}-{}", std::process::id(), elapsed_nonce());
        let t0 = Instant::now();
        let out = Command::new("runsc")
            .arg(format!("--root={}", runsc_root.display()))
            .args([
                "--platform=systrap",
                "--rootless",
                "--ignore-cgroups",
                "--network=host",
                "run",
            ])
            .arg(format!("--bundle={}", bundle.display()))
            .arg(&cid)
            .output()
            .expect("spawn runsc");
        let elapsed = t0.elapsed();
        if std::env::var_os("RVISOR_M6_DEMO1_GUEST_STDOUT").is_some() {
            eprint!("{}", String::from_utf8_lossy(&out.stdout));
            eprint!("{}", String::from_utf8_lossy(&out.stderr));
        }
        assert!(
            out.status.success(),
            "runsc failed ({:?}):\nstdout:\n{}\nstderr:\n{}",
            out.status,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        elapsed
    }

    fn elapsed_nonce() -> u64 {
        static NONCE: AtomicU64 = AtomicU64::new(0);
        NONCE.fetch_add(1, Ordering::Relaxed)
    }

    fn run_rvisor_ubuntu_trial(worker: &mut Worker, spec: BlobId, job_id: JobId) -> Duration {
        let t0 = Instant::now();
        let cp = worker.cp();
        cp.spawn(job_id, SpawnSource::ColdBoot { spec }, SpawnMode::Clone);
        let ready = cp.ready(job_id);
        assert!(
            matches!(ready, ReadyOutcome::Ready { .. }),
            "rvisor sandbox failed to become ready: {ready:?}"
        );
        let exit = cp.exit_of(job_id);
        let elapsed = t0.elapsed();
        assert!(
            exit.reason == ExitReason::Exited && exit.exit_code == 0,
            "rvisor guest failed: {exit:?} (rerun with RVISOR_M6_DEMO1_GUEST_STDOUT=1)"
        );
        elapsed
    }

    fn summarize_ms(samples: &[Duration]) -> String {
        let mut ms: Vec<f64> = samples.iter().map(|d| d.as_secs_f64() * 1000.0).collect();
        ms.sort_by(|a, b| a.total_cmp(b));
        let med = ms[ms.len() / 2];
        let min = ms[0];
        let max = *ms.last().unwrap();
        format!("{med:.1} ms ({min:.1}..{max:.1})")
    }

    fn bench_m6_demo1_hermetic_3col() {
        let Some(root) = ubuntu_root() else { return };
        let Some(host_ip) = host_non_loopback_ipv4() else {
            eprintln!("SKIP: host has no non-loopback IPv4 address");
            return;
        };
        let trials = bench_trials();
        let Some(runsc_ver) = try_runsc_version_string("bench_m6_demo1_hermetic_3col") else {
            return;
        };

        let http_repo = build_apt_repo("hello-rvisor", "hello-rvisor", "RVISOR_M6_DEMO1_PKG_OK");
        let http_server = LocalRepoServer::start(host_ip, http_repo, None);

        let https_repo = build_apt_repo(
            "hello-rvisor-tls",
            "hello-rvisor-tls",
            "RVISOR_M6_DEMO1_TLS_OK",
        );
        let tls_cfg = generate_self_signed_tls_config(host_ip);
        let https_server = LocalRepoServer::start(host_ip, https_repo, Some(tls_cfg));

        let guest_script = format!(
            r#"set -euo pipefail
rm -f /etc/apt/sources.list.d/ubuntu.sources
printf 'deb [trusted=yes] http://{host_ip}:{http_port}/ ./\n' > /etc/apt/sources.list
apt-get -o APT::Sandbox::User=root \
    -o Acquire::Languages=none \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    update >/dev/null
apt-get -o APT::Sandbox::User=root \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -y install hello-rvisor >/dev/null
[ "$(/usr/bin/hello-rvisor)" = "RVISOR_M6_DEMO1_PKG_OK" ]

printf 'deb [trusted=yes] https://{host_ip}:{https_port}/ ./\n' > /etc/apt/sources.list
apt-get -o APT::Sandbox::User=root \
    -o Acquire::Languages=none \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o Acquire::https::Verify-Peer=false \
    -o Acquire::https::Verify-Host=false \
    update >/dev/null
apt-get -o APT::Sandbox::User=root \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o Acquire::https::Verify-Peer=false \
    -o Acquire::https::Verify-Host=false \
    -y install hello-rvisor-tls >/dev/null
[ "$(/usr/bin/hello-rvisor-tls)" = "RVISOR_M6_DEMO1_TLS_OK" ]
"#,
            host_ip = host_ip,
            http_port = http_server.port,
            https_port = https_server.port,
        );

        let mut worker = Worker::start(
            "rvisor-m6-demo1-bench-hermetic",
            Some(NetConfig {
                egress_uplink: EgressUplinkMode::Host,
                egress_uplink_allow: vec![IpCidr::v4(host_ip, 32)],
                ..NetConfig::default()
            }),
        );
        let spec = ingest_ubuntu_spec(&worker.blob_dir(), &root, &guest_script);

        let mut native_times = Vec::with_capacity(trials);
        let mut runsc_times = Vec::with_capacity(trials);
        let mut rvisor_times = Vec::with_capacity(trials);

        println!("=== M6 Demo 1 Workload B (Hermetic HTTP + TLS 1.3 HTTPS apt-get) ===");
        println!(
            "trials={trials}  runsc_version={runsc_ver}  runsc_flags=--platform=systrap --rootless --ignore-cgroups --network=host  rvisor_platform=systrap"
        );
        for t in 0..trials {
            let d_native = run_native_ubuntu_script(&root, &guest_script);
            let d_runsc = run_runsc_ubuntu_script(&root, &guest_script, "hermetic");
            let d_rvisor =
                run_rvisor_ubuntu_trial(&mut worker, spec, JobId::new(21, (t + 1) as u64));
            println!(
                "trial {}: native={:.1} ms | runsc={:.1} ms | rvisor={:.1} ms",
                t + 1,
                d_native.as_secs_f64() * 1000.0,
                d_runsc.as_secs_f64() * 1000.0,
                d_rvisor.as_secs_f64() * 1000.0,
            );
            native_times.push(d_native);
            runsc_times.push(d_runsc);
            rvisor_times.push(d_rvisor);
        }
        println!(
            "| Workload B: Hermetic HTTP + TLS 1.3 apt-get ({trials} trials) | {} | {} | {} |",
            summarize_ms(&native_times),
            summarize_ms(&runsc_times),
            summarize_ms(&rvisor_times),
        );
    }

    fn bench_m6_demo1_real_internet_3col() {
        let Some(root) = ubuntu_root() else { return };
        let trials = bench_trials();
        let Some(runsc_ver) = try_runsc_version_string("bench_m6_demo1_real_internet_3col") else {
            return;
        };

        let guest_script = r#"set -euo pipefail
apt-get -o APT::Sandbox::User=root \
    -o Acquire::Languages=none \
    -o Acquire::GzipIndexes=true \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o APT::Cache-Start=100000000 \
    update >/dev/null
apt-get -o APT::Sandbox::User=root \
    -o Acquire::GzipIndexes=true \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o APT::Cache-Start=100000000 \
    -y --no-install-recommends install curl ca-certificates >/dev/null
hdr="$(curl -fsSI --max-time 30 https://example.com)"
printf '%s\n' "$hdr" | grep -Eiq '^HTTP/(1\.1|2) 200'
"#;

        let mut worker = Worker::start(
            "rvisor-m6-demo1-bench-internet",
            Some(NetConfig {
                egress_uplink: EgressUplinkMode::Host,
                ..NetConfig::default()
            }),
        );
        let spec = ingest_ubuntu_spec(&worker.blob_dir(), &root, guest_script);

        let mut native_times = Vec::with_capacity(trials);
        let mut runsc_times = Vec::with_capacity(trials);
        let mut rvisor_times = Vec::with_capacity(trials);

        println!(
            "=== M6 Demo 1 Workload A (Real-Internet apt-get update + install curl ca-certificates + HTTPS example.com) ==="
        );
        println!(
            "trials={trials}  runsc_version={runsc_ver}  runsc_flags=--platform=systrap --rootless --ignore-cgroups --network=host  rvisor_platform=systrap"
        );
        for t in 0..trials {
            let d_native = run_native_ubuntu_script(&root, guest_script);
            let d_runsc = run_runsc_ubuntu_script(&root, guest_script, "internet");
            let d_rvisor =
                run_rvisor_ubuntu_trial(&mut worker, spec, JobId::new(22, (t + 1) as u64));
            println!(
                "trial {}: native={:.1} ms | runsc={:.1} ms | rvisor={:.1} ms",
                t + 1,
                d_native.as_secs_f64() * 1000.0,
                d_runsc.as_secs_f64() * 1000.0,
                d_rvisor.as_secs_f64() * 1000.0,
            );
            native_times.push(d_native);
            runsc_times.push(d_runsc);
            rvisor_times.push(d_rvisor);
        }
        println!(
            "| Workload A: Real-Internet apt-get + curl HTTPS ({trials} trials) | {} | {} | {} |",
            summarize_ms(&native_times),
            summarize_ms(&runsc_times),
            summarize_ms(&rvisor_times),
        );
    }

    pub fn run() {
        let filter = std::env::args().nth(1);
        match filter.as_deref() {
            Some("hermetic") => bench_m6_demo1_hermetic_3col(),
            Some("real_internet") => bench_m6_demo1_real_internet_3col(),
            _ => {
                bench_m6_demo1_hermetic_3col();
                bench_m6_demo1_real_internet_3col();
            }
        }
    }
}

fn main() {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    bench::run();
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    println!("ubuntu_apt_bench: Linux x86_64/aarch64 only; skipped");
}
