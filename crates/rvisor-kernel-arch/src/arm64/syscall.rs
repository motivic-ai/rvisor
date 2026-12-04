//! Arm64 (`aarch64`) Linux syscall numbers (`include/uapi/asm-generic/unistd.h`).
//!
//! Arm64 uses the generic Linux syscall table and intentionally omits x86-64
//! legacy syscalls (`open`, `dup2`, `pipe`, `fork`, `arch_prctl`); binaries use
//! `openat`, `dup3`, `pipe2`, `clone`, and direct `TPIDR_EL0` access.

pub const SYS_SETXATTR: u64 = 5;
pub const SYS_LSETXATTR: u64 = 6;
pub const SYS_FSETXATTR: u64 = 7;
pub const SYS_GETXATTR: u64 = 8;
pub const SYS_LGETXATTR: u64 = 9;
pub const SYS_FGETXATTR: u64 = 10;
pub const SYS_LISTXATTR: u64 = 11;
pub const SYS_LLISTXATTR: u64 = 12;
pub const SYS_FLISTXATTR: u64 = 13;
pub const SYS_REMOVEXATTR: u64 = 14;
pub const SYS_LREMOVEXATTR: u64 = 15;
pub const SYS_FREMOVEXATTR: u64 = 16;
pub const SYS_GETCWD: u64 = 17;
pub const SYS_EVENTFD2: u64 = 19;
pub const SYS_EPOLL_CREATE1: u64 = 20;
pub const SYS_EPOLL_CTL: u64 = 21;
pub const SYS_EPOLL_PWAIT: u64 = 22;
pub const SYS_DUP: u64 = 23;
pub const SYS_DUP3: u64 = 24;
pub const SYS_FCNTL: u64 = 25;
pub const SYS_IOCTL: u64 = 29;
pub const SYS_FLOCK: u64 = 32;
pub const SYS_MKNODAT: u64 = 33;
pub const SYS_MKDIRAT: u64 = 34;
pub const SYS_UNLINKAT: u64 = 35;
pub const SYS_SYMLINKAT: u64 = 36;
pub const SYS_LINKAT: u64 = 37;
pub const SYS_RENAMEAT: u64 = 38;
pub const SYS_STATFS: u64 = 43;
pub const SYS_FSTATFS: u64 = 44;
pub const SYS_TRUNCATE: u64 = 45;
pub const SYS_FTRUNCATE: u64 = 46;
pub const SYS_FACCESSAT: u64 = 48;
pub const SYS_CHDIR: u64 = 49;
pub const SYS_FCHDIR: u64 = 50;
pub const SYS_FCHMOD: u64 = 52;
pub const SYS_FCHMODAT: u64 = 53;
pub const SYS_FCHOWNAT: u64 = 54;
pub const SYS_FCHOWN: u64 = 55;
pub const SYS_OPENAT: u64 = 56;
pub const SYS_CLOSE: u64 = 57;
pub const SYS_PIPE2: u64 = 59;
pub const SYS_GETDENTS64: u64 = 61;
pub const SYS_LSEEK: u64 = 62;
pub const SYS_READ: u64 = 63;
pub const SYS_WRITE: u64 = 64;
pub const SYS_READV: u64 = 65;
pub const SYS_WRITEV: u64 = 66;
pub const SYS_PREAD64: u64 = 67;
pub const SYS_PWRITE64: u64 = 68;
pub const SYS_PREADV: u64 = 69;
pub const SYS_PWRITEV: u64 = 70;
pub const SYS_SENDFILE: u64 = 71;
pub const SYS_PSELECT6: u64 = 72;
pub const SYS_PPOLL: u64 = 73;
pub const SYS_SIGNALFD4: u64 = 74;
pub const SYS_VMSPLICE: u64 = 75;
pub const SYS_SPLICE: u64 = 76;
pub const SYS_TEE: u64 = 77;
pub const SYS_READLINKAT: u64 = 78;
pub const SYS_NEWFSTATAT: u64 = 79;
pub const SYS_FSTAT: u64 = 80;
pub const SYS_FSYNC: u64 = 82;
pub const SYS_FDATASYNC: u64 = 83;
pub const SYS_UTIMENSAT: u64 = 88;
pub const SYS_CAPGET: u64 = 90;
pub const SYS_CAPSET: u64 = 91;
pub const SYS_EXIT: u64 = 93;
pub const SYS_EXIT_GROUP: u64 = 94;
pub const SYS_WAITID: u64 = 95;
pub const SYS_SET_TID_ADDRESS: u64 = 96;
pub const SYS_UNSHARE: u64 = 97;
pub const SYS_FUTEX: u64 = 98;
pub const SYS_SET_ROBUST_LIST: u64 = 99;
pub const SYS_GET_ROBUST_LIST: u64 = 100;
pub const SYS_NANOSLEEP: u64 = 101;
pub const SYS_GETITIMER: u64 = 102;
pub const SYS_SETITIMER: u64 = 103;
pub const SYS_CLOCK_SETTIME: u64 = 112;
pub const SYS_CLOCK_GETTIME: u64 = 113;
pub const SYS_CLOCK_GETRES: u64 = 114;
pub const SYS_CLOCK_NANOSLEEP: u64 = 115;
pub const SYS_PTRACE: u64 = 117;
pub const SYS_SCHED_GETSCHEDULER: u64 = 120;
pub const SYS_SCHED_GETPARAM: u64 = 121;
pub const SYS_SCHED_SETAFFINITY: u64 = 122;
pub const SYS_SCHED_GETAFFINITY: u64 = 123;
pub const SYS_SCHED_YIELD: u64 = 124;
pub const SYS_RESTART_SYSCALL: u64 = 128;
pub const SYS_KILL: u64 = 129;
pub const SYS_TKILL: u64 = 130;
pub const SYS_TGKILL: u64 = 131;
pub const SYS_SIGALTSTACK: u64 = 132;
pub const SYS_RT_SIGSUSPEND: u64 = 133;
pub const SYS_RT_SIGACTION: u64 = 134;
pub const SYS_RT_SIGPROCMASK: u64 = 135;
pub const SYS_RT_SIGPENDING: u64 = 136;
pub const SYS_RT_SIGTIMEDWAIT: u64 = 137;
pub const SYS_RT_SIGQUEUEINFO: u64 = 138;
pub const SYS_RT_SIGRETURN: u64 = 139;
pub const SYS_SETPRIORITY: u64 = 140;
pub const SYS_GETPRIORITY: u64 = 141;
pub const SYS_SETGID: u64 = 144;
pub const SYS_SETUID: u64 = 146;
pub const SYS_SETRESUID: u64 = 147;
pub const SYS_GETRESUID: u64 = 148;
pub const SYS_SETRESGID: u64 = 149;
pub const SYS_GETRESGID: u64 = 150;
pub const SYS_TIMES: u64 = 153;
pub const SYS_SETPGID: u64 = 154;
pub const SYS_GETPGID: u64 = 155;
pub const SYS_GETSID: u64 = 156;
pub const SYS_SETSID: u64 = 157;
pub const SYS_GETGROUPS: u64 = 158;
pub const SYS_SETGROUPS: u64 = 159;
pub const SYS_UNAME: u64 = 160;
pub const SYS_GETRLIMIT: u64 = 163;
pub const SYS_SETRLIMIT: u64 = 164;
pub const SYS_GETRUSAGE: u64 = 165;
pub const SYS_UMASK: u64 = 166;
pub const SYS_PRCTL: u64 = 167;
pub const SYS_GETCPU: u64 = 168;
pub const SYS_GETTIMEOFDAY: u64 = 169;
pub const SYS_GETPID: u64 = 172;
pub const SYS_GETPPID: u64 = 173;
pub const SYS_GETUID: u64 = 174;
pub const SYS_GETEUID: u64 = 175;
pub const SYS_GETGID: u64 = 176;
pub const SYS_GETEGID: u64 = 177;
pub const SYS_GETTID: u64 = 178;
pub const SYS_SYSINFO: u64 = 179;
pub const SYS_SOCKET: u64 = 198;
pub const SYS_SOCKETPAIR: u64 = 199;
pub const SYS_BIND: u64 = 200;
pub const SYS_LISTEN: u64 = 201;
pub const SYS_ACCEPT: u64 = 202;
pub const SYS_CONNECT: u64 = 203;
pub const SYS_GETSOCKNAME: u64 = 204;
pub const SYS_GETPEERNAME: u64 = 205;
pub const SYS_SENDTO: u64 = 206;
pub const SYS_RECVFROM: u64 = 207;
pub const SYS_SETSOCKOPT: u64 = 208;
pub const SYS_GETSOCKOPT: u64 = 209;
pub const SYS_SHUTDOWN: u64 = 210;
pub const SYS_SENDMSG: u64 = 211;
pub const SYS_RECVMSG: u64 = 212;
pub const SYS_BRK: u64 = 214;
pub const SYS_MUNMAP: u64 = 215;
pub const SYS_MREMAP: u64 = 216;
pub const SYS_CLONE: u64 = 220;
pub const SYS_EXECVE: u64 = 221;
pub const SYS_MMAP: u64 = 222;
pub const SYS_FADVISE64: u64 = 223;
pub const SYS_MPROTECT: u64 = 226;
pub const SYS_MSYNC: u64 = 227;
pub const SYS_MINCORE: u64 = 232;
pub const SYS_MADVISE: u64 = 233;
pub const SYS_ACCEPT4: u64 = 242;
pub const SYS_RECVMMSG: u64 = 243;
pub const SYS_WAIT4: u64 = 260;
pub const SYS_PRLIMIT64: u64 = 261;
pub const SYS_SENDMMSG: u64 = 269;
pub const SYS_RENAMEAT2: u64 = 276;
pub const SYS_GETRANDOM: u64 = 278;
pub const SYS_MEMFD_CREATE: u64 = 279;
pub const SYS_EXECVEAT: u64 = 281;
pub const SYS_MEMBARRIER: u64 = 283;
pub const SYS_COPY_FILE_RANGE: u64 = 285;
pub const SYS_STATX: u64 = 291;
pub const SYS_RSEQ: u64 = 293;
pub const SYS_CLONE3: u64 = 435;
pub const SYS_CLOSE_RANGE: u64 = 436;
pub const SYS_OPENAT2: u64 = 437;
pub const SYS_FACCESSAT2: u64 = 439;
pub const SYS_EPOLL_PWAIT2: u64 = 441;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arm64_syscall_numbers_are_strictly_increasing_and_unique() {
        let all: &[(&str, u64)] = &[
            ("SYS_SETXATTR", SYS_SETXATTR),
            ("SYS_LSETXATTR", SYS_LSETXATTR),
            ("SYS_FSETXATTR", SYS_FSETXATTR),
            ("SYS_GETXATTR", SYS_GETXATTR),
            ("SYS_LGETXATTR", SYS_LGETXATTR),
            ("SYS_FGETXATTR", SYS_FGETXATTR),
            ("SYS_LISTXATTR", SYS_LISTXATTR),
            ("SYS_LLISTXATTR", SYS_LLISTXATTR),
            ("SYS_FLISTXATTR", SYS_FLISTXATTR),
            ("SYS_REMOVEXATTR", SYS_REMOVEXATTR),
            ("SYS_LREMOVEXATTR", SYS_LREMOVEXATTR),
            ("SYS_FREMOVEXATTR", SYS_FREMOVEXATTR),
            ("SYS_GETCWD", SYS_GETCWD),
            ("SYS_EVENTFD2", SYS_EVENTFD2),
            ("SYS_EPOLL_CREATE1", SYS_EPOLL_CREATE1),
            ("SYS_EPOLL_CTL", SYS_EPOLL_CTL),
            ("SYS_EPOLL_PWAIT", SYS_EPOLL_PWAIT),
            ("SYS_DUP", SYS_DUP),
            ("SYS_DUP3", SYS_DUP3),
            ("SYS_FCNTL", SYS_FCNTL),
            ("SYS_IOCTL", SYS_IOCTL),
            ("SYS_FLOCK", SYS_FLOCK),
            ("SYS_MKNODAT", SYS_MKNODAT),
            ("SYS_MKDIRAT", SYS_MKDIRAT),
            ("SYS_UNLINKAT", SYS_UNLINKAT),
            ("SYS_SYMLINKAT", SYS_SYMLINKAT),
            ("SYS_LINKAT", SYS_LINKAT),
            ("SYS_RENAMEAT", SYS_RENAMEAT),
            ("SYS_STATFS", SYS_STATFS),
            ("SYS_FSTATFS", SYS_FSTATFS),
            ("SYS_TRUNCATE", SYS_TRUNCATE),
            ("SYS_FTRUNCATE", SYS_FTRUNCATE),
            ("SYS_FACCESSAT", SYS_FACCESSAT),
            ("SYS_CHDIR", SYS_CHDIR),
            ("SYS_FCHDIR", SYS_FCHDIR),
            ("SYS_FCHMOD", SYS_FCHMOD),
            ("SYS_FCHMODAT", SYS_FCHMODAT),
            ("SYS_FCHOWNAT", SYS_FCHOWNAT),
            ("SYS_FCHOWN", SYS_FCHOWN),
            ("SYS_OPENAT", SYS_OPENAT),
            ("SYS_CLOSE", SYS_CLOSE),
            ("SYS_PIPE2", SYS_PIPE2),
            ("SYS_GETDENTS64", SYS_GETDENTS64),
            ("SYS_LSEEK", SYS_LSEEK),
            ("SYS_READ", SYS_READ),
            ("SYS_WRITE", SYS_WRITE),
            ("SYS_READV", SYS_READV),
            ("SYS_WRITEV", SYS_WRITEV),
            ("SYS_PREAD64", SYS_PREAD64),
            ("SYS_PWRITE64", SYS_PWRITE64),
            ("SYS_PREADV", SYS_PREADV),
            ("SYS_PWRITEV", SYS_PWRITEV),
            ("SYS_SENDFILE", SYS_SENDFILE),
            ("SYS_PSELECT6", SYS_PSELECT6),
            ("SYS_PPOLL", SYS_PPOLL),
            ("SYS_SIGNALFD4", SYS_SIGNALFD4),
            ("SYS_VMSPLICE", SYS_VMSPLICE),
            ("SYS_SPLICE", SYS_SPLICE),
            ("SYS_TEE", SYS_TEE),
            ("SYS_READLINKAT", SYS_READLINKAT),
            ("SYS_NEWFSTATAT", SYS_NEWFSTATAT),
            ("SYS_FSTAT", SYS_FSTAT),
            ("SYS_FSYNC", SYS_FSYNC),
            ("SYS_FDATASYNC", SYS_FDATASYNC),
            ("SYS_UTIMENSAT", SYS_UTIMENSAT),
            ("SYS_CAPGET", SYS_CAPGET),
            ("SYS_CAPSET", SYS_CAPSET),
            ("SYS_EXIT", SYS_EXIT),
            ("SYS_EXIT_GROUP", SYS_EXIT_GROUP),
            ("SYS_WAITID", SYS_WAITID),
            ("SYS_SET_TID_ADDRESS", SYS_SET_TID_ADDRESS),
            ("SYS_UNSHARE", SYS_UNSHARE),
            ("SYS_FUTEX", SYS_FUTEX),
            ("SYS_SET_ROBUST_LIST", SYS_SET_ROBUST_LIST),
            ("SYS_GET_ROBUST_LIST", SYS_GET_ROBUST_LIST),
            ("SYS_NANOSLEEP", SYS_NANOSLEEP),
            ("SYS_GETITIMER", SYS_GETITIMER),
            ("SYS_SETITIMER", SYS_SETITIMER),
            ("SYS_CLOCK_SETTIME", SYS_CLOCK_SETTIME),
            ("SYS_CLOCK_GETTIME", SYS_CLOCK_GETTIME),
            ("SYS_CLOCK_GETRES", SYS_CLOCK_GETRES),
            ("SYS_CLOCK_NANOSLEEP", SYS_CLOCK_NANOSLEEP),
            ("SYS_PTRACE", SYS_PTRACE),
            ("SYS_SCHED_GETSCHEDULER", SYS_SCHED_GETSCHEDULER),
            ("SYS_SCHED_GETPARAM", SYS_SCHED_GETPARAM),
            ("SYS_SCHED_SETAFFINITY", SYS_SCHED_SETAFFINITY),
            ("SYS_SCHED_GETAFFINITY", SYS_SCHED_GETAFFINITY),
            ("SYS_SCHED_YIELD", SYS_SCHED_YIELD),
            ("SYS_RESTART_SYSCALL", SYS_RESTART_SYSCALL),
            ("SYS_KILL", SYS_KILL),
            ("SYS_TKILL", SYS_TKILL),
            ("SYS_TGKILL", SYS_TGKILL),
            ("SYS_SIGALTSTACK", SYS_SIGALTSTACK),
            ("SYS_RT_SIGSUSPEND", SYS_RT_SIGSUSPEND),
            ("SYS_RT_SIGACTION", SYS_RT_SIGACTION),
            ("SYS_RT_SIGPROCMASK", SYS_RT_SIGPROCMASK),
            ("SYS_RT_SIGPENDING", SYS_RT_SIGPENDING),
            ("SYS_RT_SIGTIMEDWAIT", SYS_RT_SIGTIMEDWAIT),
            ("SYS_RT_SIGQUEUEINFO", SYS_RT_SIGQUEUEINFO),
            ("SYS_RT_SIGRETURN", SYS_RT_SIGRETURN),
            ("SYS_SETPRIORITY", SYS_SETPRIORITY),
            ("SYS_GETPRIORITY", SYS_GETPRIORITY),
            ("SYS_SETGID", SYS_SETGID),
            ("SYS_SETUID", SYS_SETUID),
            ("SYS_SETRESUID", SYS_SETRESUID),
            ("SYS_GETRESUID", SYS_GETRESUID),
            ("SYS_SETRESGID", SYS_SETRESGID),
            ("SYS_GETRESGID", SYS_GETRESGID),
            ("SYS_TIMES", SYS_TIMES),
            ("SYS_SETPGID", SYS_SETPGID),
            ("SYS_GETPGID", SYS_GETPGID),
            ("SYS_GETSID", SYS_GETSID),
            ("SYS_SETSID", SYS_SETSID),
            ("SYS_GETGROUPS", SYS_GETGROUPS),
            ("SYS_SETGROUPS", SYS_SETGROUPS),
            ("SYS_UNAME", SYS_UNAME),
            ("SYS_GETRLIMIT", SYS_GETRLIMIT),
            ("SYS_SETRLIMIT", SYS_SETRLIMIT),
            ("SYS_GETRUSAGE", SYS_GETRUSAGE),
            ("SYS_UMASK", SYS_UMASK),
            ("SYS_PRCTL", SYS_PRCTL),
            ("SYS_GETCPU", SYS_GETCPU),
            ("SYS_GETTIMEOFDAY", SYS_GETTIMEOFDAY),
            ("SYS_GETPID", SYS_GETPID),
            ("SYS_GETPPID", SYS_GETPPID),
            ("SYS_GETUID", SYS_GETUID),
            ("SYS_GETEUID", SYS_GETEUID),
            ("SYS_GETGID", SYS_GETGID),
            ("SYS_GETEGID", SYS_GETEGID),
            ("SYS_GETTID", SYS_GETTID),
            ("SYS_SYSINFO", SYS_SYSINFO),
            ("SYS_SOCKET", SYS_SOCKET),
            ("SYS_SOCKETPAIR", SYS_SOCKETPAIR),
            ("SYS_BIND", SYS_BIND),
            ("SYS_LISTEN", SYS_LISTEN),
            ("SYS_ACCEPT", SYS_ACCEPT),
            ("SYS_CONNECT", SYS_CONNECT),
            ("SYS_GETSOCKNAME", SYS_GETSOCKNAME),
            ("SYS_GETPEERNAME", SYS_GETPEERNAME),
            ("SYS_SENDTO", SYS_SENDTO),
            ("SYS_RECVFROM", SYS_RECVFROM),
            ("SYS_SETSOCKOPT", SYS_SETSOCKOPT),
            ("SYS_GETSOCKOPT", SYS_GETSOCKOPT),
            ("SYS_SHUTDOWN", SYS_SHUTDOWN),
            ("SYS_SENDMSG", SYS_SENDMSG),
            ("SYS_RECVMSG", SYS_RECVMSG),
            ("SYS_BRK", SYS_BRK),
            ("SYS_MUNMAP", SYS_MUNMAP),
            ("SYS_MREMAP", SYS_MREMAP),
            ("SYS_CLONE", SYS_CLONE),
            ("SYS_EXECVE", SYS_EXECVE),
            ("SYS_MMAP", SYS_MMAP),
            ("SYS_FADVISE64", SYS_FADVISE64),
            ("SYS_MPROTECT", SYS_MPROTECT),
            ("SYS_MSYNC", SYS_MSYNC),
            ("SYS_MINCORE", SYS_MINCORE),
            ("SYS_MADVISE", SYS_MADVISE),
            ("SYS_ACCEPT4", SYS_ACCEPT4),
            ("SYS_RECVMMSG", SYS_RECVMMSG),
            ("SYS_WAIT4", SYS_WAIT4),
            ("SYS_PRLIMIT64", SYS_PRLIMIT64),
            ("SYS_SENDMMSG", SYS_SENDMMSG),
            ("SYS_RENAMEAT2", SYS_RENAMEAT2),
            ("SYS_GETRANDOM", SYS_GETRANDOM),
            ("SYS_MEMFD_CREATE", SYS_MEMFD_CREATE),
            ("SYS_EXECVEAT", SYS_EXECVEAT),
            ("SYS_MEMBARRIER", SYS_MEMBARRIER),
            ("SYS_COPY_FILE_RANGE", SYS_COPY_FILE_RANGE),
            ("SYS_STATX", SYS_STATX),
            ("SYS_RSEQ", SYS_RSEQ),
            ("SYS_CLONE3", SYS_CLONE3),
            ("SYS_CLOSE_RANGE", SYS_CLOSE_RANGE),
            ("SYS_OPENAT2", SYS_OPENAT2),
            ("SYS_FACCESSAT2", SYS_FACCESSAT2),
            ("SYS_EPOLL_PWAIT2", SYS_EPOLL_PWAIT2),
        ];

        for pair in all.windows(2) {
            assert!(
                pair[0].1 < pair[1].1,
                "{} ({}) must precede {} ({})",
                pair[0].0,
                pair[0].1,
                pair[1].0,
                pair[1].1
            );
        }
        assert_eq!(all.len(), 175);
    }
}
