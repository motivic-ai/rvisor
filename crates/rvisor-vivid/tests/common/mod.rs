use rvisor_kernel_core::PlatformError;
use rvisor_kernel_platform::GuestRam;
use rvisor_vivid::pmem::PMEM_ALIGN;

/// Whether this host lets a process watch its own memory for first touches.
pub fn missing_watch_available() -> bool {
    let ram = GuestRam::reserve(PMEM_ALIGN).expect("reserve");
    match ram.watch_missing(&[(0, PMEM_ALIGN)], |_, _| Ok(())) {
        Ok(_) => true,
        Err(PlatformError::Unsupported) => {
            eprintln!("no kernel-mode userfaultfd for missing guest memory");
            false
        }
        Err(err) => panic!("watch_missing: {err:?}"),
    }
}
