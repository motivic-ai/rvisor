#![forbid(unsafe_code)]

//! Linux ABI structs, constants, and errno definitions for rvisor.
//!
//! Architecture-neutral Linux UAPI types live in top-level modules (`errno`,
//! `signal`, `mm`, `time`, `elf`, `fcntl`, `epoll`). Architecture-divergent ABI
//! layouts and flag values sit in peer modules [`arm64`] and [`x86_64`], with
//! [`ActiveAbi`] selecting the active host architecture.

pub mod arm64;
pub mod elf;
pub mod epoll;
pub mod errno;
pub mod fcntl;
pub mod mm;
pub mod signal;
pub mod time;
pub mod x86_64;

/// Architecture-divergent Linux ABI contract implemented by [`arm64::Arm64Abi`]
/// and [`x86_64::X86_64Abi`].
pub trait Abi: Copy + Clone + 'static {
    const O_DIRECTORY: u32;
    const O_NOFOLLOW: u32;
    const O_DIRECT: u32;
    const O_LARGEFILE: u32;
    const O_TMPFILE: u32;
    const EPOLL_EVENT_SIZE: usize;
    const STAT_SIZE: usize;

    type EpollEvent: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;
    type Stat: Copy + Clone + Default + Eq + core::fmt::Debug + Send + Sync + 'static;
}

/// Active Linux ABI matching the compilation target (`x86_64` on x86-64 hosts,
/// `arm64` otherwise so macOS arm64 and Linux arm64 target arm64).
#[cfg(target_arch = "x86_64")]
pub type ActiveAbi = x86_64::X86_64Abi;

#[cfg(not(target_arch = "x86_64"))]
pub type ActiveAbi = arm64::Arm64Abi;

#[cfg(target_arch = "x86_64")]
pub use x86_64::{EpollEvent, O_DIRECT, O_DIRECTORY, O_LARGEFILE, O_NOFOLLOW, O_TMPFILE, Stat};

#[cfg(not(target_arch = "x86_64"))]
pub use arm64::{EpollEvent, O_DIRECT, O_DIRECTORY, O_LARGEFILE, O_NOFOLLOW, O_TMPFILE, Stat};
