use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use crate::build_parser::{CcBinaryTarget, LinuxSyscallBuild, SyscallTestMeta};

use super::TestEntry;
use super::presets::{Category, Tier};

pub(super) fn load_combined_source(
    bin: &CcBinaryTarget,
    local_libs: &[String],
    build: &LinuxSyscallBuild,
    src_dir: Option<&Path>,
) -> String {
    let Some(dir) = src_dir else {
        return String::new();
    };
    let mut combined = String::new();
    for src in &bin.srcs {
        if let Ok(text) = fs::read_to_string(dir.join(src)) {
            combined.push_str(&text);
            combined.push('\n');
        }
    }
    for lib_name in local_libs {
        if let Some(lib) = build.libraries.get(lib_name) {
            for src in &lib.srcs {
                if let Ok(text) = fs::read_to_string(dir.join(src)) {
                    combined.push_str(&text);
                    combined.push('\n');
                }
            }
        }
    }
    combined
}

pub(super) fn classify_target(
    bin: &CcBinaryTarget,
    local_libs: Vec<String>,
    all_deps: &[String],
    meta: Option<&SyscallTestMeta>,
    source_text: &str,
) -> TestEntry {
    let name = &bin.name;
    let dep_has = |needle: &str| all_deps.iter().any(|d| d.contains(needle));

    let uses_threads = dep_has("thread_util")
        || dep_has("absl/synchronization")
        || name.contains("futex")
        || name.contains("concurrency")
        || name.contains("pthread")
        || source_text.contains("ScopedThread")
        || source_text.contains("pthread_create")
        || source_text.contains("std::thread")
        || source_text.contains("CLONE_THREAD")
        || source_text.contains("SYS_futex")
        || source_text.contains("FUTEX_WAIT");

    let mut cats = BTreeSet::new();

    // Net detection
    let is_net = dep_has("socket_util")
        || dep_has("ip_socket_test_util")
        || dep_has("unix_domain_socket")
        || dep_has("socket_netlink")
        || dep_has("iptables")
        || meta.is_some_and(|m| {
            m.add_hostinet || m.nftables || m.add_host_connector || m.add_host_uds
        })
        || name.contains("socket")
        || name.contains("tcp")
        || name.contains("udp")
        || name.contains("accept_bind")
        || name.starts_with("bind")
        || name.starts_with("connect")
        || name.contains("iptables")
        || name.contains("nftables")
        || name.contains("raw_socket")
        || name.contains("packet_socket")
        || name.contains("ping")
        || name.contains("bridge")
        || name.contains("tuntap")
        || name.contains("netlink");
    if is_net {
        cats.insert(Category::Net);
    }

    // Cgroup detection
    let is_cgroup = dep_has("cgroup_util")
        || name.starts_with("cgroup")
        || meta.is_some_and(|m| m.in_sandbox_cgroup.is_some());
    if is_cgroup {
        cats.insert(Category::Cgroup);
    }

    // Privileged / capability detection
    let is_privileged = dep_has("capability_util")
        || dep_has("mount_util")
        || dep_has("uid_util")
        || is_cgroup
        || name.contains("capabilit")
        || name.contains("chroot")
        || name.contains("pivot_root")
        || name.contains("mount")
        || name.contains("chown")
        || name.contains("setuid")
        || name.contains("uidgid")
        || name.contains("unshare")
        || name.contains("userns")
        || name.contains("syslog")
        || name.contains("iptables")
        || name.contains("nftables")
        || name.contains("raw_socket")
        || name.contains("packet_socket")
        || name.contains("tuntap")
        || name.contains("bridge")
        || source_text.contains("HaveCapability")
        || source_text.contains("AutoCapability")
        || source_text.contains("CAP_SYS_ADMIN")
        || source_text.contains("CAP_NET_ADMIN")
        || source_text.contains("CAP_NET_RAW")
        || source_text.contains("CAP_SYS_CHROOT");
    if is_privileged {
        cats.insert(Category::Privileged);
    }

    // Filesystem detection
    let is_fs = dep_has("fs_util")
        || dep_has("temp_path")
        || dep_has("mount_util")
        || dep_has("file_base")
        || dep_has("temp_umask")
        || dep_has("pty_util")
        || dep_has("io_uring_util")
        || dep_has("proc_util")
        || meta.is_some_and(|m| {
            m.add_fusefs || m.add_overlay || m.use_tmpfs || m.requires_atime || m.iouring
        })
        || has_any_prefix(
            name,
            &[
                "access",
                "aio",
                "chdir",
                "chmod",
                "chown",
                "chroot",
                "close_range",
                "copy_file_range",
                "creat",
                "deleted",
                "dev_",
                "dup",
                "fallocate",
                "fchdir",
                "fcntl",
                "flock",
                "fsync",
                "ftruncate",
                "getdents",
                "inotify",
                "io_uring",
                "ioctl",
                "link",
                "lseek",
                "memfd",
                "mkdir",
                "mknod",
                "mount",
                "open",
                "pivot_root",
                "pread",
                "proc",
                "pty",
                "pwrite",
                "read",
                "rename",
                "rmdir",
                "sendfile",
                "splice",
                "stat",
                "sticky",
                "symlink",
                "sync",
                "sys_",
                "truncate",
                "tty",
                "umask",
                "unlink",
                "utimes",
                "write",
                "xattr",
            ],
        );
    if is_fs {
        cats.insert(Category::Fs);
    }

    // Signal detection
    if dep_has("signal_util")
        || has_any_prefix(
            name,
            &[
                "sig", "rtsignal", "kill", "tgkill", "tkill", "pause", "alarm", "itimer",
            ],
        )
    {
        cats.insert(Category::Signal);
    }

    // Memory management detection
    if dep_has("memory_util")
        || has_any_prefix(
            name,
            &[
                "brk",
                "mmap",
                "mprotect",
                "mremap",
                "munmap",
                "madvise",
                "mlock",
                "mincore",
                "msync",
                "membarrier",
                "mbind",
                "process_vm",
                "shm",
                "fault",
            ],
        )
    {
        cats.insert(Category::Mm);
    }

    // Process / task management detection
    if dep_has("multiprocess_util")
        || dep_has("rlimit_util")
        || has_any_prefix(
            name,
            &[
                "fork",
                "vfork",
                "exec",
                "exit",
                "wait",
                "getpid",
                "gettid",
                "getcpu",
                "getrusage",
                "rlimit",
                "prctl",
                "arch_prctl",
                "ptrace",
                "sched",
                "affinity",
                "priority",
                "processes",
                "pgrp",
                "session",
                "uname",
                "seccomp",
                "landlock",
                "rseq",
                "sysinfo",
                "getrandom",
            ],
        )
    {
        cats.insert(Category::Process);
    }

    // Time / clock / timer detection
    if dep_has("time_util")
        || dep_has("timer_util")
        || has_any_prefix(
            name,
            &["clock", "time", "timer", "alarm", "itimer", "vdso_clock"],
        )
    {
        cats.insert(Category::Time);
    }

    // IPC detection
    if dep_has("eventfd_util")
        || dep_has("epoll_util")
        || has_any_prefix(
            name,
            &[
                "futex", "pipe", "eventfd", "epoll", "poll", "ppoll", "select", "pselect", "mq",
                "msgqueue", "sem", "shm", "signalfd",
            ],
        )
    {
        cats.insert(Category::Ipc);
    }

    // Arch-specific detection
    let is_arch_specific = bin.arch_specific
        || has_any_prefix(
            name,
            &[
                "32bit",
                "arch_prctl",
                "fpsig",
                "fpstate",
                "pointer_auth",
                "sigreturn",
                "sysret",
                "vsyscall",
                "exceptions",
            ],
        );
    if is_arch_specific {
        cats.insert(Category::ArchSpecific);
    }

    // Helper data deps detection
    if !bin.data.is_empty() {
        cats.insert(Category::NeedsHelpers);
    }

    // Tier assignment:
    // 1. Threaded: uses threads / futexes / pthread / synchronization
    // 2. G1Adjacent: single-threaded, minimal/no fs or net, non-cgroup, non-privileged,
    //    no helper binaries, no multiprocess fork/exec requirements, or core G1 MM/signal/basic
    //    tests (`brk_test`, `clock_getres_test`, `sigaction_test`, `mmap_test`, `munmap_test`,
    //    `mincore_test`, `getrandom_test`, `getcpu_test`, `sysinfo_test`, `sched_yield_test`,
    //    `sigprocmask_test`, `sigreturn_test`, `bad_test`, etc.).
    let heavy_fs = dep_has("mount_util")
        || dep_has("file_base")
        || dep_has("pty_util")
        || dep_has("io_uring_util")
        || dep_has("temp_umask")
        || meta.is_some_and(|m| m.add_fusefs || m.add_overlay || m.use_tmpfs);
    let simple_fs_only = !heavy_fs
        && !dep_has("fs_util")
        && !dep_has("temp_path")
        && !dep_has("proc_util")
        && !dep_has("epoll_util")
        && !dep_has("eventfd_util")
        && !dep_has("multiprocess_util");

    // `mmap_test` and `mprotect_test` / `mremap_test` / `madvise_test` are classic G1-adjacent MM
    // tests even though a few subtests touch a temp file or fork; we allow minimal single-threaded
    // core MM tests (`brk_test`, `mmap_test`, `munmap_test`, `mincore_test`) when not threaded/net/privileged.
    let is_core_g1_mm = matches!(
        name.as_str(),
        "brk_test" | "mmap_test" | "munmap_test" | "mincore_test" | "mprotect_test" | "mremap_test"
    );

    let tier = if uses_threads {
        Tier::Threaded
    } else if !is_net
        && !is_cgroup
        && !is_privileged
        && bin.data.is_empty()
        && (simple_fs_only && !cats.contains(&Category::Fs) || is_core_g1_mm)
    {
        Tier::G1Adjacent
    } else {
        Tier::SingleThread
    };

    let uses_test_main = dep_has("test_main");
    let uses_errno_safe_allocator = bin
        .malloc
        .as_deref()
        .is_some_and(|m| m.contains("errno_safe_allocator"));

    TestEntry {
        name: bin.name.clone(),
        tier,
        categories: cats.into_iter().collect(),
        srcs: bin.srcs.clone(),
        local_libs,
        data_deps: bin.data.clone(),
        arch_specific: is_arch_specific,
        supported_arches: bin.supported_arches.clone(),
        uses_threads,
        uses_test_main,
        uses_errno_safe_allocator,
        size: meta.and_then(|m| m.size.clone()),
        allow_native: meta.and_then(|m| m.allow_native),
    }
}

fn has_any_prefix(name: &str, prefixes: &[&str]) -> bool {
    prefixes.iter().any(|p| name.starts_with(p))
}
