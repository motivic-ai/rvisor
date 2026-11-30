// Static musl x86-64 guest for `gpu_chardev` and `bench_gpu_chardev`, built on demand
// with `rustc`. `argv[1]` is `nvidia`, `fds`, `mmap`, `dxg`, `bench`, `pollwait`,
// `brokerdeath`, or `pollbench`; nonzero exit codes pinpoint the failing step.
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

// `fds` mode: the driver's own layouts (never instantiated, only measured), for ioctls
// whose parameter block names other descriptors. Must match `gpu_chardev.rs`.
use std::mem::offset_of;

#[allow(dead_code)]
#[repr(C)]
struct NvPciInfo {
    domain: u32,
    bus: u8,
    slot: u8,
    function: u8,
    vendor_id: u16,
    device_id: u16,
}

#[allow(dead_code)]
#[repr(C)]
struct NvCardInfo {
    valid: u8,
    pci_info: NvPciInfo,
    gpu_id: u32,
    interrupt_line: u16,
    reg_address: u64,
    reg_size: u64,
    fb_address: u64,
    fb_size: u64,
    minor_number: u32,
    dev_name: [u8; 10],
}

#[allow(dead_code)]
#[repr(C)]
struct NvAllocOsEvent {
    h_client: u32,
    h_device: u32,
    fd: u32,
    status: u32,
}

#[allow(dead_code)]
#[repr(C)]
struct Nvos33WithFd {
    h_client: u32,
    h_device: u32,
    h_memory: u32,
    offset: u64,
    length: u64,
    p_linear_address: u64,
    status: u32,
    flags: u32,
    fd: i32,
}

#[allow(dead_code)]
#[repr(C)]
struct UvmMmInitialize {
    uvm_fd: i32,
    rm_status: u32,
}

#[allow(dead_code)]
#[repr(C)]
struct UvmRegisterGpu {
    gpu_uuid: [u8; 16],
    numa_enabled: u8,
    numa_node_id: i32,
    rm_ctrl_fd: i32,
    h_client: u32,
    h_smc_part_ref: u32,
    rm_status: u32,
}

const O_CREAT: c_int = 0o100;
const O_PATH: c_int = 0o10000000;
const CARD_TABLE: usize = NV_MAX_DEVICES * size_of::<NvCardInfo>();
const NV_ESC_CARD_INFO_REAL: u32 = iowr(NV_MAGIC, 0xC8, CARD_TABLE as u32);
const NV_ESC_ATTACH_ONE_GPU: u32 = iowr(NV_MAGIC, 0xD4, 4);
const NV_ESC_REGISTER_FD: u32 = iowr(NV_MAGIC, 0xC9, 4);
const NV_ESC_ALLOC_OS_EVENT: u32 = iowr(NV_MAGIC, 0xCE, size_of::<NvAllocOsEvent>() as u32);
const NV_ESC_RM_MAP_MEMORY: u32 = iowr(NV_MAGIC, 0x4E, size_of::<Nvos33WithFd>() as u32);
const UVM_INITIALIZE: u32 = 0x3000_0001;
const UVM_REGISTER_GPU: u32 = 0x25;
const UVM_MM_INITIALIZE: u32 = 0x4B;
const VISIBLE_GPU_UUID: [u8; 16] = [0xBB; 16];
const DRIVER_STATUS: u32 = 0x77;
/// First id of the proxy's descriptor side table: an id, never a number in this task's table.
const PROXY_FD_ID_BASE: c_int = 100;

unsafe extern "C" {
    fn dup2(old: c_int, new: c_int) -> c_int;
}

fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

/// Prints `OUT <name> <hex>`: what an ioctl copied out, for the host's leak scan.
fn dump(name: &str, buf: &[u8]) {
    let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    say(&format!("OUT {name} {hex}\n"));
}

/// Issues `req` on `on` with `fd` at `fd_off` of `block`; `Ok` when it failed with `EINVAL`
/// and copied nothing out.
fn refused(on: c_int, req: u32, block: &[u8], fd_off: usize, fd: c_int) -> Result<(), ()> {
    let mut sent = block.to_vec();
    put_u32(&mut sent, fd_off, fd as u32);
    let mut buf = sent.clone();
    expect_errno(ioctl_ptr(on, req, buf.as_mut_ptr()), EINVAL)?;
    if buf == sent { Ok(()) } else { Err(()) }
}

fn fd_steps() -> Result<(), c_int> {
    let ctl_a = open_dev(b"/dev/nvidiactl\0");
    let ctl_b = open_dev(b"/dev/nvidiactl\0");
    let gpu = open_dev(b"/dev/nvidia0\0");
    let uvm = open_dev(b"/dev/nvidia-uvm\0");
    let uvm_mm = open_dev(b"/dev/nvidia-uvm\0");
    let null = open_dev(b"/dev/null\0");
    let file = unsafe { open(b"/scratch\0".as_ptr().cast(), O_RDWR | O_CREAT, 0o600) };
    let path = unsafe { open(b"/dev/nvidiactl\0".as_ptr().cast(), O_PATH) };
    if [ctl_a, ctl_b, gpu, uvm, uvm_mm, null, file, path].iter().any(|&fd| fd < 0) {
        return Err(60);
    }
    // The second control file lives on at a number unrelated to open order; its first
    // number stays closed.
    let ctl = unsafe { dup2(ctl_b, 40) };
    if ctl != 40 || unsafe { close(ctl_b) } != 0 {
        return Err(61);
    }
    let not_gpu_files =
        [file, path, null, 1, ctl_b, -1, 9999, PROXY_FD_ID_BASE, PROXY_FD_ID_BASE + 1];

    // Enumeration in the driver's layout: one card, renumbered, then attached by its id.
    let mut cards = [0xABu8; CARD_TABLE];
    if ioctl_ptr(ctl_a, NV_ESC_CARD_INFO_REAL, cards.as_mut_ptr()) != 0 {
        return Err(62);
    }
    let (first, rest) = cards.split_at(size_of::<NvCardInfo>());
    let device_id_off = offset_of!(NvCardInfo, pci_info) + offset_of!(NvPciInfo, device_id);
    let gpu_id = u32_at(first, offset_of!(NvCardInfo, gpu_id));
    if first[offset_of!(NvCardInfo, valid)] != 1
        || gpu_id != VIRTUAL_GPU_ID
        || u32_at(first, offset_of!(NvCardInfo, minor_number)) != 0
        || u16::from_le_bytes([first[device_id_off], first[device_id_off + 1]])
            != ASSIGNED_PCI_DEVICE_ID
        || rest.iter().any(|&b| b != 0)
    {
        return Err(63);
    }
    dump("card_info", first);
    let mut ids = [gpu_id];
    if ioctl_ptr(ctl_a, NV_ESC_ATTACH_ONE_GPU, ids.as_mut_ptr()) != 0 || ids[0] != gpu_id {
        return Err(64);
    }

    // NV_ESC_REGISTER_FD: `ctl_fd` must be a control file of this sandbox.
    let mut reg_fd = ctl.to_le_bytes();
    if ioctl_ptr(gpu, NV_ESC_REGISTER_FD, reg_fd.as_mut_ptr()) != 0 || reg_fd != ctl.to_le_bytes() {
        return Err(65);
    }
    for (i, bad) in not_gpu_files.into_iter().chain([uvm, gpu]).enumerate() {
        refused(gpu, NV_ESC_REGISTER_FD, &[0; 4], 0, bad).map_err(|()| 70 + i as c_int)?;
    }

    // NV_ESC_ALLOC_OS_EVENT and NV_ESC_RM_MAP_MEMORY: any frontend file.
    let mut event = [0u8; size_of::<NvAllocOsEvent>()];
    let event_fd = offset_of!(NvAllocOsEvent, fd);
    put_u32(&mut event, event_fd, ctl as u32);
    let sent = event;
    if ioctl_ptr(ctl_a, NV_ESC_ALLOC_OS_EVENT, event.as_mut_ptr()) != 0
        || u32_at(&event, event_fd) != ctl as u32
        || u32_at(&event, offset_of!(NvAllocOsEvent, status)) != DRIVER_STATUS
    {
        return Err(81);
    }
    dump("alloc_os_event", &event);
    for (i, bad) in not_gpu_files.into_iter().chain([uvm]).enumerate() {
        refused(ctl_a, NV_ESC_ALLOC_OS_EVENT, &sent, event_fd, bad)
            .map_err(|()| 100 + i as c_int)?;
    }
    let mut map = [0u8; size_of::<Nvos33WithFd>()];
    let map_fd = offset_of!(Nvos33WithFd, fd);
    put_u32(&mut map, map_fd, gpu as u32);
    let sent = map;
    if ioctl_ptr(ctl_a, NV_ESC_RM_MAP_MEMORY, map.as_mut_ptr()) != 0
        || u32_at(&map, map_fd) != gpu as u32
        || u32_at(&map, offset_of!(Nvos33WithFd, status)) != DRIVER_STATUS
    {
        return Err(82);
    }
    dump("rm_map_memory", &map);
    refused(ctl_a, NV_ESC_RM_MAP_MEMORY, &sent, map_fd, file).map_err(|()| 83)?;
    refused(ctl_a, NV_ESC_RM_MAP_MEMORY, &sent, map_fd, uvm).map_err(|()| 84)?;

    // UVM: `uvmFd` must be a UVM file, `rmCtrlFd` a frontend file.
    let mut init = [0u8; 16];
    if ioctl_ptr(uvm, UVM_INITIALIZE, init.as_mut_ptr()) != 0 || init != [0u8; 16] {
        return Err(85);
    }
    let mut mm = [0u8; size_of::<UvmMmInitialize>()];
    put_u32(&mut mm, 0, uvm as u32);
    let sent = mm;
    if ioctl_ptr(uvm_mm, UVM_MM_INITIALIZE, mm.as_mut_ptr()) != 0 || mm != sent {
        return Err(86);
    }
    dump("uvm_mm_initialize", &mm);
    for (i, bad) in not_gpu_files.into_iter().chain([ctl, gpu]).enumerate() {
        refused(uvm_mm, UVM_MM_INITIALIZE, &sent, 0, bad).map_err(|()| 120 + i as c_int)?;
    }
    let mut register = [0u8; size_of::<UvmRegisterGpu>()];
    let rm_ctrl_fd = offset_of!(UvmRegisterGpu, rm_ctrl_fd);
    register[..16].copy_from_slice(&VISIBLE_GPU_UUID);
    put_u32(&mut register, rm_ctrl_fd, ctl as u32);
    let sent = register;
    if ioctl_ptr(uvm, UVM_REGISTER_GPU, register.as_mut_ptr()) != 0 || register != sent {
        return Err(87);
    }
    dump("uvm_register_gpu", &register);
    // A negative `rmCtrlFd` means "no RM client" and is not a descriptor.
    for (i, bad) in not_gpu_files.into_iter().filter(|&fd| fd >= 0).chain([uvm]).enumerate() {
        refused(uvm, UVM_REGISTER_GPU, &sent, rm_ctrl_fd, bad).map_err(|()| 140 + i as c_int)?;
    }

    for fd in [file, path, null, ctl, ctl_a, gpu, uvm, uvm_mm] {
        if unsafe { close(fd) } != 0 {
            return Err(88);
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

// `mmap` mode: device mappings of NVIDIA files. Must match `gpu_mmap_and_pin.rs`.
#[allow(dead_code)]
#[repr(C)]
struct Nvos02 {
    h_root: u32,
    h_object_parent: u32,
    h_object_new: u32,
    h_class: u32,
    flags: u32,
    p_memory: u64,
    limit: u64,
    status: u32,
}

#[allow(dead_code)]
#[repr(C)]
struct Nvos02WithFd {
    params: Nvos02,
    fd: i32,
}

unsafe extern "C" {
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
    fn mprotect(addr: *mut c_void, len: usize, prot: c_int) -> c_int;
    fn dup(fd: c_int) -> c_int;
    fn pipe(fds: *mut c_int) -> c_int;
}

const NV_ESC_RM_ALLOC_MEMORY: u32 = iowr(NV_MAGIC, 0x27, size_of::<Nvos02WithFd>() as u32);
const NV01_MEMORY_SYSTEM: u32 = 0x3E;
const EACCES: c_int = 13;
const EFAULT: c_int = 14;
const PROT_READ: c_int = 1;
const PROT_EXEC: c_int = 4;
const MAP_SHARED: c_int = 0x01;
const PAGE: usize = 4096;
pub const MMAP_CLIENT: u32 = 0xC1D0_0001;
pub const MMAP_DEVICE: u32 = 0xC1D0_0002;
pub const SYS_VA: usize = 0x3000_0000;
pub const VID_VA: usize = 0x3100_0000;
pub const UVM_VA: usize = 0x3200_0000;
pub const DUP_VA: usize = 0x3300_0000;
pub const SYS_PAGES: usize = 2;
pub const VID_PAGES: usize = 3;
pub const UVM_PAGES: usize = 2;
/// Word the guest writes at the start of page `page` of the mapping at `va`.
pub const fn mmap_word(va: usize, page: usize) -> u64 {
    0x5EED_0000_0000_0000 | (va as u64) | page as u64
}

fn map_dev(addr: usize, len: usize, prot: c_int, flags: c_int, fd: c_int, off: usize) -> isize {
    unsafe { mmap(addr as *mut c_void, len, prot, flags, fd, off as i64) as isize }
}

/// `Ok` when an `mmap` of `fd` failed with `want`.
fn map_refused(len: usize, prot: c_int, flags: c_int, fd: c_int, off: usize, want: c_int) -> Result<(), ()> {
    let ret = map_dev(0, len, prot, flags, fd, off);
    if ret == -1 && errno() == want { Ok(()) } else { Err(()) }
}

fn write_words(va: usize, pages: usize) {
    for page in 0..pages {
        let p = (va + page * PAGE) as *mut u64;
        unsafe { p.write_volatile(mmap_word(va, page)) };
    }
}

fn words_match(va: usize, pages: impl IntoIterator<Item = usize>) -> bool {
    pages.into_iter().all(|page| {
        let p = (va + page * PAGE) as *const u64;
        (unsafe { p.read_volatile() }) == mmap_word(va, page)
    })
}

fn mmap_steps() -> Result<(), c_int> {
    let ctl = open_dev(b"/dev/nvidiactl\0");
    let sys = open_dev(b"/dev/nvidia0\0");
    let vid = open_dev(b"/dev/nvidia0\0");
    let other = open_dev(b"/dev/nvidia0\0");
    let uvm = open_dev(b"/dev/nvidia-uvm\0");
    if [ctl, sys, vid, other, uvm].iter().any(|&fd| fd < 0) {
        return Err(200);
    }
    let fixed = MAP_SHARED | MAP_FIXED;
    // No file may be mapped before an RM call gave it an mmap context.
    map_refused(PAGE, PROT_RW, MAP_SHARED, sys, 0, EINVAL).map_err(|()| 201)?;

    // System memory: NV_ESC_RM_ALLOC_MEMORY names `sys` as the mapping file.
    let mut alloc = [0u8; size_of::<Nvos02WithFd>()];
    put_u32(&mut alloc, offset_of!(Nvos02, h_root), MMAP_CLIENT);
    put_u32(&mut alloc, offset_of!(Nvos02, h_object_parent), MMAP_DEVICE);
    put_u32(&mut alloc, offset_of!(Nvos02, h_object_new), 0x51);
    put_u32(&mut alloc, offset_of!(Nvos02, h_class), NV01_MEMORY_SYSTEM);
    let limit = offset_of!(Nvos02, limit);
    alloc[limit..limit + 8].copy_from_slice(&((SYS_PAGES * PAGE - 1) as u64).to_le_bytes());
    put_u32(&mut alloc, offset_of!(Nvos02WithFd, fd), sys as u32);
    if ioctl_ptr(ctl, NV_ESC_RM_ALLOC_MEMORY, alloc.as_mut_ptr()) != 0
        || u32_at(&alloc, offset_of!(Nvos02, status)) != 0
    {
        return Err(202);
    }
    if map_dev(SYS_VA, SYS_PAGES * PAGE, PROT_RW, fixed, sys, 0) != SYS_VA as isize {
        return Err(203);
    }
    write_words(SYS_VA, SYS_PAGES);
    if !words_match(SYS_VA, 0..SYS_PAGES) {
        return Err(204);
    }
    // A duplicated descriptor is the same open file: same mmap context, same memory.
    let sys_dup = unsafe { dup(sys) };
    if map_dev(DUP_VA, SYS_PAGES * PAGE, PROT_RW, fixed, sys_dup, 0) != DUP_VA as isize {
        return Err(230);
    }
    let first = unsafe { (DUP_VA as *const u64).read_volatile() };
    if first != mmap_word(SYS_VA, 0) {
        return Err(231);
    }
    if unsafe { munmap(DUP_VA as *mut c_void, SYS_PAGES * PAGE) } != 0 || unsafe { close(sys_dup) } != 0 {
        return Err(232);
    }

    // Video memory: NV_ESC_RM_MAP_MEMORY on the control file names `vid`.
    let mut map = [0u8; size_of::<Nvos33WithFd>()];
    put_u32(&mut map, offset_of!(Nvos33WithFd, h_client), MMAP_CLIENT);
    put_u32(&mut map, offset_of!(Nvos33WithFd, h_device), MMAP_DEVICE);
    put_u32(&mut map, offset_of!(Nvos33WithFd, h_memory), 0x52);
    let length = offset_of!(Nvos33WithFd, length);
    map[length..length + 8].copy_from_slice(&((VID_PAGES * PAGE) as u64).to_le_bytes());
    put_u32(&mut map, offset_of!(Nvos33WithFd, fd), vid as u32);
    let sent = map;
    if ioctl_ptr(ctl, NV_ESC_RM_MAP_MEMORY, map.as_mut_ptr()) != 0
        || u32_at(&map, offset_of!(Nvos33WithFd, status)) != 0
    {
        return Err(205);
    }
    // A file holds one mmap context (gVisor `rmMapMemory`).
    refused(ctl, NV_ESC_RM_MAP_MEMORY, &sent, offset_of!(Nvos33WithFd, fd), vid)
        .map_err(|()| 206)?;

    // Only the length and offset that call set up, on that file, shared, never executable.
    let len = VID_PAGES * PAGE;
    map_refused(len - PAGE, PROT_RW, MAP_SHARED, vid, 0, EINVAL).map_err(|()| 207)?;
    map_refused(len, PROT_RW, MAP_SHARED, vid, PAGE, EINVAL).map_err(|()| 208)?;
    map_refused(len, PROT_RW, MAP_SHARED, other, 0, EINVAL).map_err(|()| 209)?;
    map_refused(len, PROT_RW, MAP_SHARED, ctl, 0, EINVAL).map_err(|()| 210)?;
    map_refused(len, PROT_RW, MAP_PRIVATE, vid, 0, EINVAL).map_err(|()| 211)?;
    map_refused(len, PROT_READ | PROT_EXEC, MAP_SHARED, vid, 0, EACCES).map_err(|()| 212)?;
    if map_dev(VID_VA, len, PROT_RW, fixed, vid, 0) != VID_VA as isize {
        return Err(213);
    }
    write_words(VID_VA, VID_PAGES);
    let exec = unsafe { mprotect(VID_VA as *mut c_void, PAGE, PROT_READ | PROT_EXEC) };
    expect_errno(exec, EACCES).map_err(|()| 214)?;
    // The mapping outlives its descriptor, as on Linux.
    if unsafe { close(vid) } != 0 {
        return Err(215);
    }
    if !words_match(VID_VA, 0..VID_PAGES) {
        return Err(216);
    }
    if unsafe { munmap((VID_VA + PAGE) as *mut c_void, PAGE) } != 0 {
        return Err(217);
    }
    if !words_match(VID_VA, [0, 2]) {
        return Err(218);
    }
    if unsafe { munmap(VID_VA as *mut c_void, len) } != 0 {
        return Err(219);
    }

    // UVM: mapped only at address == offset (`uvm_mmap`).
    let len = UVM_PAGES * PAGE;
    if map_dev(UVM_VA, len, PROT_RW, fixed, uvm, UVM_VA) != UVM_VA as isize {
        return Err(220);
    }
    write_words(UVM_VA, UVM_PAGES);
    if !words_match(UVM_VA, 0..UVM_PAGES) {
        return Err(221);
    }
    let elsewhere = map_dev(UVM_VA + 0x10_0000, len, PROT_RW, fixed, uvm, UVM_VA);
    expect_errno(elsewhere as c_int, EINVAL).map_err(|()| 222)?;
    map_refused(len, PROT_RW, MAP_SHARED, uvm, UVM_VA, EINVAL).map_err(|()| 223)?;

    // Anonymous memory MAP_FIXED over a live device page replaces only that page.
    let anon = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
    if map_dev(SYS_VA, PAGE, PROT_RW, anon, -1, 0) != SYS_VA as isize {
        return Err(225);
    }
    if unsafe { (SYS_VA as *const u64).read_volatile() } != 0 || !words_match(SYS_VA, [1]) {
        return Err(226);
    }

    // `sys` stays mapped and open, UVM mapped and closed: the sandbox's teardown releases both.
    for fd in [uvm, other, ctl] {
        if unsafe { close(fd) } != 0 {
            return Err(224);
        }
    }
    say("MMAP DONE\n");
    Ok(())
}

/// Exercises warden `copy_in` (`write(2)` from device-mapped guest memory) and `copy_out`
/// (`read(2)` into device-mapped guest memory), plus `mprotect(PROT_READ)` and partial
/// `munmap` offset tracking on frontend device mappings, and verifies UVM `mmap` +
/// guest-direct access succeeds while warden `copy_in`/`copy_out` on UVM returns `EFAULT`.
fn devcopy_steps() -> Result<(), c_int> {
    let ctl = open_dev(b"/dev/nvidiactl\0");
    let sys = open_dev(b"/dev/nvidia0\0");
    let uvm = open_dev(b"/dev/nvidia-uvm\0");
    if [ctl, sys, uvm].iter().any(|&fd| fd < 0) {
        return Err(240);
    }
    let mut pipes = [-1 as c_int; 2];
    if unsafe { pipe(pipes.as_mut_ptr()) } != 0 {
        return Err(241);
    }
    let (rd, wr) = (pipes[0], pipes[1]);

    // Allocate & map 2 pages of NV01_MEMORY_SYSTEM at SYS_VA.
    let mut alloc = [0u8; size_of::<Nvos02WithFd>()];
    put_u32(&mut alloc, offset_of!(Nvos02, h_root), MMAP_CLIENT);
    put_u32(&mut alloc, offset_of!(Nvos02, h_object_parent), MMAP_DEVICE);
    put_u32(&mut alloc, offset_of!(Nvos02, h_object_new), 0x61);
    put_u32(&mut alloc, offset_of!(Nvos02, h_class), NV01_MEMORY_SYSTEM);
    let limit = offset_of!(Nvos02, limit);
    alloc[limit..limit + 8].copy_from_slice(&((SYS_PAGES * PAGE - 1) as u64).to_le_bytes());
    put_u32(&mut alloc, offset_of!(Nvos02WithFd, fd), sys as u32);
    if ioctl_ptr(ctl, NV_ESC_RM_ALLOC_MEMORY, alloc.as_mut_ptr()) != 0
        || u32_at(&alloc, offset_of!(Nvos02, status)) != 0
    {
        return Err(242);
    }
    let fixed = MAP_SHARED | MAP_FIXED;
    if map_dev(SYS_VA, SYS_PAGES * PAGE, PROT_RW, fixed, sys, 0) != SYS_VA as isize {
        return Err(243);
    }

    // 1. Guest writes across page 0 -> page 1 boundary, then calls write(2) from device memory
    //    (warden copy_in) into the pipe and reads back into a stack buffer.
    let pattern_a: [u8; 32] = *b"GPU_DEVICE_COPY_IN_ACROSS_PAGES!";
    let span_va = SYS_VA + PAGE - 16;
    for (i, &b) in pattern_a.iter().enumerate() {
        unsafe { ((span_va + i) as *mut u8).write_volatile(b) };
    }
    if unsafe { write(wr, span_va as *const c_void, pattern_a.len()) } != pattern_a.len() as isize {
        return Err(244);
    }
    let mut got = [0u8; 32];
    if unsafe { read(rd, got.as_mut_ptr().cast(), got.len()) } != got.len() as isize
        || got != pattern_a
    {
        return Err(245);
    }

    // 2. Write a new pattern into the pipe, then read(2) into device-mapped guest memory
    //    (warden copy_out) and verify directly from guest memory.
    let pattern_b: [u8; 32] = *b"GPU_DEVICE_COPY_OUT_TO_DEV_MEM!!";
    if unsafe { write(wr, pattern_b.as_ptr().cast(), pattern_b.len()) } != pattern_b.len() as isize {
        return Err(246);
    }
    if unsafe { read(rd, span_va as *mut c_void, pattern_b.len()) } != pattern_b.len() as isize {
        return Err(247);
    }
    for (i, &want) in pattern_b.iter().enumerate() {
        let b = unsafe { ((span_va + i) as *const u8).read_volatile() };
        if b != want {
            return Err(248);
        }
    }

    // 3. mprotect(PROT_READ) on page 1: write(2) from it succeeds, read(2) into it returns EFAULT.
    if unsafe { mprotect((SYS_VA + PAGE) as *mut c_void, PAGE, PROT_READ) } != 0 {
        return Err(249);
    }
    if unsafe { write(wr, (SYS_VA + PAGE) as *const c_void, 16) } != 16 {
        return Err(250);
    }
    let mut p1_buf = [0u8; 16];
    if unsafe { read(rd, p1_buf.as_mut_ptr().cast(), 16) } != 16 || p1_buf != pattern_b[16..32] {
        return Err(251);
    }
    if unsafe { write(wr, pattern_a.as_ptr().cast(), 16) } != 16 {
        return Err(252);
    }
    let ro_read = unsafe { read(rd, (SYS_VA + PAGE) as *mut c_void, 16) };
    expect_errno(ro_read as c_int, EFAULT).map_err(|()| 253)?;

    // 4. Unmap front page (page 0): page 1 must still read at io_offset == PAGE.
    if unsafe { munmap(SYS_VA as *mut c_void, PAGE) } != 0 {
        return Err(255);
    }
    if unsafe { write(wr, (SYS_VA + PAGE) as *const c_void, 16) } != 16 {
        return Err(256);
    }
    let mut after_unmap = [0u8; 16];
    if unsafe { read(rd, after_unmap.as_mut_ptr().cast(), 16) } != 16
        || after_unmap != pattern_b[16..32]
    {
        return Err(257);
    }

    // 5. UVM mapping (addr == offset): guest mmap and direct reads/writes succeed, while
    //    warden copy_in/copy_out return EFAULT (io: None so the warden never claims the
    //    UVM VA range before the guest stub maps it).
    if map_dev(UVM_VA, UVM_PAGES * PAGE, PROT_RW, fixed, uvm, UVM_VA) != UVM_VA as isize {
        return Err(258);
    }
    let uvm_direct: [u8; 16] = *b"UVM_DIRECT_RW!!!";
    for (i, &b) in uvm_direct.iter().enumerate() {
        unsafe { ((UVM_VA + i) as *mut u8).write_volatile(b) };
    }
    for (i, &want) in uvm_direct.iter().enumerate() {
        let b = unsafe { ((UVM_VA + i) as *const u8).read_volatile() };
        if b != want {
            return Err(259);
        }
    }
    let uvm_wr = unsafe { write(wr, UVM_VA as *const c_void, uvm_direct.len()) };
    expect_errno(uvm_wr as c_int, EFAULT).map_err(|()| 260)?;
    let uvm_probe: [u8; 16] = *b"UVM_COPY_OUT_NOP";
    if unsafe { write(wr, uvm_probe.as_ptr().cast(), uvm_probe.len()) } != uvm_probe.len() as isize {
        return Err(261);
    }
    let uvm_rd = unsafe { read(rd, UVM_VA as *mut c_void, uvm_probe.len()) };
    expect_errno(uvm_rd as c_int, EFAULT).map_err(|()| 262)?;
    for (i, &want) in uvm_direct.iter().enumerate() {
        let b = unsafe { ((UVM_VA + i) as *const u8).read_volatile() };
        if b != want {
            return Err(263);
        }
    }

    for fd in [rd, wr, uvm, sys, ctl] {
        if unsafe { close(fd) } != 0 {
            return Err(264);
        }
    }
    say("DEVCOPY DONE\n");
    Ok(())
}

#[allow(dead_code)]
#[repr(C)]
struct Nvos21 {
    h_root: u32,
    h_object_parent: u32,
    h_object_new: u32,
    h_class: u32,
    p_alloc_parms: u64,
    params_size: u32,
    status: u32,
}

#[allow(dead_code)]
#[repr(C)]
struct Nvos00 {
    h_root: u32,
    h_object_parent: u32,
    h_object_old: u32,
    status: u32,
}

const NV_ESC_RM_ALLOC: u32 = iowr(NV_MAGIC, 0x2b, size_of::<Nvos21>() as u32);
const NV_ESC_RM_FREE: u32 = iowr(NV_MAGIC, 0x29, size_of::<Nvos00>() as u32);
const NV01_ROOT_CLIENT: u32 = 0x41;
const NV01_MEMORY_SYSTEM_OS_DESCRIPTOR: u32 = 0x71;
const OSDESC_CLIENT: u32 = 0xC100_0001;
const OSDESC_VA: usize = 0x3300_0000;
const OSDESC_VA2: usize = 0x3310_0000;

/// Exercises `NV_ESC_RM_ALLOC_MEMORY(NV01_MEMORY_SYSTEM_OS_DESCRIPTOR)` end-to-end
/// through `NvidiaDeviceFile` + `MmManager::pin_backing`: allocates a root client on
/// `ctl`, pins two anonymous buffers, frees one via `NV_ESC_RM_FREE`, and lets the
/// second release via client cascade on `close(ctl)`.
fn osdesc_steps() -> Result<(), c_int> {
    let ctl = open_dev(b"/dev/nvidiactl\0");
    if ctl < 0 {
        return Err(260);
    }

    // Allocate root client OSDESC_CLIENT through ctl so close(ctl) cascades its free.
    let mut client_req = [0u8; size_of::<Nvos21>()];
    put_u32(&mut client_req, offset_of!(Nvos21, h_object_new), OSDESC_CLIENT);
    put_u32(&mut client_req, offset_of!(Nvos21, h_class), NV01_ROOT_CLIENT);
    if ioctl_ptr(ctl, NV_ESC_RM_ALLOC, client_req.as_mut_ptr()) != 0
        || u32_at(&client_req, offset_of!(Nvos21, status)) != 0
    {
        return Err(259);
    }

    let anon = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
    if map_dev(OSDESC_VA, 2 * PAGE, PROT_RW, anon, -1, 0) != OSDESC_VA as isize {
        return Err(261);
    }
    if map_dev(OSDESC_VA2, PAGE, PROT_RW, anon, -1, 0) != OSDESC_VA2 as isize {
        return Err(262);
    }

    // Write pre-pin data into page 0 (leave page 1 unbacked so pin_backing coalesces!).
    for (i, &b) in b"OS_DESC_PIN_DATA".iter().enumerate() {
        unsafe { ((OSDESC_VA + i) as *mut u8).write_volatile(b) };
    }

    // Pin 2-page buffer at OSDESC_VA via NV01_MEMORY_SYSTEM_OS_DESCRIPTOR (handle 0x71).
    let mut alloc = [0u8; size_of::<Nvos02WithFd>()];
    put_u32(&mut alloc, offset_of!(Nvos02, h_root), OSDESC_CLIENT);
    put_u32(&mut alloc, offset_of!(Nvos02, h_object_parent), OSDESC_CLIENT);
    put_u32(&mut alloc, offset_of!(Nvos02, h_object_new), 0x71);
    put_u32(&mut alloc, offset_of!(Nvos02, h_class), NV01_MEMORY_SYSTEM_OS_DESCRIPTOR);
    let p_mem = offset_of!(Nvos02, p_memory);
    alloc[p_mem..p_mem + 8].copy_from_slice(&(OSDESC_VA as u64).to_le_bytes());
    let limit = offset_of!(Nvos02, limit);
    alloc[limit..limit + 8].copy_from_slice(&((2 * PAGE - 1) as u64).to_le_bytes());
    put_u32(&mut alloc, offset_of!(Nvos02WithFd, fd), (-1i32) as u32);
    if ioctl_ptr(ctl, NV_ESC_RM_ALLOC_MEMORY, alloc.as_mut_ptr()) != 0
        || u32_at(&alloc, offset_of!(Nvos02, status)) != 0
    {
        return Err(263);
    }
    // Broker VA must never leak back to guest: p_memory stays OSDESC_VA.
    let ret_pmem = u64::from_le_bytes(alloc[p_mem..p_mem + 8].try_into().unwrap());
    if ret_pmem != OSDESC_VA as u64 {
        return Err(264);
    }
    // Pre-pin data must remain intact after coalescing/pinning, and post-pin writes work.
    for (i, &want) in b"OS_DESC_PIN_DATA".iter().enumerate() {
        if unsafe { ((OSDESC_VA + i) as *const u8).read_volatile() } != want {
            return Err(265);
        }
    }
    for (i, &b) in b"POST_PIN_GUEST!!".iter().enumerate() {
        unsafe { ((OSDESC_VA + PAGE + i) as *mut u8).write_volatile(b) };
    }

    // Pin a second 1-page unbacked buffer at OSDESC_VA2 (handle 0x72), left for close(ctl).
    let mut alloc2 = [0u8; size_of::<Nvos02WithFd>()];
    put_u32(&mut alloc2, offset_of!(Nvos02, h_root), OSDESC_CLIENT);
    put_u32(&mut alloc2, offset_of!(Nvos02, h_object_parent), OSDESC_CLIENT);
    put_u32(&mut alloc2, offset_of!(Nvos02, h_object_new), 0x72);
    put_u32(&mut alloc2, offset_of!(Nvos02, h_class), NV01_MEMORY_SYSTEM_OS_DESCRIPTOR);
    alloc2[p_mem..p_mem + 8].copy_from_slice(&(OSDESC_VA2 as u64).to_le_bytes());
    alloc2[limit..limit + 8].copy_from_slice(&((PAGE - 1) as u64).to_le_bytes());
    put_u32(&mut alloc2, offset_of!(Nvos02WithFd, fd), (-1i32) as u32);
    if ioctl_ptr(ctl, NV_ESC_RM_ALLOC_MEMORY, alloc2.as_mut_ptr()) != 0
        || u32_at(&alloc2, offset_of!(Nvos02, status)) != 0
    {
        return Err(266);
    }

    // Free handle 0x71 explicitly via NV_ESC_RM_FREE.
    let mut free_req = [0u8; size_of::<Nvos00>()];
    put_u32(&mut free_req, offset_of!(Nvos00, h_root), OSDESC_CLIENT);
    put_u32(&mut free_req, offset_of!(Nvos00, h_object_parent), OSDESC_CLIENT);
    put_u32(&mut free_req, offset_of!(Nvos00, h_object_old), 0x71);
    if ioctl_ptr(ctl, NV_ESC_RM_FREE, free_req.as_mut_ptr()) != 0
        || u32_at(&free_req, offset_of!(Nvos00, status)) != 0
    {
        return Err(267);
    }

    // Closing ctl releases handle 0x72's transient mapping and kernel pin.
    if unsafe { close(ctl) } != 0 {
        return Err(268);
    }
    say("OSDESC DONE\n");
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
        b"fds" => fd_steps(),
        b"mmap" => mmap_steps(),
        b"devcopy" => devcopy_steps(),
        b"osdesc" => osdesc_steps(),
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
