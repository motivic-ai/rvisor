use core::ffi::{c_int, c_long};
use rvisor_kernel_core::{Host, PlatformError};
use rvisor_kernel_platform::kvm::arm64::{Arm64, Arm64VcpuConfig, Arm64VmConfig};
use rvisor_kernel_platform::{
    BackingRegistry, DirtyPage, GuestRam, Kicker, Kvm, LinuxHost, Machine, MachineArch,
    dirty_page_bytes,
};
use std::collections::BTreeSet;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub(crate) const RAM_GPA: u64 = 0x4000_0000;
// Disjoint second slot GPA aligned to 4 KiB, 16 KiB, and 64 KiB host page sizes.
pub(crate) const SLOT1_GPA: u64 = 0x5000_0000;
// Multiple of 4 KiB, 16 KiB, and 64 KiB host page sizes.
pub(crate) const RAM_LEN: usize = 64 * 1024;
pub(crate) const GIC_DIST_GPA: u64 = 0x0800_0000;
pub(crate) const GIC_REDIST_GPA: u64 = 0x080a_0000;
pub(crate) const IPA_BITS: u8 = 40;
pub(crate) const MMIO_A: u64 = 0x0900_0000;
pub(crate) const MMIO_B: u64 = 0x0900_1000;
pub(crate) const NISV_FAULT_GPA: u64 = 0x0a00_0120;

const EFD_CLOEXEC: c_int = 0x80000;
const EFD_NONBLOCK: c_int = 0x800;
pub(crate) const SYS_MEMFD_CREATE: c_long = 279;
pub(crate) const MFD_CLOEXEC: c_long = 0x0001;
pub(crate) const MFD_HUGETLB: c_long = 0x0004;
pub(crate) const MFD_HUGE_2MB: c_long = 21 << 26;

pub(crate) const DEFAULT_VM_CFG: Arm64VmConfig = Arm64VmConfig {
    ipa_bits: IPA_BITS,
    gic_dist_addr: GIC_DIST_GPA,
    gic_redist_addr: GIC_REDIST_GPA,
    cpu_tag: None,
};

unsafe extern "C" {
    fn eventfd(initval: u32, flags: c_int) -> c_int;
    pub(crate) fn syscall(num: c_long, ...) -> c_long;
}

pub(crate) fn new_eventfd(nonblock: bool) -> OwnedFd {
    let flags = if nonblock {
        EFD_CLOEXEC | EFD_NONBLOCK
    } else {
        EFD_CLOEXEC
    };
    // SAFETY: `eventfd(2)` takes integer flags and returns a new fd or `-1`.
    let raw = unsafe { eventfd(0, flags) };
    assert!(
        raw >= 0,
        "eventfd failed: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `raw` is a freshly created valid owned file descriptor.
    unsafe { OwnedFd::from_raw_fd(raw) }
}

pub(crate) fn try_kvm() -> Option<Kvm> {
    match Kvm::open() {
        Ok(kvm) => Some(kvm),
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 KVM test: /dev/kvm not available on this host");
            None
        }
        Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
    }
}

pub(crate) struct KickOnDrop {
    kicker: Kicker,
    armed: bool,
}

impl KickOnDrop {
    pub(crate) fn new(kicker: Kicker) -> Self {
        Self {
            kicker,
            armed: true,
        }
    }

    pub(crate) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for KickOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.kicker.kick();
        }
    }
}

pub(crate) fn dirty_page_size() -> usize {
    let bytes = dirty_page_bytes();
    assert!(
        bytes >= 4096 && bytes.is_power_of_two(),
        "unexpected dirty_page_bytes: {bytes}"
    );
    usize::try_from(bytes).expect("dirty_page_bytes fits usize")
}

pub(crate) fn write_u64s(ram: &GuestRam, offset: u64, values: &[u64]) {
    let mut buf = Vec::with_capacity(values.len() * 8);
    for &v in values {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    ram.write(offset, &buf).expect("ram.write u64s");
}

pub(crate) fn copy_ram_bytes(ram: &GuestRam) -> Vec<u8> {
    let mut buf = vec![0u8; usize::try_from(ram.len()).expect("ram.len fits usize")];
    ram.read(0, &mut buf).expect("ram.read all");
    buf
}

pub(crate) fn assert_dirty_set(reported: &[DirtyPage], expected: &BTreeSet<DirtyPage>) {
    assert!(
        reported.windows(2).all(|w| w[0] < w[1]),
        "dirty pages must be strictly sorted and deduplicated: {reported:?}"
    );
    let reported_set: BTreeSet<DirtyPage> = reported.iter().copied().collect();
    let missing: Vec<DirtyPage> = expected.difference(&reported_set).copied().collect();
    let unexpected: Vec<DirtyPage> = reported_set.difference(expected).copied().collect();
    assert!(
        missing.is_empty() && unexpected.is_empty(),
        "dirty page mismatch: missing ({}) {:?}, unexpected ({}) {:?}",
        missing.len(),
        &missing[..missing.len().min(16)],
        unexpected.len(),
        &unexpected[..unexpected.len().min(16)],
    );
}

pub(crate) fn try_build_machine(kvm: &Kvm, vcpu_count: usize) -> Option<Machine<Arm64>> {
    let vcpus = vec![Arm64VcpuConfig; vcpu_count];
    let machine = match Arm64::build(kvm, &DEFAULT_VM_CFG, &vcpus) {
        Ok(machine) => machine,
        Err(PlatformError::Unsupported) => {
            eprintln!("skipping arm64 KVM test: Arm64::build unsupported on this host");
            return None;
        }
        Err(e) => panic!("unexpected Arm64::build() error: {e:?}"),
    };
    assert_eq!(machine.vcpus.len(), vcpu_count);
    for (idx, vcpu) in machine.vcpus.iter().enumerate() {
        assert_eq!(vcpu.index() as usize, idx);
    }
    assert_eq!(machine.config, (DEFAULT_VM_CFG, vcpus));
    Some(machine)
}

pub(crate) fn try_build_with_ram_bytes(
    kvm: &Kvm,
    vcpu_count: usize,
    ram_bytes: usize,
) -> Option<(
    LinuxHost,
    rvisor_kernel_core::HostRegion,
    GuestRam,
    Machine<Arm64>,
)> {
    let machine = try_build_machine(kvm, vcpu_count)?;
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(ram_bytes).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    machine
        .vm
        .set_ram(0, RAM_GPA, &ram, false)
        .expect("vm.set_ram");
    Some((host, region, ram, machine))
}

pub(crate) fn try_build_with_ram(
    kvm: &Kvm,
    vcpu_count: usize,
) -> Option<(
    LinuxHost,
    rvisor_kernel_core::HostRegion,
    GuestRam,
    Machine<Arm64>,
)> {
    try_build_with_ram_bytes(kvm, vcpu_count, RAM_LEN)
}

pub(crate) fn run_bounded(limit: Duration, body: impl FnOnce(&dyn Fn(String)) + Send + 'static) {
    let step = Arc::new(Mutex::new(String::from("start")));
    let (tx, rx) = mpsc::channel();
    let worker = {
        let step = Arc::clone(&step);
        std::thread::spawn(move || {
            body(&|s| *step.lock().unwrap() = s);
            let _ = tx.send(());
        })
    };
    match rx.recv_timeout(limit) {
        Ok(()) => worker.join().expect("worker thread panicked"),
        Err(RecvTimeoutError::Disconnected) => {
            std::panic::resume_unwind(worker.join().expect_err("body dropped its sender"))
        }
        Err(RecvTimeoutError::Timeout) => {
            panic!(
                "not finished after {limit:?}; last step: {}",
                step.lock().unwrap()
            )
        }
    }
}

pub(crate) fn build_from_encoded_config(
    kvm: &Kvm,
    cfg_bytes: &[u8],
    ram: &GuestRam,
) -> Machine<Arm64> {
    let (vm_cfg, vcpu_cfgs) = Arm64::decode_config(cfg_bytes).expect("decode_config");
    let machine = Arm64::build(kvm, &vm_cfg, &vcpu_cfgs).expect("Arm64::build");
    machine
        .vm
        .set_ram(0, RAM_GPA, ram, false)
        .expect("vm.set_ram");
    machine
}

pub(crate) fn save_machine(machine: &Machine<Arm64>) -> (Vec<u8>, Vec<u8>) {
    Arm64::flush_to_guest_ram(machine).expect("flush_to_guest_ram");
    let mut cfg_bytes = Vec::new();
    Arm64::encode_config(&machine.config.0, &machine.config.1, &mut cfg_bytes);
    let mut state = Vec::new();
    Arm64::save(machine, &mut state).expect("save");
    (cfg_bytes, state)
}
