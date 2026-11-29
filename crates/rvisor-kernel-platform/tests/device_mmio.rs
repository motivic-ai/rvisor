//! `MapSource::Device` on `PtracePlatform`: a registered host descriptor is
//! mapped into a live guest address space at an exact file offset.
//!
//! A `memfd` stands in for the device node. Run with
//! `cargo xtask test rvisor-kernel-platform device_mmio`.

#![cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]

use std::fs::{self, File};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_arch::Regs;
use rvisor_kernel_core::{
    Access, CacheMode, DeviceRange, Exit, ExtentRun, GuestRange, Host, MapSource, Platform,
    PlatformError, Prot, SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, PtracePlatform};

const PAGE: u64 = 4096;
const CODE_ADDR: u64 = 0x0040_0000;
/// Guest address of the device mapping and, as `/dev/nvidia-uvm` requires, its file offset.
const DEV_ADDR: u64 = 0x1000_0000;
const DEV_LEN: u64 = 4 * PAGE;
const RW: Prot = Prot::READ.union(Prot::WRITE);

/// Guest code: `store` at offset 0 writes the value register through the
/// pointer register and traps; `load` at [`guest::LOAD`] reads it back and traps.
/// The raw system call helpers below it run in the test process, not the guest.
#[cfg(target_arch = "x86_64")]
mod guest {
    use rvisor_kernel_arch::x86_64::X86_64;
    use rvisor_kernel_arch::{Arch, Regs};

    pub const CODE: &[u8] = &[
        0x48, 0x89, 0x37, // mov %rsi, (%rdi)
        0x0f, 0x05, // syscall
        0x48, 0x8b, 0x37, // mov (%rdi), %rsi
        0x0f, 0x05, // syscall
    ];
    pub const LOAD: u64 = 5;

    pub fn regs(pc: u64, ptr: u64, value: u64) -> Regs {
        let mut regs = X86_64::init_user_regs(pc, 0);
        regs.rdi = ptr;
        regs.rsi = value;
        regs
    }

    pub fn value(regs: &Regs) -> u64 {
        regs.rsi
    }

    /// `memfd_create(name, MFD_CLOEXEC)`.
    pub fn memfd_create(name: &core::ffi::CStr) -> isize {
        let ret: isize;
        // SAFETY: `name` is a valid NUL-terminated string for the call.
        unsafe {
            core::arch::asm!(
                "syscall",
                inlateout("rax") 319isize => ret,
                in("rdi") name.as_ptr(),
                in("rsi") 1usize,
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack),
            );
        }
        ret
    }

    /// `ioctl(fd, cmd, arg)`.
    ///
    /// # Safety
    ///
    /// `T` must be the parameter block the driver expects for `cmd`.
    pub unsafe fn ioctl<T>(fd: i32, cmd: u64, arg: &mut T) -> isize {
        let ret: isize;
        // SAFETY: `arg` is live and writable; the caller vouches for its layout.
        unsafe {
            core::arch::asm!(
                "syscall",
                inlateout("rax") 16isize => ret,
                in("rdi") fd as usize,
                in("rsi") cmd,
                in("rdx") arg as *mut T,
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack),
            );
        }
        ret
    }

    /// `mmap(NULL, len, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0)` in this process.
    pub fn mmap_shared(fd: i32, len: u64) -> isize {
        let ret: isize;
        // SAFETY: a fresh mapping at an address the kernel picks replaces nothing.
        unsafe {
            core::arch::asm!(
                "syscall",
                inlateout("rax") 9isize => ret,
                in("rdi") 0usize,
                in("rsi") len,
                in("rdx") 3usize,
                in("r10") 1usize,
                in("r8") fd as usize,
                in("r9") 0usize,
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack),
            );
        }
        ret
    }

    /// `munmap(addr, len)`.
    pub fn munmap(addr: u64, len: u64) -> isize {
        let ret: isize;
        // SAFETY: the caller no longer uses the range.
        unsafe {
            core::arch::asm!(
                "syscall",
                inlateout("rax") 11isize => ret,
                in("rdi") addr,
                in("rsi") len,
                lateout("rcx") _,
                lateout("r11") _,
                options(nostack),
            );
        }
        ret
    }
}

#[cfg(target_arch = "aarch64")]
mod guest {
    use rvisor_kernel_arch::arm64::Arm64;
    use rvisor_kernel_arch::{Arch, Regs};

    pub const CODE: &[u8] = &[
        0x01, 0x00, 0x00, 0xf9, // str x1, [x0]
        0x01, 0x00, 0x00, 0xd4, // svc #0
        0x01, 0x00, 0x40, 0xf9, // ldr x1, [x0]
        0x01, 0x00, 0x00, 0xd4, // svc #0
    ];
    pub const LOAD: u64 = 8;

    pub fn regs(pc: u64, ptr: u64, value: u64) -> Regs {
        let mut regs = Arm64::init_user_regs(pc, 0);
        regs.pt.x[0] = ptr;
        regs.pt.x[1] = value;
        regs
    }

    pub fn value(regs: &Regs) -> u64 {
        regs.pt.x[1]
    }

    /// `memfd_create(name, MFD_CLOEXEC)`.
    pub fn memfd_create(name: &core::ffi::CStr) -> isize {
        let ret: isize;
        // SAFETY: `name` is a valid NUL-terminated string for the call.
        unsafe {
            core::arch::asm!(
                "svc 0",
                in("x8") 279usize,
                inlateout("x0") name.as_ptr() => ret,
                in("x1") 1usize,
                options(nostack),
            );
        }
        ret
    }
}

/// One platform with one guest address space, one vCPU and one registered
/// stand-in device.
struct Sandbox {
    host: LinuxHost,
    plat: PtracePlatform,
    space: SpaceId,
    vcpu: VcpuId,
    dev: File,
    dev_name: String,
    device_id: u32,
}

impl Sandbox {
    fn new() -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dev_name = format!(
            "rvisor-device-mmio-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let dev = memfd(&dev_name, DEV_ADDR + DEV_LEN);

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = PtracePlatform::with_registry(Arc::clone(&registry)).expect("PtracePlatform");
        let device_id =
            registry.register_device_for_test(dev.try_clone().expect("dup device").into());
        let vcpu = plat
            .new_vcpu(&VcpuConfig {
                id: VcpuId(1),
                ..VcpuConfig::default()
            })
            .expect("new_vcpu");
        let space = new_space(&host, &plat);
        Self {
            host,
            plat,
            space,
            vcpu,
            dev,
            dev_name,
            device_id,
        }
    }

    fn map_device(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        self.plat
            .map(space, at, device(self.device_id, at.start, at.len), prot)
    }

    fn store(&self, space: SpaceId, addr: u64, value: u64) -> Exit {
        let mut regs = guest::regs(CODE_ADDR, addr, value);
        self.plat.run(self.vcpu, space, &mut regs).expect("run")
    }

    fn load(&self, space: SpaceId, addr: u64) -> Result<u64, Exit> {
        let mut regs: Regs = guest::regs(CODE_ADDR + guest::LOAD, addr, 0);
        match self.plat.run(self.vcpu, space, &mut regs).expect("run") {
            Exit::Syscall => Ok(guest::value(&regs)),
            exit => Err(exit),
        }
    }

    fn host_read(&self, offset: u64) -> u64 {
        let mut buf = [0u8; 8];
        self.dev.read_exact_at(&mut buf, offset).expect("pread");
        u64::from_le_bytes(buf)
    }

    fn host_write(&self, offset: u64, value: u64) {
        self.dev
            .write_all_at(&value.to_le_bytes(), offset)
            .expect("pwrite");
    }

    /// `/proc/<stub>/maps` lines that name the stand-in device.
    fn stub_device_vmas(&self, space: SpaceId) -> Vec<String> {
        let pid = self.plat.stub_pid(space).expect("live stub");
        fs::read_to_string(format!("/proc/{pid}/maps"))
            .expect("read stub maps")
            .lines()
            .filter(|line| line.contains(&self.dev_name))
            .map(str::to_owned)
            .collect()
    }
}

/// A sparse `memfd` of `len` bytes.
fn memfd(name: &str, len: u64) -> File {
    let c_name = std::ffi::CString::new(name).expect("memfd name");
    let fd = guest::memfd_create(&c_name);
    assert!(fd >= 0, "memfd_create failed: {fd}");
    // SAFETY: `memfd_create` returned a fresh descriptor that nothing else owns.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd as i32) });
    file.set_len(len).expect("size memfd");
    file
}

fn new_space(host: &LinuxHost, plat: &PtracePlatform) -> SpaceId {
    let space = plat.new_address_space().expect("new_address_space");
    let code = host.alloc_backing(PAGE as usize).expect("alloc code");
    // SAFETY: `code.base` is a fresh writable mapping of at least one page.
    unsafe {
        core::ptr::copy_nonoverlapping(
            guest::CODE.as_ptr(),
            code.base as *mut u8,
            guest::CODE.len(),
        );
    }
    plat.map(
        space,
        GuestRange::new(CODE_ADDR, PAGE),
        MapSource::Extents(ExtentRun {
            region: code.id,
            offset: 0,
            len: PAGE,
        }),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    space
}

fn device(device_id: u32, offset: u64, len: u64) -> MapSource {
    MapSource::Device(DeviceRange {
        device_id,
        offset,
        len,
        cache_mode: CacheMode::Uncached,
    })
}

fn fault(addr: u64) -> Exit {
    Exit::Fault {
        addr,
        access: Access::UNKNOWN,
    }
}

/// Targets of every descriptor open in the stub process of `space`.
fn stub_fds(plat: &PtracePlatform, space: SpaceId) -> Vec<String> {
    let pid = plat.stub_pid(space).expect("live stub");
    fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("read stub fd dir")
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .map(|target| target.to_string_lossy().into_owned())
        .collect()
}

#[test]
fn device_mmio_guest_reads_and_writes_at_offset_equal_to_address() {
    let sb = Sandbox::new();
    assert!(sb.plat.caps().device_mapping);

    let at = GuestRange::new(DEV_ADDR, DEV_LEN);
    assert_eq!(sb.load(sb.space, DEV_ADDR), Err(fault(DEV_ADDR)));
    sb.map_device(sb.space, at, RW).expect("map device");

    // The stub holds one shared VMA of the descriptor whose file offset is the guest address.
    let vmas = sb.stub_device_vmas(sb.space);
    assert_eq!(vmas.len(), 1, "{vmas:?}");
    let fields: Vec<&str> = vmas[0].split_whitespace().collect();
    assert_eq!(
        fields[0],
        format!("{:x}-{:x}", DEV_ADDR, DEV_ADDR + DEV_LEN)
    );
    assert_eq!(fields[1], "rw-s");
    assert_eq!(u64::from_str_radix(fields[2], 16), Ok(DEV_ADDR));

    // Host write through the descriptor is what the guest reads.
    sb.host_write(DEV_ADDR + 0x10, 0x1122_3344_5566_7788);
    assert_eq!(
        sb.load(sb.space, DEV_ADDR + 0x10),
        Ok(0x1122_3344_5566_7788)
    );

    // Guest write lands at offset == address in the descriptor, not at offset 0.
    let addr = DEV_ADDR + PAGE + 8;
    assert_eq!(
        sb.store(sb.space, addr, 0xcafe_f00d_dead_beef),
        Exit::Syscall
    );
    assert_eq!(sb.host_read(addr), 0xcafe_f00d_dead_beef);
    assert_eq!(sb.host_read(PAGE + 8), 0);

    sb.plat.unmap(sb.space, at).expect("unmap device");
    assert!(sb.stub_device_vmas(sb.space).is_empty());
    assert_eq!(
        sb.load(sb.space, DEV_ADDR + 0x10),
        Err(fault(DEV_ADDR + 0x10))
    );
    assert_eq!(sb.store(sb.space, addr, 1), fault(addr));
    assert_eq!(sb.host_read(addr), 0xcafe_f00d_dead_beef);
}

#[test]
fn device_mmio_protect_and_partial_unmap() {
    let sb = Sandbox::new();
    let page = |i: u64| DEV_ADDR + i * PAGE;
    sb.map_device(sb.space, GuestRange::new(DEV_ADDR, DEV_LEN), RW)
        .expect("map device");
    for i in 0..4 {
        sb.host_write(page(i), 0x100 + i);
    }

    // Read-only: the guest still reads, a write faults and never reaches the device.
    sb.plat
        .protect(sb.space, GuestRange::new(page(1), PAGE), Prot::READ)
        .expect("protect READ");
    assert_eq!(sb.store(sb.space, page(1), 7), fault(page(1)));
    assert_eq!(sb.load(sb.space, page(1)), Ok(0x101));
    assert_eq!(sb.host_read(page(1)), 0x101);

    // No access, then writable again.
    sb.plat
        .protect(sb.space, GuestRange::new(page(1), PAGE), Prot::NONE)
        .expect("protect NONE");
    assert_eq!(sb.load(sb.space, page(1)), Err(fault(page(1))));
    sb.plat
        .protect(sb.space, GuestRange::new(page(1), PAGE), RW)
        .expect("protect RW");
    assert_eq!(sb.store(sb.space, page(1), 0x201), Exit::Syscall);
    assert_eq!(sb.host_read(page(1)), 0x201);

    // Unmap the middle: the pages on either side keep their own offsets.
    sb.plat
        .unmap(sb.space, GuestRange::new(page(1), 2 * PAGE))
        .expect("unmap middle");
    assert_eq!(sb.load(sb.space, page(1)), Err(fault(page(1))));
    assert_eq!(sb.load(sb.space, page(2)), Err(fault(page(2))));
    assert_eq!(sb.load(sb.space, page(0)), Ok(0x100));
    assert_eq!(sb.load(sb.space, page(3)), Ok(0x103));
    assert_eq!(sb.store(sb.space, page(3), 0x303), Exit::Syscall);
    assert_eq!(sb.host_read(page(3)), 0x303);
    assert_eq!(sb.stub_device_vmas(sb.space).len(), 2);

    // Map one page of the hole again, at its own offset.
    sb.map_device(sb.space, GuestRange::new(page(2), PAGE), Prot::READ)
        .expect("remap page 2");
    assert_eq!(sb.load(sb.space, page(2)), Ok(0x102));
}

#[test]
fn device_mmio_mapping_past_the_end_of_the_device_is_a_bus_fault() {
    let sb = Sandbox::new();
    let page = |i: u64| DEV_ADDR + i * PAGE;
    let short = memfd(&format!("{}-short", sb.dev_name), page(1));
    let id = sb.plat.registry().register_device_for_test(short.into());

    // The length is not checked against the device: four pages map, one is backed.
    sb.plat
        .map(
            sb.space,
            GuestRange::new(DEV_ADDR, DEV_LEN),
            device(id, DEV_ADDR, DEV_LEN),
            RW,
        )
        .expect("map past the end");
    assert_eq!(sb.load(sb.space, page(0)), Ok(0));

    // Past the end the host raises SIGBUS, reported as a fault with unknown
    // access at an address that is still mapped read-write.
    assert_eq!(sb.load(sb.space, page(2)), Err(fault(page(2))));
    assert_eq!(sb.store(sb.space, page(2), 1), fault(page(2)));
    let vmas = sb.stub_device_vmas(sb.space);
    assert_eq!(vmas.len(), 1, "{vmas:?}");
    assert!(vmas[0].contains(" rw-s "), "{vmas:?}");
    assert_eq!(sb.store(sb.space, page(0), 5), Exit::Syscall);
    assert_eq!(sb.load(sb.space, page(0)), Ok(5));
}

#[test]
fn device_mmio_teardown_with_live_mappings_and_no_descriptor_leak() {
    let mut sb = Sandbox::new();
    let at = GuestRange::new(DEV_ADDR, DEV_LEN);
    let registry = sb.plat.registry();

    // Two address spaces (as after a guest fork) map the same device.
    let other = new_space(&sb.host, &sb.plat);
    sb.map_device(sb.space, at, RW).expect("map in first space");
    sb.map_device(other, at, RW).expect("map in second space");
    assert_eq!(sb.store(sb.space, DEV_ADDR, 0xaaaa), Exit::Syscall);
    assert_eq!(sb.load(other, DEV_ADDR), Ok(0xaaaa));

    // A map the host refuses (a read-only descriptor mapped writable) leaves the
    // mapping that was there, and no descriptor behind in the stub.
    let read_only = File::open(format!("/proc/self/fd/{}", sb.dev.as_raw_fd()))
        .expect("reopen device read-only");
    let read_only_id = registry.register_device_for_test(read_only.into());
    for _ in 0..3 {
        assert_eq!(
            sb.plat
                .map(other, at, device(read_only_id, DEV_ADDR, DEV_LEN), RW),
            Err(PlatformError::Backend(13))
        );
    }
    assert!(registry.unregister_device(read_only_id));
    assert_eq!(sb.load(other, DEV_ADDR), Ok(0xaaaa));

    // x86-64 stubs have their own descriptor table: the control socket and nothing else.
    #[cfg(target_arch = "x86_64")]
    for space in [sb.space, other] {
        let fds = stub_fds(&sb.plat, space);
        assert_eq!(fds.len(), 1, "{fds:?}");
        assert!(fds[0].starts_with("socket:"), "{fds:?}");
    }

    // Destroy one space with its device mapping still present.
    let stub_pid = sb.plat.stub_pid(sb.space).expect("live stub");
    sb.plat
        .destroy_address_space(sb.space)
        .expect("destroy with live mapping");
    assert!(!std::path::Path::new(&format!("/proc/{stub_pid}")).exists());
    assert_eq!(sb.host_read(DEV_ADDR), 0xaaaa);
    assert_eq!(sb.load(other, DEV_ADDR), Ok(0xaaaa));

    // Unregister and close the test's own handle (by replacing it): no stub
    // descriptor names the device.
    assert!(registry.unregister_device(sb.device_id));
    assert!(!registry.unregister_device(sb.device_id));
    sb.dev = File::open("/dev/null").expect("open /dev/null");
    let fds = stub_fds(&sb.plat, other);
    assert!(!fds.iter().any(|fd| fd.contains(&sb.dev_name)), "{fds:?}");

    // The id is dead for new mappings; the mapping made earlier lives until unmapped.
    assert_eq!(
        sb.map_device(other, GuestRange::new(DEV_ADDR + DEV_LEN, PAGE), RW),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(sb.store(other, DEV_ADDR + 8, 0xbbbb), Exit::Syscall);
    assert_eq!(sb.load(other, DEV_ADDR + 8), Ok(0xbbbb));
    assert_eq!(sb.stub_device_vmas(other).len(), 1);
    sb.plat.unmap(other, at).expect("unmap after unregister");
    assert!(sb.stub_device_vmas(other).is_empty());
    assert_eq!(sb.load(other, DEV_ADDR), Err(fault(DEV_ADDR)));

    // Dropping the platform with a mapping present reaps the stub. `/dev/zero`
    // passes the character-device check; mapped shared it is ordinary shared
    // memory, not a driver mapping.
    let zero = File::open("/dev/zero").expect("open /dev/zero");
    let zero_id = registry
        .register_device(zero.into())
        .expect("register /dev/zero");
    sb.plat
        .map(other, at, device(zero_id, 0, DEV_LEN), Prot::READ)
        .expect("map /dev/zero");
    assert_eq!(sb.load(other, DEV_ADDR), Ok(0));
    let stub_pid = sb.plat.stub_pid(other).expect("live stub");
    let Sandbox { plat, vcpu, .. } = sb;
    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    drop(plat);
    assert!(!std::path::Path::new(&format!("/proc/{stub_pid}")).exists());
}

#[test]
fn device_mmio_rejects_bad_ranges_and_reserved_holes() {
    let sb = Sandbox::new();
    let layout = sb.plat.layout();
    let map = |at: GuestRange, src: MapSource| sb.plat.map(sb.space, at, src, RW);
    let at = GuestRange::new(DEV_ADDR, DEV_LEN);
    let id = sb.device_id;

    // Unknown and never-valid ids.
    assert_eq!(
        map(at, device(0, DEV_ADDR, DEV_LEN)),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        map(at, device(id + 1, DEV_ADDR, DEV_LEN)),
        Err(PlatformError::InvalidArgument)
    );
    // Without the unchecked entry only a character device can be registered.
    let not_a_device = sb.dev.try_clone().expect("dup device");
    let refused = sb.plat.registry().register_device(not_a_device.into());
    assert_eq!(
        refused.map_err(|err| err.kind()),
        Err(std::io::ErrorKind::InvalidInput)
    );
    // Length mismatch, unaligned offset, offset that overflows.
    assert_eq!(
        map(at, device(id, DEV_ADDR, PAGE)),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        map(at, device(id, DEV_ADDR + 8, DEV_LEN)),
        Err(PlatformError::InvalidArgument)
    );
    assert_eq!(
        map(at, device(id, u64::MAX - DEV_LEN + 1, DEV_LEN)),
        Err(PlatformError::InvalidArgument)
    );
    // The end of the range has to fit `off_t`: `1 << 63` is one byte too far.
    let one = GuestRange::new(DEV_ADDR, PAGE);
    assert_eq!(
        map(one, device(id, (1 << 63) - PAGE, PAGE)),
        Err(PlatformError::InvalidArgument)
    );
    map(one, device(id, (1 << 63) - 2 * PAGE, PAGE)).expect("map at the largest offset");
    sb.plat.unmap(sb.space, one).expect("unmap largest offset");
    // Rule H2: the reserved holes stay closed to device mappings, including the
    // vDSO pages that extent mappings may fill.
    let trampoline = layout.sigreturn_trampoline_page;
    for start in [
        0,
        layout.low_reserved.end - PAGE,
        trampoline,
        trampoline + 2 * PAGE,
        trampoline + 3 * PAGE,
        layout.stub_reserved.start,
    ] {
        assert_eq!(
            map(GuestRange::new(start, PAGE), device(id, start, PAGE)),
            Err(PlatformError::InvalidAddress),
            "{start:#x}"
        );
    }
    // A range that runs from user memory into the reserved hole above it.
    let straddle = GuestRange::new(layout.user_mappable.end - PAGE, 2 * PAGE);
    assert_eq!(
        map(straddle, device(id, straddle.start, straddle.len)),
        Err(PlatformError::InvalidAddress)
    );
    assert!(sb.stub_device_vmas(sb.space).is_empty());

    // The last user page is fine.
    let last = GuestRange::new(layout.user_mappable.end - PAGE, PAGE);
    sb.plat
        .map(sb.space, last, device(id, 0, PAGE), Prot::READ)
        .expect("map last user page");
}

/// On a host with the NVIDIA driver loaded: `/dev/nvidia-uvm` maps in a stub at
/// address == offset when `UVM_INITIALIZE` carried the multi-process sharing
/// flag, and is refused without it. Skipped where the device node is absent;
/// the one recorded run is in `BENCHMARKS.md`, "Device-descriptor mappings on a
/// real NVIDIA driver".
#[cfg(target_arch = "x86_64")]
#[test]
fn device_mmio_nvidia_uvm_maps_in_the_stub_at_offset_equal_to_address() {
    // NVIDIA open-gpu-kernel-modules: `uvm_linux_ioctl.h`, `uvm_ioctl.h`,
    // `uvm_types.h`, `nvstatuscodes.h`.
    const UVM_INITIALIZE: u64 = 0x3000_0001;
    const UVM_VALIDATE_VA_RANGE: u64 = 0x48;
    const UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE: u64 = 0x2;
    const NV_OK: u32 = 0;
    const NV_ERR_INVALID_ADDRESS: u32 = 0x1e;
    const UVM_VA: u64 = 0x3b00_0000_0000;
    const UVM_LEN: u64 = 2 << 20;

    #[repr(C)]
    struct Initialize {
        flags: u64,
        rm_status: u32,
    }
    #[repr(C)]
    struct ValidateVaRange {
        base: u64,
        length: u64,
        rm_status: u32,
    }

    let open = |flags: u64| {
        let file = open_device("/dev/nvidia-uvm")?;
        let mut init = Initialize {
            flags,
            rm_status: u32::MAX,
        };
        // SAFETY: `Initialize` is `UVM_INITIALIZE_PARAMS`.
        let rc = unsafe { guest::ioctl(file.as_raw_fd(), UVM_INITIALIZE, &mut init) };
        assert_eq!(
            (rc, init.rm_status),
            (0, NV_OK),
            "UVM_INITIALIZE {flags:#x}"
        );
        Some(file)
    };
    let validate = |file: &File| {
        let mut range = ValidateVaRange {
            base: UVM_VA,
            length: UVM_LEN,
            rm_status: u32::MAX,
        };
        // SAFETY: `ValidateVaRange` is `UVM_VALIDATE_VA_RANGE_PARAMS`.
        let rc = unsafe { guest::ioctl(file.as_raw_fd(), UVM_VALIDATE_VA_RANGE, &mut range) };
        assert_eq!(rc, 0, "UVM_VALIDATE_VA_RANGE");
        range.rm_status
    };
    let Some(shared) = open(UVM_INIT_FLAGS_MULTI_PROCESS_SHARING_MODE) else {
        return;
    };
    let private = open(0).expect("second open of /dev/nvidia-uvm");

    let sb = Sandbox::new();
    let registry = sb.plat.registry();
    let register = |file: &File| {
        registry
            .register_device(file.try_clone().expect("dup uvm").into())
            .expect("register /dev/nvidia-uvm")
    };
    let at = GuestRange::new(UVM_VA, UVM_LEN);
    let uvm_vmas = || -> Vec<String> {
        let pid = sb.plat.stub_pid(sb.space).expect("live stub");
        fs::read_to_string(format!("/proc/{pid}/maps"))
            .expect("read stub maps")
            .lines()
            .filter(|line| line.contains("/dev/nvidia-uvm"))
            .map(str::to_owned)
            .collect()
    };

    let refused = sb.plat.map(
        sb.space,
        at,
        device(register(&private), UVM_VA, UVM_LEN),
        RW,
    );
    // EOPNOTSUPP: the driver refuses another process's `mmap` without the flag.
    assert_eq!(refused, Err(PlatformError::Backend(95)));
    assert!(uvm_vmas().is_empty());

    sb.plat
        .map(sb.space, at, device(register(&shared), UVM_VA, UVM_LEN), RW)
        .expect("map with the sharing flag");
    let vmas = uvm_vmas();
    assert_eq!(vmas.len(), 1, "{vmas:?}");
    let fields: Vec<&str> = vmas[0].split_whitespace().collect();
    assert_eq!(fields[0], format!("{:x}-{:x}", UVM_VA, UVM_VA + UVM_LEN));
    assert_eq!(fields[1], "rw-s");
    assert_eq!(u64::from_str_radix(fields[2], 16), Ok(UVM_VA));
    // The driver sees the stub's range in the address space the warden initialised.
    assert_eq!(validate(&shared), NV_OK);

    // The `mmap` itself creates a managed range; the driver fills it on CPU fault.
    assert_eq!(sb.load(sb.space, UVM_VA), Ok(0));
    assert_eq!(sb.store(sb.space, UVM_VA, 0x5a5a), Exit::Syscall);
    assert_eq!(sb.load(sb.space, UVM_VA), Ok(0x5a5a));
    assert_eq!(sb.load(sb.space, UVM_VA + UVM_LEN - PAGE), Ok(0));

    sb.plat.unmap(sb.space, at).expect("unmap");
    assert!(uvm_vmas().is_empty());
    assert_eq!(sb.load(sb.space, UVM_VA), Err(fault(UVM_VA)));
    assert_eq!(validate(&shared), NV_ERR_INVALID_ADDRESS);
}

/// On a host with the NVIDIA driver loaded: a `/dev/nvidiactl` descriptor that
/// the warden issued `NV_ESC_RM_MAP_MEMORY` on for a system-memory object maps
/// in a stub, and the guest's writes reach the warden's own mapping of it.
/// Uses GPU 0: skipped where `/dev/nvidiactl` or `/dev/nvidia0` is absent.
#[cfg(target_arch = "x86_64")]
#[test]
fn device_mmio_nvidia_rm_map_memory_descriptor_maps_in_the_stub() {
    // NVIDIA open-gpu-kernel-modules: escapes from `nv_escape.h` and
    // `nv-ioctl-numbers.h`; classes from `cl0000.h`, `cl0080.h`, `cl2080.h`,
    // `cl003e.h`; parameter blocks and `NVOS32_*` values from `nvos.h`, `cl0080.h`
    // and `nv-unix-nvos-params-wrappers.h`.
    const NV_ESC_RM_ALLOC: u64 = 0x2b;
    const NV_ESC_RM_MAP_MEMORY: u64 = 0x4e;
    const NV_ESC_REGISTER_FD: u64 = 0xc9;
    const NV01_ROOT_CLIENT: u32 = 0x41;
    const NV01_DEVICE_0: u32 = 0x80;
    const NV20_SUBDEVICE_0: u32 = 0x2080;
    const NV01_MEMORY_SYSTEM: u32 = 0x3e;
    const NVOS32_TYPE_NOTIFIER: u32 = 13;
    const NVOS32_ALLOC_FLAGS_IGNORE_BANK_PLACEMENT: u32 = 0x1;
    const NVOS32_ALLOC_FLAGS_ALIGNMENT_FORCE: u32 = 0x100;
    const NVOS32_ALLOC_FLAGS_MEMORY_HANDLE_PROVIDED: u32 = 0x4000;
    const NVOS32_ALLOC_FLAGS_MAP_NOT_REQUIRED: u32 = 0x8000;
    // `NVOS32_ATTR_PHYSICALITY` (28:27) and `NVOS32_ATTR_LOCATION` (26:25).
    const NVOS32_ATTR_PHYSICALITY_ALLOW_NONCONTIGUOUS: u32 = 3 << 27;
    const NVOS32_ATTR_LOCATION_PCI: u32 = 1 << 25;
    // `NVOS32_ATTR2_ZBC` (1:0) and `NVOS32_ATTR2_GPU_CACHEABLE` (3:2).
    const NVOS32_ATTR2_ZBC_PREFER_NO_ZBC: u32 = 1;
    const NVOS32_ATTR2_GPU_CACHEABLE_NO: u32 = 2 << 2;
    /// `NV_MMU_PTE_KIND_GENERIC_MEMORY` (`dev_mmu.h`), the requested format.
    const KIND_GENERIC_MEMORY: u32 = 6;
    const LEN: u64 = 2 << 20;
    const AT: u64 = 0x2000_0000;

    /// `_IOWR('F', nr, size)`.
    const fn nv_iowr(nr: u64, size: usize) -> u64 {
        (3 << 30) | ((size as u64) << 16) | ((b'F' as u64) << 8) | nr
    }
    #[repr(C)]
    #[derive(Default)]
    struct Nvos21 {
        h_root: u32,
        h_parent: u32,
        h_new: u32,
        h_class: u32,
        p_alloc_parms: u64,
        params_size: u32,
        status: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct Nv0080Alloc {
        device_id: u32,
        h_client_share: u32,
        h_target_client: u32,
        h_target_device: u32,
        flags: u32,
        va_space_size: u64,
        va_start_internal: u64,
        va_limit_internal: u64,
        va_mode: u32,
    }
    #[repr(C)]
    #[derive(Default)]
    struct MemoryAlloc {
        owner: u32,
        type_: u32,
        flags: u32,
        width: u32,
        height: u32,
        pitch: i32,
        attr: u32,
        attr2: u32,
        format: u32,
        compr_covg: u32,
        zcull_covg: u32,
        range_lo: u64,
        range_hi: u64,
        size: u64,
        alignment: u64,
        offset: u64,
        limit: u64,
        address: u64,
        ctag_offset: u32,
        h_va_space: u32,
        internal_flags: u32,
        tag: u32,
        numa_node: i32,
    }
    #[repr(C)]
    #[derive(Default)]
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
    const _: () = assert!(size_of::<Nvos21>() == 32);
    const _: () = assert!(size_of::<Nv0080Alloc>() == 56);
    const _: () = assert!(size_of::<MemoryAlloc>() == 128);
    const _: () = assert!(size_of::<Nvos33WithFd>() == 56);

    let Some(ctl) = open_device("/dev/nvidiactl") else {
        return;
    };
    let Some(gpu) = open_device("/dev/nvidia0") else {
        return;
    };
    let alloc = |root: u32, parent: u32, class: u32, params: Option<&mut [u8]>| {
        let mut p = Nvos21 {
            h_root: root,
            h_parent: parent,
            h_class: class,
            ..Nvos21::default()
        };
        if let Some(params) = params {
            p.p_alloc_parms = params.as_mut_ptr() as u64;
            p.params_size = params.len() as u32;
        }
        // SAFETY: `Nvos21` is `NVOS21_PARAMETERS`; the nested block outlives the call.
        let rc = unsafe { guest::ioctl(ctl.as_raw_fd(), nv_iowr(NV_ESC_RM_ALLOC, 32), &mut p) };
        assert_eq!((rc, p.status), (0, 0), "RM_ALLOC class {class:#x}");
        p.h_new
    };
    fn bytes<T>(v: &mut T) -> &mut [u8] {
        // SAFETY: a plain `repr(C)` parameter block viewed as its bytes.
        unsafe { core::slice::from_raw_parts_mut((v as *mut T).cast(), size_of::<T>()) }
    }

    let root = alloc(0, 0, NV01_ROOT_CLIENT, None);
    let mut ctl_fd = ctl.as_raw_fd();
    // SAFETY: `NV_ESC_REGISTER_FD` takes the control descriptor as one `int`.
    let rc = unsafe { guest::ioctl(gpu.as_raw_fd(), nv_iowr(NV_ESC_REGISTER_FD, 4), &mut ctl_fd) };
    assert_eq!(rc, 0, "REGISTER_FD");
    let mut device_params = Nv0080Alloc {
        h_client_share: root,
        ..Nv0080Alloc::default()
    };
    let h_device = alloc(root, root, NV01_DEVICE_0, Some(bytes(&mut device_params)));
    let mut sub_device_id = 0u32;
    alloc(
        root,
        h_device,
        NV20_SUBDEVICE_0,
        Some(bytes(&mut sub_device_id)),
    );
    let mut memory_params = MemoryAlloc {
        owner: root,
        type_: NVOS32_TYPE_NOTIFIER,
        flags: NVOS32_ALLOC_FLAGS_IGNORE_BANK_PLACEMENT
            | NVOS32_ALLOC_FLAGS_ALIGNMENT_FORCE
            | NVOS32_ALLOC_FLAGS_MEMORY_HANDLE_PROVIDED
            | NVOS32_ALLOC_FLAGS_MAP_NOT_REQUIRED,
        attr: NVOS32_ATTR_PHYSICALITY_ALLOW_NONCONTIGUOUS | NVOS32_ATTR_LOCATION_PCI,
        attr2: NVOS32_ATTR2_GPU_CACHEABLE_NO | NVOS32_ATTR2_ZBC_PREFER_NO_ZBC,
        format: KIND_GENERIC_MEMORY,
        size: LEN,
        alignment: PAGE,
        limit: LEN - 1,
        ..MemoryAlloc::default()
    };
    let memory = alloc(
        root,
        h_device,
        NV01_MEMORY_SYSTEM,
        Some(bytes(&mut memory_params)),
    );

    let mapfd = open_device("/dev/nvidiactl").expect("open the mapping descriptor");
    let mut map = Nvos33WithFd {
        h_client: root,
        h_device,
        h_memory: memory,
        length: LEN,
        fd: mapfd.as_raw_fd(),
        ..Nvos33WithFd::default()
    };
    // SAFETY: `Nvos33WithFd` is `nv_ioctl_nvos33_parameters_with_fd`.
    let rc = unsafe { guest::ioctl(ctl.as_raw_fd(), nv_iowr(NV_ESC_RM_MAP_MEMORY, 56), &mut map) };
    assert_eq!((rc, map.status), (0, 0), "RM_MAP_MEMORY");

    let warden_map = HostMapping::shared(&mapfd, LEN);
    let own = warden_map.0 as *mut u64;
    // SAFETY: `own` is a live shared mapping of `LEN` bytes until the guard drops.
    unsafe { own.write_volatile(0x1111) };

    let sb = Sandbox::new();
    let id = sb
        .plat
        .registry()
        .register_device(mapfd.try_clone().expect("dup mapfd").into())
        .expect("register /dev/nvidiactl");
    let at = GuestRange::new(AT, LEN);
    sb.plat
        .map(sb.space, at, device(id, 0, LEN), RW)
        .expect("map the RM_MAP_MEMORY descriptor");
    assert_eq!(sb.load(sb.space, AT), Ok(0x1111));
    assert_eq!(sb.store(sb.space, AT + 8, 0x2222), Exit::Syscall);
    assert_eq!(sb.store(sb.space, AT + LEN - 8, 0x3333), Exit::Syscall);
    // SAFETY: as above.
    unsafe {
        assert_eq!(own.add(1).read_volatile(), 0x2222);
        assert_eq!(own.add((LEN / 8 - 1) as usize).read_volatile(), 0x3333);
    }

    sb.plat.unmap(sb.space, at).expect("unmap");
    assert_eq!(sb.load(sb.space, AT), Err(fault(AT)));
}

/// Opens a device node read-write, or `None` with a skip line where it does not
/// exist. Any other error fails the test.
#[cfg(target_arch = "x86_64")]
fn open_device(path: &str) -> Option<File> {
    match fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => Some(file),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipped: no {path} on this host");
            None
        }
        Err(e) => panic!("open {path}: {e}"),
    }
}

/// A shared mapping in the test process, unmapped on drop (also on unwind).
#[cfg(target_arch = "x86_64")]
struct HostMapping(u64, u64);

#[cfg(target_arch = "x86_64")]
impl HostMapping {
    fn shared(file: &File, len: u64) -> Self {
        let addr = guest::mmap_shared(file.as_raw_fd(), len);
        assert!(addr > 0, "mmap: {addr}");
        Self(addr as u64, len)
    }
}

#[cfg(target_arch = "x86_64")]
impl Drop for HostMapping {
    fn drop(&mut self) {
        guest::munmap(self.0, self.1);
    }
}
