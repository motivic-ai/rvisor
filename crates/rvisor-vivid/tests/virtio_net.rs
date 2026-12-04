//! Real-KVM Linux guest + `rvisor-worker-switch` integration tests for Vivid virtio-net.
//!
//! Boots the Vivid x86-64 Linux guest fixture with a virtio-net device backed by `ShmNicBackend`
//! paired with a `SharedMemNicPort` (`NicPort`) registered on a live `Switch`, verifies Linux
//! `virtio_net` interface bring-up, ARP resolution through the L2/L3 shim, end-to-end IPv4 DNS
//! traffic through the `Switch`, and snapshot/restore continuity.
//!
//! Skips cleanly with a printed reason when `/dev/kvm` or the Vivid guest fixture is absent.

#![forbid(unsafe_code)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use core::sync::atomic::{AtomicU64, Ordering};
use std::fs::{self, File, OpenOptions};
use std::io::Cursor;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::Kvm;
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_vivid::block::{Block, BlockBackend, FileBlockBackend};
use rvisor_vivid::x86_64::{ConsoleConfig, ExtraDevices, MachineConfig, X86_64Machine};
use rvisor_vivid::{Net, NetBackend, NetConfig, ShmNicBackend};
use rvisor_worker_switch::{
    EgressPolicy, InMemoryAliasDirectory, InMemoryLocationDirectory, MockUpstreamResolver,
    RateLimits, SandboxRegistration, SharedMemNicPort, Switch, SwitchConfig, SystemMonotonicClock,
    TunnelTransport, UdpTunnelTransport,
};

const BOOT_DEADLINE: Duration = Duration::from_secs(30);
const CMD_DEADLINE: Duration = Duration::from_secs(15);
const GUEST_RAM_BYTES: u64 = 256 * 1024 * 1024;
const GUEST_MAC: [u8; 6] = [0x02, 0x72, 0x76, 0x00, 0x00, 0x42];
const GUEST_MAC_STR: &str = "02:72:76:00:00:42";
const GUEST_MTU: u16 = 1420;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vivid-net-{tag}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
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

struct SwitchGuard {
    switch: Arc<Switch>,
    thread: Option<JoinHandle<()>>,
}

impl SwitchGuard {
    fn start(switch: Arc<Switch>) -> Self {
        let sw = Arc::clone(&switch);
        let thread = thread::Builder::new()
            .name("vivid-net-test-switch".to_string())
            .spawn(move || sw.run())
            .expect("spawn switch thread");
        Self {
            switch,
            thread: Some(thread),
        }
    }
}

impl Drop for SwitchGuard {
    fn drop(&mut self) {
        self.switch.stop();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn kvm_available() -> bool {
    match Kvm::open() {
        Ok(_) => true,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping Vivid virtio-net KVM test: /dev/kvm is not available on this host");
            false
        }
        Err(err) => panic!("unexpected Kvm::open() error: {err:?}"),
    }
}

fn locate_fixture() -> Option<(PathBuf, PathBuf)> {
    if let Some(dir) = std::env::var_os("RVISOR_VIVID_FIXTURE") {
        let base = PathBuf::from(dir);
        let vmlinux = base.join("vmlinux");
        let rootfs = base.join("rootfs.ext4");
        assert!(
            vmlinux.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            vmlinux.display()
        );
        assert!(
            rootfs.is_file(),
            "RVISOR_VIVID_FIXTURE is set, but {} does not exist",
            rootfs.display()
        );
        return Some((vmlinux, rootfs));
    }
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/fixtures/x86_64-vivid");
    let vmlinux = base.join("vmlinux");
    let rootfs = base.join("rootfs.ext4");
    if vmlinux.is_file() && rootfs.is_file() {
        Some((vmlinux, rootfs))
    } else {
        eprintln!(
            "skipping Vivid virtio-net test: RVISOR_VIVID_FIXTURE is unset and {} does not exist",
            base.display()
        );
        None
    }
}

fn open_rootfs_copy(fixture_rootfs: &Path, dst: &Path) -> File {
    fs::copy(fixture_rootfs, dst).expect("copy rootfs.ext4");
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(dst)
        .expect("open rootfs copy")
}

fn write_all_console(machine: &X86_64Machine, cmd: &[u8]) {
    let mut off = 0;
    let deadline = Instant::now() + CMD_DEADLINE;
    while off < cmd.len() {
        let n = machine.write_console_input(&cmd[off..]);
        if n > 0 {
            off += n;
        } else {
            assert!(
                Instant::now() < deadline,
                "timed out writing console input to guest"
            );
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn register_guest_nic(sw: &Switch, job_id: JobId, epoch: u64, port: Arc<SharedMemNicPort>) {
    sw.register_sandbox(SandboxRegistration {
        job_id,
        tenant_id: 1,
        network_id: 42,
        epoch: PlacementEpoch(epoch),
        lease_deadline_ms: u64::MAX,
        egress_blocks: Vec::new(),
        dedicated_ingress_ips: Vec::new(),
        egress_policy: EgressPolicy::allow_domains(["example.test", "after-restore.test"]),
        rate_limits: RateLimits::UNLIMITED,
        nic: port,
        imported_state: None,
    })
    .expect("register_sandbox");
}

fn make_machine_config(rootfs: File, net_dev: Net<Box<dyn NetBackend>>) -> MachineConfig {
    let block_backend: Box<dyn BlockBackend> =
        Box::new(FileBlockBackend::new(rootfs).expect("FileBlockBackend"));
    let root_disk = Block::new(block_backend, false, 128).expect("root Block::new");
    MachineConfig {
        ram_bytes: GUEST_RAM_BYTES,
        vcpus: 1,
        initrd: None,
        extra_cmdline: String::from("init=/sbin/vivid-init"),
        console: ConsoleConfig {
            output_capacity: 256 * 1024,
            input_capacity: 64 * 1024,
            input_queue_size: 16,
        },
        root_disk: Some(root_disk),
        output_capacity: 256 * 1024,
        // Include an agent channel before `extra.net` so snapshot/restore also proves
        // `validate_restore_inputs` matches `build_unbooted` device slot order.
        agent_channel: Some(Default::default()),
        extra: ExtraDevices {
            net: Some(net_dev),
            ..Default::default()
        },
    }
}

#[test]
fn linux_guest_virtio_net_talks_through_switch_nic_port_and_survives_restore() {
    if !kvm_available() {
        return;
    }
    let Some((vmlinux_path, rootfs_fixture)) = locate_fixture() else {
        return;
    };

    let tmp = TempDir::new("switch-e2e");
    let rootfs_path = tmp.path().join("rootfs.ext4");
    let rootfs = open_rootfs_copy(&rootfs_fixture, &rootfs_path);

    let transport: Arc<dyn TunnelTransport> = Arc::new(
        UdpTunnelTransport::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
            .expect("bind udp tunnel"),
    );
    let locations = Arc::new(InMemoryLocationDirectory::new());
    let aliases = Arc::new(InMemoryAliasDirectory::new());
    let upstream = Arc::new(MockUpstreamResolver::new());
    upstream.add_a("example.test", Ipv4Addr::new(203, 0, 113, 42), 60);
    upstream.add_a("after-restore.test", Ipv4Addr::new(203, 0, 113, 99), 60);

    let sw = Arc::new(
        Switch::new(
            SwitchConfig::new(1, 0, [0x11; 32], [0x22; 32]),
            transport,
            locations,
            aliases,
            upstream,
            Arc::new(SystemMonotonicClock::new()),
            None,
        )
        .expect("Switch::new"),
    );
    let _switch_guard = SwitchGuard::start(Arc::clone(&sw));

    let job_id = JobId {
        shard: 0,
        sequence: 100,
    };
    let (port1, backend1) = ShmNicBackend::pair().expect("ShmNicBackend::pair");
    register_guest_nic(&sw, job_id, 1, port1);

    let net_cfg = NetConfig {
        mac: GUEST_MAC,
        mtu: GUEST_MTU,
        queue_size: 256,
    };
    let net_dev1 = Net::new(Box::new(backend1) as Box<dyn NetBackend>, net_cfg).expect("Net::new");

    let mut kernel = File::open(&vmlinux_path).expect("open vmlinux");
    let mut machine = X86_64Machine::start(make_machine_config(rootfs, net_dev1), &mut kernel)
        .expect("X86_64Machine::start");

    // Wait for fixture init to print VIVID-FIXTURE-READY on hvc0.
    assert!(
        machine.wait_console(b"VIVID-FIXTURE-READY", Instant::now() + BOOT_DEADLINE),
        "guest did not reach VIVID-FIXTURE-READY; console:\n{}",
        String::from_utf8_lossy(&machine.console_output().snapshot())
    );

    // Check MAC, MTU, bring eth0 up with 100.64.0.2/24, and query Switch DNS at 100.64.0.53.
    let setup_script = b"\
echo MAC=$(cat /sys/class/net/eth0/address)\n\
echo MTU=$(cat /sys/class/net/eth0/mtu)\n\
ip addr add 100.64.0.2/24 dev eth0\n\
ip link set eth0 up\n\
/bin/busybox nslookup example.test 100.64.0.53\n\
echo NET-PRE-DONE\n";
    write_all_console(&machine, setup_script);

    assert!(
        machine.wait_console(b"NET-PRE-DONE", Instant::now() + CMD_DEADLINE),
        "pre-restore network script did not finish; console:\n{}",
        String::from_utf8_lossy(&machine.console_output().snapshot())
    );
    let pre_out = String::from_utf8_lossy(&machine.console_output().snapshot()).into_owned();
    assert!(
        pre_out.contains(&format!("MAC={GUEST_MAC_STR}")),
        "expected MAC={GUEST_MAC_STR} in console:\n{pre_out}"
    );
    assert!(
        pre_out.contains(&format!("MTU={GUEST_MTU}")),
        "expected MTU={GUEST_MTU} in console:\n{pre_out}"
    );
    assert!(
        pre_out.contains("203.0.113.42"),
        "expected DNS reply 203.0.113.42 via Switch NicPort in console:\n{pre_out}"
    );

    // Pause, save state + RAM, and stop the original machine.
    machine.pause().expect("pause machine");
    let saved_state = machine.save_state().expect("save_state");
    let mut saved_ram = Vec::new();
    machine.save_ram(&mut saved_ram).expect("save_ram");
    drop(machine);

    // Re-register a fresh SharedMemNicPort for the restored machine on the live Switch.
    sw.close_and_unregister_sandbox(job_id);
    let (port2, backend2) = ShmNicBackend::pair().expect("ShmNicBackend::pair (restore)");
    register_guest_nic(&sw, job_id, 2, port2);

    let rootfs2 = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&rootfs_path)
        .expect("reopen rootfs");
    let net_dev2 = Net::new(Box::new(backend2) as Box<dyn NetBackend>, net_cfg).expect("Net::new");
    let restored = X86_64Machine::restore(
        make_machine_config(rootfs2, net_dev2),
        &saved_state,
        &mut Cursor::new(&saved_ram),
    )
    .expect("X86_64Machine::restore")
    .start()
    .expect("start restored machine");

    // Verify network traffic continues cleanly after restore.
    let post_script = b"/bin/busybox nslookup after-restore.test 100.64.0.53\necho NET-POST-DONE\n";
    write_all_console(&restored, post_script);
    assert!(
        restored.wait_console(b"NET-POST-DONE", Instant::now() + CMD_DEADLINE),
        "post-restore network script did not finish; console:\n{}",
        String::from_utf8_lossy(&restored.console_output().snapshot())
    );
    let post_out = String::from_utf8_lossy(&restored.console_output().snapshot()).into_owned();
    assert!(
        post_out.contains("203.0.113.99"),
        "expected post-restore DNS reply 203.0.113.99 via Switch NicPort in console:\n{post_out}"
    );
}
