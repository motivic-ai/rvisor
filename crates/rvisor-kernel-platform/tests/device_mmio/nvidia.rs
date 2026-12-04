use std::fs::{self, File};
use std::os::fd::AsRawFd;

use rvisor_kernel_core::{Exit, GuestRange, Platform, PlatformError};
use rvisor_kernel_platform::PtracePlatform;

use crate::helpers::{PAGE, RW, Sandbox, device, guest};

/// On a host with the NVIDIA driver loaded: `/dev/nvidia-uvm` maps in a stub at
/// address == offset when `UVM_INITIALIZE` carried the multi-process sharing
/// flag, and is refused without it. Skipped where the device node is absent;
/// the one recorded run is in `BENCHMARKS.md`, "Device-descriptor mappings on a
/// real NVIDIA driver".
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
struct HostMapping(u64, u64);

impl HostMapping {
    fn shared(file: &File, len: u64) -> Self {
        let addr = guest::mmap_shared(file.as_raw_fd(), len);
        assert!(addr > 0, "mmap: {addr}");
        Self(addr as u64, len)
    }
}

impl Drop for HostMapping {
    fn drop(&mut self) {
        guest::munmap(self.0, self.1);
    }
}
