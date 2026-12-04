#![forbid(unsafe_code)]
#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

//! Phase 2 Step 2 (M6 Demo 1): stock Ubuntu 24.04 `apt-get update`, package
//! installation, and TLS 1.3 HTTPS fetch through the real `rvisor-worker --net
//! --egress-uplink host` + `rvisor-warden` stack.
//!
//! Hermetic (no internet access required): serves two in-process local APT
//! repositories on the host's non-loopback IPv4 — one plain HTTP and one
//! TLS 1.3-only HTTPS (backed by `rustls` + an ephemeral self-signed EC P-256
//! certificate generated via `openssl`). Inside the Ubuntu 24.04 sandbox:
//! 1. Verifies `/etc/resolv.conf` contains the switch DNS proxy nameservers
//!    (`100.64.0.53` and `fd00:7276:2::53`).
//! 2. Runs `apt-get update` and `apt-get install -y hello-rvisor` over HTTP,
//!    then runs `/usr/bin/hello-rvisor` and checks its output.
//! 3. Runs `apt-get update` and `apt-get install -y hello-rvisor-tls` over
//!    TLS 1.3 HTTPS (via stock `/usr/lib/apt/methods/https` / GnuTLS), then
//!    runs `/usr/bin/hello-rvisor-tls` and checks its output.
//!
//! The Ubuntu rootfs is located the same way as `ubuntu_userland.rs`:
//! `RVISOR_UBUNTU_ROOTFS`, else `$RVISOR_UBUNTU_FIXTURE_DIR/ubuntu-rootfs`,
//! else `target/fixtures/<arch>-linux-gnu/ubuntu-rootfs`. If unconfigured,
//! the test prints `SKIP` and returns so local `cargo test` without fixtures
//! stays green.

#[path = "support/m6_demo1_ubuntu_apt.rs"]
mod support;

use rvisor_protocol::{ExitReason, JobId, ReadyOutcome, SpawnMode, SpawnSource};
use rvisor_worker::{EgressUplinkMode, NetConfig};
use rvisor_worker_switch::IpCidr;

use support::{
    LocalRepoServer, Worker, build_apt_repo, generate_self_signed_tls_config,
    host_non_loopback_ipv4, ingest_ubuntu_spec, ubuntu_root,
};

#[test]
fn ubuntu_apt_update_install_and_tls13_https_through_host_uplink() {
    let Some(root) = ubuntu_root() else { return };
    let Some(host_ip) = host_non_loopback_ipv4() else {
        eprintln!("SKIP: host has no non-loopback IPv4 address");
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

# 1. Verify /etc/resolv.conf written on --nic-socket attach.
grep -qx 'nameserver 100.64.0.53' /etc/resolv.conf || {{ echo "FAIL resolv.conf ipv4"; cat /etc/resolv.conf; exit 10; }}
grep -qx 'nameserver fd00:7276:2::53' /etc/resolv.conf || {{ echo "FAIL resolv.conf ipv6"; cat /etc/resolv.conf; exit 11; }}

# Isolate APT sources from upstream Ubuntu mirrors.
rm -f /etc/apt/sources.list.d/ubuntu.sources

# 2. HTTP APT mirror: apt-get update + install + execute.
# Note: Dir::Cache::pkgcache="" / srcpkgcache="" avoids apt's binary mmap cache
# sync (`msync(2)`, currently ENOSYS in rvisor-kernel-sys).
printf 'deb [trusted=yes] http://{host_ip}:{http_port}/ ./\n' > /etc/apt/sources.list
apt-get -o APT::Sandbox::User=root \
    -o Acquire::Languages=none \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    update || {{ echo "FAIL apt-get update http"; exit 20; }}
apt-get -o APT::Sandbox::User=root \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -y install hello-rvisor || {{ echo "FAIL apt-get install http"; exit 21; }}
out_http="$(/usr/bin/hello-rvisor)"
[ "$out_http" = "RVISOR_M6_DEMO1_PKG_OK" ] || {{ echo "FAIL hello-rvisor output: $out_http"; exit 22; }}

# 3. TLS 1.3 HTTPS APT mirror (stock /usr/lib/apt/methods/https via GnuTLS):
#    apt-get update + install + execute.
printf 'deb [trusted=yes] https://{host_ip}:{https_port}/ ./\n' > /etc/apt/sources.list
apt-get -o APT::Sandbox::User=root \
    -o Acquire::Languages=none \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o Acquire::https::Verify-Peer=false \
    -o Acquire::https::Verify-Host=false \
    update || {{ echo "FAIL apt-get update https"; exit 30; }}
apt-get -o APT::Sandbox::User=root \
    -o Dir::Cache::pkgcache="" \
    -o Dir::Cache::srcpkgcache="" \
    -o Acquire::https::Verify-Peer=false \
    -o Acquire::https::Verify-Host=false \
    -y install hello-rvisor-tls || {{ echo "FAIL apt-get install https"; exit 31; }}
out_tls="$(/usr/bin/hello-rvisor-tls)"
[ "$out_tls" = "RVISOR_M6_DEMO1_TLS_OK" ] || {{ echo "FAIL hello-rvisor-tls output: $out_tls"; exit 32; }}
"#,
        host_ip = host_ip,
        http_port = http_server.port,
        https_port = https_server.port,
    );

    let mut worker = Worker::start(
        "rvisor-m6-demo1-ubuntu-apt",
        Some(NetConfig {
            egress_uplink: EgressUplinkMode::Host,
            egress_uplink_allow: vec![IpCidr::v4(host_ip, 32)],
            ..NetConfig::default()
        }),
    );

    let spec = ingest_ubuntu_spec(&worker.blob_dir(), &root, &guest_script);
    let job_id = JobId::new(20, 1);
    let cp = worker.cp();
    cp.spawn(job_id, SpawnSource::ColdBoot { spec }, SpawnMode::Clone);
    let ready = cp.ready(job_id);
    assert!(
        matches!(ready, ReadyOutcome::Ready { .. }),
        "sandbox failed to become ready: {ready:?}"
    );
    let exit = cp.exit_of(job_id);
    let http_hits = http_server.recorded_hits();
    let https_hits = https_server.recorded_hits();
    let tls_handshakes = https_server.tls_handshake_count();

    assert!(
        exit.reason == ExitReason::Exited && exit.exit_code == 0,
        "Ubuntu M6 Demo 1 guest failed: {exit:?}\n\
         (exit codes: 10/11=resolv.conf, 20=apt update http, 21=apt install http, 22=pkg output, \
         30=apt update https, 31=apt install https, 32=tls pkg output)\n\
         http_hits={http_hits:?}\n\
         https_hits={https_hits:?}\n\
         tls_handshakes={tls_handshakes}\n\
         Tip: rerun with RVISOR_M6_DEMO1_GUEST_STDOUT=1 -- --nocapture for full guest output"
    );

    assert!(
        http_hits.iter().any(|h| h == "GET /Packages"),
        "expected HTTP GET /Packages, got {http_hits:?}"
    );
    assert!(
        http_hits
            .iter()
            .any(|h| h == "GET /pool/hello-rvisor_1.0_all.deb"),
        "expected HTTP GET /pool/hello-rvisor_1.0_all.deb, got {http_hits:?}"
    );
    assert!(
        tls_handshakes >= 1,
        "expected at least one TLS 1.3 handshake on local HTTPS server, got {tls_handshakes}"
    );
    assert!(
        https_hits.iter().any(|h| h == "GET /Packages"),
        "expected HTTPS GET /Packages, got {https_hits:?}"
    );
    assert!(
        https_hits
            .iter()
            .any(|h| h == "GET /pool/hello-rvisor-tls_1.0_all.deb"),
        "expected HTTPS GET /pool/hello-rvisor-tls_1.0_all.deb, got {https_hits:?}"
    );
}
