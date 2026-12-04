use std::fs::{self, File};
use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_arch::Regs;
use rvisor_kernel_core::{
    CacheMode, DeviceRange, Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError,
    Prot, RegionId, SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, PtracePlatform};

pub const PAGE: u64 = 4096;
pub const CODE_ADDR: u64 = 0x0040_0000;
/// Guest address of the device mapping and, as `/dev/nvidia-uvm` requires, its file offset.
pub const DEV_ADDR: u64 = 0x1000_0000;
pub const DEV_LEN: u64 = 4 * PAGE;
pub const RW: Prot = Prot::READ.union(Prot::WRITE);

/// Guest code: `store` at offset 0 writes the value register through the
/// pointer register and traps; `load` at [`guest::LOAD`] reads it back and traps;
/// [`guest::SPIN`] increments the word at the pointer for ever.
/// The raw system call helpers below it run in the test process, not the guest.
#[cfg(target_arch = "x86_64")]
pub mod guest {
    use rvisor_kernel_arch::x86_64::X86_64;
    use rvisor_kernel_arch::{Arch, Regs};

    pub const CODE: &[u8] = &[
        0x48, 0x89, 0x37, // mov %rsi, (%rdi)
        0x0f, 0x05, // syscall
        0x48, 0x8b, 0x37, // mov (%rdi), %rsi
        0x0f, 0x05, // syscall
        0x48, 0xff, 0x07, // 1: incq (%rdi)
        0xeb, 0xfb, // jmp 1b
    ];
    pub const LOAD: u64 = 5;
    pub const SPIN: u64 = 10;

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
pub mod guest {
    use rvisor_kernel_arch::arm64::Arm64;
    use rvisor_kernel_arch::{Arch, Regs};

    pub const CODE: &[u8] = &[
        0x01, 0x00, 0x00, 0xf9, // str x1, [x0]
        0x01, 0x00, 0x00, 0xd4, // svc #0
        0x01, 0x00, 0x40, 0xf9, // ldr x1, [x0]
        0x01, 0x00, 0x00, 0xd4, // svc #0
        0x01, 0x00, 0x40, 0xf9, // 1: ldr x1, [x0]
        0x21, 0x04, 0x00, 0x91, // add x1, x1, #1
        0x01, 0x00, 0x00, 0xf9, // str x1, [x0]
        0xfd, 0xff, 0xff, 0x17, // b 1b
    ];
    pub const LOAD: u64 = 8;
    pub const SPIN: u64 = 16;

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

/// What the tests need of a backend beyond [`Platform`].
pub trait Backend: Platform + Sized {
    fn create(registry: Arc<BackingRegistry>) -> Self;
    fn registry(&self) -> Arc<BackingRegistry>;
    fn stub_pid(&self, space: SpaceId) -> Option<i32>;
    /// Whether the descriptors open in a stub (their `/proc/<pid>/fd` targets)
    /// are exactly the backend's own, or `None` where the stub shares the
    /// warden's descriptor table.
    fn stub_fds_are_its_own(fds: &[String]) -> Option<bool>;
    /// What a host `SIGBUS` (`BUS_ADRERR`) at `addr` is reported as.
    fn bus_error(addr: u64) -> Exit {
        use rvisor_kernel_abi::signal::{BUS_ADRERR, SIGBUS};
        Exit::Signal(rvisor_kernel_core::SignalInfo {
            signo: SIGBUS,
            code: BUS_ADRERR,
            addr,
        })
    }
}

impl Backend for PtracePlatform {
    fn create(registry: Arc<BackingRegistry>) -> Self {
        PtracePlatform::with_registry(registry).expect("PtracePlatform")
    }

    fn registry(&self) -> Arc<BackingRegistry> {
        PtracePlatform::registry(self)
    }

    fn stub_pid(&self, space: SpaceId) -> Option<i32> {
        PtracePlatform::stub_pid(self, space)
    }

    fn stub_fds_are_its_own(fds: &[String]) -> Option<bool> {
        // x86-64 stubs have their own table: the control socket and nothing else.
        (cfg!(target_arch = "x86_64")).then(|| fds.len() == 1 && fds[0].starts_with("socket:"))
    }
}

impl Backend for rvisor_kernel_platform::SeccompTrapPlatform {
    fn create(registry: Arc<BackingRegistry>) -> Self {
        Self::with_registry(registry).expect("SeccompTrapPlatform")
    }

    fn registry(&self) -> Arc<BackingRegistry> {
        Self::registry(self)
    }

    fn stub_pid(&self, space: SpaceId) -> Option<i32> {
        Self::stub_pid(self, space)
    }

    fn stub_fds_are_its_own(fds: &[String]) -> Option<bool> {
        // The control socket, the MM reply memfd, the usertrap memfd (x86-64, once a
        // site is patched) and the cached extent backings (`LinuxHost::alloc_backing`).
        let own = |fd: &String| {
            fd.starts_with("socket:")
                || fd.starts_with("/memfd:rvisor-systrap-reply ")
                || fd.starts_with("/memfd:rvisor-arm64-systrap-reply ")
                || fd.starts_with("/memfd:rvisor-usertrap ")
                || fd.starts_with("/memfd:rvisor-backing ")
        };
        Some(fds.iter().all(own))
    }
}

/// One platform with one guest address space, one vCPU and one registered
/// stand-in device.
pub struct Sandbox<P> {
    pub host: LinuxHost,
    pub plat: P,
    pub space: SpaceId,
    pub vcpu: VcpuId,
    pub dev: File,
    pub dev_name: String,
    pub device_id: u32,
}

impl<P: Backend> Sandbox<P> {
    pub fn new() -> Self {
        let dev_name = unique_name("rvisor-device-mmio");
        let dev = memfd(&dev_name, DEV_ADDR + DEV_LEN);

        let registry = Arc::new(BackingRegistry::new());
        let host = LinuxHost::with_registry(Arc::clone(&registry));
        let plat = P::create(Arc::clone(&registry));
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

    pub fn map_device(
        &self,
        space: SpaceId,
        at: GuestRange,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        self.plat
            .map(space, at, device(self.device_id, at.start, at.len), prot)
    }

    pub fn store(&self, space: SpaceId, addr: u64, value: u64) -> Exit {
        let mut regs = guest::regs(CODE_ADDR, addr, value);
        self.plat.run(self.vcpu, space, &mut regs).expect("run")
    }

    pub fn load(&self, space: SpaceId, addr: u64) -> Result<u64, Exit> {
        let mut regs: Regs = guest::regs(CODE_ADDR + guest::LOAD, addr, 0);
        match self.plat.run(self.vcpu, space, &mut regs).expect("run") {
            Exit::Syscall => Ok(guest::value(&regs)),
            exit => Err(exit),
        }
    }

    #[track_caller]
    pub fn load_faults(&self, space: SpaceId, addr: u64) {
        assert_fault(self.load(space, addr).expect_err("load faults"), addr);
    }

    pub fn host_read(&self, offset: u64) -> u64 {
        let mut buf = [0u8; 8];
        self.dev.read_exact_at(&mut buf, offset).expect("pread");
        u64::from_le_bytes(buf)
    }

    pub fn host_write(&self, offset: u64, value: u64) {
        self.dev
            .write_all_at(&value.to_le_bytes(), offset)
            .expect("pwrite");
    }

    /// `/proc/<stub>/maps` lines that name the stand-in device.
    pub fn stub_device_vmas(&self, space: SpaceId) -> Vec<String> {
        let pid = self.plat.stub_pid(space).expect("live stub");
        fs::read_to_string(format!("/proc/{pid}/maps"))
            .expect("read stub maps")
            .lines()
            .filter(|line| line.contains(&self.dev_name))
            .map(str::to_owned)
            .collect()
    }
}

pub fn unique_name(prefix: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

/// A sparse `memfd` of `len` bytes.
pub fn memfd(name: &str, len: u64) -> File {
    let c_name = std::ffi::CString::new(name).expect("memfd name");
    let fd = guest::memfd_create(&c_name);
    assert!(fd >= 0, "memfd_create failed: {fd}");
    // SAFETY: `memfd_create` returned a fresh descriptor that nothing else owns.
    let file = File::from(unsafe { OwnedFd::from_raw_fd(fd as i32) });
    file.set_len(len).expect("size memfd");
    file
}

pub fn extent(region: RegionId, len: u64) -> MapSource {
    MapSource::Extents(ExtentRun {
        region,
        offset: 0,
        len,
    })
}

pub fn new_space<P: Platform>(host: &LinuxHost, plat: &P) -> SpaceId {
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
        extent(code.id, PAGE),
        Prot::READ.union(Prot::EXEC),
    )
    .expect("map code");
    space
}

pub fn device(device_id: u32, offset: u64, len: u64) -> MapSource {
    MapSource::Device(DeviceRange {
        device_id,
        offset,
        len,
        cache_mode: CacheMode::Uncached,
    })
}

/// A fault at `addr` (systrap reports the access, `ptrace` does not).
#[track_caller]
pub fn assert_fault(exit: Exit, addr: u64) {
    assert!(
        matches!(exit, Exit::Fault { addr: a, .. } if a == addr),
        "expected a fault at {addr:#x}, got {exit:?}"
    );
}

/// Targets of every descriptor open in the stub process of `space`.
pub fn stub_fds<P: Backend>(plat: &P, space: SpaceId) -> Vec<String> {
    let pid = plat.stub_pid(space).expect("live stub");
    fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("read stub fd dir")
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .map(|target| target.to_string_lossy().into_owned())
        .collect()
}
