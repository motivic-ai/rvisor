//! Drives a real `BrokerServer` child process through `BrokerClient` and reports
//! per-ioctl latency for the SHM ring and the UDS control channel, with and
//! without struct-embedded descriptor patches.
//!
//! The broker child runs a no-op executor that only touches the staged bytes,
//! so the numbers isolate transport and patch overhead from any driver cost.

use std::io::{BufRead, BufReader};
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

use rvisor_warden_gpuio::{
    BrokerClient, BrokerConfig, BrokerError, BrokerFd, BrokerServer, IoctlExecutor, IoctlPatch,
};

const ENV_BROKER: &str = "RVISOR_PATCH_BENCH_BROKER";
const PAYLOADS: &[usize] = &[64, 16 * 1024];
const CONCURRENCY: &[usize] = &[1, 8];
const OPS_PER_CONFIG: usize = 16_000;
const WARMUP: usize = 500;
const XOR: u64 = 0x5A5A_A5A5_1234_5678;

const REQ_PLAIN: u64 = 1;
const REQ_FD: u64 = 2;
const REQ_FD_PTR: u64 = 3;
const FD_OFFSET: usize = 8;
const PTR_OFFSET: usize = 16;
const NESTED_OFFSET: usize = 32;

struct BenchExecutor;

impl IoctlExecutor for BenchExecutor {
    unsafe fn execute(
        &self,
        raw_fd: RawFd,
        request: u64,
        arg: *mut libc::c_void,
        arena_len: u32,
    ) -> rvisor_warden_gpuio::Result<i32> {
        let p = arg.cast::<u8>();
        // SAFETY: every benchmark block is at least 64 bytes; patched pointers were
        // relocated by the broker into the same block.
        let seen_fd = unsafe {
            match request {
                REQ_FD => p.add(FD_OFFSET).cast::<i32>().read_unaligned(),
                REQ_FD_PTR => {
                    let nested = p.add(PTR_OFFSET).cast::<u64>().read_unaligned() as *const u8;
                    nested.add(16).cast::<i32>().read_unaligned()
                }
                _ => raw_fd,
            }
        };
        if seen_fd != raw_fd {
            return Err(BrokerError::from_errno(libc::EBADF, "bench patch check"));
        }
        if arena_len >= 8 {
            // SAFETY: the broker guarantees `arg` covers `arena_len >= 8` bytes.
            unsafe {
                p.cast::<u64>()
                    .write_unaligned(p.cast::<u64>().read_unaligned() ^ XOR)
            };
        }
        Ok(0)
    }
}

#[derive(Copy, Clone)]
enum Mode {
    RingPlain,
    RingFd,
    RingFdPtr,
    UdsPlain,
    UdsFd,
}

impl Mode {
    const ALL: &[Self] = &[
        Self::RingPlain,
        Self::RingFd,
        Self::RingFdPtr,
        Self::UdsPlain,
        Self::UdsFd,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::RingPlain => "ring_plain",
            Self::RingFd => "ring_fd",
            Self::RingFdPtr => "ring_fd_ptr",
            Self::UdsPlain => "uds_plain",
            Self::UdsFd => "uds_fd",
        }
    }
}

struct BrokerChild(Child);

impl Drop for BrokerChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_broker_child(socket: PathBuf) {
    let server =
        BrokerServer::bind_with_executor(BrokerConfig::new(socket), Arc::new(BenchExecutor))
            .expect("bind broker");
    println!("READY");
    server.run().expect("broker run");
}

fn spawn_broker(socket: &PathBuf) -> BrokerChild {
    let exe = std::env::current_exe().expect("current_exe");
    let mut child = Command::new(exe)
        .env(ENV_BROKER, socket)
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn broker child");
    let stdout = child.stdout.take().expect("piped stdout");
    let guard = BrokerChild(child);
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("broker readiness");
    assert_eq!(line.trim(), "READY", "broker child failed to start");
    guard
}

fn one_ioctl(client: &BrokerClient, fd: BrokerFd, mode: Mode, off: u64, len: u32) {
    let fd_patch = IoctlPatch::fd(FD_OFFSET, fd).expect("patch");
    let res = match mode {
        Mode::RingPlain => client.ioctl(fd, REQ_PLAIN, off, len),
        Mode::RingFd => client.ioctl_patched(fd, REQ_FD, off, len, [fd_patch, IoctlPatch::NONE]),
        Mode::RingFdPtr => client.ioctl_patched(
            fd,
            REQ_FD_PTR,
            off,
            len,
            [
                IoctlPatch::ptr(PTR_OFFSET).expect("patch"),
                IoctlPatch::fd(NESTED_OFFSET + 16, fd).expect("patch"),
            ],
        ),
        Mode::UdsPlain => client.ioctl_via_uds(fd, REQ_PLAIN, off, len),
        Mode::UdsFd => {
            client.ioctl_patched_via_uds(fd, REQ_FD, off, len, [fd_patch, IoctlPatch::NONE])
        }
    };
    assert_eq!(res.expect("ioctl").ret, 0);
}

fn bench(client: &Arc<BrokerClient>, fd: BrokerFd, mode: Mode, payload: usize, conc: usize) {
    let per_thread = OPS_PER_CONFIG / conc;
    let barrier = Arc::new(Barrier::new(conc + 1));
    let handles: Vec<_> = (0..conc)
        .map(|_| {
            let client = Arc::clone(client);
            let barrier = Arc::clone(&barrier);
            thread::spawn(move || {
                let mut lease = client.arena().alloc(payload).expect("lease");
                lease.write(0, &vec![0xA5u8; payload]).expect("stage");
                let nested_va = lease.broker_va_at(NESTED_OFFSET).expect("nested va");
                lease.write_u64(PTR_OFFSET, nested_va).expect("stage ptr");
                let (off, len) = (lease.offset() as u64, payload as u32);
                for _ in 0..WARMUP {
                    one_ioctl(&client, fd, mode, off, len);
                }
                barrier.wait();
                let mut samples = Vec::with_capacity(per_thread);
                for _ in 0..per_thread {
                    let t = Instant::now();
                    one_ioctl(&client, fd, mode, off, len);
                    samples.push(t.elapsed().as_nanos() as u64);
                }
                samples
            })
        })
        .collect();
    barrier.wait();
    let start = Instant::now();
    let mut all: Vec<u64> = handles
        .into_iter()
        .flat_map(|h| h.join().expect("bench thread"))
        .collect();
    let secs = start.elapsed().as_secs_f64();
    all.sort_unstable();
    let pct = |p: f64| all[((all.len() as f64 * p) as usize).min(all.len() - 1)] as f64 / 1000.0;
    println!(
        "{:<12} {:>7} {:>4} {:>9.2} {:>9.2} {:>9.2} {:>11.0}",
        mode.name(),
        payload,
        conc,
        pct(0.50),
        pct(0.95),
        pct(0.99),
        all.len() as f64 / secs
    );
}

pub fn run() {
    if let Some(socket) = std::env::var_os(ENV_BROKER) {
        run_broker_child(PathBuf::from(socket));
        return;
    }
    let args: Vec<String> = std::env::args().collect();
    let rounds = args
        .iter()
        .position(|a| a == "--rounds")
        .and_then(|i| args.get(i + 1))
        .map_or(1, |v| v.parse::<usize>().expect("--rounds <n>"));

    let dir = std::env::temp_dir().join(format!("rvisor-patch-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let socket = dir.join("broker.sock");
    let broker = spawn_broker(&socket);
    let client = Arc::new(BrokerClient::connect(&socket).expect("attach active"));
    let fd = client
        .open_device("/dev/null", libc::O_RDWR)
        .expect("open /dev/null");

    for round in 1..=rounds {
        println!("# round {round}");
        println!(
            "{:<12} {:>7} {:>4} {:>9} {:>9} {:>9} {:>11}",
            "mode", "bytes", "conc", "p50_us", "p95_us", "p99_us", "ops_per_s"
        );
        for &payload in PAYLOADS {
            for &conc in CONCURRENCY {
                for &mode in Mode::ALL {
                    bench(&client, fd, mode, payload, conc);
                }
            }
        }
    }

    match Arc::try_unwrap(client) {
        Ok(c) => c.detach().expect("detach"),
        Err(_) => unreachable!("bench threads joined"),
    }
    drop(broker);
    let _ = std::fs::remove_dir_all(&dir);
}
