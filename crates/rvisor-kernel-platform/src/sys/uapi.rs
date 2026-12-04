//! Shared Linux UAPI constants identical across `aarch64` and `x86_64`.
//!
//! Architecture-specific syscall numbers and architecture-only constants (such as
//! `PTRACE_GETREGS` / `PTRACE_SETREGS` on x86-64) live in [`super::aarch64`] and
//! [`super::x86_64`].

use core::ffi::c_int;

use rvisor_kernel_abi::errno::Errno;

// ---------------------------------------------------------------------------
// Linux errno constants (`uapi/asm-generic/errno-base.h` & `errno.h`)
// ---------------------------------------------------------------------------

pub const EPERM: i32 = Errno::EPERM.raw();
pub const ENOENT: i32 = Errno::ENOENT.raw();
pub const ESRCH: i32 = Errno::ESRCH.raw();
pub const EINTR: i32 = Errno::EINTR.raw();
pub const EIO: i32 = Errno::EIO.raw();
pub const ENXIO: i32 = Errno::ENXIO.raw();
pub const E2BIG: i32 = Errno::E2BIG.raw();
pub const ECHILD: i32 = Errno::ECHILD.raw();
pub const EAGAIN: i32 = Errno::EAGAIN.raw();
pub const ENOMEM: i32 = Errno::ENOMEM.raw();
pub const EACCES: i32 = Errno::EACCES.raw();
pub const EFAULT: i32 = Errno::EFAULT.raw();
pub const EEXIST: i32 = Errno::EEXIST.raw();
pub const ENODEV: i32 = Errno::ENODEV.raw();
pub const EINVAL: i32 = Errno::EINVAL.raw();
pub const ENOSYS: i32 = Errno::ENOSYS.raw();

// ---------------------------------------------------------------------------
// File descriptors, `openat`, `fcntl`, `memfd`, sealing, `fallocate`, `lseek`
// ---------------------------------------------------------------------------

pub const AT_FDCWD: isize = -100;
pub const O_RDONLY: usize = 0;
pub const O_RDWR: usize = 2;
pub const O_NONBLOCK: usize = 0o4000;
pub const O_CLOEXEC: usize = 0o200_0000;
pub const O_ACCMODE: usize = 3;

pub const F_GETFD: usize = 1;
pub const FD_CLOEXEC: usize = 1;
pub const F_GETFL: usize = 3;
pub const F_DUPFD_CLOEXEC: usize = 1030;
pub const F_ADD_SEALS: usize = 1033;
pub const F_GET_SEALS: usize = 1034;
pub const F_SEAL_SEAL: usize = 0x0001;
pub const F_SEAL_SHRINK: usize = 0x0002;
pub const F_SEAL_GROW: usize = 0x0004;
pub const F_SEAL_WRITE: usize = 0x0008;

pub const MFD_CLOEXEC: usize = 0x0001;
pub const MFD_ALLOW_SEALING: usize = 0x0002;
pub const MFD_HUGETLB: usize = 0x0004;
pub const HUGETLBFS_MAGIC: i64 = 0x9584_58f6;

pub const SEEK_DATA: usize = 3;
pub const SEEK_HOLE: usize = 4;

pub const FALLOC_FL_KEEP_SIZE: usize = 0x01;
pub const FALLOC_FL_PUNCH_HOLE: usize = 0x02;

// ---------------------------------------------------------------------------
// `poll`, `epoll`, `eventfd`
// ---------------------------------------------------------------------------

pub const POLLIN: i16 = 0x0001;
pub const POLLOUT: i16 = 0x0004;
pub const POLLERR: i16 = 0x0008;
pub const POLLHUP: i16 = 0x0010;
pub const POLLNVAL: i16 = 0x0020;

pub const EPOLL_CLOEXEC: usize = 0x8_0000;
pub const EPOLL_CTL_ADD: usize = 1;
pub const EPOLL_CTL_DEL: usize = 2;
pub const EPOLLIN: u32 = 0x001;
pub const EPOLLERR: u32 = 0x008;
pub const EPOLLHUP: u32 = 0x010;

pub const EFD_CLOEXEC: usize = 0x8_0000;
pub const EFD_NONBLOCK: usize = 0x800;

// ---------------------------------------------------------------------------
// Memory management (`madvise`, `mremap`, `mmap` extras)
// ---------------------------------------------------------------------------

pub const MADV_DONTNEED: usize = 4;
pub const MADV_NOHUGEPAGE: usize = 15;
pub const MADV_PAGEOUT: usize = 21;
pub const MADV_POPULATE_READ: usize = 22;
pub const MADV_COLLAPSE: usize = 25;

pub const MREMAP_MAYMOVE: usize = 1;
pub const MREMAP_FIXED: usize = 2;

pub const MAP_NORESERVE: u32 = 0x4000;

// ---------------------------------------------------------------------------
// Sockets and ancillary messages (`uapi/linux/socket.h`, `asm-generic/socket.h`)
// ---------------------------------------------------------------------------

pub const AF_UNIX: usize = 1;
pub const SOCK_SEQPACKET: usize = 5;
pub const SOCK_CLOEXEC: usize = 0x8_0000;
pub const SOL_SOCKET: c_int = 1;
pub const SCM_RIGHTS: c_int = 1;
pub const MSG_PEEK: usize = 0x0002;
pub const MSG_DONTWAIT: usize = 0x0040;
pub const MSG_NOSIGNAL: usize = 0x4000;
pub const MSG_CMSG_CLOEXEC: usize = 0x4000_0000;

// ---------------------------------------------------------------------------
// Process, `wait4`, `clone`, `prctl`, `rlimit`, `auxv`
// ---------------------------------------------------------------------------

pub const WNOHANG: usize = 0x0000_0001;
pub const WUNTRACED: usize = 0x0000_0002;
pub const __WALL: usize = 0x4000_0000;

pub const CLONE_VM: usize = 0x0000_0100;
pub const CLONE_FS: usize = 0x0000_0200;
pub const CLONE_FILES: usize = 0x0000_0400;
pub const CLONE_SIGHAND: usize = 0x0000_0800;
pub const CLONE_PTRACE: usize = 0x0000_2000;
pub const CLONE_THREAD: usize = 0x0001_0000;
pub const CLONE_SETTLS: usize = 0x0008_0000;
pub const CLONE_CHILD_CLEARTID: usize = 0x0020_0000;
pub const CLONE_CHILD_SETTID: usize = 0x0100_0000;

pub const PR_SET_PDEATHSIG: usize = 1;
pub const PR_SET_CHILD_SUBREAPER: c_int = 36;

pub const RLIMIT_NOFILE: usize = 7;

pub const AT_NULL: usize = 0;
pub const AT_PAGESZ: usize = 6;
pub const AT_HWCAP: usize = 16;
pub const AT_HWCAP2: usize = 26;

// ---------------------------------------------------------------------------
// Futex (`uapi/linux/futex.h`)
// ---------------------------------------------------------------------------

pub const FUTEX_WAIT: usize = 0;
pub const FUTEX_WAKE: usize = 1;
pub const FUTEX_PRIVATE_FLAG: usize = 128;
pub const FUTEX_WAIT_PRIVATE: usize = FUTEX_WAIT | FUTEX_PRIVATE_FLAG;
pub const FUTEX_WAKE_PRIVATE: usize = FUTEX_WAKE | FUTEX_PRIVATE_FLAG;

// ---------------------------------------------------------------------------
// Ptrace (`uapi/linux/ptrace.h`)
// ---------------------------------------------------------------------------

pub const PTRACE_CONT: usize = 7;
pub const PTRACE_ATTACH: usize = 16;
pub const PTRACE_DETACH: usize = 17;
pub const PTRACE_SYSEMU: usize = 31;
pub const PTRACE_SYSEMU_SINGLESTEP: usize = 32;
pub const PTRACE_SETOPTIONS: usize = 0x4200;
pub const PTRACE_GETSIGINFO: usize = 0x4202;
pub const PTRACE_GETREGSET: usize = 0x4204;
pub const PTRACE_SETREGSET: usize = 0x4205;
pub const PTRACE_SEIZE: usize = 0x4206;

pub const PTRACE_O_TRACESYSGOOD: usize = 1;
pub const PTRACE_O_TRACEEXIT: usize = 1 << 6;
pub const PTRACE_O_EXITKILL: usize = 1 << 20;

// ---------------------------------------------------------------------------
// Classic BPF & seccomp (`uapi/linux/filter.h`, `uapi/linux/seccomp.h`)
// ---------------------------------------------------------------------------

pub const BPF_LD_W_ABS: u16 = 0x20;
pub const BPF_JMP_JEQ_K: u16 = 0x15;
pub const BPF_JMP_JGE_K: u16 = 0x35;
pub const BPF_RET_K: u16 = 0x06;

pub const SECCOMP_SET_MODE_FILTER: usize = 1;
pub const SECCOMP_FILTER_FLAG_NEW_LISTENER: usize = 1 << 3;

pub const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
pub const SECCOMP_RET_TRAP: u32 = 0x0003_0000;
pub const SECCOMP_RET_USER_NOTIF: u32 = 0x7FC0_0000;
pub const SECCOMP_RET_ALLOW: u32 = 0x7FFF_0000;

/// Little-endian `struct seccomp_data` field offsets (identical on x86-64 and aarch64).
pub const SECCOMP_DATA_NR: u32 = 0;
pub const SECCOMP_DATA_ARCH: u32 = 4;
pub const SECCOMP_DATA_IP_LO: u32 = 8;
pub const SECCOMP_DATA_IP_HI: u32 = 12;

/// Linux `siginfo.si_code` for seccomp-generated `SIGSYS` (`SYS_SECCOMP`).
/// Named `SI_SYS_SECCOMP` here to avoid colliding with the `SYS_SECCOMP` syscall number.
pub const SI_SYS_SECCOMP: i32 = 1;
