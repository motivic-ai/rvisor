//! Unit tests for the arm64 `ptrace` backend helpers.

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    BUS_ADRALN, BUS_ADRERR, SEGV_ACCERR, SEGV_MAPERR, SI_KERNEL, SI_USER, SIGBUS, SIGSEGV, SigInfo,
};
use rvisor_kernel_core::{Access, Exit, PlatformError, SignalInfo};

use super::runner::classify_stop_signal;
use super::{
    LocalSpinBackoff, SPIN_MAX_LEVEL, SpinBackoff, errno_to_platform, pick_nth_cpu_in_mask,
    platform_err_to_errno,
};

#[test]
fn classify_stop_signal_restricts_exit_fault_to_page_fault_segv_codes() {
    let addr = 0x0000_0000_1234_5678u64;

    for code in [SEGV_MAPERR, SEGV_ACCERR] {
        let info = SigInfo::fault(SIGSEGV, code, addr);
        assert_eq!(
            classify_stop_signal(SIGSEGV, &info),
            Exit::Fault {
                addr,
                access: Access::UNKNOWN,
            },
            "SIGSEGV with si_code={code} must map to Exit::Fault"
        );
    }

    for code in [SI_USER, SI_KERNEL, 9 /* SEGV_MTESERR */] {
        let info = SigInfo::fault(SIGSEGV, code, addr);
        assert_eq!(
            classify_stop_signal(SIGSEGV, &info),
            Exit::Signal(SignalInfo {
                signo: SIGSEGV,
                code,
                addr,
            }),
            "non-page-fault SIGSEGV with si_code={code} must map to Exit::Signal"
        );
    }

    for code in [BUS_ADRERR, BUS_ADRALN] {
        let info = SigInfo::fault(SIGBUS, code, addr);
        assert_eq!(
            classify_stop_signal(SIGBUS, &info),
            Exit::Signal(SignalInfo {
                signo: SIGBUS,
                code,
                addr,
            }),
            "SIGBUS with si_code={code} must map to Exit::Signal"
        );
    }
}

#[test]
fn pick_nth_cpu_in_mask_handles_sparse_multiword_and_empty_masks() {
    assert_eq!(pick_nth_cpu_in_mask(&[], 0), None);
    assert_eq!(pick_nth_cpu_in_mask(&[0, 0], 0), None);
    assert_eq!(pick_nth_cpu_in_mask(&[1u64 << 3], 0), Some(3));
    assert_eq!(pick_nth_cpu_in_mask(&[1u64 << 3], 1), None);

    // Sparse CPUs across 3 64-bit words: 2, 5, 65, 130.
    let sparse = [(1u64 << 2) | (1u64 << 5), 1u64 << 1, 1u64 << 2];
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 0), Some(2));
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 1), Some(5));
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 2), Some(65));
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 3), Some(130));
    assert_eq!(pick_nth_cpu_in_mask(&sparse, 4), None);
}

#[test]
fn errno_to_platform_maps_standard_errnos_consistently() {
    assert_eq!(
        errno_to_platform(Errno::ENOMEM.raw()),
        PlatformError::OutOfMemory
    );
    assert_eq!(
        errno_to_platform(Errno::EINVAL.raw()),
        PlatformError::InvalidArgument
    );
    assert_eq!(
        errno_to_platform(Errno::ENOSYS.raw()),
        PlatformError::Unsupported
    );
    assert_eq!(
        errno_to_platform(Errno::EIO.raw()),
        PlatformError::Backend(Errno::EIO.raw())
    );
}

#[test]
fn platform_err_to_errno_covers_all_variants() {
    assert_eq!(
        platform_err_to_errno(PlatformError::Backend(Errno::EIO.raw())),
        Errno::EIO.raw()
    );
    assert_eq!(
        platform_err_to_errno(PlatformError::Backend(Errno::EPERM.raw())),
        Errno::EPERM.raw()
    );
    assert_eq!(
        platform_err_to_errno(PlatformError::OutOfMemory),
        Errno::ENOMEM.raw()
    );
    assert_eq!(
        platform_err_to_errno(PlatformError::InvalidArgument),
        Errno::EINVAL.raw()
    );
    assert_eq!(
        platform_err_to_errno(PlatformError::InvalidAddress),
        Errno::EINVAL.raw()
    );
    assert_eq!(
        platform_err_to_errno(PlatformError::Unsupported),
        Errno::EOPNOTSUPP.raw()
    );
}

#[test]
fn spin_backoff_and_local_spin_backoff_enforce_exponential_skip_cap_and_hit_reset() {
    let atomic = SpinBackoff::default();
    let mut local = LocalSpinBackoff::default();

    assert!(atomic.try_spin());
    assert!(local.try_spin());

    for level in 1..=SPIN_MAX_LEVEL {
        atomic.miss();
        local.miss();
        let expected_skips = (1u32 << level) - 1;
        for _ in 0..expected_skips {
            assert!(!atomic.try_spin(), "atomic level {level}");
            assert!(!local.try_spin(), "local level {level}");
        }
        assert!(atomic.try_spin(), "atomic spin after level {level}");
        assert!(local.try_spin(), "local spin after level {level}");
    }

    // Further misses stay capped at SPIN_MAX_LEVEL.
    let max_skips = (1u32 << SPIN_MAX_LEVEL) - 1;
    atomic.miss();
    local.miss();
    for _ in 0..max_skips {
        assert!(!atomic.try_spin());
        assert!(!local.try_spin());
    }
    assert!(atomic.try_spin());
    assert!(local.try_spin());

    // `hit` resets backoff level to 0 so the next miss skips only once.
    atomic.hit();
    local.hit();
    atomic.miss();
    local.miss();
    assert!(!atomic.try_spin());
    assert!(!local.try_spin());
    assert!(atomic.try_spin());
    assert!(local.try_spin());
}
