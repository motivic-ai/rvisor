#![forbid(unsafe_code)]

//! Automatic cataloging, progressive tiering, and category tagging of gVisor
//! Linux syscall tests from `test/syscalls/linux/BUILD` and test sources.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::Path;

use crate::build_parser::{CcBinaryTarget, LinuxSyscallBuild, SyscallTestMeta};
use crate::elf::Arch;
use crate::json::JsonValue;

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

/// One classified gVisor syscall test binary target.
#[derive(Clone, Debug)]
pub struct TestEntry {
    pub name: String,
    pub tier: Tier,
    pub categories: Vec<Category>,
    pub srcs: Vec<String>,
    pub local_libs: Vec<String>,
    pub data_deps: Vec<String>,
    pub arch_specific: bool,
    pub supported_arches: Vec<Arch>,
    pub uses_threads: bool,
    pub uses_test_main: bool,
    pub uses_errno_safe_allocator: bool,
    pub size: Option<String>,
    pub allow_native: Option<bool>,
}

impl TestEntry {
    pub fn supports_arch(&self, arch: Arch) -> bool {
        self.supported_arches.contains(&arch)
    }

    pub fn has_category(&self, cat: Category) -> bool {
        self.categories.contains(&cat)
    }

    pub fn to_json(&self) -> JsonValue {
        let mut obj = BTreeMap::new();
        obj.insert("name".into(), JsonValue::Str(self.name.clone()));
        obj.insert("tier".into(), JsonValue::Str(self.tier.as_str().into()));
        obj.insert(
            "categories".into(),
            JsonValue::Array(
                self.categories
                    .iter()
                    .map(|c| JsonValue::Str(c.as_str().into()))
                    .collect(),
            ),
        );
        obj.insert(
            "srcs".into(),
            JsonValue::Array(self.srcs.iter().cloned().map(JsonValue::Str).collect()),
        );
        obj.insert(
            "local_libs".into(),
            JsonValue::Array(
                self.local_libs
                    .iter()
                    .cloned()
                    .map(JsonValue::Str)
                    .collect(),
            ),
        );
        obj.insert(
            "data_deps".into(),
            JsonValue::Array(self.data_deps.iter().cloned().map(JsonValue::Str).collect()),
        );
        obj.insert("arch_specific".into(), JsonValue::Bool(self.arch_specific));
        obj.insert(
            "supported_arches".into(),
            JsonValue::Array(
                self.supported_arches
                    .iter()
                    .map(|a| JsonValue::Str(a.as_str().into()))
                    .collect(),
            ),
        );
        obj.insert("uses_threads".into(), JsonValue::Bool(self.uses_threads));
        if let Some(size) = &self.size {
            obj.insert("size".into(), JsonValue::Str(size.clone()));
        }
        if let Some(allow_native) = self.allow_native {
            obj.insert("allow_native".into(), JsonValue::Bool(allow_native));
        }
        JsonValue::Object(obj)
    }
}

/// Complete catalog derived automatically from a gVisor checkout.
#[derive(Clone, Debug)]
pub struct Catalog {
    pub arch: Arch,
    pub tests: Vec<TestEntry>,
    pub helper_binaries: Vec<String>,
}

impl Catalog {
    /// Load and classify all syscall test targets from `gvisor_dir`.
    pub fn from_gvisor_dir(gvisor_dir: &Path, arch: Arch) -> Result<Self, String> {
        let build = LinuxSyscallBuild::load(gvisor_dir, arch)?;
        Ok(Self::from_build(
            &build,
            Some(&gvisor_dir.join("test/syscalls/linux")),
            arch,
        ))
    }

    /// Classify targets from an already-parsed [`LinuxSyscallBuild`].
    /// If `src_dir` is provided, test `.cc` sources are also inspected for
    /// threading and capability/privilege markers.
    pub fn from_build(build: &LinuxSyscallBuild, src_dir: Option<&Path>, arch: Arch) -> Self {
        let mut tests = Vec::new();
        let mut helper_binaries = Vec::new();

        for bin in &build.binaries {
            if !bin.name.ends_with("_test") {
                helper_binaries.push(bin.name.clone());
                continue;
            }
            let (local_libs, all_deps) = build.resolve_transitive_deps(&bin.deps);
            let meta = build.syscall_meta.get(&bin.name);
            let source_text = load_combined_source(bin, &local_libs, build, src_dir);
            let entry = classify_target(bin, local_libs, &all_deps, meta, &source_text);
            tests.push(entry);
        }

        tests.sort_by(|a, b| a.name.cmp(&b.name));
        helper_binaries.sort();

        Self {
            arch,
            tests,
            helper_binaries,
        }
    }

    /// Filter catalog entries by optional tier, category, and substring.
    pub fn filter(
        &self,
        tier: Option<Tier>,
        category: Option<Category>,
        substring: Option<&str>,
    ) -> Vec<&TestEntry> {
        self.filter_with_preset(tier, None, category, substring)
    }

    /// Filter catalog entries by optional tier, curated preset, category, and substring.
    pub fn filter_with_preset(
        &self,
        tier: Option<Tier>,
        preset: Option<Preset>,
        category: Option<Category>,
        substring: Option<&str>,
    ) -> Vec<&TestEntry> {
        self.tests
            .iter()
            .filter(|t| tier.is_none_or(|want| t.tier == want))
            .filter(|t| preset.is_none_or(|want| want.matches_binary(&t.name)))
            .filter(|t| category.is_none_or(|want| t.has_category(want)))
            .filter(|t| substring.is_none_or(|sub| t.name.contains(sub)))
            .collect()
    }

    pub fn tier_counts(&self) -> BTreeMap<Tier, usize> {
        let mut counts = BTreeMap::new();
        for tier in Tier::ALL {
            counts.insert(tier, 0);
        }
        for t in &self.tests {
            *counts.entry(t.tier).or_default() += 1;
        }
        counts
    }

    pub fn category_counts(&self) -> BTreeMap<Category, usize> {
        let mut counts = BTreeMap::new();
        for t in &self.tests {
            for &cat in &t.categories {
                *counts.entry(cat).or_default() += 1;
            }
        }
        counts
    }

    pub fn to_json(&self, entries: &[&TestEntry]) -> JsonValue {
        let mut tier_summary = BTreeMap::new();
        for tier in Tier::ALL {
            let n = entries.iter().filter(|e| e.tier == tier).count();
            tier_summary.insert(tier.as_str().into(), JsonValue::Int(n as i64));
        }
        let mut cat_counts: BTreeMap<String, usize> = BTreeMap::new();
        for e in entries {
            for c in &e.categories {
                *cat_counts.entry(c.as_str().into()).or_default() += 1;
            }
        }
        let cat_summary: BTreeMap<String, JsonValue> = cat_counts
            .into_iter()
            .map(|(k, v)| (k, JsonValue::Int(v as i64)))
            .collect();

        let mut root = BTreeMap::new();
        root.insert("arch".into(), JsonValue::Str(self.arch.as_str().into()));
        root.insert("total_tests".into(), JsonValue::Int(entries.len() as i64));
        root.insert("tier_counts".into(), JsonValue::Object(tier_summary));
        root.insert("category_counts".into(), JsonValue::Object(cat_summary));
        root.insert(
            "helper_binaries".into(),
            JsonValue::Array(
                self.helper_binaries
                    .iter()
                    .cloned()
                    .map(JsonValue::Str)
                    .collect(),
            ),
        );
        root.insert(
            "tests".into(),
            JsonValue::Array(entries.iter().map(|e| e.to_json()).collect()),
        );
        JsonValue::Object(root)
    }

    pub fn format_table(&self, entries: &[&TestEntry]) -> String {
        let mut out = String::new();
        let g1 = entries
            .iter()
            .filter(|e| e.tier == Tier::G1Adjacent)
            .count();
        let st = entries
            .iter()
            .filter(|e| e.tier == Tier::SingleThread)
            .count();
        let th = entries.iter().filter(|e| e.tier == Tier::Threaded).count();
        out.push_str(&format!(
            "gVisor Syscall Test Catalog (arch={}): {} tests ({} g1-adjacent, {} single-thread, {} threaded; {} helper binaries)\n\n",
            self.arch,
            entries.len(),
            g1,
            st,
            th,
            self.helper_binaries.len()
        ));
        out.push_str(&format!(
            "{:<48} {:<15} {:<32} {}\n",
            "TARGET", "TIER", "CATEGORIES", "ARCHES"
        ));
        out.push_str(&"-".repeat(110));
        out.push('\n');
        for e in entries {
            let cats: Vec<&str> = e.categories.iter().map(|c| c.as_str()).collect();
            let arches: Vec<&str> = e.supported_arches.iter().map(|a| a.as_str()).collect();
            out.push_str(&format!(
                "{:<48} {:<15} {:<32} {}\n",
                e.name,
                e.tier.as_str(),
                if cats.is_empty() {
                    "-".to_string()
                } else {
                    cats.join(",")
                },
                arches.join(","),
            ));
        }
        out
    }
}

fn load_combined_source(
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

fn classify_target(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_all_and_parsing_cover_tier0_through_tier3() {
        assert_eq!(Preset::ALL.len(), 4);
        assert_eq!(
            Preset::ALL,
            [
                Preset::G1Adjacent,
                Preset::VfsProc,
                Preset::ThreadsReadinessPty,
                Preset::NetSockets,
            ]
        );

        for alias in ["tier0", "tier-0", "g1-adjacent", "tier0:g1-adjacent"] {
            assert_eq!(Preset::parse(alias).unwrap(), Preset::G1Adjacent);
        }
        for alias in ["tier1", "tier-1", "vfs-proc", "tier1:vfs-proc"] {
            assert_eq!(Preset::parse(alias).unwrap(), Preset::VfsProc);
        }
        for alias in [
            "tier2",
            "tier-2",
            "threads-readiness-pty",
            "tier2:threads-readiness-pty",
        ] {
            assert_eq!(Preset::parse(alias).unwrap(), Preset::ThreadsReadinessPty);
        }
        for alias in ["tier3", "tier-3", "net-sockets", "tier3:net-sockets"] {
            assert_eq!(Preset::parse(alias).unwrap(), Preset::NetSockets);
        }

        assert_eq!(Preset::NetSockets.as_str(), "net-sockets");
        assert_eq!(Preset::NetSockets.tier_label(), "tier3");
        assert_eq!(Preset::NetSockets.to_string(), "net-sockets");

        let err = Preset::parse("tier99").unwrap_err();
        assert!(err.contains("tier3"));
        assert!(err.contains("net-sockets"));
    }

    #[test]
    fn preset_net_sockets_targets_are_disjoint_and_well_formed() {
        let mut seen = BTreeSet::new();
        for preset in Preset::ALL {
            assert!(
                !preset.requested_syscalls().is_empty(),
                "{preset} requested_syscalls should not be empty"
            );
            assert!(
                !preset.binary_names().is_empty(),
                "{preset} binary_names should not be empty"
            );
            for &bin in preset.binary_names() {
                assert!(
                    bin.ends_with("_test"),
                    "binary name `{bin}` must end with _test"
                );
                assert!(
                    seen.insert(bin),
                    "binary `{bin}` appears in multiple presets"
                );
                assert_eq!(Preset::for_binary(bin), Some(preset));
            }
        }

        let expected_tier3 = [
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
        ];
        assert_eq!(Preset::NetSockets.binary_names(), &expected_tier3);
        assert_eq!(
            Preset::NetSockets.requested_syscalls().len(),
            expected_tier3.len()
        );

        let formatted = Preset::format_all();
        assert!(formatted.contains("tier3 (net-sockets)"));
        assert!(formatted.contains("socket_unix_dgram_local_test"));
        assert!(formatted.contains("socket_netlink_route_test"));
    }
}
