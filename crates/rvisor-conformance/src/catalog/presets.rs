use std::fmt;

/// Progressive conformance tier guiding the kernel swath's implementation queue.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Tier {
    /// Minimal single-threaded syscall tests (no threads, networking, cgroups,
    /// privileges, or heavy filesystem dependencies): first targets after G1.
    G1Adjacent,
    /// Other single-threaded syscall tests (including fs, net, IPC, or privileged
    /// tests that do not spawn threads or use futexes).
    SingleThread,
    /// Multi-threaded syscall tests using pthreads, `thread_util`, `ScopedThread`,
    /// `CLONE_THREAD`, futexes, or Abseil synchronization primitives.
    Threaded,
}

impl Tier {
    pub const ALL: [Self; 3] = [Self::G1Adjacent, Self::SingleThread, Self::Threaded];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::G1Adjacent => "g1-adjacent",
            Self::SingleThread => "single-thread",
            Self::Threaded => "threaded",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "g1-adjacent" | "g1" => Ok(Self::G1Adjacent),
            "single-thread" | "single" => Ok(Self::SingleThread),
            "threaded" | "multi-thread" => Ok(Self::Threaded),
            other => Err(format!(
                "unknown tier `{other}` (expected `g1-adjacent`, `single-thread`, or `threaded`)"
            )),
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Curated work-queue presets agreed on Issue #6 (`[to:kernel]`) and Issue #875 (`[to:devex]`).
///
/// Unlike [`Tier`] (which classifies every target automatically from gVisor's
/// `BUILD` rules and sources), a [`Preset`] selects an explicit milestone smoke
/// slice by test binary name even when no `manifest.json` is present.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Preset {
    /// Tier 0 (`g1-adjacent`): `brk`, `mmap` (includes `mprotect`), `sigaction`,
    /// `sigprocmask`, `sigaltstack`, `clock_gettime`, `clock_getres`,
    /// `nanosleep` (`clock_nanosleep`), `getpid`, `write`.
    G1Adjacent,
    /// Tier 1 (`vfs-proc`): `pipe`, `dup`, `open`, `read`, `stat`, `mkdir`,
    /// `unlink`, `rename`, `fork`, `exec`, `wait`.
    VfsProc,
    /// Tier 2 (`threads-readiness-pty`): `futex`, `tgkill`, `poll`, `ppoll`,
    /// `epoll`, `eventfd`, `pty`.
    ThreadsReadinessPty,
    /// Tier 3 (`net-sockets`): curated socket/TCP/UDP/AF_UNIX/netlink targets
    /// (Issue #875, network Phase 2 Step 8).
    NetSockets,
}

impl Preset {
    pub const ALL: [Self; 4] = [
        Self::G1Adjacent,
        Self::VfsProc,
        Self::ThreadsReadinessPty,
        Self::NetSockets,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::G1Adjacent => "g1-adjacent",
            Self::VfsProc => "vfs-proc",
            Self::ThreadsReadinessPty => "threads-readiness-pty",
            Self::NetSockets => "net-sockets",
        }
    }

    pub const fn tier_label(self) -> &'static str {
        match self {
            Self::G1Adjacent => "tier0",
            Self::VfsProc => "tier1",
            Self::ThreadsReadinessPty => "tier2",
            Self::NetSockets => "tier3",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "tier0" | "tier-0" | "g1-adjacent" | "tier0:g1-adjacent" => Ok(Self::G1Adjacent),
            "tier1" | "tier-1" | "vfs-proc" | "tier1:vfs-proc" => Ok(Self::VfsProc),
            "tier2" | "tier-2" | "threads-readiness-pty" | "tier2:threads-readiness-pty" => {
                Ok(Self::ThreadsReadinessPty)
            }
            "tier3" | "tier-3" | "net-sockets" | "tier3:net-sockets" => Ok(Self::NetSockets),
            other => Err(format!(
                "unknown preset `{other}` (expected `tier0`/`g1-adjacent`, `tier1`/`vfs-proc`, `tier2`/`threads-readiness-pty`, or `tier3`/`net-sockets`)"
            )),
        }
    }

    /// Syscall/subsystem names requested for this preset (Issue #6 / Issue #875).
    pub const fn requested_syscalls(self) -> &'static [&'static str] {
        match self {
            Self::G1Adjacent => &[
                "brk",
                "mmap",
                "mprotect",
                "sigaction",
                "sigprocmask",
                "sigaltstack",
                "clock_gettime",
                "clock_getres",
                "nanosleep",
                "getpid",
                "write",
            ],
            Self::VfsProc => &[
                "pipe", "dup", "open", "read", "stat", "mkdir", "unlink", "rename", "fork", "exec",
                "wait",
            ],
            Self::ThreadsReadinessPty => &[
                "futex", "tgkill", "poll", "ppoll", "epoll", "eventfd", "pty",
            ],
            Self::NetSockets => &[
                "socket",
                "tcp_socket",
                "udp_socket",
                "socket_unix_stream",
                "socket_unix_dgram",
                "socket_unix_seqpacket",
                "socket_unix_pair",
                "socket_ip_tcp_loopback",
                "socket_ip_udp_loopback",
                "socket_ipv4_udp_unbound_loopback",
                "socket_ipv6_udp_unbound_loopback",
                "socket_netlink_route",
                "socket_netlink_uevent",
                "socket_domain",
                "socket_capability",
                "socket_blocking_local",
                "socket_non_stream_blocking_local",
            ],
        }
    }

    /// Concrete gVisor `test/syscalls/linux/*_test` binary names matched by this preset.
    ///
    /// Note on Tier 0 mapping to gVisor's repository layout:
    /// - `mprotect` subtests live inside `mmap_test` (`mprotect_test` is also matched if present).
    /// - `nanosleep` subtests live inside `clock_nanosleep_test` (`nanosleep_test` is also matched if present).
    /// - gVisor has no standalone `getpid_test` (`getpid_test` is matched if present; `getpid(2)` is
    ///   exercised across `sigaction_test`, `sigprocmask_test`, `write_test`, and `processes_test`).
    ///
    /// Note on Tier 3 (`net-sockets`) mapping to gVisor's repository layout:
    /// - `socket_unix_dgram` lives in `socket_unix_dgram_local_test`.
    /// - `socket_unix_seqpacket` lives in `socket_unix_seqpacket_local_test`.
    pub const fn binary_names(self) -> &'static [&'static str] {
        match self {
            Self::G1Adjacent => &[
                "brk_test",
                "mmap_test",
                "mprotect_test",
                "sigaction_test",
                "sigprocmask_test",
                "sigaltstack_test",
                "clock_gettime_test",
                "clock_getres_test",
                "clock_nanosleep_test",
                "nanosleep_test",
                "getpid_test",
                "write_test",
            ],
            Self::VfsProc => &[
                "pipe_test",
                "dup_test",
                "open_test",
                "read_test",
                "stat_test",
                "mkdir_test",
                "unlink_test",
                "rename_test",
                "fork_test",
                "exec_test",
                "wait_test",
            ],
            Self::ThreadsReadinessPty => &[
                "futex_test",
                "tgkill_test",
                "poll_test",
                "ppoll_test",
                "epoll_test",
                "eventfd_test",
                "pty_test",
            ],
            Self::NetSockets => &[
                "socket_test",
                "tcp_socket_test",
                "udp_socket_test",
                "socket_unix_stream_test",
                "socket_unix_dgram_local_test",
                "socket_unix_seqpacket_local_test",
                "socket_unix_pair_test",
                "socket_ip_tcp_loopback_test",
                "socket_ip_udp_loopback_test",
                "socket_ipv4_udp_unbound_loopback_test",
                "socket_ipv6_udp_unbound_loopback_test",
                "socket_netlink_route_test",
                "socket_netlink_uevent_test",
                "socket_domain_test",
                "socket_capability_test",
                "socket_blocking_local_test",
                "socket_non_stream_blocking_local_test",
            ],
        }
    }

    /// Returns `true` if `binary_name` belongs to this preset.
    pub fn matches_binary(self, binary_name: &str) -> bool {
        self.binary_names().contains(&binary_name)
    }

    /// Return the curated [`Preset`] containing `binary_name`, if any.
    pub fn for_binary(binary_name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|p| p.matches_binary(binary_name))
    }

    /// Human-readable description of all curated presets.
    pub fn format_all() -> String {
        let mut out = String::from("Curated conformance presets (Issue #6, Issue #875):\n\n");
        for preset in Self::ALL {
            out.push_str(&format!(
                "  {} ({})\n    Syscalls: {}\n    Targets:  {}\n\n",
                preset.tier_label(),
                preset.as_str(),
                preset.requested_syscalls().join(", "),
                preset.binary_names().join(", "),
            ));
        }
        out
    }
}

impl fmt::Display for Preset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Functional category/requirement tags attached to each syscall test.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum Category {
    Fs,
    Net,
    Cgroup,
    Privileged,
    Signal,
    Mm,
    Process,
    Ipc,
    Time,
    ArchSpecific,
    NeedsHelpers,
}

impl Category {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fs => "fs",
            Self::Net => "net",
            Self::Cgroup => "cgroup",
            Self::Privileged => "privileged",
            Self::Signal => "signal",
            Self::Mm => "mm",
            Self::Process => "process",
            Self::Ipc => "ipc",
            Self::Time => "time",
            Self::ArchSpecific => "arch-specific",
            Self::NeedsHelpers => "needs-helpers",
        }
    }

    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "fs" => Ok(Self::Fs),
            "net" => Ok(Self::Net),
            "cgroup" => Ok(Self::Cgroup),
            "privileged" => Ok(Self::Privileged),
            "signal" => Ok(Self::Signal),
            "mm" => Ok(Self::Mm),
            "process" => Ok(Self::Process),
            "ipc" => Ok(Self::Ipc),
            "time" => Ok(Self::Time),
            "arch-specific" => Ok(Self::ArchSpecific),
            "needs-helpers" => Ok(Self::NeedsHelpers),
            other => Err(format!("unknown category `{other}`")),
        }
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
