//! `MapSource::Device`: a registered host descriptor is mapped into a live
//! guest address space at an exact file offset, on `PtracePlatform` and
//! `SeccompTrapPlatform`.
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
use std::sync::mpsc;
use std::time::Duration;

use rvisor_kernel_arch::Regs;
use rvisor_kernel_core::{
    CacheMode, DeviceRange, Exit, ExtentRun, GuestRange, Host, MapSource, Platform, PlatformError,
    Prot, SpaceId, VcpuConfig, VcpuId,
};
use rvisor_kernel_platform::{BackingRegistry, LinuxHost, PtracePlatform};

const PAGE: u64 = 4096;
const CODE_ADDR: u64 = 0x0040_0000;
/// Guest address of the device mapping and, as `/dev/nvidia-uvm` requires, its file offset.
const DEV_ADDR: u64 = 0x1000_0000;
const DEV_LEN: u64 = 4 * PAGE;
const RW: Prot = Prot::READ.union(Prot::WRITE);

/// Guest code: `store` at offset 0 writes the value register through the
/// pointer register and traps; `load` at [`guest::LOAD`] reads it back and traps;
/// [`guest::SPIN`] increments the word at the pointer for ever.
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
mod guest {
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
trait Backend: Platform + Sized {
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

    fn bus_error(addr: u64) -> Exit {
        // The arm64 `ptrace` backend still folds it into a fault with unknown access.
        if cfg!(target_arch = "aarch64") {
            return Exit::Fault {
                addr,
                access: rvisor_kernel_core::Access::UNKNOWN,
            };
        }
        use rvisor_kernel_abi::signal::{BUS_ADRERR, SIGBUS};
        Exit::Signal(rvisor_kernel_core::SignalInfo {
            signo: SIGBUS,
            code: BUS_ADRERR,
            addr,
        })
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
struct Sandbox<P> {
    host: LinuxHost,
    plat: P,
    space: SpaceId,
    vcpu: VcpuId,
    dev: File,
    dev_name: String,
    device_id: u32,
}

impl<P: Backend> Sandbox<P> {
    fn new() -> Self {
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

    #[track_caller]
    fn load_faults(&self, space: SpaceId, addr: u64) {
        assert_fault(self.load(space, addr).expect_err("load faults"), addr);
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

fn unique_name(prefix: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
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

fn extent(region: rvisor_kernel_core::RegionId, len: u64) -> MapSource {
    MapSource::Extents(ExtentRun {
        region,
        offset: 0,
        len,
    })
}

fn new_space<P: Platform>(host: &LinuxHost, plat: &P) -> SpaceId {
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

fn device(device_id: u32, offset: u64, len: u64) -> MapSource {
    MapSource::Device(DeviceRange {
        device_id,
        offset,
        len,
        cache_mode: CacheMode::Uncached,
    })
}

/// A fault at `addr` (systrap reports the access, `ptrace` does not).
#[track_caller]
fn assert_fault(exit: Exit, addr: u64) {
    assert!(
        matches!(exit, Exit::Fault { addr: a, .. } if a == addr),
        "expected a fault at {addr:#x}, got {exit:?}"
    );
}

/// Targets of every descriptor open in the stub process of `space`.
fn stub_fds<P: Backend>(plat: &P, space: SpaceId) -> Vec<String> {
    let pid = plat.stub_pid(space).expect("live stub");
    fs::read_dir(format!("/proc/{pid}/fd"))
        .expect("read stub fd dir")
        .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
        .map(|target| target.to_string_lossy().into_owned())
        .collect()
}

/// One `#[test]` per backend for each generic test below.
macro_rules! backend_tests {
    ($($name:ident),* $(,)?) => {
        mod ptrace {
            $(#[test]
            fn $name() {
                super::$name::<rvisor_kernel_platform::PtracePlatform>();
            })*
        }
        mod systrap {
            $(#[test]
            fn $name() {
                super::$name::<rvisor_kernel_platform::SeccompTrapPlatform>();
            })*
        }
    };
}

backend_tests!(
    device_mmio_guest_reads_and_writes_at_offset_equal_to_address,
    device_mmio_protect_and_partial_unmap,
    device_mmio_protect_and_unmap_while_another_vcpu_runs,
    device_mmio_mapping_past_the_end_of_the_device_is_a_bus_error,
    device_mmio_extent_faults_stay_faults,
    device_mmio_teardown_with_live_mappings_and_no_descriptor_leak,
    device_mmio_rejects_bad_ranges_and_reserved_holes,
);

fn device_mmio_guest_reads_and_writes_at_offset_equal_to_address<P: Backend>() {
    let sb = Sandbox::<P>::new();
    assert!(sb.plat.caps().device_mapping);

    let at = GuestRange::new(DEV_ADDR, DEV_LEN);
    sb.load_faults(sb.space, DEV_ADDR);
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
    sb.load_faults(sb.space, DEV_ADDR + 0x10);
    assert_fault(sb.store(sb.space, addr, 1), addr);
    assert_eq!(sb.host_read(addr), 0xcafe_f00d_dead_beef);
}

fn device_mmio_protect_and_partial_unmap<P: Backend>() {
    let sb = Sandbox::<P>::new();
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
    assert_fault(sb.store(sb.space, page(1), 7), page(1));
    assert_eq!(sb.load(sb.space, page(1)), Ok(0x101));
    assert_eq!(sb.host_read(page(1)), 0x101);

    // No access, then writable again.
    sb.plat
        .protect(sb.space, GuestRange::new(page(1), PAGE), Prot::NONE)
        .expect("protect NONE");
    sb.load_faults(sb.space, page(1));
    sb.plat
        .protect(sb.space, GuestRange::new(page(1), PAGE), RW)
        .expect("protect RW");
    assert_eq!(sb.store(sb.space, page(1), 0x201), Exit::Syscall);
    assert_eq!(sb.host_read(page(1)), 0x201);

    // Unmap the middle: the pages on either side keep their own offsets.
    sb.plat
        .unmap(sb.space, GuestRange::new(page(1), 2 * PAGE))
        .expect("unmap middle");
    sb.load_faults(sb.space, page(1));
    sb.load_faults(sb.space, page(2));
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

/// A second vCPU of the space keeps writing a device page while `protect`,
/// `unmap` and `map` change the pages beside it; a `protect` of its own page
/// stops it at once.
fn device_mmio_protect_and_unmap_while_another_vcpu_runs<P: Backend>() {
    let sb = Sandbox::<P>::new();
    let page = |i: u64| DEV_ADDR + i * PAGE;
    sb.map_device(sb.space, GuestRange::new(DEV_ADDR, DEV_LEN), RW)
        .expect("map device");
    for i in 0..3 {
        sb.host_write(page(i), 0x100 + i);
    }

    std::thread::scope(|s| {
        let (vcpu_tx, vcpu_rx) = mpsc::channel();
        let (exit_tx, exit_rx) = mpsc::channel();
        let (plat, space) = (&sb.plat, sb.space);
        s.spawn(move || {
            let vcpu = plat
                .new_vcpu(&VcpuConfig {
                    id: VcpuId(2),
                    ..VcpuConfig::default()
                })
                .expect("new_vcpu");
            vcpu_tx.send(vcpu).expect("send vcpu");
            let mut regs = guest::regs(CODE_ADDR + guest::SPIN, page(3), 0);
            let exit = plat.run(vcpu, space, &mut regs);
            plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
            exit_tx.send(exit).expect("send exit");
        });
        let spinner = vcpu_rx.recv().expect("spinner vcpu");
        // A failed assertion below must not leave the scope waiting on the spinner.
        struct KickOnDrop<'a, P: Platform>(&'a P, VcpuId);
        impl<P: Platform> Drop for KickOnDrop<'_, P> {
            fn drop(&mut self) {
                let _ = self.0.kick(self.1);
            }
        }
        let _stop = KickOnDrop(&sb.plat, spinner);
        let running = || {
            let before = sb.host_read(page(3));
            (0..1000).any(|_| {
                std::thread::sleep(Duration::from_millis(5));
                sb.host_read(page(3)) != before
            })
        };
        assert!(running(), "the spinning vCPU never ran");

        for round in 0..20 {
            let one = |i: u64| GuestRange::new(page(i), PAGE);
            sb.plat
                .protect(sb.space, one(1), Prot::READ)
                .expect("protect READ");
            assert_fault(sb.store(sb.space, page(1), round), page(1));
            assert_eq!(sb.load(sb.space, page(1)), Ok(0x101));
            sb.plat
                .protect(sb.space, one(1), Prot::NONE)
                .expect("protect NONE");
            sb.load_faults(sb.space, page(1));
            sb.plat.protect(sb.space, one(1), RW).expect("protect RW");
            assert_eq!(sb.store(sb.space, page(1), 0x101), Exit::Syscall);

            sb.plat.unmap(sb.space, one(2)).expect("unmap page 2");
            sb.load_faults(sb.space, page(2));
            sb.map_device(sb.space, one(2), RW).expect("remap page 2");
            assert_eq!(sb.load(sb.space, page(2)), Ok(0x102));
            assert_eq!(sb.load(sb.space, page(0)), Ok(0x100));
            assert!(exit_rx.try_recv().is_err(), "the spinning vCPU stopped");
        }
        assert!(running(), "the spinning vCPU stopped running");

        // Read-only under the running vCPU: its next increment faults.
        sb.plat
            .protect(sb.space, GuestRange::new(page(3), PAGE), Prot::READ)
            .expect("protect the spinner's page");
        let exit = exit_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the spinning vCPU did not stop");
        assert_fault(exit.expect("run"), page(3));
        let frozen = sb.host_read(page(3));
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(sb.host_read(page(3)), frozen);
    });
}

fn device_mmio_mapping_past_the_end_of_the_device_is_a_bus_error<P: Backend>() {
    let sb = Sandbox::<P>::new();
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

    // Past the end the host raises SIGBUS at an address that is still mapped
    // read-write, for loads and stores alike.
    assert_eq!(sb.load(sb.space, page(2)), Err(P::bus_error(page(2))));
    assert_eq!(
        sb.store(sb.space, page(3) + 8, 1),
        P::bus_error(page(3) + 8)
    );
    let vmas = sb.stub_device_vmas(sb.space);
    assert_eq!(vmas.len(), 1, "{vmas:?}");
    assert!(vmas[0].contains(" rw-s "), "{vmas:?}");
    assert_eq!(sb.store(sb.space, page(0), 5), Exit::Syscall);
    assert_eq!(sb.load(sb.space, page(0)), Ok(5));
}

/// The `SIGBUS` split leaves extents alone: a `memfd` extent cannot be mapped
/// past its backing, and a protection fault in one is still `Exit::Fault`.
/// Only a backing shrunk under its mapping (a read-only file truncated by the
/// host) raises a host `SIGBUS`, reported as one except by arm64 `ptrace`.
fn device_mmio_extent_faults_stay_faults<P: Backend>() {
    let sb = Sandbox::<P>::new();
    let at = GuestRange::new(DEV_ADDR, 2 * PAGE);
    let region = sb.host.alloc_backing(PAGE as usize).expect("alloc_backing");
    assert_eq!(
        sb.plat.map(sb.space, at, extent(region.id, 2 * PAGE), RW),
        Err(PlatformError::InvalidArgument)
    );
    sb.plat
        .map(
            sb.space,
            GuestRange::new(DEV_ADDR, PAGE),
            extent(region.id, PAGE),
            Prot::READ,
        )
        .expect("map extent");
    assert_eq!(sb.load(sb.space, DEV_ADDR + 8), Ok(0));
    assert_fault(sb.store(sb.space, DEV_ADDR + 8, 1), DEV_ADDR + 8);
    sb.load_faults(sb.space, DEV_ADDR + PAGE);

    let name = unique_name("rvisor-device-mmio-file");
    let file = memfd(&name, PAGE);
    let read_only = File::open(format!("/proc/self/fd/{}", file.as_raw_fd())).expect("reopen");
    let source = sb
        .host
        .register_readonly_file(read_only)
        .expect("register file");
    let file_region = sb
        .host
        .map_readonly_private(source, 0, PAGE as usize)
        .expect("map file");
    let file_at = GuestRange::new(DEV_ADDR + PAGE, PAGE);
    sb.plat
        .map(sb.space, file_at, extent(file_region.id, PAGE), Prot::READ)
        .expect("map file extent");
    assert_eq!(sb.load(sb.space, file_at.start), Ok(0));
    file.set_len(0).expect("truncate file");
    let addr = file_at.start + 0x18;
    assert_eq!(sb.load(sb.space, addr), Err(P::bus_error(addr)));
}

fn device_mmio_teardown_with_live_mappings_and_no_descriptor_leak<P: Backend>() {
    let mut sb = Sandbox::<P>::new();
    let at = GuestRange::new(DEV_ADDR, DEV_LEN);
    let registry = sb.plat.registry();
    let own_fds_only = |sb: &Sandbox<P>, space: SpaceId| {
        let fds = stub_fds(&sb.plat, space);
        // A stub that shares the warden's table also sees the test's own handles.
        if let Some(own) = P::stub_fds_are_its_own(&fds) {
            assert!(own, "{fds:?}");
            assert!(!fds.iter().any(|fd| fd.contains(&sb.dev_name)), "{fds:?}");
        }
    };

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

    // Mapped many times over, a device descriptor is never kept in a stub.
    for _ in 0..100 {
        sb.map_device(other, at, RW).expect("map again");
    }
    for space in [sb.space, other] {
        own_fds_only(&sb, space);
    }

    // Destroy one space with its device mapping still present.
    let destroyed_pid = sb.plat.stub_pid(sb.space).expect("live stub");
    sb.plat
        .destroy_address_space(sb.space)
        .expect("destroy with live mapping");
    // `SIGKILL` tears down the stub's address space and descriptors immediately;
    // backends with non-blocking reap queues may keep the dead PID as a zombie
    // until a later sweep or `drop(plat)`.
    let dead_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let status = std::fs::read_to_string(format!("/proc/{destroyed_pid}/status"));
        let is_dead = match status {
            Err(_) => true,
            Ok(s) => s
                .lines()
                .any(|l| l.starts_with("State:\tZ") || l.starts_with("State:\tX")),
        };
        if is_dead {
            break;
        }
        assert!(
            std::time::Instant::now() < dead_deadline,
            "destroyed stub {destroyed_pid} stayed alive after destroy_address_space"
        );
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert_eq!(sb.host_read(DEV_ADDR), 0xaaaa);
    assert_eq!(sb.load(other, DEV_ADDR), Ok(0xaaaa));

    // Unregister and close the test's own handle (by replacing it): no stub
    // descriptor names the device.
    assert!(registry.unregister_device(sb.device_id));
    assert!(!registry.unregister_device(sb.device_id));
    sb.dev = File::open("/dev/null").expect("open /dev/null");
    own_fds_only(&sb, other);
    let fds = stub_fds(&sb.plat, other);
    assert!(!fds.iter().any(|fd| fd.contains(&sb.dev_name)), "{fds:?}");

    // The id is dead for new mappings, in a space made later too; the mapping
    // made earlier lives until unmapped.
    assert_eq!(
        sb.map_device(other, GuestRange::new(DEV_ADDR + DEV_LEN, PAGE), RW),
        Err(PlatformError::InvalidArgument)
    );
    let later = new_space(&sb.host, &sb.plat);
    assert_eq!(
        sb.map_device(later, at, RW),
        Err(PlatformError::InvalidArgument)
    );
    sb.plat.destroy_address_space(later).expect("destroy later");
    assert_eq!(sb.store(other, DEV_ADDR + 8, 0xbbbb), Exit::Syscall);
    assert_eq!(sb.load(other, DEV_ADDR + 8), Ok(0xbbbb));
    assert_eq!(sb.stub_device_vmas(other).len(), 1);
    sb.plat.unmap(other, at).expect("unmap after unregister");
    assert!(sb.stub_device_vmas(other).is_empty());
    sb.load_faults(other, DEV_ADDR);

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
    assert!(!std::path::Path::new(&format!("/proc/{destroyed_pid}")).exists());
    assert!(!std::path::Path::new(&format!("/proc/{stub_pid}")).exists());
}

fn device_mmio_rejects_bad_ranges_and_reserved_holes<P: Backend>() {
    let sb = Sandbox::<P>::new();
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

    let sb = Sandbox::<PtracePlatform>::new();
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
    sb.load_faults(sb.space, UVM_VA);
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

    let sb = Sandbox::<PtracePlatform>::new();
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
    sb.load_faults(sb.space, AT);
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

/// Syscall-site patching (systrap, x86-64) never touches a device range: a hot
/// `mov $nr, %eax; syscall` in a device page keeps trapping, the stub keeps
/// mapping the device there, and `protect` / `unmap` / `map` over it leave the
/// patch index able to patch the extent that takes its place.
#[cfg(target_arch = "x86_64")]
#[test]
fn device_mmio_systrap_device_pages_are_never_patched() {
    use rvisor_kernel_platform::{SeccompTrapConfig, SeccompTrapPlatform};

    const THRESHOLD: u32 = 2;
    const SYS_GETPID: u64 = 39;
    const SITE: [u8; 7] = [0xb8, 39, 0, 0, 0, 0x0f, 0x05]; // mov $39, %eax; syscall
    /// A page that is an extent first, then the device, then an extent again.
    const SWAP: u64 = DEV_ADDR - PAGE;
    let rx = Prot::READ.union(Prot::EXEC);

    let registry = Arc::new(BackingRegistry::new());
    let config = SeccompTrapConfig::default().with_patch_threshold(THRESHOLD);
    let plat = SeccompTrapPlatform::with_registry_and_config(Arc::clone(&registry), config)
        .expect("SeccompTrapPlatform");
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let space = new_space(&host, &plat);
    if !plat
        .debug_stub_layout(space)
        .is_some_and(|l| l.has_fsgsbase)
    {
        eprintln!("skipping: no FSGSBASE, patching is off");
        return;
    }
    let vcpu = plat.new_vcpu(&VcpuConfig::default()).expect("new_vcpu");
    let stats = || plat.debug_usertrap_stats(space).expect("usertrap stats");
    let mapping = |addr: u64| {
        let pid = plat.stub_pid(space).expect("live stub");
        let want = format!("{addr:08x}-");
        fs::read_to_string(format!("/proc/{pid}/maps"))
            .expect("read stub maps")
            .lines()
            .find(|l| l.starts_with(&want))
            .unwrap_or_default()
            .to_owned()
    };
    let hammer = |addr: u64, n: u32| {
        for _ in 0..n {
            let mut regs = guest::regs(addr, 0, 0);
            assert_eq!(plat.run(vcpu, space, &mut regs), Ok(Exit::Syscall));
            assert_eq!(regs.orig_rax, SYS_GETPID);
            assert_eq!(regs.rip, addr + 7);
        }
    };

    let dev_name = unique_name("rvisor-device-mmio-text");
    let dev = memfd(&dev_name, DEV_ADDR + DEV_LEN);
    for offset in [SWAP, DEV_ADDR, DEV_ADDR + PAGE] {
        dev.write_all_at(&SITE, offset).expect("pwrite site");
    }
    let device_id = registry.register_device_for_test(dev.try_clone().expect("dup").into());
    let dev_at = GuestRange::new(DEV_ADDR, 2 * PAGE);
    plat.map(space, dev_at, device(device_id, DEV_ADDR, dev_at.len), rx)
        .expect("map device text");

    let text = host.alloc_backing(PAGE as usize).expect("alloc text");
    // SAFETY: `text.base` is a fresh writable mapping of one page.
    unsafe { core::ptr::copy_nonoverlapping(SITE.as_ptr(), text.base as *mut u8, SITE.len()) };
    let swap_at = GuestRange::new(SWAP, PAGE);
    plat.map(space, swap_at, extent(text.id, PAGE), rx)
        .expect("map extent text");

    // The extent's site patches; the device's never does, however hot.
    hammer(SWAP, THRESHOLD + 2);
    assert_eq!(stats().patched_sites, 1);
    assert!(
        mapping(SWAP).contains("rvisor-usertrap"),
        "{}",
        mapping(SWAP)
    );
    let before = stats().sigsys_exits;
    hammer(DEV_ADDR, 50 * THRESHOLD);
    hammer(DEV_ADDR + PAGE, 50 * THRESHOLD);
    assert_eq!(stats().patched_sites, 1);
    assert_eq!(stats().sigsys_exits, before + 100 * u64::from(THRESHOLD));
    assert!(
        mapping(DEV_ADDR).contains(&dev_name),
        "{}",
        mapping(DEV_ADDR)
    );

    // The device mapped over the patched page drops the patch, and the page then
    // never patches; `protect` and `unmap` over device text change nothing.
    plat.map(space, swap_at, device(device_id, SWAP, PAGE), rx)
        .expect("map device over patched page");
    assert_eq!(stats().patched_sites, 0);
    assert!(mapping(SWAP).contains(&dev_name), "{}", mapping(SWAP));
    hammer(SWAP, 10 * THRESHOLD);
    plat.protect(space, dev_at, Prot::READ).expect("protect r");
    assert_fault(
        plat.run(vcpu, space, &mut guest::regs(DEV_ADDR, 0, 0))
            .expect("run"),
        DEV_ADDR,
    );
    plat.protect(space, dev_at, rx).expect("protect rx");
    plat.unmap(space, GuestRange::new(DEV_ADDR + PAGE, PAGE))
        .expect("unmap device page");
    hammer(DEV_ADDR, 10 * THRESHOLD);
    hammer(SWAP, 10 * THRESHOLD);
    assert_eq!(stats().patched_sites, 0);

    // An extent mapped back where the device was counts afresh and patches.
    plat.map(space, swap_at, extent(text.id, PAGE), rx)
        .expect("map extent over device");
    hammer(SWAP, THRESHOLD + 2);
    assert_eq!(stats().patched_sites, 1);
    assert!(
        mapping(SWAP).contains("rvisor-usertrap"),
        "{}",
        mapping(SWAP)
    );
    assert!(
        mapping(DEV_ADDR).contains(&dev_name),
        "{}",
        mapping(DEV_ADDR)
    );

    // Neither the device nor the extent backing ever held patched bytes.
    let mut now = [0u8; 7];
    for offset in [SWAP, DEV_ADDR, DEV_ADDR + PAGE] {
        dev.read_exact_at(&mut now, offset).expect("pread");
        assert_eq!(now, SITE, "device bytes at {offset:#x}");
    }
    // SAFETY: `text.base` is a live mapping of one page.
    unsafe { core::ptr::copy_nonoverlapping(text.base as *const u8, now.as_mut_ptr(), 7) };
    assert_eq!(now, SITE, "extent backing bytes");

    plat.destroy_vcpu(vcpu).expect("destroy_vcpu");
    plat.destroy_address_space(space).expect("destroy space");
}
