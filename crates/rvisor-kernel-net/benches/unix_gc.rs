#![forbid(unsafe_code)]

//! VFS-seam benchmark for Unix socket cycle collection and its effect on another task.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, init_host};
use rvisor_kernel_fs::{FdTable, Vfs};
use rvisor_kernel_net::abi::{AF_UNIX, MsgFlags, PeerCredentials, SCM_MAX_FD, SOCK_DGRAM};
use rvisor_kernel_net::addr::JobId;
use rvisor_kernel_net::sockabi::LinuxSockAddr;
use rvisor_kernel_net::unix::{UnixGcCounters, types::UnixAddr};
use rvisor_kernel_net::vfs_seam::{NetSubsystem, SendMsgControl};
use rvisor_kernel_table::{QuiescenceDomain, RegisteredThread};

#[repr(C, align(4096))]
#[derive(Clone)]
struct AlignedPage([u8; 4096]);

struct BenchHost {
    next_id: AtomicU64,
    regions: Mutex<HashMap<RegionId, Box<[AlignedPage]>>>,
    start: Instant,
}

impl BenchHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            regions: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }
}

impl Host for BenchHost {
    fn page_size(&self) -> usize {
        4096
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        if len == 0 {
            return Err(HostError::InvalidArgument);
        }
        let pages = len.div_ceil(4096);
        let actual_len = pages * 4096;
        let backing = vec![AlignedPage([0u8; 4096]); pages].into_boxed_slice();
        let base = backing.as_ptr() as usize;
        let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
        self.regions.lock().unwrap().insert(id, backing);
        Ok(HostRegion {
            id,
            base,
            len: actual_len,
        })
    }

    fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
        self.alloc_region(len)
    }

    fn map_readonly_private(
        &self,
        _source_id: u64,
        _offset: u64,
        _len: usize,
    ) -> Result<HostRegion, HostError> {
        Err(HostError::Unsupported)
    }

    fn release_region(&self, region: RegionId) -> Result<(), HostError> {
        self.regions
            .lock()
            .unwrap()
            .remove(&region)
            .ok_or(HostError::NotFound)?;
        Ok(())
    }

    fn discard_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
    ) -> Result<(), HostError> {
        Ok(())
    }

    fn dirty_pages(
        &self,
        _region: RegionId,
        _page_offset: usize,
        _page_count: usize,
        _bitmap_out: &mut [u64],
    ) -> Result<usize, HostError> {
        Err(HostError::Unsupported)
    }

    fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37).wrapping_add(13);
        }
        Ok(())
    }

    fn monotonic_nanos(&self) -> u64 {
        self.start.elapsed().as_nanos() as u64
    }

    fn boottime_nanos(&self) -> u64 {
        self.monotonic_nanos()
    }

    fn realtime_nanos(&self) -> u64 {
        1_750_000_000_000_000_000u64.saturating_add(self.monotonic_nanos())
    }

    fn write_console(&self, _bytes: &[u8]) {}
}

struct Sandbox {
    vfs: Arc<Vfs>,
    net: Arc<NetSubsystem>,
    fds: Arc<FdTable>,
}

impl Sandbox {
    fn new(n: usize) -> Self {
        let vfs = Vfs::new(QuiescenceDomain::new()).unwrap();
        let net = NetSubsystem::new_default(JobId::new(1, 1));
        net.register_with_vfs(&vfs);
        Self {
            vfs,
            net,
            fds: FdTable::new(n as u32 + 4),
        }
    }

    fn socket(&self, t: &RegisteredThread) -> u32 {
        self.net
            .socket(&self.vfs, t, &self.fds, AF_UNIX.into(), SOCK_DGRAM, 0)
            .unwrap()
    }

    fn pair(&self, t: &RegisteredThread) -> (u32, u32) {
        self.net
            .socketpair(&self.vfs, t, &self.fds, AF_UNIX.into(), SOCK_DGRAM, 0)
            .unwrap()
    }

    fn send(
        &self,
        t: &RegisteredThread,
        fd: u32,
        dest: Option<&LinuxSockAddr>,
        data: &[u8],
        control: &SendMsgControl,
    ) {
        let sent = self
            .net
            .sendmsg(
                &self.vfs,
                t,
                &self.fds,
                fd,
                data,
                dest,
                control,
                MsgFlags::EMPTY,
                PeerCredentials::default(),
            )
            .unwrap();
        assert_eq!(sent, data.len());
    }

    fn send_rights(
        &self,
        t: &RegisteredThread,
        fd: u32,
        dest: Option<&LinuxSockAddr>,
        rights: &[u32],
    ) {
        let control = SendMsgControl {
            rights_fds: rights.iter().map(|&r| r as i32).collect(),
            ..Default::default()
        };
        self.send(t, fd, dest, b"x", &control);
    }

    fn close(&self, t: &RegisteredThread, fd: u32) {
        self.vfs.close(t, &self.fds, fd).unwrap();
    }

    fn bound_socket(&self, t: &RegisteredThread, name: &LinuxSockAddr, self_send: bool) -> u32 {
        let fd = self.socket(t);
        self.net.bind(&self.vfs, t, &self.fds, fd, name).unwrap();
        if self_send {
            self.send_rights(t, fd, Some(name), &[fd]);
        }
        fd
    }

    fn round_trip(&self, t: &RegisteredThread, (a, b): (u32, u32)) {
        let mut buf = [0x5a; 64];
        let control = SendMsgControl::default();
        for (from, to) in [(a, b), (b, a)] {
            self.send(t, from, None, &buf, &control);
            let msg = self
                .net
                .recvmsg(&self.vfs, t, &self.fds, to, &mut buf, MsgFlags::EMPTY, 0)
                .unwrap();
            assert_eq!(msg.bytes, buf.len());
        }
    }
}

fn counters(c: UnixGcCounters) -> String {
    format!(
        "{}/{}/{}",
        c.collections_run, c.endpoints_collected, c.drain_pass_limit_hits
    )
}

fn check_counts(before: UnixGcCounters, after: UnixGcCounters, scans: u64, collected: u64) {
    assert_eq!(after.collections_run - before.collections_run, scans);
    assert_eq!(
        after.endpoints_collected - before.endpoints_collected,
        collected
    );
    assert_eq!(after.drain_pass_limit_hits, before.drain_pass_limit_hits);
}

fn explicit_scans(sb: &Sandbox, t: &RegisteredThread, n: usize, rescued: usize, repeats: u64) {
    let live = n + usize::from(rescued > 0); // The reachable rights share one open receiver.
    let case = if rescued == 0 { "empty" } else { "rescue" };
    let before = sb.net.unix_gc_counters();
    let mut elapsed = Duration::ZERO;
    for _ in 0..repeats {
        let start = Instant::now();
        let stats = sb.net.collect_unix_garbage(t);
        elapsed += start.elapsed();
        assert_eq!(
            (
                stats.scanned,
                stats.candidates,
                stats.rescued,
                stats.collected
            ),
            (live, rescued, rescued, 0)
        );
    }
    let after = sb.net.unix_gc_counters();
    check_counts(before, after, repeats, 0);
    let ns = elapsed.as_nanos() as f64 / repeats as f64;
    println!(
        "scan {n} {case} {live} {repeats} {ns:.0} {:.2} 0 {} {}",
        ns / live as f64,
        counters(before),
        counters(after)
    );
}

fn cycle_scans(sb: &Sandbox, t: &RegisteredThread, n: usize, repeats: u64) {
    let before = sb.net.unix_gc_counters();
    let mut elapsed = Duration::ZERO;
    for _ in 0..repeats {
        let (a, b) = sb.pair(t);
        sb.send_rights(t, a, None, &[a]);
        sb.send_rights(t, b, None, &[b]);
        let pre_first = sb.net.unix_gc_counters();
        sb.close(t, a); // Scans while b is still rooted. Only the last close is timed.
        let pre_close = sb.net.unix_gc_counters();
        check_counts(pre_first, pre_close, 1, 0);
        let start = Instant::now();
        sb.close(t, b);
        elapsed += start.elapsed();
        check_counts(pre_close, sb.net.unix_gc_counters(), 1, 2);
    }
    let after = sb.net.unix_gc_counters();
    let setup_scans = after.collections_run - before.collections_run - repeats;
    check_counts(before, after, repeats + setup_scans, 2 * repeats);
    let live = n + 2;
    let ns = elapsed.as_nanos() as f64 / repeats as f64;
    println!(
        "scan {n} cycle {live} {repeats} {ns:.0} {:.2} {setup_scans} {} {}",
        ns / live as f64,
        counters(before),
        counters(after)
    );
}

fn guest_loop(
    sb: &Sandbox,
    t: &mut RegisteredThread,
    n: usize,
    self_send: bool,
    duration: Duration,
) {
    let name = LinuxSockAddr::Unix(UnixAddr::Abstract(b"churn".to_vec()));
    let before = sb.net.unix_gc_counters();
    let start = Instant::now();
    let mut closes = Duration::ZERO;
    let mut iters = 0;
    while start.elapsed() < duration {
        let fd = sb.bound_socket(t, &name, self_send);
        let close_start = Instant::now();
        sb.close(t, fd);
        closes += close_start.elapsed();
        iters += 1;
        t.quiesce();
    }
    let elapsed = start.elapsed();
    let after = sb.net.unix_gc_counters();
    assert!(iters > 0, "the loop did no iteration");
    let scans = u64::from(self_send) * iters;
    check_counts(before, after, scans, scans);
    let case = if self_send { "self" } else { "plain" };
    println!(
        "loop {n} {case} {iters} {:.0} {:.0} {:.2} {:.2} {} {}",
        elapsed.as_nanos() as f64 / iters as f64,
        closes.as_nanos() as f64 / iters as f64,
        (after.collections_run - before.collections_run) as f64 / iters as f64,
        (after.endpoints_collected - before.endpoints_collected) as f64 / iters as f64,
        counters(before),
        counters(after)
    );
}

fn round_trips(
    sb: &Sandbox,
    t: &mut RegisteredThread,
    n: usize,
    background: Option<bool>,
    duration: Duration,
) {
    let pair = sb.pair(t);
    sb.round_trip(t, pair);
    let before = sb.net.unix_gc_counters();
    let mut samples = Vec::new();
    let barrier = Barrier::new(2);
    let (elapsed, iters) = thread::scope(|scope| {
        let ready = &barrier;
        let (stop, running) = mpsc::channel::<()>();
        let worker = background.map(|self_send| {
            scope.spawn(move || {
                let mut t = sb.vfs.quiescence().register();
                let name = LinuxSockAddr::Unix(UnixAddr::Abstract(b"churn".to_vec()));
                let mut iters = 0u64;
                ready.wait();
                while running.try_recv() == Err(mpsc::TryRecvError::Empty) {
                    let fd = sb.bound_socket(&t, &name, self_send);
                    sb.close(&t, fd);
                    iters += 1;
                    t.quiesce();
                }
                iters
            })
        });
        if worker.is_some() {
            ready.wait();
        }
        let start = Instant::now();
        while start.elapsed() < duration || samples.len() < 2000 {
            let tick = Instant::now();
            sb.round_trip(t, pair);
            samples.push(tick.elapsed().as_nanos() as u64);
            t.quiesce();
        }
        let elapsed = start.elapsed();
        drop(stop);
        (elapsed, worker.map_or(0, |w| w.join().unwrap()))
    });
    let after = sb.net.unix_gc_counters();
    assert!(
        background.is_none() || iters > 0,
        "the other task did no iteration"
    );
    let scans = if background == Some(true) { iters } else { 0 };
    check_counts(before, after, scans, scans);
    samples.sort_unstable();
    let count = samples.len();
    let percentile = |per_mille: usize| samples[(count * per_mille).div_ceil(1000) - 1];
    let case = match background {
        None => "alone",
        Some(true) => "self",
        Some(false) => "plain",
    };
    println!(
        "rtt {n} {case} {count} {iters} {} {} {} {} {:.0} {} {}",
        percentile(500),
        percentile(990),
        percentile(999),
        samples[count - 1],
        count as f64 / elapsed.as_secs_f64(),
        counters(before),
        counters(after)
    );
    sb.close(t, pair.0);
    sb.close(t, pair.1);
}

fn positive_env(key: &str, default: u64) -> u64 {
    let value =
        std::env::var(key).map_or(default, |s| s.parse().expect("expected a positive integer"));
    assert!(value > 0, "{key} must be positive");
    value
}

fn main() {
    init_host(Box::leak(Box::new(BenchHost::new()))).unwrap();
    let repeats = positive_env("UNIX_GC_SCANS", 32);
    let loop_secs = positive_env("UNIX_GC_LOOP_SECS", 4);
    let rtt_secs = positive_env("UNIX_GC_RTT_SECS", 9);
    println!(
        "scans={repeats} loop_s={loop_secs} rtt_s={rtt_secs} counters=runs/collected/drain_limit_hits"
    );
    println!("scan N case live timed_scans ns/scan ns/live setup_scans before after");
    println!("loop N case iterations ns/iter ns/close runs/iter collected/iter before after");
    println!(
        "rtt N case trips background_iters p50_ns p99_ns p99.9_ns max_ns trips/s before after"
    );
    for n in [1000, 10_000, 100_000] {
        let sb = Sandbox::new(n);
        let mut t = sb.vfs.quiescence().register();
        let fds: Vec<_> = (0..n).map(|_| sb.socket(&t)).collect();
        explicit_scans(&sb, &t, n, 0, repeats);
        cycle_scans(&sb, &t, n, repeats);
        for self_send in [true, false] {
            guest_loop(&sb, &mut t, n, self_send, Duration::from_secs(loop_secs));
        }
        for background in [None, Some(true), Some(false)] {
            round_trips(&sb, &mut t, n, background, Duration::from_secs(rtt_secs));
        }

        let name = LinuxSockAddr::Unix(UnixAddr::Abstract(b"receiver".to_vec()));
        let receiver = sb.bound_socket(&t, &name, false);
        let reachable = &fds[..1000];
        for chunk in reachable.chunks(SCM_MAX_FD) {
            sb.send_rights(&t, receiver, Some(&name), chunk);
            for &fd in chunk {
                sb.close(&t, fd);
            }
        }
        explicit_scans(&sb, &t, n, reachable.len(), repeats);
        sb.close(&t, receiver);
        for &fd in &fds[reachable.len()..] {
            sb.close(&t, fd);
        }
    }
}
