use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_kernel_core::host;
use rvisor_kernel_sys::TaskExit;
use rvisor_warden_gpu::chardev::{NVIDIA_CTL_MINOR, install_nvidia_devices};
use rvisor_warden_gpu::nvidia::{GpuUuid, HostGpuConfig, MockNvidiaBroker, NvidiaProxy};
use rvisor_warden_gpu::passthrough::{BrokerFdId, BrokerTransport, CapabilityMask};

use crate::sandbox::{BrokerChild, TempDir, broker_args, compile_guest, run_guest};
use crate::socket_nvidia::SocketNvidiaTransport;

const ARENA_BASE: u64 = 0x0000_3B40_0000_0000;
const ARENA_SIZE: usize = 4 * 1024 * 1024;
/// Lets the guest get back into `poll` before the next event.
const SETTLE: Duration = Duration::from_millis(2);

fn gpu() -> HostGpuConfig {
    HostGpuConfig {
        host_minor: 0,
        host_gpu_id: 0x0B00,
        pci_domain: 0,
        pci_bus: 0x41,
        pci_slot: 0,
        pci_function: 0,
        pci_vendor_id: 0x10DE,
        pci_device_id: 0x2B85,
        model_name: "mock".into(),
        driver_version: "580.196.11".into(),
        uuid: GpuUuid::from_bytes([7; 16]),
        total_vram_bytes: 32 << 30,
        mig_slice: None,
        guest_uuid: None,
        guest_pci: None,
    }
}

fn ctl_fd<B: BrokerTransport>(proxy: &NvidiaProxy<B>) -> BrokerFdId {
    proxy
        .passthrough()
        .open_fds()
        .into_iter()
        .find(|f| f.virtual_minor == NVIDIA_CTL_MINOR)
        .expect("guest opened /dev/nvidiactl")
        .broker_fd
}

/// One guest run of `iters` wakeups; returns raise-to-wake latencies in ns.
fn round<B: BrokerTransport + 'static>(
    elf: &[u8],
    proxy: &Arc<NvidiaProxy<B>>,
    iters: usize,
    raise: impl Fn(&NvidiaProxy<B>, BrokerFdId) + Send + Sync,
) -> Vec<u64> {
    let iters_arg = iters.to_string();
    let raised = Mutex::new(Vec::with_capacity(iters));
    let run = run_guest(
        elf,
        &[b"/bin/gpu_guest", b"pollbench", iters_arg.as_bytes()],
        Duration::from_secs(600),
        |vfs, thread, dev| {
            install_nvidia_devices(vfs, thread, dev, Arc::clone(proxy)).unwrap();
        },
        |view| {
            if !view.wait_stdout("BENCH READY", 1) {
                return;
            }
            let fd = ctl_fd(proxy);
            for i in 0..iters {
                if !view.wait_stdout("WOKE", i) {
                    return;
                }
                thread::sleep(SETTLE);
                raised.lock().unwrap().push(host().monotonic_nanos());
                raise(proxy, fd);
            }
        },
    );
    assert!(
        run.exit == TaskExit::GroupExited(0) && !run.timed_out,
        "bench guest failed ({:?}); stdout: {}",
        run.exit,
        run.stdout
    );
    let woke: Vec<u64> = run
        .stdout
        .lines()
        .filter_map(|l| l.strip_prefix("WOKE ")?.parse().ok())
        .collect();
    let raised = raised.into_inner().unwrap();
    assert_eq!(woke.len(), raised.len());
    woke.iter().zip(&raised).map(|(w, r)| w - r).collect()
}

/// `p50 p95 p99 mean` in microseconds.
fn stats(mut ns: Vec<u64>) -> [f64; 4] {
    ns.sort_unstable();
    let n = ns.len();
    let pct = |p: usize| ns[(n * p / 100).min(n - 1)] as f64 / 1000.0;
    let mean = ns.iter().sum::<u64>() as f64 / n as f64 / 1000.0;
    [pct(50), pct(95), pct(99), mean]
}

pub fn run() {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("--broker-child") {
        std::process::exit(rvisor_warden_gpuio::run_broker_cli(args));
    }
    let iters: usize = first.and_then(|v| v.parse().ok()).unwrap_or(500);
    let rounds: usize = args.next().and_then(|v| v.parse().ok()).unwrap_or(3);

    let elf = compile_guest();
    let dir = TempDir::new("rvisor-gpu-poll-bench");
    let socket = dir.path().join("gpuio.sock");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.arg("--broker-child")
        .args(broker_args(&socket, ARENA_BASE, ARENA_SIZE));
    let _broker = BrokerChild::spawn(cmd, socket);
    let caps = CapabilityMask::DEFAULT_COMPUTE;
    let mock = Arc::new(NvidiaProxy::new(
        MockNvidiaBroker::new(vec![gpu()]),
        vec![gpu()],
        caps,
    ));
    let live = Arc::new(NvidiaProxy::new(
        SocketNvidiaTransport::attach(&_broker.socket_path),
        vec![gpu()],
        caps,
    ));

    println!(
        "=== rvisor-warden-gpu bench_gpu_poll_wake: event raised -> guest poll(-1) returns ==="
    );
    println!("iters={iters}/round, rounds={rounds}, settle={SETTLE:?} between events");
    println!(
        "the wake stamp is the guest's clock_gettime, so it includes that trap's entry half\n"
    );
    println!(
        "{:<26} | round | p50 (us) | p95 (us) | p99 (us) | mean (us)",
        "notification path"
    );
    let mut p50s = (Vec::new(), Vec::new());
    for r in 1..=rounds {
        let rows = [
            (
                "mock driver (in-process)",
                stats(round(&elf, &mock, iters, |p, fd| {
                    p.passthrough().broker().inject_poll_event(fd, 1);
                })),
            ),
            (
                "gpuio broker (pipe)",
                stats(round(&elf, &live, iters, |p, fd| {
                    p.passthrough().broker().raise(fd);
                })),
            ),
        ];
        for (name, [p50, p95, p99, mean]) in rows {
            println!("{name:<26} | {r:>5} | {p50:>8.2} | {p95:>8.2} | {p99:>8.2} | {mean:>9.2}");
        }
        p50s.0.push(rows[0].1[0]);
        p50s.1.push(rows[1].1[0]);
    }
    let spread = |v: &[f64]| {
        let lo = v.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        format!("{lo:.2}..{hi:.2}")
    };
    println!(
        "\np50 spread across rounds: mock {} us, gpuio broker {} us",
        spread(&p50s.0),
        spread(&p50s.1)
    );
}
