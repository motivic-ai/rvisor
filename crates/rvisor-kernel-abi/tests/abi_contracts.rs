#![forbid(unsafe_code)]

use core::mem::{align_of, offset_of, size_of};
use rvisor_kernel_abi::signal::{KernelSigAction, SigInfo, SigSet, SignalStack};
use rvisor_kernel_abi::time::Timespec;
use rvisor_kernel_abi::{Abi, ActiveAbi, arm64, epoll, fcntl, x86_64};

#[test]
fn open_flags_match_linux_uapi_per_arch() {
    // x86-64 (`include/uapi/asm-generic/fcntl.h`)
    assert_eq!(x86_64::O_DIRECT, 0x4000);
    assert_eq!(x86_64::O_LARGEFILE, 0x8000);
    assert_eq!(x86_64::O_DIRECTORY, 0x1_0000);
    assert_eq!(x86_64::O_NOFOLLOW, 0x2_0000);
    assert_eq!(x86_64::O_TMPFILE, fcntl::__O_TMPFILE | x86_64::O_DIRECTORY);

    // arm64 (`arch/arm64/include/uapi/asm/fcntl.h`)
    assert_eq!(arm64::O_DIRECTORY, 0x4000);
    assert_eq!(arm64::O_NOFOLLOW, 0x8000);
    assert_eq!(arm64::O_DIRECT, 0x1_0000);
    assert_eq!(arm64::O_LARGEFILE, 0x2_0000);
    assert_eq!(arm64::O_TMPFILE, fcntl::__O_TMPFILE | arm64::O_DIRECTORY);

    // All four flags genuinely diverge between x86-64 and arm64.
    assert_ne!(x86_64::O_DIRECTORY, arm64::O_DIRECTORY);
    assert_ne!(x86_64::O_NOFOLLOW, arm64::O_NOFOLLOW);
    assert_ne!(x86_64::O_DIRECT, arm64::O_DIRECT);
    assert_ne!(x86_64::O_LARGEFILE, arm64::O_LARGEFILE);
    assert_ne!(x86_64::O_TMPFILE, arm64::O_TMPFILE);

    // Arch-neutral flags match Linux asm-generic.
    assert_eq!(fcntl::O_CREAT, 0x40);
    assert_eq!(fcntl::O_EXCL, 0x80);
    assert_eq!(fcntl::O_TRUNC, 0x200);
    assert_eq!(fcntl::O_APPEND, 0x400);
    assert_eq!(fcntl::O_NONBLOCK, 0x800);
    assert_eq!(fcntl::O_CLOEXEC, 0x8_0000);
    assert_eq!(epoll::EPOLL_CLOEXEC, fcntl::O_CLOEXEC);
}

#[test]
fn epoll_event_layouts_and_roundtrip_match_linux_uapi() {
    // x86-64: packed 12 bytes, align 1, no gap between events and data.
    assert_eq!(size_of::<x86_64::EpollEvent>(), 12);
    assert_eq!(align_of::<x86_64::EpollEvent>(), 1);
    assert_eq!(offset_of!(x86_64::EpollEvent, events), 0);
    assert_eq!(offset_of!(x86_64::EpollEvent, data), 4);
    assert_eq!(x86_64::X86_64Abi::EPOLL_EVENT_SIZE, 12);

    let x_ev = x86_64::EpollEvent::new(epoll::EPOLLIN | epoll::EPOLLET, 0x0123_4567_89ab_cdef);
    assert_eq!(x_ev.events(), epoll::EPOLLIN | epoll::EPOLLET);
    assert_eq!(x_ev.data(), 0x0123_4567_89ab_cdef);
    let x_bytes = x_ev.to_le_bytes();
    assert_eq!(
        &x_bytes[0..4],
        &(epoll::EPOLLIN | epoll::EPOLLET).to_le_bytes()
    );
    assert_eq!(&x_bytes[4..12], &0x0123_4567_89ab_cdefu64.to_le_bytes());
    assert_eq!(x86_64::EpollEvent::from_le_bytes(x_bytes), x_ev);
    assert!(format!("{x_ev:?}").contains("EpollEvent"));

    // arm64: unpacked 16 bytes, align 8, explicit 4-byte _pad before data.
    assert_eq!(size_of::<arm64::EpollEvent>(), 16);
    assert_eq!(align_of::<arm64::EpollEvent>(), 8);
    assert_eq!(offset_of!(arm64::EpollEvent, events), 0);
    assert_eq!(offset_of!(arm64::EpollEvent, _pad), 4);
    assert_eq!(offset_of!(arm64::EpollEvent, data), 8);
    assert_eq!(arm64::Arm64Abi::EPOLL_EVENT_SIZE, 16);

    let a_ev = arm64::EpollEvent::new(epoll::EPOLLOUT, 0xfedc_ba98_7654_3210);
    assert_eq!(a_ev.events(), epoll::EPOLLOUT);
    assert_eq!(a_ev.data(), 0xfedc_ba98_7654_3210);
    let a_bytes = a_ev.to_le_bytes();
    assert_eq!(&a_bytes[0..4], &epoll::EPOLLOUT.to_le_bytes());
    assert_eq!(&a_bytes[4..8], &[0, 0, 0, 0]);
    assert_eq!(&a_bytes[8..16], &0xfedc_ba98_7654_3210u64.to_le_bytes());
    assert_eq!(arm64::EpollEvent::from_le_bytes(a_bytes), a_ev);
}

#[test]
fn stat_layouts_and_offsets_match_linux_uapi() {
    // x86-64: 144 bytes, zero implicit padding.
    assert_eq!(size_of::<x86_64::Stat>(), 144);
    assert_eq!(align_of::<x86_64::Stat>(), 8);
    assert_eq!(offset_of!(x86_64::Stat, st_dev), 0);
    assert_eq!(offset_of!(x86_64::Stat, st_ino), 8);
    assert_eq!(offset_of!(x86_64::Stat, st_nlink), 16);
    assert_eq!(offset_of!(x86_64::Stat, st_mode), 24);
    assert_eq!(offset_of!(x86_64::Stat, st_uid), 28);
    assert_eq!(offset_of!(x86_64::Stat, st_gid), 32);
    assert_eq!(offset_of!(x86_64::Stat, _pad0), 36);
    assert_eq!(offset_of!(x86_64::Stat, st_rdev), 40);
    assert_eq!(offset_of!(x86_64::Stat, st_size), 48);
    assert_eq!(offset_of!(x86_64::Stat, st_blksize), 56);
    assert_eq!(offset_of!(x86_64::Stat, st_blocks), 64);
    assert_eq!(offset_of!(x86_64::Stat, st_atim), 72);
    assert_eq!(offset_of!(x86_64::Stat, st_mtim), 88);
    assert_eq!(offset_of!(x86_64::Stat, st_ctim), 104);
    assert_eq!(offset_of!(x86_64::Stat, _unused), 120);
    assert_eq!(x86_64::X86_64Abi::STAT_SIZE, 144);

    let x_st = x86_64::Stat {
        st_dev: 1,
        st_ino: 2,
        st_nlink: 3,
        st_mode: 0o100644,
        st_uid: 1000,
        st_gid: 1000,
        _pad0: 0,
        st_rdev: 4,
        st_size: 4096,
        st_blksize: 4096,
        st_blocks: 8,
        st_atim: Timespec {
            tv_sec: 10,
            tv_nsec: 11,
        },
        st_mtim: Timespec {
            tv_sec: 20,
            tv_nsec: 21,
        },
        st_ctim: Timespec {
            tv_sec: 30,
            tv_nsec: 31,
        },
        _unused: [0; 3],
    };
    assert_eq!(x86_64::Stat::from_le_bytes(&x_st.to_le_bytes()), x_st);

    // arm64 (`uapi/asm-generic/stat.h`): 128 bytes, zero implicit padding.
    assert_eq!(size_of::<arm64::Stat>(), 128);
    assert_eq!(align_of::<arm64::Stat>(), 8);
    assert_eq!(offset_of!(arm64::Stat, st_dev), 0);
    assert_eq!(offset_of!(arm64::Stat, st_ino), 8);
    assert_eq!(offset_of!(arm64::Stat, st_mode), 16);
    assert_eq!(offset_of!(arm64::Stat, st_nlink), 20);
    assert_eq!(offset_of!(arm64::Stat, st_uid), 24);
    assert_eq!(offset_of!(arm64::Stat, st_gid), 28);
    assert_eq!(offset_of!(arm64::Stat, st_rdev), 32);
    assert_eq!(offset_of!(arm64::Stat, _pad1), 40);
    assert_eq!(offset_of!(arm64::Stat, st_size), 48);
    assert_eq!(offset_of!(arm64::Stat, st_blksize), 56);
    assert_eq!(offset_of!(arm64::Stat, _pad2), 60);
    assert_eq!(offset_of!(arm64::Stat, st_blocks), 64);
    assert_eq!(offset_of!(arm64::Stat, st_atim), 72);
    assert_eq!(offset_of!(arm64::Stat, st_mtim), 88);
    assert_eq!(offset_of!(arm64::Stat, st_ctim), 104);
    assert_eq!(offset_of!(arm64::Stat, _unused), 120);
    assert_eq!(arm64::Arm64Abi::STAT_SIZE, 128);

    let a_st = arm64::Stat {
        st_dev: 1,
        st_ino: 2,
        st_mode: 0o100644,
        st_nlink: 3,
        st_uid: 1000,
        st_gid: 1000,
        st_rdev: 4,
        _pad1: 0,
        st_size: 4096,
        st_blksize: 4096,
        _pad2: 0,
        st_blocks: 8,
        st_atim: Timespec {
            tv_sec: 10,
            tv_nsec: 11,
        },
        st_mtim: Timespec {
            tv_sec: 20,
            tv_nsec: 21,
        },
        st_ctim: Timespec {
            tv_sec: 30,
            tv_nsec: 31,
        },
        _unused: [0; 2],
    };
    assert_eq!(arm64::Stat::from_le_bytes(&a_st.to_le_bytes()), a_st);
}

#[test]
fn active_abi_and_shared_struct_sizes_match_target() {
    assert_eq!(size_of::<SigSet>(), 8);
    assert_eq!(size_of::<KernelSigAction>(), 32);
    assert_eq!(size_of::<SignalStack>(), 24);
    assert_eq!(size_of::<SigInfo>(), 128);
    assert_eq!(size_of::<Timespec>(), 16);

    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(ActiveAbi::O_DIRECTORY, x86_64::O_DIRECTORY);
        assert_eq!(ActiveAbi::EPOLL_EVENT_SIZE, 12);
        assert_eq!(ActiveAbi::STAT_SIZE, 144);
        assert_eq!(size_of::<rvisor_kernel_abi::EpollEvent>(), 12);
        assert_eq!(size_of::<rvisor_kernel_abi::Stat>(), 144);
    }

    #[cfg(not(target_arch = "x86_64"))]
    {
        assert_eq!(ActiveAbi::O_DIRECTORY, arm64::O_DIRECTORY);
        assert_eq!(ActiveAbi::EPOLL_EVENT_SIZE, 16);
        assert_eq!(ActiveAbi::STAT_SIZE, 128);
        assert_eq!(size_of::<rvisor_kernel_abi::EpollEvent>(), 16);
        assert_eq!(size_of::<rvisor_kernel_abi::Stat>(), 128);
    }
}
