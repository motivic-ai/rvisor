pub(crate) use core::ffi::{c_int, c_long};
pub(crate) use std::collections::BTreeSet;
pub(crate) use std::fs::{self, File};
pub(crate) use std::io::{Read, Write};
pub(crate) use std::os::fd::{AsFd, FromRawFd, OwnedFd};
pub(crate) use std::path::{Path, PathBuf};
pub(crate) use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
pub(crate) use std::sync::mpsc::{self, RecvTimeoutError};
pub(crate) use std::sync::{Arc, Mutex};
pub(crate) use std::time::{Duration, Instant};

pub(crate) use rvisor_kernel_abi::signal::SIGUSR1;
pub(crate) use rvisor_kernel_arch::x86_64::PAGE_SIZE;
pub(crate) use rvisor_kernel_core::{Host, PlatformError, RegionId};
pub(crate) use rvisor_kernel_platform::kvm::x86_64::{
    X86_64, X86_64BootState, X86_64LongMode, X86_64VcpuConfig, X86_64VmConfig,
};
pub(crate) use rvisor_kernel_platform::{
    BackingEntry, BackingRegistry, DirtyPage, GuestRam, Kvm, LinuxHost, Machine, MachineArch,
    RegionKind, SystemEvent, VmExit, dirty_page_bytes,
};

pub(crate) const PAGE: usize = PAGE_SIZE as usize;
pub(crate) const EFD_CLOEXEC: c_int = 0x80000;
pub(crate) const EFD_NONBLOCK: c_int = 0x800;
pub(crate) const SYS_GETTID: c_long = 186;
pub(crate) const SYS_TGKILL: c_long = 234;

unsafe extern "C" {
    pub(crate) fn eventfd(initval: u32, flags: c_int) -> c_int;
    pub(crate) fn syscall(num: c_long, ...) -> c_long;
}

pub(crate) fn current_tid() -> c_int {
    // SAFETY: `SYS_gettid` takes no arguments and always returns the calling thread ID.
    unsafe { syscall(SYS_GETTID) as c_int }
}

pub(crate) fn send_signal_to_thread(tid: c_int, sig: c_int) {
    let pid = std::process::id() as c_int;
    // SAFETY: `SYS_tgkill` takes integer thread-group ID, thread ID, and signal number.
    unsafe {
        let _ = syscall(SYS_TGKILL, pid as c_long, tid as c_long, sig as c_long);
    }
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
            eprintln!("skipping KVM test: /dev/kvm not available on this host");
            None
        }
        Err(e) => panic!("unexpected Kvm::open() error: {e:?}"),
    }
}

pub(crate) struct KickOnDrop(pub(crate) rvisor_kernel_platform::Kicker);

impl Drop for KickOnDrop {
    fn drop(&mut self) {
        self.0.kick();
    }
}

pub(crate) struct SetOnDrop<'a>(pub(crate) &'a AtomicBool);

impl Drop for SetOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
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
        Ok(()) => {}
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

pub(crate) fn build_single_vcpu_with_ram(
    kvm: &Kvm,
    ram_bytes: usize,
) -> (
    LinuxHost,
    rvisor_kernel_core::HostRegion,
    GuestRam,
    Machine<X86_64>,
) {
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(ram_bytes).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    let machine = X86_64::build(kvm, &X86_64VmConfig, &[X86_64VcpuConfig]).expect("X86_64::build");
    assert_eq!(machine.vcpus.len(), 1);
    assert_eq!(machine.vcpus[0].index(), 0);
    assert_eq!(machine.config, (X86_64VmConfig, vec![X86_64VcpuConfig]));
    machine.vm.set_ram(0, 0, &ram, false).expect("vm.set_ram");
    (host, region, ram, machine)
}

static TEST_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        let pid = std::process::id();
        let seq = TEST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("rvisor-{prefix}-{pid}-{seq}"));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn copy_ram_bytes(ram: &GuestRam) -> Vec<u8> {
    let mut bytes = vec![0u8; ram.len() as usize];
    ram.read(0, &mut bytes).expect("ram.read all");
    bytes
}

pub(crate) fn build_from_encoded_config(
    kvm: &Kvm,
    cfg_bytes: &[u8],
    ram_bytes: &[u8],
) -> (
    LinuxHost,
    rvisor_kernel_core::HostRegion,
    GuestRam,
    Machine<X86_64>,
) {
    let (vm_cfg, vcpu_cfgs) = X86_64::decode_config(cfg_bytes).expect("decode_config");
    let registry = Arc::new(BackingRegistry::new());
    let host = LinuxHost::with_registry(Arc::clone(&registry));
    let region = host.alloc_backing(ram_bytes.len()).expect("alloc_backing");
    let ram = GuestRam::map(&registry, region.id).expect("GuestRam::map");
    ram.write(0, ram_bytes).expect("ram.write snapshot");
    let machine = X86_64::build(kvm, &vm_cfg, &vcpu_cfgs).expect("X86_64::build");
    machine.vm.set_ram(0, 0, &ram, false).expect("vm.set_ram");
    (host, region, ram, machine)
}

pub(crate) fn split_state_sections(blob: &[u8]) -> Vec<(usize, &[u8])> {
    assert!(blob.len() >= 8);
    assert_eq!(&blob[0..8], b"RVVX0002");
    let mut pos = 8usize;
    let mut out = Vec::new();
    while pos < blob.len() {
        let len = u32::from_le_bytes(blob[pos..pos + 4].try_into().unwrap()) as usize;
        let payload_start = pos + 4;
        let payload_end = payload_start + len;
        out.push((pos, &blob[payload_start..payload_end]));
        pos = payload_end;
    }
    assert_eq!(pos, blob.len());
    out
}

pub(crate) fn saved_msrs(blob: &[u8], vcpu: usize) -> Vec<(u32, u64)> {
    let msrs = split_state_sections(blob)[6 + vcpu * 9 + 8].1;
    let count = u32::from_le_bytes(msrs[0..4].try_into().unwrap()) as usize;
    (0..count)
        .map(|i| {
            let entry = &msrs[4 + i * 12..16 + i * 12];
            (
                u32::from_le_bytes(entry[0..4].try_into().unwrap()),
                u64::from_le_bytes(entry[4..12].try_into().unwrap()),
            )
        })
        .collect()
}

pub(crate) fn saved_msr(blob: &[u8], vcpu: usize, index: u32) -> Option<u64> {
    saved_msrs(blob, vcpu)
        .into_iter()
        .find_map(|(i, v)| (i == index).then_some(v))
}

pub(crate) fn push_wrmsr(code: &mut Vec<u8>, msr: u32, val: u64) {
    let lo = val as u32;
    let hi = (val >> 32) as u32;
    code.extend_from_slice(&[0x66, 0xb9]); // mov ecx, imm32
    code.extend_from_slice(&msr.to_le_bytes());
    code.extend_from_slice(&[0x66, 0xb8]); // mov eax, imm32
    code.extend_from_slice(&lo.to_le_bytes());
    code.extend_from_slice(&[0x66, 0xba]); // mov edx, imm32
    code.extend_from_slice(&hi.to_le_bytes());
    code.extend_from_slice(&[0x0f, 0x30]); // wrmsr
}

pub(crate) fn assert_dirty_set(
    reported: &[DirtyPage],
    required: &BTreeSet<DirtyPage>,
    extra_allowed: &BTreeSet<DirtyPage>,
) {
    assert!(
        reported.windows(2).all(|w| w[0] < w[1]),
        "dirty pages must be strictly sorted and deduplicated: {reported:?}"
    );
    let reported_set: BTreeSet<DirtyPage> = reported.iter().copied().collect();
    let missing: Vec<DirtyPage> = required.difference(&reported_set).copied().collect();
    assert!(
        missing.is_empty(),
        "missing expected dirty pages (count {}): {:?}",
        missing.len(),
        &missing[..missing.len().min(16)]
    );
    let allowed: BTreeSet<DirtyPage> = required.union(extra_allowed).copied().collect();
    let unexpected: Vec<DirtyPage> = reported_set.difference(&allowed).copied().collect();
    assert!(
        unexpected.is_empty(),
        "unexpected dirty pages reported (count {}): {:?}",
        unexpected.len(),
        &unexpected[..unexpected.len().min(16)]
    );
}
