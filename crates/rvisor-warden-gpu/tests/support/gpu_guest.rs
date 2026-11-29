// Static musl x86-64 guest for `gpu_chardev` and `bench_gpu_chardev`, built on demand
// with `rustc`. `argv[1]` is `nvidia`, `dxg`, `bench`, `pollwait`, `brokerdeath`, or
// `pollbench`; nonzero exit codes pinpoint the failing step.
#![no_main]

use std::ffi::{c_int, c_void};

const O_RDWR: c_int = 2;
const ENOENT: c_int = 2;
const EPERM: c_int = 1;
const ENXIO: c_int = 6;
const EINVAL: c_int = 22;
const ENODEV: c_int = 19;
const EOPNOTSUPP: c_int = 95;
const EPOLL_CTL_ADD: c_int = 1;
const POLLIN: i16 = 1;
const POLLERR: i16 = 8;
const EPOLLIN: u32 = 1;
const PROT_RW: c_int = 3;
const MAP_PRIVATE: c_int = 0x02;
const MAP_FIXED: c_int = 0x10;
const MAP_ANONYMOUS: c_int = 0x20;
const CLOCK_MONOTONIC: c_int = 1;

const fn iowr(ty: u32, nr: u32, size: u32) -> u32 {
    (3 << 30) | (size << 16) | (ty << 8) | nr
}

const NV_MAGIC: u32 = 0x46;
const NV_MAX_DEVICES: usize = 32;
const NV_CARD_INFO_ENTRY: usize = 32;
const NV_ESC_CARD_INFO: u32 = iowr(NV_MAGIC, 0xC8, (NV_MAX_DEVICES * NV_CARD_INFO_ENTRY) as u32);
const NV_ESC_CARD_INFO_SHORT: u32 = iowr(NV_MAGIC, 0xC8, 512);
const NV_ESC_UNKNOWN: u32 = iowr(NV_MAGIC, 0xEE, 16);
const NV_ESC_ATTACH_GPUS_TO_FD: u32 = iowr(NV_MAGIC, 0xD4, 16);
// Passthrough escape the poll tests use as the "dequeue the event" step (drains a socket device).
const NV_ESC_CHECK_VERSION_STR: u32 = iowr(NV_MAGIC, 0xD2, 72);
const VIRTUAL_GPU_ID: u32 = 0x0001_0000;

// Must match `gpu_chardev.rs`.
const HOST_GPU_IDS: [u32; 2] = [0x0000_0A00, 0x0000_0B00];
const ASSIGNED_PCI_DEVICE_ID: u16 = 0x2B85;
const TOCTOU_ADDR: usize = 0x2000_0000;

const LX_DXENUMADAPTERS3: u32 = 0xC018_473E;
const LX_DXQUERYADAPTERINFO: u32 = 0xC018_4709;
const LX_DXCREATEALLOCATION: u32 = 0xC048_4706;
const KMTQAITYPE_ADAPTERTYPE: u32 = 15;
const ENUM_FILTER_ALL: u64 = 0b11;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

#[repr(C, packed)]
struct EpollEvent {
    events: u32,
    data: u64,
}

/// `epoll_ctl(EPOLL_CTL_ADD, fd)` result in a fresh epoll instance.
fn epoll_add(fd: c_int) -> c_int {
    let epfd = unsafe { epoll_create1(0) };
    let mut ev = EpollEvent { events: EPOLLIN, data: 0 };
    let ret = if epfd < 0 { -2 } else { unsafe { epoll_ctl(epfd, EPOLL_CTL_ADD, fd, &mut ev) } };
    unsafe { close(epfd) };
    ret
}

#[repr(C)]
struct Timespec {
    sec: i64,
    nsec: i64,
}

#[repr(C)]
#[derive(Default)]
struct EnumAdapters3 {
    filter: u64,
    adapter_count: u32,
    reserved: u32,
    adapters: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct AdapterInfo {
    handle: u32,
    luid_low: u32,
    luid_high: u32,
    num_sources: u32,
    present_move_regions_preferred: u32,
}

#[repr(C)]
struct QueryAdapterInfo {
    adapter: u32,
    info_type: u32,
    private_data: u64,
    private_data_size: u32,
    pad: u32,
}

unsafe extern "C" {
    fn open(path: *const i8, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn ioctl(fd: c_int, req: c_int, ...) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, n: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, n: usize) -> isize;
    fn poll(fds: *mut PollFd, n: u64, timeout: c_int) -> c_int;
    fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64)
    -> *mut c_void;
    fn clock_gettime(clk: c_int, ts: *mut Timespec) -> c_int;
    fn getppid() -> c_int;
    fn epoll_create1(flags: c_int) -> c_int;
    fn epoll_ctl(epfd: c_int, op: c_int, fd: c_int, event: *mut EpollEvent) -> c_int;
    fn epoll_wait(epfd: c_int, events: *mut EpollEvent, max: c_int, timeout: c_int) -> c_int;
    fn __errno_location() -> *mut c_int;
}

fn errno() -> c_int {
    unsafe { *__errno_location() }
}

fn open_dev(path: &[u8]) -> c_int {
    unsafe { open(path.as_ptr().cast(), O_RDWR) }
}

fn ioctl_ptr<T>(fd: c_int, req: u32, arg: *mut T) -> c_int {
    unsafe { ioctl(fd, req as c_int, arg) }
}

/// `Ok(())` when the call failed with `want`.
fn expect_errno(ret: c_int, want: c_int) -> Result<(), ()> {
    if ret == -1 && errno() == want { Ok(()) } else { Err(()) }
}

fn say(msg: &str) {
    let bytes = msg.as_bytes();
    unsafe { write(1, bytes.as_ptr().cast(), bytes.len()) };
}

fn u32_at(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn nvidia_steps() -> Result<(), c_int> {
    let ctl = open_dev(b"/dev/nvidiactl\0");
    if ctl < 0 {
        return Err(10);
    }

    // Only the one assigned GPU is visible, renumbered to minor 0 / virtual GPU ID.
    let mut cards = [0xABu8; NV_MAX_DEVICES * NV_CARD_INFO_ENTRY];
    if ioctl_ptr(ctl, NV_ESC_CARD_INFO, cards.as_mut_ptr()) != 0 {
        return Err(11);
    }
    let pci_device_id = u16::from_le_bytes([cards[14], cards[15]]);
    if u32_at(&cards, 0) != 1
        || u32_at(&cards, 16) != VIRTUAL_GPU_ID
        || u32_at(&cards, 20) != 0
        || pci_device_id != ASSIGNED_PCI_DEVICE_ID
    {
        return Err(12);
    }
    if cards[NV_CARD_INFO_ENTRY..].iter().any(|&b| b != 0) {
        return Err(13);
    }
    if cards
        .chunks_exact(4)
        .any(|w| HOST_GPU_IDS.contains(&u32::from_le_bytes(w.try_into().unwrap())))
    {
        return Err(14);
    }

    // Fail closed: short `_IOC_SIZE` and unknown escapes are EINVAL with no copy-out.
    let mut short = [0xCDu8; 512];
    expect_errno(ioctl_ptr(ctl, NV_ESC_CARD_INFO_SHORT, short.as_mut_ptr()), EINVAL)
        .map_err(|()| 15)?;
    if short.iter().any(|&b| b != 0xCD) {
        return Err(16);
    }
    let mut junk = [0x5Au8; 16];
    expect_errno(ioctl_ptr(ctl, NV_ESC_UNKNOWN, junk.as_mut_ptr()), EINVAL).map_err(|()| 17)?;
    if junk.iter().any(|&b| b != 0x5A) {
        return Err(18);
    }

    let gpu0 = open_dev(b"/dev/nvidia0\0");
    if gpu0 < 0 {
        return Err(20);
    }
    expect_errno(open_dev(b"/dev/nvidia1\0"), ENOENT).map_err(|()| 21)?;
    let uvm = open_dev(b"/dev/nvidia-uvm\0");
    if uvm < 0 {
        return Err(22);
    }

    let mut fds = [
        PollFd { fd: ctl, events: POLLIN, revents: -1 },
        PollFd { fd: gpu0, events: POLLIN, revents: -1 },
    ];
    if unsafe { poll(fds.as_mut_ptr(), 2, 0) } != 0 || fds.iter().any(|p| p.revents != 0) {
        return Err(23);
    }
    let mut byte = [0u8; 1];
    if unsafe { read(ctl, byte.as_mut_ptr().cast(), 1) } != -1 || errno() != EINVAL {
        return Err(24);
    }
    // Device mmap is not wired yet (roadmap step 3): the kernel refuses with ENODEV.
    let mapped = unsafe { mmap(std::ptr::null_mut(), 4096, PROT_RW, MAP_PRIVATE, gpu0, 0) };
    expect_errno(mapped as isize as c_int, ENODEV).map_err(|()| 25)?;
    if epoll_add(ctl) != 0 {
        return Err(26);
    }

    // TOCTOU: the host flips this page between the virtual GPU ID and an unassigned
    // host GPU ID while these ioctls run; each call must be accepted or rejected whole.
    let page = unsafe {
        mmap(
            TOCTOU_ADDR as *mut c_void,
            4096,
            PROT_RW,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
            -1,
            0,
        )
    };
    if page as usize != TOCTOU_ADDR {
        return Err(30);
    }
    let ids = page.cast::<u32>();
    for i in 0..4 {
        unsafe { ids.add(i).write_volatile(VIRTUAL_GPU_ID) };
    }
    say("IDS READY\n");
    let (mut accepted, mut rejected) = (0u32, 0u32);
    for _ in 0..20_000 {
        if accepted >= 20 && rejected >= 20 {
            break;
        }
        match ioctl_ptr(ctl, NV_ESC_ATTACH_GPUS_TO_FD, ids) {
            0 => accepted += 1,
            -1 if errno() == ENXIO => rejected += 1,
            _ => return Err(31),
        }
    }
    say(&format!("TOCTOU accepted={accepted} rejected={rejected}\n"));

    for fd in [uvm, gpu0, ctl] {
        if unsafe { close(fd) } != 0 {
            return Err(32);
        }
    }
    Ok(())
}

fn dxg_enum_first(dxg: c_int) -> Result<AdapterInfo, c_int> {
    let mut count = EnumAdapters3 { filter: ENUM_FILTER_ALL, ..Default::default() };
    if ioctl_ptr(dxg, LX_DXENUMADAPTERS3, &mut count) != 0 || count.adapter_count != 1 {
        return Err(41);
    }
    let mut adapters = [AdapterInfo::default(); 4];
    let guest_ptr = adapters.as_mut_ptr() as u64;
    let mut req = EnumAdapters3 {
        filter: ENUM_FILTER_ALL,
        adapter_count: adapters.len() as u32,
        reserved: 0,
        adapters: guest_ptr,
    };
    if ioctl_ptr(dxg, LX_DXENUMADAPTERS3, &mut req) != 0
        || req.adapter_count != 1
        || req.adapters != guest_ptr
        || adapters[0].handle == 0
    {
        return Err(42);
    }
    Ok(adapters[0])
}

fn query_adapter_type(dxg: c_int, handle: u32, out: &mut u32) -> c_int {
    let mut q = QueryAdapterInfo {
        adapter: handle,
        info_type: KMTQAITYPE_ADAPTERTYPE,
        private_data: (out as *mut u32) as u64,
        private_data_size: 4,
        pad: 0,
    };
    let ret = ioctl_ptr(dxg, LX_DXQUERYADAPTERINFO, &mut q);
    if ret == 0 && q.private_data != (out as *mut u32) as u64 {
        return -2;
    }
    ret
}

fn dxg_steps() -> Result<(), c_int> {
    let dxg = open_dev(b"/dev/dxg\0");
    if dxg < 0 {
        return Err(40);
    }
    let adapter = dxg_enum_first(dxg)?;
    let mut adapter_type = 0u32;
    if query_adapter_type(dxg, adapter.handle, &mut adapter_type) != 0 || adapter_type == 0 {
        return Err(43);
    }
    let mut forged = 0u32;
    expect_errno(query_adapter_type(dxg, adapter.handle ^ 0x4000, &mut forged), EINVAL)
        .map_err(|()| 44)?;
    let mut alloc = [0u8; 0x48];
    expect_errno(ioctl_ptr(dxg, LX_DXCREATEALLOCATION, alloc.as_mut_ptr()), EOPNOTSUPP)
        .map_err(|()| 45)?;
    expect_errno(epoll_add(dxg), EPERM).map_err(|()| 47)?;
    say(&format!(
        "DXG luid={:08x}:{:08x} type={adapter_type:#x}\n",
        adapter.luid_high, adapter.luid_low
    ));
    if unsafe { close(dxg) } != 0 {
        return Err(46);
    }
    Ok(())
}

fn now_ns() -> u64 {
    let mut ts = Timespec { sec: 0, nsec: 0 };
    unsafe { clock_gettime(CLOCK_MONOTONIC, &mut ts) };
    ts.sec as u64 * 1_000_000_000 + ts.nsec as u64
}

/// Prints `RESULT <op> <round> <p50> <p95> <p99> <mean> <batch_mean>` (ns).
fn measure(op: &str, round: usize, iters: usize, mut f: impl FnMut() -> bool) -> Result<(), c_int> {
    for _ in 0..iters / 10 {
        if !f() {
            return Err(51);
        }
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = now_ns();
        let ok = f();
        samples.push(now_ns() - t0);
        if !ok {
            return Err(52);
        }
    }
    let t0 = now_ns();
    for _ in 0..iters {
        f();
    }
    let batch_mean = (now_ns() - t0) / iters as u64;
    samples.sort_unstable();
    let pct = |p: usize| samples[(iters * p / 100).min(iters - 1)];
    let mean = samples.iter().sum::<u64>() / iters as u64;
    say(&format!(
        "RESULT {op} {round} {} {} {} {mean} {batch_mean}\n",
        pct(50),
        pct(95),
        pct(99)
    ));
    Ok(())
}

fn bench_steps(iters: usize, rounds: usize) -> Result<(), c_int> {
    let dxg = open_dev(b"/dev/dxg\0");
    if dxg < 0 {
        return Err(50);
    }
    let adapter = dxg_enum_first(dxg)?;
    let mut adapter_type = 0u32;
    for round in 1..=rounds {
        measure("getppid", round, iters, || unsafe { getppid() } >= 0)?;
        measure("LX_DXQUERYADAPTERINFO", round, iters, || {
            query_adapter_type(dxg, adapter.handle, &mut adapter_type) == 0
        })?;
    }
    unsafe { close(dxg) };
    Ok(())
}

/// A blocking wait must have slept at least this long (the host raises after 200 ms).
const MIN_BLOCK_NS: u64 = 50_000_000;
const EARLY_SLEEP_MS: c_int = 300;
const CTL_DATA: u64 = 0xC71;
const GPU_DATA: u64 = 0x6D0;

/// `poll` with no descriptors (musl's `nanosleep` needs `clock_nanosleep`, which rvisor lacks).
fn sleep_ms(ms: c_int) {
    unsafe { poll(std::ptr::null_mut(), 0, ms) };
}

/// Dequeue the event, as libcuda does after a wakeup (a no-op on the mock driver).
fn ack(fd: c_int) {
    let mut buf = [0u8; 72];
    ioctl_ptr(fd, NV_ESC_CHECK_VERSION_STR, buf.as_mut_ptr());
}

fn poll2(ctl: c_int, gpu0: c_int, timeout: c_int) -> (c_int, i16, i16) {
    let mut fds = [
        PollFd { fd: ctl, events: POLLIN, revents: -1 },
        PollFd { fd: gpu0, events: POLLIN, revents: -1 },
    ];
    let n = unsafe { poll(fds.as_mut_ptr(), 2, timeout) };
    (n, fds[0].revents, fds[1].revents)
}

fn epoll_wait_max(epfd: c_int, max: c_int, timeout: c_int) -> (c_int, u32, u64) {
    let mut evs = [EpollEvent { events: 0, data: 0 }, EpollEvent { events: 0, data: 0 }];
    let n = unsafe { epoll_wait(epfd, evs.as_mut_ptr(), max, timeout) };
    (n, evs[0].events, evs[0].data)
}

fn epoll_wait_one(epfd: c_int, timeout: c_int) -> (c_int, u32, u64) {
    epoll_wait_max(epfd, 2, timeout)
}

/// The host raises one `POLLIN` on `nvidiactl` after each marker: 200 ms after the
/// `BLOCK` ones (the guest is asleep in the wait), right away after the `EARLY` ones
/// (the guest only starts waiting 300 ms later). Each event is seen exactly once, on
/// `nvidiactl` only. After `EPOLL BOTH` the host raises one event on each file and two
/// `maxevents = 1` waits must return both (polling consumes readiness, so a wait may only
/// poll what it can return). The guest exits with both descriptors still in an epoll set.
fn pollwait_steps() -> Result<(), c_int> {
    let ctl = open_dev(b"/dev/nvidiactl\0");
    let gpu0 = open_dev(b"/dev/nvidia0\0");
    if ctl < 0 || gpu0 < 0 {
        return Err(60);
    }
    if poll2(ctl, gpu0, 0) != (0, 0, 0) {
        return Err(61);
    }

    say("POLL BLOCK\n");
    let t0 = now_ns();
    if poll2(ctl, gpu0, -1) != (1, POLLIN, 0) {
        return Err(62);
    }
    if now_ns() - t0 < MIN_BLOCK_NS {
        return Err(63);
    }
    ack(ctl);
    if poll2(ctl, gpu0, 0) != (0, 0, 0) {
        return Err(64);
    }

    say("POLL EARLY\n");
    sleep_ms(EARLY_SLEEP_MS);
    if poll2(ctl, gpu0, -1) != (1, POLLIN, 0) {
        return Err(65);
    }
    ack(ctl);
    if poll2(ctl, gpu0, 0) != (0, 0, 0) {
        return Err(66);
    }

    let epfd = unsafe { epoll_create1(0) };
    let mut ev_ctl = EpollEvent { events: EPOLLIN, data: CTL_DATA };
    let mut ev_gpu = EpollEvent { events: EPOLLIN, data: GPU_DATA };
    if epfd < 0
        || unsafe { epoll_ctl(epfd, EPOLL_CTL_ADD, ctl, &mut ev_ctl) } != 0
        || unsafe { epoll_ctl(epfd, EPOLL_CTL_ADD, gpu0, &mut ev_gpu) } != 0
    {
        return Err(67);
    }
    if epoll_wait_one(epfd, 0).0 != 0 {
        return Err(68);
    }

    say("EPOLL BLOCK\n");
    let t0 = now_ns();
    if epoll_wait_one(epfd, -1) != (1, EPOLLIN, CTL_DATA) {
        return Err(69);
    }
    if now_ns() - t0 < MIN_BLOCK_NS {
        return Err(70);
    }
    ack(ctl);
    if epoll_wait_one(epfd, 0).0 != 0 {
        return Err(71);
    }

    say("EPOLL EARLY\n");
    sleep_ms(EARLY_SLEEP_MS);
    if epoll_wait_one(epfd, -1) != (1, EPOLLIN, CTL_DATA) {
        return Err(72);
    }
    ack(ctl);
    if epoll_wait_one(epfd, 0).0 != 0 {
        return Err(73);
    }

    say("EPOLL BOTH\n");
    sleep_ms(EARLY_SLEEP_MS);
    let (n1, _, d1) = epoll_wait_max(epfd, 1, 0);
    let (n2, _, d2) = epoll_wait_max(epfd, 1, 1000);
    if n1 != 1 || n2 != 1 || d1.min(d2) != GPU_DATA || d1.max(d2) != CTL_DATA {
        say(&format!("BOTH n1={n1} d1={d1:#x} n2={n2} d2={d2:#x}\n"));
        return Err(74);
    }
    ack(ctl);
    ack(gpu0);
    if epoll_wait_one(epfd, 0).0 != 0 {
        return Err(75);
    }
    Ok(())
}

/// Blocks in `poll(-1)` until the host kills the broker; the wakeup must report `POLLERR`.
fn brokerdeath_steps() -> Result<(), c_int> {
    let ctl = open_dev(b"/dev/nvidiactl\0");
    if ctl < 0 {
        return Err(80);
    }
    say("DEATH BLOCK\n");
    let mut fds = [PollFd { fd: ctl, events: POLLIN, revents: 0 }];
    if unsafe { poll(fds.as_mut_ptr(), 1, -1) } != 1 || fds[0].revents & POLLERR == 0 {
        return Err(81);
    }
    Ok(())
}

/// Per wakeup, prints `WOKE <monotonic ns>` right after `poll(-1)` returns, then acks.
fn pollbench_steps(iters: usize) -> Result<(), c_int> {
    let ctl = open_dev(b"/dev/nvidiactl\0");
    if ctl < 0 {
        return Err(90);
    }
    say("BENCH READY\n");
    for _ in 0..iters {
        let mut fds = [PollFd { fd: ctl, events: POLLIN, revents: 0 }];
        if unsafe { poll(fds.as_mut_ptr(), 1, -1) } != 1 || fds[0].revents != POLLIN {
            return Err(91);
        }
        let woke = now_ns();
        ack(ctl);
        say(&format!("WOKE {woke}\n"));
    }
    Ok(())
}

#[unsafe(no_mangle)]
pub extern "C" fn main(argc: c_int, argv: *const *const i8) -> c_int {
    let arg = |i: usize| -> &[u8] {
        if i >= argc as usize {
            return b"";
        }
        unsafe { std::ffi::CStr::from_ptr(*argv.add(i)) }.to_bytes()
    };
    let parse = |i: usize, default: usize| {
        std::str::from_utf8(arg(i)).ok().and_then(|s| s.parse().ok()).unwrap_or(default)
    };
    let result = match arg(1) {
        b"nvidia" => nvidia_steps(),
        b"dxg" => dxg_steps(),
        b"bench" => bench_steps(parse(2, 2000), parse(3, 3)),
        b"pollwait" => pollwait_steps(),
        b"brokerdeath" => brokerdeath_steps(),
        b"pollbench" => pollbench_steps(parse(2, 300)),
        _ => Err(2),
    };
    match result {
        Ok(()) => {
            say("RVISOR_GPU_CHARDEV_GUEST_PASS\n");
            0
        }
        Err(code) => code,
    }
}
