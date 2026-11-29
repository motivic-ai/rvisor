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
    const UVM_INITIALIZE: u64 = 0x3000_0001;
    const UVM_VALIDATE_VA_RANGE: u64 = 0x48;
    const MULTI_PROCESS_SHARING_MODE: u64 = 0x2;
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
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/nvidia-uvm")
            .ok()?;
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
    let Some(shared) = open(MULTI_PROCESS_SHARING_MODE) else {
        eprintln!("skipped: no /dev/nvidia-uvm on this host");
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
