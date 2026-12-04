use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rvisor_kernel_sys::TaskExit;
use rvisor_warden_gpu::broker_transport::GpuioBrokerTransport;
use rvisor_warden_gpu::chardev::install_dxg_device;
use rvisor_warden_gpu::dxg::{
    D3dkmtAdapterType, D3dkmtCloseAdapter, D3dkmtHandle, D3dkmtOpenAdapterFromLuid,
    D3dkmtQueryAdapterInfo, DXG_DEVICE_PATH, DxgProxy, KMTQAITYPE_ADAPTERTYPE, LX_DXCLOSEADAPTER,
    LX_DXOPENADAPTERFROMLUID, LX_DXQUERYADAPTERINFO,
};
use rvisor_warden_gpu::passthrough::{AtomicGuestMemory, GuestMemory};

use crate::sandbox::{BrokerChild, TempDir, broker_args, compile_guest, pick_dxg_luid, run_guest};

const ARENA_BASE: u64 = 0x0000_3B00_0000_0000;
const ARENA_SIZE: usize = 4 * 1024 * 1024;

/// `p50 p95 p99 mean batch_mean` in microseconds.
#[derive(Copy, Clone)]
struct Row([f64; 5]);

fn host_proxy_round(proxy: &DxgProxy<GpuioBrokerTransport>, iters: usize) -> Row {
    let mem = AtomicGuestMemory::new(0x10_0000, 16 * 1024);
    let open = D3dkmtOpenAdapterFromLuid {
        adapter_luid: proxy.assigned_luids()[0],
        adapter_handle: D3dkmtHandle::NULL,
    };
    mem.write_bytes(0x10_0000, &open.to_bytes()).unwrap();
    assert_eq!(
        proxy.ioctl(LX_DXOPENADAPTERFROMLUID, 0x10_0000, &mem),
        Ok(0)
    );
    let mut raw = [0u8; D3dkmtOpenAdapterFromLuid::WIRE_LEN];
    mem.read_bytes(0x10_0000, &mut raw).unwrap();
    let adapter = D3dkmtOpenAdapterFromLuid::from_bytes(&raw)
        .unwrap()
        .adapter_handle;
    let query = D3dkmtQueryAdapterInfo {
        adapter,
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: 0x10_0200,
        private_data_size: D3dkmtAdapterType::WIRE_LEN as u32,
        _pad: 0,
    };
    mem.write_bytes(0x10_0100, &query.to_bytes()).unwrap();
    let call = || assert_eq!(proxy.ioctl(LX_DXQUERYADAPTERINFO, 0x10_0100, &mem), Ok(0));

    for _ in 0..iters / 10 {
        call();
    }
    let mut samples: Vec<u64> = (0..iters)
        .map(|_| {
            let t0 = Instant::now();
            call();
            t0.elapsed().as_nanos() as u64
        })
        .collect();
    let t0 = Instant::now();
    for _ in 0..iters {
        call();
    }
    let batch_mean = t0.elapsed().as_nanos() as u64 / iters as u64;

    let close = D3dkmtCloseAdapter {
        adapter_handle: adapter,
    };
    mem.write_bytes(0x10_0400, &close.to_bytes()).unwrap();
    assert_eq!(proxy.ioctl(LX_DXCLOSEADAPTER, 0x10_0400, &mem), Ok(0));

    samples.sort_unstable();
    let pct = |p: usize| samples[(iters * p / 100).min(iters - 1)];
    let mean = samples.iter().sum::<u64>() / iters as u64;
    row_ns([pct(50), pct(95), pct(99), mean, batch_mean])
}

fn row_ns(ns: [u64; 5]) -> Row {
    Row(ns.map(|v| v as f64 / 1000.0))
}

/// Parses the guest's `RESULT <op> <round> <p50> <p95> <p99> <mean> <batch_mean>` lines.
fn parse_rows(stdout: &str, op: &str) -> Vec<Row> {
    stdout
        .lines()
        .filter_map(|l| l.strip_prefix("RESULT "))
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            (f.first() == Some(&op)).then(|| {
                let ns: Vec<u64> = f[2..7].iter().map(|v| v.parse().unwrap()).collect();
                row_ns(ns.try_into().unwrap())
            })
        })
        .collect()
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    v[v.len() / 2]
}

fn print_layer(name: &str, rows: &[Row]) {
    for (i, r) in rows.iter().enumerate() {
        let [p50, p95, p99, mean, batch] = r.0;
        println!(
            "{name:<34} | {:>5} | {p50:>8.2} | {p95:>8.2} | {p99:>8.2} | {mean:>8.2} | {batch:>10.2}",
            i + 1
        );
    }
}

fn summary(name: &str, rows: &[Row]) -> f64 {
    let col = |c: usize| rows.iter().map(|r| r.0[c]).collect::<Vec<_>>();
    let (p50, batch) = (col(0), col(4));
    let spread = |v: &[f64]| {
        let lo = v.iter().copied().fold(f64::INFINITY, f64::min);
        let hi = v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        format!("{lo:.2}..{hi:.2}")
    };
    let med_batch = median(batch.clone());
    println!(
        "{name:<34} | {:>8.2} | {:>15} | {:>10.2} | {:>15}",
        median(p50.clone()),
        spread(&p50),
        med_batch,
        spread(&batch)
    );
    med_batch
}

pub fn run() {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("--broker-child") {
        std::process::exit(rvisor_warden_gpuio::run_broker_cli(args));
    }
    let iters: usize = first.and_then(|v| v.parse().ok()).unwrap_or(2000);
    let rounds: usize = args.next().and_then(|v| v.parse().ok()).unwrap_or(3);
    if !Path::new(DXG_DEVICE_PATH).exists() {
        eprintln!("{DXG_DEVICE_PATH} is absent; nothing to measure");
        return;
    }

    let elf = compile_guest();
    let dir = TempDir::new("rvisor-gpu-chardev-bench");
    let socket = dir.path().join("gpuio.sock");
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.arg("--broker-child")
        .args(broker_args(&socket, ARENA_BASE, ARENA_SIZE));
    let mut broker = BrokerChild::spawn(cmd, socket);
    let transport = GpuioBrokerTransport::attach_active(&broker.socket_path).unwrap();
    let (luid, host_adapters) = pick_dxg_luid(&transport);
    let proxy = Arc::new(DxgProxy::new(transport, vec![luid]));

    // Rounds alternate host proxy and guest so load drift on a shared host hits both.
    let iters_arg = iters.to_string();
    let argv: [&[u8]; 4] = [b"/bin/gpu_guest", b"bench", iters_arg.as_bytes(), b"1"];
    let (mut host_rows, mut trap_rows, mut guest_rows) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..rounds {
        proxy.open().unwrap();
        host_rows.push(host_proxy_round(&proxy, iters));
        proxy.close().unwrap();

        let run = run_guest(
            &elf,
            &argv,
            Duration::from_secs(600),
            |vfs, thread, dev| install_dxg_device(vfs, thread, dev, Arc::clone(&proxy)).unwrap(),
            |_| {},
        );
        assert!(
            run.exit == TaskExit::GroupExited(0) && !run.timed_out,
            "bench guest failed ({:?}); stdout: {}",
            run.exit,
            run.stdout
        );
        trap_rows.extend(parse_rows(&run.stdout, "getppid"));
        guest_rows.extend(parse_rows(&run.stdout, "LX_DXQUERYADAPTERINFO"));
    }
    assert_eq!((trap_rows.len(), guest_rows.len()), (rounds, rounds));

    println!("=== rvisor-warden-gpu bench_gpu_chardev: LX_DXQUERYADAPTERINFO per call ===");
    println!(
        "adapter {luid} ({host_adapters} host adapters), iters={iters}/round (+{} warmup), rounds={rounds}",
        iters / 10
    );
    println!(
        "guest per-call samples bracket each call with clock_gettime traps; batch mean does not\n"
    );
    println!(
        "{:<34} | round | p50 (us) | p95 (us) | p99 (us) | mean (us) | batch mean (us)",
        "layer"
    );
    print_layer("host DxgProxy (AtomicGuestMemory)", &host_rows);
    print_layer("guest getppid (trap baseline)", &trap_rows);
    print_layer("guest ioctl via chardev seam", &guest_rows);

    println!("\n=== median across {rounds} rounds ===");
    println!(
        "{:<34} | p50 (us) | p50 spread (us) | batch (us) | batch spread (us)",
        "layer"
    );
    let host = summary("host DxgProxy (AtomicGuestMemory)", &host_rows);
    let trap = summary("guest getppid (trap baseline)", &trap_rows);
    let guest = summary("guest ioctl via chardev seam", &guest_rows);
    println!(
        "\nguest path - host proxy (batch medians): {:.2} us; minus trap baseline: {:.2} us",
        guest - host,
        guest - host - trap
    );

    let proxy = Arc::into_inner(proxy).expect("sole DxgProxy owner");
    proxy.into_broker().detach().unwrap();
    assert!(broker.wait_exit().success());
}
